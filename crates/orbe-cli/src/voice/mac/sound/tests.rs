use super::*;

#[test]
fn stereo_input_is_mixed_and_overrun_discards_the_utterance() {
    let (mut writer, mut reader) = RingBuffer::new(1);
    assert!(!mix(&[0.75, -0.25, 1.0, 0.0], 2, &mut writer));
    assert_eq!(reader.pop(), Ok(0.25));
    assert!(!mix(&[f32::NAN], 1, &mut writer));
    assert!(reader.is_empty());
}

#[test]
fn a_new_press_discards_only_prior_speech_and_underrun_is_silent() -> Result<()> {
    let (mut writer, mut reader) = RingBuffer::new(10);
    writer.push_entire_slice(&[(0, 0.125), (0, -0.25), (0, 0.875)])?;
    let generation = AtomicU32::new(0);
    let mut frames = [0.0; 2];
    render(&mut frames, 2, &mut reader, &generation);
    assert_eq!(frames, [0.125; 2]);
    // Advance generation while stale frames remain, then push new-generation audio.
    generation.store(1, Ordering::Release);
    writer.push_entire_slice(&[(1, 0.75), (1, -0.625)])?;
    let mut frames = [1.0; 6];
    render(&mut frames, 2, &mut reader, &generation);
    assert_eq!(frames, [0.75, 0.75, -0.625, -0.625, 0.0, 0.0]);
    assert!(reader.is_empty());
    assert_eq!(generation.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn repeated_flushes_drain_all_stale_generations_without_truncating_new_speech() -> Result<()> {
    let (mut writer, mut reader) = RingBuffer::new(16);
    writer.push_entire_slice(&[(1, 0.1), (1, 0.2), (2, 0.3), (2, 0.4), (3, 0.9)])?;
    let generation = AtomicU32::new(3);
    let mut frames = [0.0; 4];
    render(&mut frames, 2, &mut reader, &generation);
    assert_eq!(frames, [0.9, 0.9, 0.0, 0.0]);
    assert!(reader.is_empty());

    // Flushing with no new speech drains every stale sample and outputs silence.
    writer.push_entire_slice(&[(3, 0.5), (3, -0.5)])?;
    generation.store(4, Ordering::Release);
    let mut silence = [1.0; 2];
    render(&mut silence, 2, &mut reader, &generation);
    assert_eq!(silence, [0.0, 0.0]);
    assert!(reader.is_empty());
    Ok(())
}

#[test]
fn hardware_format_limits_bound_buffers() {
    let check = |sample_rate, channels| {
        rate(&StreamConfig {
            sample_rate,
            channels,
            buffer_size: cpal::BufferSize::Default,
        })
    };
    assert!(check(0, 1).is_err());
    assert!(check(44_100, 0).is_err());
    assert!(check(44_100, 2).is_ok());
    assert!(check(192_000, 1).is_ok());
    assert!(check(192_001, 1).is_err());
    for sample_rate in [8_000, 16_000, 44_100, 48_000, 96_000, 192_000] {
        let chunk = capture_chunk(sample_rate);
        assert_eq!(chunk * 25, sample_rate);
        assert!(chunk < sample_rate / 2);
    }
}

#[test]
fn conversion_preserves_duration_and_flushes_the_final_syllable() -> Result<()> {
    for (input, output) in [
        (48_000, MIC_RATE),
        (44_100, MIC_RATE),
        (16_000, MIC_RATE),
        (SPEECH_RATE, 48_000),
        (SPEECH_RATE, 44_100),
    ] {
        let mut convert = Converter::new(input, output);
        let mut result = Vec::new();
        let data = vec![0.5; usize::try_from(input)? / 10];
        for block in data.chunks(137) {
            result.extend(convert.convert(block, false)?);
        }
        result.extend(convert.convert(&[], true)?);
        assert_eq!(result.len(), usize::try_from(output)? / 10);
        assert!(result.last().is_some_and(|sample| *sample > 0.15));
        let next = convert.convert(&[0.0; 170], true)?;
        assert_ne!(next, [] as [f32; 0]);
        assert!(next.iter().all(|sample| sample.abs() < 0.0001));
    }
    Ok(())
}

#[test]
fn stream_error_classification_allows_bluetooth_rate_switches_and_xruns_but_faults_disconnects() {
    let faults = Faults::default();
    let rate_changed = AtomicBool::new(false);

    record_stream_error(cpal::ErrorKind::StreamInvalidated, &faults, &rate_changed);
    assert!(!faults.failed.load(Ordering::Relaxed));
    assert!(!faults.disconnected.load(Ordering::Relaxed));
    assert!(rate_changed.swap(false, Ordering::AcqRel));

    record_stream_error(cpal::ErrorKind::Xrun, &faults, &rate_changed);
    assert!(!faults.failed.load(Ordering::Relaxed));
    assert!(!faults.disconnected.load(Ordering::Relaxed));
    assert!(!rate_changed.load(Ordering::Acquire));

    record_stream_error(cpal::ErrorKind::DeviceNotAvailable, &faults, &rate_changed);
    assert!(faults.disconnected.load(Ordering::Relaxed));
    assert!(!faults.failed.load(Ordering::Relaxed));
    assert!(!rate_changed.load(Ordering::Acquire));

    for kind in [
        cpal::ErrorKind::PermissionDenied,
        cpal::ErrorKind::BackendError,
        cpal::ErrorKind::DeviceChanged,
    ] {
        let faults = Faults::default();
        record_stream_error(kind, &faults, &rate_changed);
        assert!(faults.failed.load(Ordering::Relaxed), "{kind:?} must fault");
        assert!(!faults.disconnected.load(Ordering::Relaxed));
        assert!(!rate_changed.load(Ordering::Acquire));
    }
}

fn device(uid: &str) -> DeviceId {
    DeviceId::new(cpal::HostId::CoreAudio, uid)
}

#[test]
fn only_the_builtin_microphone_is_eligible_even_with_a_headset() -> Result<()> {
    let builtin = "BuiltInMicrophoneDevice";
    for ids in [["headset-mic", builtin], [builtin, "headset-mic"]] {
        assert_eq!(
            built_in_microphone(ids.into_iter().map(device))?,
            device(builtin)
        );
    }
    let other = [
        "headset-mic",
        "usb-mic",
        "BuiltInSpeakerDevice",
        "BuiltInMicrophoneDevice-copy",
    ];
    assert!(built_in_microphone(other.into_iter().map(device)).is_err());
    assert!(built_in_microphone(std::iter::empty()).is_err());
    Ok(())
}

#[test]
fn reconnect_pins_output_and_retry_still_requires_the_builtin_mic() -> Result<()> {
    let route = |inputs: &[&str], output: &str| -> Setup<Route> {
        Ok(Route {
            mic: built_in_microphone(inputs.iter().copied().map(device))?,
            speaker: device(output),
        })
    };
    let inputs = &["headset-mic", "BuiltInMicrophoneDevice"];
    let original = route(inputs, "headset-output")?;
    let previous = Some(&original);
    let missing = route(&["headset-mic"], "headset-output");
    assert!(Route::select(previous, missing.clone())?.is_none());
    assert!(Route::select(None, missing).is_err());
    let changed = route(inputs, "speakers")?;
    assert!(Route::select(previous, Ok(changed.clone()))?.is_none());
    assert!(Route::select(None, Ok(changed.clone()))? == Some(changed));
    assert!(Route::select(previous, Ok(original.clone()))?.as_ref() == previous);
    Ok(())
}
