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
    let failed = AtomicBool::new(false);
    let rate_changed = AtomicBool::new(false);

    record_stream_error(cpal::ErrorKind::StreamInvalidated, &failed, &rate_changed);
    assert!(!failed.load(Ordering::Relaxed));
    assert!(rate_changed.swap(false, Ordering::AcqRel));

    record_stream_error(cpal::ErrorKind::Xrun, &failed, &rate_changed);
    assert!(!failed.load(Ordering::Relaxed));
    assert!(!rate_changed.load(Ordering::Acquire));

    for kind in [
        cpal::ErrorKind::DeviceNotAvailable,
        cpal::ErrorKind::PermissionDenied,
        cpal::ErrorKind::BackendError,
        cpal::ErrorKind::DeviceChanged,
    ] {
        failed.store(false, Ordering::Relaxed);
        record_stream_error(kind, &failed, &rate_changed);
        assert!(failed.load(Ordering::Relaxed), "{kind:?} must fault");
        assert!(!rate_changed.load(Ordering::Acquire));
    }
}
