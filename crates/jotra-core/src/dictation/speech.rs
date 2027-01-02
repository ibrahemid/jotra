//! Telling speech from the noise around it, one frame at a time.
//!
//! Each frame's RMS level is compared with a noise floor that follows the
//! quietest recent frames: it drops at once to a quieter frame and rises
//! slowly otherwise. A frame is loud when it is clearly above that floor and
//! above an absolute minimum, so steady fan or room noise never counts. A
//! frame of digital silence (all zeros, as a device delivers while it starts)
//! or near it (zeros with a bit of dither) is never loud and leaves the floor
//! where it is.
//!
//! Loud alone is not speech: a key click or a struck cup is loud too. A loud
//! frame is speech when it is within 300 ms of a steady stretch, 80 ms through
//! which the level holds as it does in a vowel, spoken or whispered. A click
//! and its echo in the room fall away instead.

use std::collections::VecDeque;

use super::level::rms_dbfs;
use super::samples_for_ms;

/// A frame is loud only above this level.
const ABS_MIN_DBFS: f32 = -50.0;
/// A frame is loud only this far above the noise floor.
const MARGIN_DB: f32 = 10.0;
/// The first frame sets the floor, at most this high, so a session that
/// starts mid-word still finds the word.
const FLOOR_START_CAP_DBFS: f32 = -40.0;
/// How fast the floor rises toward louder frames.
const FLOOR_RISE_DB_PER_S: f32 = 3.3;
/// A frame below this level is digital silence, or zeros with dither of a
/// bit or two; no microphone's own noise is this quiet.
const NEAR_SILENCE_DBFS: f32 = -85.0;
/// How often the level is read to find a steady stretch.
const READING_MS: u32 = 10;
const READING_SAMPLES: usize = samples_for_ms(READING_MS);
/// A steady stretch has this many readings in a row, all of them loud: 80 ms,
/// as long as the vowel of a short word.
const STEADY_READINGS: usize = 8;
/// The most the level moves within a steady stretch.
const STEADY_RANGE_DB: f32 = 10.0;
/// A level that falls faster than this from one reading to the next fades as
/// an echo does, by 60 dB within a second. In a steady stretch fewer than
/// half of the steps do.
const FADE_DB: f32 = 0.6;
/// A loud frame this close to a steady stretch, on either side, is speech.
const NEAR_STEADY_MS: u32 = 300;

/// What a [`SpeechDetector`] makes of one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Classified {
    /// The frame's level in dBFS.
    pub db: f32,
    /// Whether it is clearly above the noise.
    pub loud: bool,
    /// Whether it is speech.
    pub speech: bool,
    /// How far back this frame settles the ones before it: the loud frames
    /// among this many are speech too.
    pub earlier: usize,
}

/// Classifies frames as speech against a noise floor it keeps.
#[derive(Debug, Clone)]
pub struct SpeechDetector {
    floor_db: Option<f32>,
    floor_rise_db: f32,
    near_frames: usize,
    look_back: usize,
    /// The last readings in a row that were loud, as many as a steady stretch
    /// has.
    readings: VecDeque<f32>,
    /// Frames since the last steady stretch.
    since_steady: Option<usize>,
}

impl SpeechDetector {
    /// A detector for frames `frame_ms` long; the floor rises at the same rate
    /// per second whatever the frame length.
    pub fn new(frame_ms: u32) -> Self {
        let frames_for = |ms: u32| ms.div_ceil(frame_ms.max(1)) as usize;
        let near_frames = frames_for(NEAR_STEADY_MS);
        Self {
            floor_db: None,
            floor_rise_db: FLOOR_RISE_DB_PER_S * frame_ms as f32 / 1000.0,
            near_frames,
            look_back: near_frames + frames_for(READING_MS * STEADY_READINGS as u32),
            readings: VecDeque::with_capacity(STEADY_READINGS),
            since_steady: None,
        }
    }

    /// How many frames a loud frame can wait before it is settled as speech:
    /// the most [`Classified::earlier`] reaches back.
    pub fn look_back(&self) -> usize {
        self.look_back
    }

    /// Classifies the next frame.
    pub fn classify(&mut self, samples: &[i16]) -> Classified {
        let db = rms_dbfs(samples);
        let limit = self.loud_above(db);
        let loud = db > limit;
        let mut steady = false;
        for reading in samples.as_chunks::<READING_SAMPLES>().0 {
            steady |= self.holds(rms_dbfs(reading), limit);
        }
        let steady = steady && loud;
        self.since_steady = if steady {
            Some(0)
        } else {
            self.since_steady.map(|frames| frames + 1)
        };
        Classified {
            db,
            loud,
            speech: loud && self.since_steady.is_some_and(|f| f <= self.near_frames),
            earlier: if steady { self.look_back } else { 0 },
        }
    }

    /// The level a frame at `db` has to pass to be clearly above the noise
    /// floor, which then moves toward the frame.
    fn loud_above(&mut self, db: f32) -> f32 {
        if db < NEAR_SILENCE_DBFS {
            return f32::INFINITY;
        }
        let floor = self.floor_db.unwrap_or(db.min(FLOOR_START_CAP_DBFS));
        self.floor_db = Some(if db < floor {
            db
        } else {
            (floor + self.floor_rise_db).min(db)
        });
        ABS_MIN_DBFS.max(floor + MARGIN_DB)
    }

    /// Takes the next reading of the level, and answers whether the last ones
    /// are a steady stretch.
    fn holds(&mut self, reading: f32, limit: f32) -> bool {
        if reading <= limit {
            self.readings.clear();
            return false;
        }
        if self.readings.len() == STEADY_READINGS {
            self.readings.pop_front();
        }
        self.readings.push_back(reading);
        if self.readings.len() < STEADY_READINGS {
            return false;
        }
        let low = self.readings.iter().copied().fold(f32::INFINITY, f32::min);
        let high = self
            .readings
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max);
        let steps = self.readings.iter().zip(self.readings.iter().skip(1));
        let fading = steps.filter(|(from, to)| *from - *to > FADE_DB).count();
        high - low <= STEADY_RANGE_DB && 2 * fading < STEADY_READINGS - 1
    }
}
