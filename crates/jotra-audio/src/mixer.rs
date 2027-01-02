//! Mixing the inputs of one device to one channel.

/// How fast an input's level falls after a sound, to about a third in this
/// time. Between the waves of a mains hum, up to 20 ms apart, it hardly moves.
const LEVEL_FALL_S: f32 = 0.1;
/// An input's noise is the lowest its level has been, and may double in this
/// time. Speech falls back to it between words.
const NOISE_DOUBLES_S: f32 = 1.0;
/// What the noise is taken to be at first, -40 dBFS, so that a hum there from
/// the start is not taken for a sound.
const FIRST_NOISE: f32 = 0.01;
/// The least an input's level counts as, -60 dBFS.
const LEAST_LEVEL: f32 = 0.001;
/// An input is in use while its level is over this many times its noise.
const IN_USE: f32 = 2.0;
/// An input fades in and out over this long, so that neither clicks.
const FADE_S: f32 = 0.005;
/// The most use an input is credited with, so that one used for minutes still
/// gives way to another.
const MOST_USE_S: f32 = 10.0;

/// One input of the device.
#[derive(Debug, Clone)]
struct Input {
    level: f32,
    noise: f32,
    /// Samples it has been in use for, less those another has been since.
    used: u32,
}

impl Input {
    fn in_use(&self) -> bool {
        self.level > IN_USE * self.noise
    }
}

/// Adds up the inputs in use and brings the sum to the level of the loudest,
/// with one gain for all.
///
/// A microphone on one input of many keeps its level, and two inputs that
/// carry the same come out as one. A loud sound on another input takes at most
/// half off a microphone, and only until it has died away. Hiss and hum are
/// steady, so they never put an input in use, and the input used most is the
/// one a pause keeps open.
#[derive(Debug)]
pub(crate) struct ChannelMixer {
    level_fall: f32,
    noise_rise: f32,
    fade: u32,
    most_use: u32,
    inputs: Vec<Input>,
}

impl ChannelMixer {
    /// A mixer for frames of `channels` samples, `rate` of them a second.
    pub(crate) fn new(rate: u32, channels: u16) -> Self {
        let samples = |seconds: f32| seconds * rate as f32;
        let fade = (samples(FADE_S) as u32).max(1);
        let input = Input {
            level: FIRST_NOISE,
            noise: FIRST_NOISE,
            used: fade,
        };
        Self {
            level_fall: (-1.0 / samples(LEVEL_FALL_S)).exp(),
            noise_rise: (1.0 / samples(NOISE_DOUBLES_S)).exp2(),
            fade,
            most_use: (samples(MOST_USE_S) as u32).max(fade),
            inputs: vec![input; usize::from(channels)],
        }
    }

    /// One sample for each frame. A trailing partial frame is dropped.
    pub(crate) fn mix(&mut self, interleaved: &[f32]) -> Vec<f32> {
        if self.inputs.len() == 1 {
            return interleaved.to_vec();
        }
        interleaved
            .chunks_exact(self.inputs.len())
            .map(|frame| self.mix_frame(frame))
            .collect()
    }

    fn mix_frame(&mut self, frame: &[f32]) -> f32 {
        let mut any_in_use = false;
        let mut most_used = 0;
        for (input, sample) in self.inputs.iter_mut().zip(frame) {
            let fallen = input.level * self.level_fall;
            input.level = in_range(*sample).abs().max(fallen).max(LEAST_LEVEL);
            input.noise = (input.noise * self.noise_rise).min(input.level);
            if input.in_use() {
                any_in_use = true;
                input.used = (input.used + 1).min(self.most_use);
            }
            most_used = most_used.max(input.used);
        }
        // An input in use is never closed, nor is the one used most while none
        // is, so `levels` is never zero.
        let (mut sum, mut levels, mut loudest) = (0.0, 0.0, 0.0f32);
        for (input, sample) in self.inputs.iter_mut().zip(frame) {
            if !input.in_use() && (any_in_use || input.used < most_used) {
                input.used = input.used.saturating_sub(1);
            }
            let open = (input.used as f32 / self.fade as f32).min(1.0);
            let level = open * input.level;
            sum += open * in_range(*sample);
            levels += level;
            loudest = loudest.max(level);
        }
        sum * (loudest / levels)
    }
}

/// The sample as the mix may use it: a broken one may not outweigh the other
/// inputs.
pub(crate) fn in_range(sample: f32) -> f32 {
    if sample.is_nan() {
        0.0
    } else {
        sample.clamp(-1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An input at 1 kHz: words of 0.8 s at `voice` with 0.4 s between them,
    /// over `noise`.
    fn speech(seconds: usize, voice: f32, noise: f32) -> Vec<f32> {
        (0..seconds * 1_000)
            .map(|i| if i % 1_200 < 800 { voice } else { noise })
            .zip([1.0, -1.0].into_iter().cycle())
            .map(|(level, sign)| level * sign)
            .collect()
    }

    fn silence(seconds: usize, noise: f32) -> Vec<f32> {
        speech(seconds, noise, noise)
    }

    /// How loud the mix of two inputs gets from `seconds` on.
    fn loudest_after(seconds: usize, first: &[f32], second: &[f32]) -> f32 {
        let frames = first.iter().zip(second).flat_map(|(a, b)| [*a, *b]);
        let mixed = ChannelMixer::new(1_000, 2).mix(&frames.collect::<Vec<_>>());
        mixed[seconds * 1_000..]
            .iter()
            .fold(0.0, |most, sample| most.max(sample.abs()))
    }

    #[test]
    fn an_input_used_for_long_gives_way_to_the_one_used_since() {
        let first = [speech(30, 0.1, 0.01), silence(14, 0.01)].concat();
        let second = [
            silence(30, 0.000_2),
            speech(12, 0.1, 0.000_2),
            silence(2, 0.000_2),
        ]
        .concat();
        let pause = loudest_after(43, &first, &second);
        assert!(pause < 0.000_3, "the pause carries {pause}");
    }

    #[test]
    fn a_hum_that_sets_in_later_leaves_the_mix() {
        let first = [
            silence(10, 0.000_2),
            speech(6, 0.1, 0.000_2),
            silence(4, 0.000_2),
        ]
        .concat();
        let second = [silence(1, 0.000_2), silence(19, 0.03)].concat();
        let pause = loudest_after(17, &first, &second);
        assert!(pause < 0.000_3, "the pause carries {pause}");
    }
}
