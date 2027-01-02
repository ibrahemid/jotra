use jotra_audio::{AudioFrame, CaptureError, Converter, Framer, FRAME_SAMPLES};

fn sine(rate: u32, channels: u16, seconds: f32, hz: f32, amp: f32) -> Vec<f32> {
    let frames = (rate as f32 * seconds) as usize;
    let mut out = Vec::with_capacity(frames * usize::from(channels));
    for i in 0..frames {
        let v = (i as f32 / rate as f32 * hz * std::f32::consts::TAU).sin() * amp;
        for _ in 0..channels {
            out.push(v);
        }
    }
    out
}

/// Feeds `input` in device-sized buffers of `buffer_frames` and ends the
/// stream.
fn convert(rate: u32, channels: u16, input: &[f32], buffer_frames: usize) -> Vec<i16> {
    let mut converter = Converter::new(rate, channels).unwrap();
    let mut out = Vec::new();
    for chunk in input.chunks(buffer_frames * usize::from(channels)) {
        out.extend(converter.push(chunk));
    }
    out.extend(converter.finish());
    out
}

fn peak(samples: &[i16]) -> f32 {
    samples
        .iter()
        .map(|s| f32::from(*s).abs())
        .fold(0.0, f32::max)
        / f32::from(i16::MAX)
}

#[test]
fn stereo_48_khz_comes_out_as_16_khz_mono_at_the_same_level() {
    let input = sine(48_000, 2, 1.0, 440.0, 0.5);
    let out = convert(48_000, 2, &input, 512);
    assert!(out.len().abs_diff(16_000) <= FRAME_SAMPLES, "{}", out.len());
    let middle = &out[4_000..12_000];
    let level = peak(middle);
    assert!((level - 0.5).abs() < 0.03, "peak {level}");
}

#[test]
fn mono_44_1_khz_comes_out_as_16_khz_at_the_same_level() {
    let input = sine(44_100, 1, 1.0, 300.0, 0.8);
    let out = convert(44_100, 1, &input, 441);
    assert!(out.len().abs_diff(16_000) <= FRAME_SAMPLES, "{}", out.len());
    let level = peak(&out[4_000..12_000]);
    assert!((level - 0.8).abs() < 0.04, "peak {level}");
}

#[test]
fn the_buffer_size_does_not_change_the_length() {
    let input = sine(48_000, 1, 0.5, 440.0, 0.5);
    let a = convert(48_000, 1, &input, 128);
    let b = convert(48_000, 1, &input, 4_096);
    assert_eq!(a.len(), b.len());
    assert_eq!(a.len(), 8_000);
}

#[test]
fn audio_at_16_khz_passes_through() {
    let mut converter = Converter::new(16_000, 1).unwrap();
    assert_eq!(converter.push(&[0.0, 0.5, -0.5]), vec![0, 16_384, -16_384]);
    assert!(converter.finish().is_empty());
}

#[test]
fn samples_past_full_scale_are_clamped() {
    let mut converter = Converter::new(16_000, 1).unwrap();
    assert_eq!(
        converter.push(&[1.5, -2.0, 1.0, -1.0, f32::NAN]),
        vec![i16::MAX, -i16::MAX, i16::MAX, -i16::MAX, 0]
    );
}

/// `channels` inputs of 48 kHz audio: `signals` holds an input's index and its
/// samples, and every other input is silent.
fn inputs(channels: usize, signals: &[(usize, Vec<f32>)]) -> Vec<f32> {
    let frames = signals.iter().map(|(_, s)| s.len()).max().unwrap_or(0);
    let mut out = vec![0.0; frames * channels];
    for (input, samples) in signals {
        for (frame, sample) in samples.iter().enumerate() {
            out[frame * channels + input] = *sample;
        }
    }
    out
}

/// Adds `sound` to an input's 48 kHz audio, from `seconds` on.
fn add(input: &mut [f32], seconds: f32, sound: &[f32]) {
    let from = (48_000.0 * seconds) as usize;
    for (sample, more) in input[from..].iter_mut().zip(sound) {
        *sample += more;
    }
}

/// The amplitude of the `hz` tone in 16 kHz `samples`, which hold whole waves
/// of every tone in them.
fn tone_in(samples: &[i16], hz: f64) -> f64 {
    let (mut along, mut across) = (0.0, 0.0);
    for (i, sample) in samples.iter().enumerate() {
        let angle = i as f64 / 16_000.0 * hz * std::f64::consts::TAU;
        along += f64::from(*sample) * angle.cos();
        across += f64::from(*sample) * angle.sin();
    }
    2.0 * along.hypot(across) / samples.len() as f64 / f64::from(i16::MAX)
}

/// Uniform noise at `dbfs` RMS, different for each `seed`.
fn noise(seconds: f32, dbfs: f32, seed: u32) -> Vec<f32> {
    let amp = 3f32.sqrt() * 10f32.powf(dbfs / 20.0);
    let mut state = 0x2545_f491 ^ seed.wrapping_mul(0x9e37_79b9);
    (0..(48_000.0 * seconds) as usize)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * amp
        })
        .collect()
}

#[test]
fn a_microphone_on_one_input_of_eight_keeps_its_level() {
    let input = inputs(8, &[(0, sine(48_000, 1, 1.0, 440.0, 0.1))]);
    let out = convert(48_000, 8, &input, 512);
    assert!(out.len().abs_diff(16_000) <= FRAME_SAMPLES, "{}", out.len());
    let level = peak(&out[4_000..12_000]);
    assert!((level - 0.1).abs() < 0.005, "peak {level}");
}

#[test]
fn a_quiet_microphone_is_heard_over_seventeen_unused_inputs() {
    // Speech at -30 dBFS, and the hiss of inputs with nothing plugged in.
    let mut signals: Vec<(usize, Vec<f32>)> = (0..18)
        .map(|input| (input, noise(1.0, -75.0, input as u32)))
        .collect();
    signals[2].1 = sine(48_000, 1, 1.0, 440.0, 0.0447);
    let out = convert(48_000, 18, &inputs(18, &signals), 512);
    let level = peak(&out[4_000..12_000]);
    assert!((level - 0.0447).abs() < 0.003, "peak {level}");
}

#[test]
fn a_microphone_is_heard_after_a_loud_sound_on_another_input() {
    for (sound, loud) in [
        ("a knock", noise(0.02, 0.0, 1)),
        ("a voice close to it", noise(2.0, -12.0, 1)),
    ] {
        let mut microphone = noise(4.0, -75.0, 2);
        let after = loud.len() as f32 / 48_000.0 + 0.1;
        add(&mut microphone, after, &sine(48_000, 1, 1.0, 440.0, 0.04));
        let out = convert(48_000, 2, &inputs(2, &[(0, microphone), (1, loud)]), 512);
        let level_at = |seconds: f32| {
            let from = ((after + seconds) * 16_000.0) as usize;
            tone_in(&out[from..from + 1_600], 440.0)
        };
        let first = level_at(0.02);
        assert!(first > 0.02, "{first} right after {sound}");
        let later = level_at(0.7);
        assert!((later - 0.04).abs() < 0.002, "{later} after {sound}");
    }
}

#[test]
fn a_loud_sound_on_another_input_takes_at_most_half_of_the_microphone() {
    let microphone = sine(48_000, 1, 1.0, 440.0, 0.05);
    let loud = sine(48_000, 1, 1.0, 100.0, 0.5);
    let out = convert(48_000, 2, &inputs(2, &[(0, microphone), (1, loud)]), 512);
    let level = tone_in(&out[4_000..12_000], 440.0);
    assert!(level > 0.025, "{level} of a tone at 0.05");
}

#[test]
fn two_inputs_at_once_are_no_louder_than_the_louder_one() {
    let low = sine(48_000, 1, 1.0, 200.0, 0.9);
    let high = sine(48_000, 1, 1.0, 330.0, 0.9);
    let out = convert(48_000, 2, &inputs(2, &[(0, low), (1, high)]), 512);
    let level = peak(&out[4_000..12_000]);
    assert!(level < 0.91, "peak {level}");
}

#[test]
fn a_pause_does_not_bring_up_the_other_inputs() {
    let mut microphone = noise(6.0, -75.0, 9);
    add(&mut microphone, 0.0, &sine(48_000, 1, 1.0, 440.0, 0.1));
    let mut signals: Vec<(usize, Vec<f32>)> = (1..8)
        .map(|input| (input, noise(6.0, -60.0, input as u32)))
        .collect();
    signals.push((0, microphone));
    let out = convert(48_000, 8, &inputs(8, &signals), 512);
    let level = peak(&out[5 * 16_000..]);
    assert!(level < 0.000_5, "peak {level}");
}

#[test]
fn a_knock_in_a_pause_leaves_the_pause_to_the_microphone() {
    let mut microphone = noise(4.0, -75.0, 1);
    add(&mut microphone, 0.5, &sine(48_000, 1, 1.0, 440.0, 0.1));
    let mut other = noise(4.0, -45.0, 2);
    add(&mut other, 2.0, &noise(0.02, 0.0, 3));
    let out = convert(48_000, 2, &inputs(2, &[(0, microphone), (1, other)]), 512);
    let level = peak(&out[3 * 16_000..]);
    assert!(level < 0.000_5, "peak {level}");
}

#[test]
fn a_steady_hum_on_another_input_stays_out_of_the_mix() {
    // A dimmer's buzz is one spike in each wave, 20 ms from the next.
    let buzz = (0..48_000 * 4).map(|i| if i % 960 < 48 { 0.014 } else { 0.0 });
    for (sound, steady) in [
        ("a hum", sine(48_000, 1, 4.0, 50.0, 0.014)),
        ("a buzz", buzz.collect()),
    ] {
        let mut microphone = noise(4.0, -75.0, 1);
        add(&mut microphone, 0.5, &sine(48_000, 1, 1.0, 440.0, 0.03));
        let out = convert(48_000, 2, &inputs(2, &[(0, microphone), (1, steady)]), 512);
        let level = peak(&out[2 * 16_000..]);
        assert!(level < 0.000_5, "peak {level} with {sound}");
    }
}

#[test]
fn a_voice_just_over_its_own_noise_is_heard_among_knocks_on_another_input() {
    let words = [1.0, 1.5, 2.0, 2.5];
    let mut microphone = noise(3.0, -40.0, 1);
    for word in words {
        add(&mut microphone, word, &sine(48_000, 1, 0.3, 440.0, 0.024));
    }
    let mut other = noise(3.0, -75.0, 2);
    for knock in 0..12 {
        add(&mut other, knock as f32 / 4.0, &noise(0.02, -20.0, 3));
    }
    let out = convert(48_000, 2, &inputs(2, &[(0, microphone), (1, other)]), 512);
    for word in words {
        let from = ((word + 0.05) * 16_000.0) as usize;
        let level = tone_in(&out[from..from + 3_200], 440.0);
        assert!(level > 0.012, "{level} of a word at 0.024, {word} s in");
    }
}

#[test]
fn an_input_that_joins_in_brings_no_click() {
    let first = sine(48_000, 1, 1.0, 200.0, 0.2);
    let mut second = vec![0.0; 24_000];
    second.extend(sine(48_000, 1, 0.5, 200.0, 0.2));
    let out = convert(48_000, 2, &inputs(2, &[(0, first), (1, second)]), 480);
    let steepest = |samples: &[i16]| {
        samples
            .windows(2)
            .map(|pair| (i32::from(pair[1]) - i32::from(pair[0])).abs())
            .max()
            .unwrap_or(0)
    };
    let before = steepest(&out[2_000..7_500]);
    let joining = steepest(&out[7_500..8_500]);
    assert!(
        joining <= before + before / 10,
        "a step of {joining} where the tone's own are {before}"
    );
}

#[test]
fn two_equal_channels_come_out_as_one() {
    let mut converter = Converter::new(16_000, 2).unwrap();
    assert_eq!(
        converter.push(&[0.5, 0.5, -0.25, -0.25, 1.0, 1.0]),
        vec![16_384, -8_192, i16::MAX]
    );
    // A frame the buffer cuts short is dropped.
    assert_eq!(converter.push(&[0.5, 0.5, 0.5]), vec![16_384]);
}

#[test]
fn a_broken_sample_on_one_input_leaves_the_others_alone() {
    let mut converter = Converter::new(16_000, 3).unwrap();
    assert!(converter.push(&[0.5, f32::NAN, 0.0])[0] > 8_000);
    for broken in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
        converter.push(&[0.5, broken, 0.0]);
    }
    for _ in 0..16_000 {
        converter.push(&[0.5, 0.0, 0.0]);
    }
    assert!(converter.push(&[0.5, 0.0, 0.0])[0] > 8_000);
}

#[test]
fn a_device_without_a_rate_or_channels_is_refused() {
    assert!(matches!(
        Converter::new(0, 1),
        Err(CaptureError::Unsupported(_))
    ));
    assert!(matches!(
        Converter::new(48_000, 0),
        Err(CaptureError::Unsupported(_))
    ));
}

#[test]
fn the_framer_cuts_20_ms_frames_and_keeps_the_rest() {
    let mut framer = Framer::default();
    assert!(framer.push(&[1_000; 300]).is_empty());
    let frames = framer.push(&[1_000; 400]);
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.samples.len() == FRAME_SAMPLES));
    assert!(frames[0].level > 0.0);
    let last = framer.finish().unwrap();
    assert_eq!(last.samples.len(), 700 - 2 * FRAME_SAMPLES);
    assert!(Framer::default().finish().is_none());
}

#[test]
fn a_silent_frame_has_no_level() {
    assert_eq!(AudioFrame::from_samples(vec![0; FRAME_SAMPLES]).level, 0.0);
    let loud = AudioFrame::from_samples(vec![i16::MAX; FRAME_SAMPLES]);
    assert!(loud.level > 0.99);
}
