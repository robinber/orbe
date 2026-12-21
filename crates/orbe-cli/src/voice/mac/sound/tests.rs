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
    writer.push_entire_slice(&[0.125, -0.25, 0.875])?;
    let skip = AtomicUsize::new(0);
    let mut frames = [0.0; 2];
    render(&mut frames, 2, &mut reader, &skip);
    assert_eq!(frames, [0.125; 2]);
    skip.store(2, Ordering::Release);
    writer.push_entire_slice(&[0.75, -0.625])?;
    let mut frames = [1.0; 6];
    render(&mut frames, 2, &mut reader, &skip);
    assert_eq!(frames, [0.75, 0.75, -0.625, -0.625, 0.0, 0.0]);
    assert!(reader.is_empty());
    assert_eq!(skip.load(Ordering::Relaxed), 0);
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
