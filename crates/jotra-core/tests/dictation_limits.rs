use jotra_core::dictation::{
    samples_for_ms, Classified, DictationEvent, QuietWatch, SessionLimits, SpeechDetector,
    QUEUE_LIMIT_MS, QUIET_STOP_MS,
};

const PER_MS: usize = 16;

fn silence(ms: usize) -> Vec<i16> {
    vec![0; ms * PER_MS]
}

/// A steady 220 Hz tone at about -13.5 dBFS.
fn tone(ms: usize) -> Vec<i16> {
    (0..ms * PER_MS)
        .map(|i| {
            let t = i as f32 / 16_000.0;
            ((t * 220.0 * std::f32::consts::TAU).sin() * 0.3 * f32::from(i16::MAX)) as i16
        })
        .collect()
}

/// Uniform noise at about -45 dBFS RMS from a fixed generator.
fn fan(ms: usize) -> Vec<i16> {
    let mut state: u32 = 0x2545_f491;
    (0..ms * PER_MS)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = (state >> 8) as f32 / (1u32 << 24) as f32;
            ((unit * 2.0 - 1.0) * 319.0) as i16
        })
        .collect()
}

/// Key clicks five times a second over room noise at -60 dBFS. Each click is
/// 2 ms long and its echo dies away by 60 dB over 300 ms.
fn typing(ms: usize) -> Vec<i16> {
    const CLICK_EVERY: usize = 200 * PER_MS;
    const CLICK: usize = 2 * PER_MS;
    const ECHO: usize = 300 * PER_MS;
    let mut state: u32 = 0x1234_5677;
    let echo_at = |since: usize| match since {
        _ if since < CLICK => 0.3,
        _ if since < ECHO => 0.1 * 10f32.powf(-3.0 * since as f32 / ECHO as f32),
        _ => 0.0,
    };
    (0..ms * PER_MS)
        .map(|i| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = (state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
            let since = i % CLICK_EVERY;
            let before = if i >= CLICK_EVERY {
                echo_at(since + CLICK_EVERY)
            } else {
                0.0
            };
            (unit * (0.001_732 + echo_at(since) + before) * f32::from(i16::MAX)) as i16
        })
        .collect()
}

#[test]
fn the_limits_are_a_minute_of_quiet_and_five_minutes_of_queue() {
    assert_eq!(QUIET_STOP_MS, 60_000);
    assert_eq!(QUEUE_LIMIT_MS, 300_000);
    assert_eq!(
        SessionLimits::default(),
        SessionLimits {
            quiet_stop_ms: 60_000,
            queue_ms: 300_000,
        }
    );
}

#[test]
fn the_queue_is_full_at_its_limit_of_audio() {
    let limits = SessionLimits::default();
    assert!(!limits.is_queue_full(samples_for_ms(300_000) - 1));
    assert!(limits.is_queue_full(samples_for_ms(300_000)));
    assert!(limits.is_queue_full(samples_for_ms(400_000)));
}

#[test]
fn a_minute_of_silence_fires_the_quiet_watch() {
    let mut watch = QuietWatch::new(60_000);
    assert!(!watch.push(&silence(59_970)));
    assert!(watch.push(&silence(30)));
}

#[test]
fn steady_fan_noise_counts_as_quiet() {
    let mut watch = SessionLimits::default().quiet_watch();
    assert!(!watch.push(&fan(30_000)));
    assert!(watch.push(&fan(30_000)));
}

#[test]
fn key_clicks_with_a_room_echo_count_as_quiet() {
    let mut watch = SessionLimits::default().quiet_watch();
    let audio = typing(70_000);
    let (before, after) = audio.split_at(59_000 * PER_MS);
    assert!(!watch.push(before));
    assert!(watch.push(after));
}

#[test]
fn speech_starts_the_minute_again() {
    let mut watch = QuietWatch::new(60_000);
    assert!(!watch.push(&silence(50_000)));
    assert!(!watch.push(&tone(1_000)));
    assert!(!watch.push(&silence(50_000)));
    assert!(watch.push(&silence(10_000)));
}

#[test]
fn the_chunk_size_does_not_change_when_the_watch_fires() {
    let audio: Vec<i16> = [tone(500), silence(2_000)].concat();
    let fired_at = |chunk: usize| {
        let mut watch = QuietWatch::new(1_000);
        let mut fed = 0;
        for part in audio.chunks(chunk) {
            fed += part.len();
            if watch.push(part) {
                return Some(fed / (30 * PER_MS));
            }
        }
        None
    };
    let whole_frames = fired_at(30 * PER_MS);
    assert!(whole_frames.is_some());
    assert_eq!(fired_at(7), whole_frames);
    assert_eq!(fired_at(13), whole_frames);
}

/// What a detector of 30 ms frames makes of each frame of `audio`.
fn classify(audio: &[i16]) -> Vec<Classified> {
    let mut detector = SpeechDetector::new(30);
    audio
        .chunks(30 * PER_MS)
        .map(|frame| detector.classify(frame))
        .collect()
}

#[test]
fn a_tone_after_digital_silence_is_speech() {
    let heard = classify(&[silence(30), tone(90)].concat());
    assert!(!heard[0].loud && !heard[0].speech);
    // Loud at once, speech once its level has held for 80 ms.
    assert!(heard[1].loud && !heard[1].speech);
    assert!(heard[2].loud && !heard[2].speech);
    assert!(heard[3].loud && heard[3].speech);
}

#[test]
fn a_steady_stretch_settles_the_frames_up_to_300_ms_before_it() {
    let heard = classify(&[silence(30), tone(90), silence(300)].concat());
    let look_back = SpeechDetector::new(30).look_back();
    // 300 ms, and the 80 ms of the stretch itself in whole frames.
    assert_eq!(look_back, 10 + 3);
    let earlier: Vec<usize> = heard.iter().map(|frame| frame.earlier).collect();
    assert_eq!(earlier[..4], [0, 0, 0, look_back]);
    assert!(earlier[4..].iter().all(|earlier| *earlier == 0));
}

#[test]
fn a_loud_frame_up_to_300_ms_after_a_steady_stretch_is_speech() {
    let click = || tone(30);
    let near = classify(&[tone(90), silence(270), click()].concat());
    assert!(near.last().is_some_and(|frame| frame.loud && frame.speech));
    let far = classify(&[tone(90), silence(300), click()].concat());
    assert!(far.last().is_some_and(|frame| frame.loud && !frame.speech));
}

#[test]
fn a_level_that_fades_as_an_echo_does_is_not_a_steady_stretch() {
    // A tone that falls by 60 dB over `over_ms`.
    let fading = |over_ms: f32| -> Vec<i16> {
        tone(300)
            .iter()
            .enumerate()
            .map(|(i, sample)| {
                let ms = i as f32 / PER_MS as f32;
                (f32::from(*sample) * 10f32.powf(-3.0 * ms / over_ms)) as i16
            })
            .collect()
    };
    // Within 80 ms the slower ones move by less than 10 dB.
    for over_ms in [200.0, 400.0, 600.0, 800.0] {
        let heard = classify(&[silence(30), fading(over_ms)].concat());
        assert!(heard[1].loud, "{over_ms} ms");
        assert!(heard.iter().all(|frame| !frame.speech), "{over_ms} ms");
    }
    let heard = classify(&[silence(30), fading(3_000.0)].concat());
    assert!(
        heard.iter().any(|frame| frame.speech),
        "a voice that trails off"
    );
}

#[test]
fn the_stop_notices_name_why_the_session_stopped() {
    assert_eq!(
        DictationEvent::stopped_after_silence(),
        DictationEvent::Notice {
            message: "Dictation stopped after a minute of silence.".to_string(),
        }
    );
    assert_eq!(
        DictationEvent::stopped_service_behind(),
        DictationEvent::Notice {
            message: "Dictation stopped because the transcription service could not keep up."
                .to_string(),
        }
    );
    assert!(!DictationEvent::stopped_after_silence().is_terminal());
    assert!(!DictationEvent::stopped_service_behind().is_terminal());
}
