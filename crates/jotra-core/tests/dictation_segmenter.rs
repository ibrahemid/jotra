use jotra_core::dictation::{Segment, Segmenter, SegmenterParams};

const PER_MS: usize = 16;
const FRAME: usize = 30 * PER_MS;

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

/// A tone that drops to a murmur for 60 ms in every 400 ms, like the gaps
/// between syllables.
fn speech(ms: usize) -> Vec<i16> {
    (0..ms * PER_MS)
        .map(|i| {
            let t = i as f32 / 16_000.0;
            let amp = if (i / PER_MS) % 400 >= 340 { 0.03 } else { 0.3 };
            ((t * 220.0 * std::f32::consts::TAU).sin() * amp * f32::from(i16::MAX)) as i16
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

/// Zeros with dither of one bit: each sample -1, 0 or 1, about -92 dBFS RMS.
fn dither(ms: usize) -> Vec<i16> {
    let mut state: u32 = 0x9e37_79b9;
    (0..ms * PER_MS)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 16) % 3) as i16 - 1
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

/// A sound that falls by 2 dB every 10 ms from about -9 dBFS, as a struck
/// consonant does.
fn burst(ms: usize) -> Vec<i16> {
    (0..ms * PER_MS)
        .map(|i| {
            let t = i as f32 / 16_000.0;
            let amp = 0.5 * 10f32.powf(-t * 10.0);
            ((t * 1_800.0 * std::f32::consts::TAU).sin() * amp * f32::from(i16::MAX)) as i16
        })
        .collect()
}

/// Scales the `ms` from `at` in `audio` by `level`.
fn scale(audio: &mut [i16], at: usize, ms: usize, level: f32) {
    for sample in &mut audio[at * PER_MS..(at + ms) * PER_MS] {
        *sample = (f32::from(*sample) * level) as i16;
    }
}

fn feed(segmenter: &mut Segmenter, parts: &[Vec<i16>]) -> Vec<Segment> {
    parts.iter().flat_map(|p| segmenter.push(p)).collect()
}

fn new() -> Segmenter {
    Segmenter::new(SegmenterParams::default())
}

#[test]
fn the_defaults_are_the_documented_tuning() {
    let p = SegmenterParams::default();
    assert_eq!(p.frame_ms, 30);
    assert_eq!(p.close_after_silence_ms, 800);
    assert_eq!(p.min_speech_to_close_ms, 3_000);
    assert_eq!(p.max_segment_ms, 30_000);
    assert_eq!(p.pre_roll_ms, 300);
    assert_eq!(p.tail_ms, 300);
    assert_eq!(p.min_speech_ms, 250);
}

#[test]
fn silence_alone_gives_nothing() {
    let mut s = new();
    assert!(feed(&mut s, &[silence(10_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn a_pause_closes_four_seconds_of_speech_after_about_800_ms() {
    let mut s = new();
    // Ends on a voiced frame: the last 60 ms of each 400 are a murmur.
    assert!(feed(&mut s, &[silence(990), speech(3_940)]).is_empty());
    let mut closed_at = None;
    let mut segments = Vec::new();
    for ms in 1..=1_000 {
        let out = s.push(&silence(1));
        if !out.is_empty() && closed_at.is_none() {
            closed_at = Some(ms);
        }
        segments.extend(out);
    }
    let closed_at = closed_at.expect("the pause closes the segment");
    assert!(
        (780..=850).contains(&closed_at),
        "closed after {closed_at} ms"
    );
    assert_eq!(segments.len(), 1);
    let len_ms = segments[0].samples.len() / PER_MS;
    assert!((4_300..=4_700).contains(&len_ms), "{len_ms} ms");
    assert!(segments[0].speech_ms >= 3_000);
    assert!(s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn the_pre_roll_and_tail_are_kept() {
    let mut s = new();
    let out = feed(&mut s, &[silence(990), tone(3_990), silence(2_000)]);
    assert_eq!(out.len(), 1);
    let samples = &out[0].samples;
    assert_eq!(samples.len(), (10 + 133 + 10) * FRAME);
    assert!(samples[..10 * FRAME].iter().all(|v| *v == 0));
    assert!(samples[10 * FRAME..11 * FRAME].iter().any(|v| *v != 0));
    assert!(samples[samples.len() - 10 * FRAME..]
        .iter()
        .all(|v| *v == 0));
    assert_eq!(out[0].speech_ms, 133 * 30);
}

#[test]
fn two_short_phrases_with_a_pause_stay_one_segment() {
    let mut s = new();
    let out = feed(
        &mut s,
        &[
            silence(990),
            tone(1_980),
            silence(1_500),
            tone(1_980),
            silence(2_000),
        ],
    );
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].speech_ms, 132 * 30);
    assert_eq!(s.finish(), None);
}

#[test]
fn a_long_pause_after_short_speech_is_not_kept_whole() {
    let mut s = new();
    let out = feed(
        &mut s,
        &[
            silence(990),
            tone(1_980),
            silence(20_000),
            tone(1_980),
            silence(2_000),
        ],
    );
    assert_eq!(out.len(), 1);
    let len_ms = out[0].samples.len() / PER_MS;
    assert!(len_ms < 6_000, "{len_ms} ms kept");
}

/// Where speech longer than a segment is cut, in ms from its first sound.
fn cut_at(audio: Vec<i16>) -> usize {
    let len = audio.len();
    let mut s = new();
    let mut out = feed(&mut s, &[silence(990), audio, silence(2_000)]);
    out.extend(s.finish());
    assert_eq!(out.len(), 2);
    for segment in &out {
        assert!(segment.samples.len() <= 30_000 * PER_MS);
    }
    let total: usize = out.iter().map(|seg| seg.samples.len()).sum();
    assert!(total >= len, "the cut drops no speech");
    out[0].samples.len() / PER_MS - 300
}

#[test]
fn continuous_speech_is_cut_in_the_middle_of_its_longest_pause_within_30_s() {
    let mut audio = speech(45_000);
    // One silent frame, and a murmur of 240 ms after it.
    scale(&mut audio, 26_010, 30, 0.0);
    scale(&mut audio, 27_210, 240, 0.02);
    assert_eq!(cut_at(audio), 27_210 + 240 / 2);
}

#[test]
fn of_two_pauses_as_long_the_later_one_is_cut() {
    let mut audio = speech(45_000);
    scale(&mut audio, 26_010, 120, 0.0);
    scale(&mut audio, 28_020, 120, 0.02);
    assert_eq!(cut_at(audio), 28_080);
}

#[test]
fn a_pause_before_the_last_five_seconds_is_not_cut() {
    let mut audio = speech(45_000);
    scale(&mut audio, 20_010, 600, 0.0);
    scale(&mut audio, 27_000, 90, 0.02);
    assert_eq!(cut_at(audio), 27_030);
}

#[test]
fn speech_without_a_pause_is_cut_at_its_quietest_frame() {
    // No gap between syllables from 24 s to 31 s, and one frame 3 dB down.
    let mut unbroken = tone(6_960);
    scale(&mut unbroken, 0, 60, 0.002);
    scale(&mut unbroken, 3_000, 30, 0.7);
    let audio = [speech(24_000), unbroken, speech(14_040)].concat();
    assert_eq!(cut_at(audio), 27_000);
}

#[test]
fn finish_returns_the_open_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[silence(990), tone(1_980), silence(300)]).is_empty());
    let segment = s.finish().expect("open speech");
    assert_eq!(segment.samples.len(), (10 + 66 + 10) * FRAME);
    assert_eq!(segment.speech_ms, 66 * 30);
}

#[test]
fn finish_keeps_a_trailing_partial_frame_of_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[silence(990), tone(1_995)]).is_empty());
    let segment = s.finish().expect("open speech");
    assert_eq!(segment.samples.len(), 10 * FRAME + 1_995 * PER_MS);
}

#[test]
fn steady_fan_noise_is_not_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[fan(10_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn digital_silence_before_fan_noise_does_not_make_the_fan_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[silence(60), fan(10_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn digital_silence_mid_stream_does_not_make_the_fan_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[fan(2_000), silence(90), fan(10_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn dithered_silence_before_fan_noise_does_not_make_the_fan_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[dither(60), fan(10_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn dithered_silence_mid_stream_does_not_make_the_fan_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[fan(2_000), dither(90), fan(10_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn speech_after_dithered_silence_is_found() {
    let mut s = new();
    let out = feed(&mut s, &[dither(990), speech(4_000), dither(2_000)]);
    assert_eq!(out.len(), 1);
    assert!(out[0].speech_ms >= 3_000);
}

#[test]
fn speech_over_fan_noise_is_found() {
    let mut s = new();
    let mut voiced = speech(4_000);
    for (v, n) in voiced.iter_mut().zip(fan(4_000)) {
        *v = v.saturating_add(n);
    }
    let out = feed(&mut s, &[fan(2_000), voiced, fan(2_000)]);
    assert_eq!(out.len(), 1);
    assert!(out[0].speech_ms >= 3_000);
}

#[test]
fn key_clicks_with_a_room_echo_are_not_speech() {
    let mut s = new();
    assert!(feed(&mut s, &[typing(70_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn typing_through_a_pause_still_closes_the_segment() {
    let mut s = new();
    let out = feed(&mut s, &[typing(990), tone(3_990), typing(3_000)]);
    assert_eq!(out.len(), 1);
    let len_ms = out[0].samples.len() / PER_MS;
    // The pre-roll, the speech with the clicks up to 330 ms off either end of
    // it, and the tail.
    assert!((4_590..=5_250).contains(&len_ms), "{len_ms} ms");
    assert_eq!(s.finish(), None);
}

#[test]
fn a_struck_consonant_before_a_vowel_is_part_of_the_word() {
    let mut s = new();
    // Alone the vowel is under the 250 ms a segment needs.
    let out = feed(
        &mut s,
        &[silence(990), burst(90), tone(210), silence(2_000)],
    );
    assert!(out.is_empty(), "too little speech to close at a pause");
    let segment = s.finish().expect("the word is kept");
    assert_eq!(segment.speech_ms, 300);
    assert_eq!(segment.samples.len(), (300 + 90 + 210 + 300) * PER_MS);
    assert!(segment.samples[..300 * PER_MS].iter().all(|v| *v == 0));
}

#[test]
fn a_short_word_around_a_vowel_of_90_ms_is_kept() {
    let mut s = new();
    // A room at -60 dBFS.
    let mut room = fan(990);
    scale(&mut room, 0, 990, 0.18);
    // The first consonant is far weaker than the vowel.
    let mut word = [burst(60), tone(90), silence(60), burst(120)].concat();
    scale(&mut word, 0, 60, 0.1);
    assert!(feed(&mut s, &[room, word, silence(2_000)]).is_empty());
    let segment = s.finish().expect("the word is kept");
    // All of it but the closed lips before its last consonant.
    assert_eq!(segment.speech_ms, 270);
}

#[test]
fn a_sound_further_than_300_ms_from_a_vowel_is_not_speech() {
    let mut s = new();
    let audio = [
        silence(990),
        burst(90),
        silence(330),
        tone(300),
        silence(330),
        burst(90),
        silence(2_000),
    ];
    assert!(feed(&mut s, &audio).is_empty());
    let segment = s.finish().expect("the vowel is kept");
    assert_eq!(segment.speech_ms, 300);
}

#[test]
fn a_word_that_starts_as_a_long_pause_sets_in_keeps_its_first_sound() {
    // The pause is skipped from 810 ms on; the word's consonant straddles it.
    for pause in (720..=930).step_by(30) {
        let mut s = new();
        let audio = [
            silence(990),
            tone(990),
            silence(pause),
            burst(90),
            tone(600),
            silence(300),
        ];
        assert!(feed(&mut s, &audio).is_empty());
        let segment = s.finish().expect("open speech");
        assert_eq!(segment.speech_ms, 990 + 90 + 600, "after {pause} ms");
        let kept = segment.samples.len() / PER_MS;
        assert_eq!(kept, 300 + 990 + pause + 90 + 600 + 300, "after {pause} ms");
    }
}

#[test]
fn a_blip_under_250_ms_is_dropped() {
    let mut s = new();
    assert!(feed(&mut s, &[silence(990), tone(150), silence(3_000)]).is_empty());
    assert!(!s.heard_speech());
    assert_eq!(s.finish(), None);
}

#[test]
fn the_chunk_size_does_not_change_the_segments() {
    let audio: Vec<i16> = [
        silence(990),
        speech(4_000),
        typing(1_500),
        burst(90),
        speech(2_000),
    ]
    .concat();
    let mut whole = new();
    let mut whole_out = whole.push(&audio);
    whole_out.extend(whole.finish());

    let mut chunked = new();
    let mut chunked_out: Vec<Segment> = audio.chunks(7).flat_map(|c| chunked.push(c)).collect();
    chunked_out.extend(chunked.finish());

    assert_eq!(whole_out, chunked_out);
    assert_eq!(whole_out.len(), 2);
}
