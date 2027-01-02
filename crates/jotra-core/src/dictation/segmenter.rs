//! Cutting a stream of 16 kHz samples into segments at pauses.
//!
//! Frames are told apart as speech or not by a [`SpeechDetector`], which can
//! settle a frame a little after it came. A segment opens on speech with the
//! frames just before it, closes after a pause once it holds enough speech,
//! and is cut in its longest recent pause when it reaches the length limit. A
//! segment with too little speech is dropped.

use std::collections::VecDeque;

use super::samples_for_ms;
use super::speech::SpeechDetector;

/// The hard cut looks for a pause in this much recent audio.
const CUT_WINDOW_MS: u32 = 5_000;
/// The shortest frame the segmenter works with.
const MIN_FRAME_MS: u32 = 10;

/// Tuning for [`Segmenter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmenterParams {
    /// Length of one analysis frame.
    pub frame_ms: u32,
    /// A pause this long closes a segment that holds enough speech.
    pub close_after_silence_ms: u32,
    /// A pause closes a segment only once it holds this much speech.
    pub min_speech_to_close_ms: u32,
    /// A segment is cut once it reaches this length.
    pub max_segment_ms: u32,
    /// Audio kept from before the first speech frame.
    pub pre_roll_ms: u32,
    /// Audio kept after the last speech frame.
    pub tail_ms: u32,
    /// A segment with less speech than this is dropped.
    pub min_speech_ms: u32,
}

impl Default for SegmenterParams {
    fn default() -> Self {
        Self {
            frame_ms: 30,
            close_after_silence_ms: 800,
            min_speech_to_close_ms: 3_000,
            max_segment_ms: 30_000,
            pre_roll_ms: 300,
            tail_ms: 300,
            min_speech_ms: 250,
        }
    }
}

/// One piece of speech ready to transcribe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// 16 kHz mono samples.
    pub samples: Vec<i16>,
    /// How much of it is speech.
    pub speech_ms: u32,
}

#[derive(Debug)]
struct Frame {
    samples: Vec<i16>,
    db: f32,
    loud: bool,
    speech: bool,
}

/// Marks the loud frames among the last `earlier` of `frames` as speech.
/// Answers how many it marked.
fn mark_speech<'a>(frames: impl DoubleEndedIterator<Item = &'a mut Frame>, earlier: usize) -> u32 {
    let mut marked = 0;
    for frame in frames.rev().take(earlier) {
        if frame.loud && !frame.speech {
            frame.speech = true;
            marked += 1;
        }
    }
    marked
}

#[derive(Debug, Default)]
struct OpenSegment {
    frames: Vec<Frame>,
    speech_frames: u32,
    last_speech: usize,
    silence_run: u32,
    skipping: bool,
}

impl OpenSegment {
    fn from_frames(frames: Vec<Frame>) -> Self {
        let speech_frames = frames.iter().filter(|f| f.speech).count() as u32;
        let last_speech = frames.iter().rposition(|f| f.speech).unwrap_or(0);
        let silence_run = frames.iter().rev().take_while(|f| !f.speech).count() as u32;
        Self {
            frames,
            speech_frames,
            last_speech,
            silence_run,
            skipping: false,
        }
    }

    fn push_speech(&mut self, frame: Frame) {
        self.frames.push(frame);
        self.speech_frames += 1;
        self.last_speech = self.frames.len() - 1;
        self.silence_run = 0;
    }
}

/// Turns a stream of samples into [`Segment`]s.
#[derive(Debug)]
pub struct Segmenter {
    params: SegmenterParams,
    frame_len: usize,
    close_frames: u32,
    min_close_speech_frames: u32,
    max_frames: usize,
    pre_roll_frames: usize,
    tail_frames: usize,
    cut_window_frames: usize,
    detector: SpeechDetector,
    pending: Vec<i16>,
    /// The frames before the next speech. Any of them may still turn out to
    /// be speech, so it holds the pre-roll and as many as the detector looks
    /// back on.
    pre_roll: VecDeque<Frame>,
    open: Option<OpenSegment>,
    speech_frames_total: u32,
}

fn frames_for(ms: u32, frame_ms: u32) -> u32 {
    ms.div_ceil(frame_ms)
}

impl Segmenter {
    /// A segmenter with `params`; frames shorter than 10 ms are raised to 10.
    pub fn new(params: SegmenterParams) -> Self {
        let frame_ms = params.frame_ms.max(MIN_FRAME_MS);
        let params = SegmenterParams { frame_ms, ..params };
        Self {
            params,
            frame_len: samples_for_ms(frame_ms),
            close_frames: frames_for(params.close_after_silence_ms, frame_ms).max(1),
            min_close_speech_frames: frames_for(params.min_speech_to_close_ms, frame_ms),
            max_frames: frames_for(params.max_segment_ms, frame_ms).max(2) as usize,
            pre_roll_frames: frames_for(params.pre_roll_ms, frame_ms) as usize,
            tail_frames: frames_for(params.tail_ms, frame_ms) as usize,
            cut_window_frames: frames_for(CUT_WINDOW_MS, frame_ms).max(1) as usize,
            detector: SpeechDetector::new(frame_ms),
            pending: Vec::new(),
            pre_roll: VecDeque::new(),
            open: None,
            speech_frames_total: 0,
        }
    }

    /// Feeds `samples` and returns the segments they closed, in order.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Segment> {
        let mut out = Vec::new();
        let mut rest = samples;
        if !self.pending.is_empty() {
            let take = (self.frame_len - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.pending.len() == self.frame_len {
                let frame = std::mem::take(&mut self.pending);
                self.process(frame, &mut out);
            }
        }
        for chunk in rest.chunks(self.frame_len) {
            if chunk.len() == self.frame_len {
                self.process(chunk.to_vec(), &mut out);
            } else {
                self.pending.extend_from_slice(chunk);
            }
        }
        out
    }

    /// Ends the stream and returns the speech still open, trimmed to its last
    /// speech frame and the tail.
    pub fn finish(mut self) -> Option<Segment> {
        let pending = std::mem::take(&mut self.pending);
        let mut open = self.open.take();
        if !pending.is_empty() {
            let (frame, earlier) = self.classify(pending);
            if frame.speech {
                open = Some(self.add_speech(open, frame, earlier));
            } else if let Some(open) = open.as_mut().filter(|open| !open.skipping) {
                open.frames.push(frame);
            }
        }
        let mut open = open?;
        let end = (open.last_speech + 1 + self.tail_frames).min(open.frames.len());
        open.frames.truncate(end);
        self.segment_from(open.frames)
    }

    /// Whether the stream has held at least the minimum amount of speech.
    pub fn heard_speech(&self) -> bool {
        self.speech_frames_total * self.params.frame_ms >= self.params.min_speech_ms.max(1)
    }

    /// The next frame, and how far back it makes loud frames speech.
    fn classify(&mut self, samples: Vec<i16>) -> (Frame, usize) {
        let heard = self.detector.classify(&samples);
        let frame = Frame {
            samples,
            db: heard.db,
            loud: heard.loud,
            speech: heard.speech,
        };
        (frame, heard.earlier)
    }

    fn process(&mut self, samples: Vec<i16>, out: &mut Vec<Segment>) {
        let (frame, earlier) = self.classify(samples);
        let open = self.open.take();
        let open = if frame.speech {
            self.add_speech(open, frame, earlier)
        } else {
            let Some(mut open) = open else {
                self.remember(frame);
                return;
            };
            open.silence_run += 1;
            let can_close = open.speech_frames >= self.min_close_speech_frames;
            if !can_close && open.silence_run > self.close_frames {
                open.skipping = true;
                self.remember(frame);
                self.open = Some(open);
                return;
            }
            open.frames.push(frame);
            if can_close && open.silence_run >= self.close_frames {
                self.close(open, out);
                return;
            }
            open
        };

        if open.frames.len() >= self.max_frames {
            self.cut(open, out);
        } else {
            self.open = Some(open);
        }
    }

    /// Adds a speech frame, and the speech it reveals among the `earlier`
    /// frames before it, to the open segment or to a new one.
    fn add_speech(
        &mut self,
        open: Option<OpenSegment>,
        frame: Frame,
        earlier: usize,
    ) -> OpenSegment {
        let held = self.pre_roll.len();
        let found = mark_speech(self.pre_roll.iter_mut(), earlier);
        let mut open = open.unwrap_or_default();
        let found_open = mark_speech(open.frames.iter_mut(), earlier.saturating_sub(held));
        // Speech already in the segment runs on into the frames held since.
        if found_open == 0 {
            self.trim_pre_roll();
        }
        open.frames.extend(self.pre_roll.drain(..));
        open.skipping = false;
        open.speech_frames += found + found_open;
        open.push_speech(frame);
        self.speech_frames_total += found + found_open + 1;
        open
    }

    /// Drops what the pre-roll holds from further back than it keeps before
    /// its first speech, or before the frame about to follow it.
    fn trim_pre_roll(&mut self) {
        let first = self
            .pre_roll
            .iter()
            .position(|frame| frame.speech)
            .unwrap_or(self.pre_roll.len());
        self.pre_roll
            .drain(..first.saturating_sub(self.pre_roll_frames));
    }

    fn remember(&mut self, frame: Frame) {
        self.pre_roll.push_back(frame);
        while self.pre_roll.len() > self.pre_roll_frames + self.detector.look_back() {
            self.pre_roll.pop_front();
        }
    }

    fn close(&mut self, mut open: OpenSegment, out: &mut Vec<Segment>) {
        let end = (open.last_speech + 1 + self.tail_frames).min(open.frames.len());
        let rest = open.frames.split_off(end);
        out.extend(self.segment_from(open.frames));
        for frame in rest {
            self.remember(frame);
        }
    }

    fn cut(&mut self, mut open: OpenSegment, out: &mut Vec<Segment>) {
        let at = self.cut_point(&open.frames);
        let rest = open.frames.split_off(at);
        out.extend(self.segment_from(open.frames));
        let rest = OpenSegment::from_frames(rest);
        if rest.speech_frames == 0 {
            for frame in rest.frames {
                self.remember(frame);
            }
        } else {
            self.open = Some(rest);
        }
    }

    /// Where a full segment is cut: the middle of the longest pause in its
    /// last frames, the later of two as long, or the quietest frame where
    /// there is no pause.
    fn cut_point(&self, frames: &[Frame]) -> usize {
        let len = frames.len();
        let start = len.saturating_sub(self.cut_window_frames).max(1);
        // A loud frame this late may still turn out to be speech.
        let settled = len.saturating_sub(self.detector.look_back());
        let mut longest = start..start;
        let mut pause = start..start;
        for (at, frame) in frames.iter().enumerate().skip(start) {
            if frame.speech || (frame.loud && at >= settled) {
                pause = at + 1..at + 1;
                continue;
            }
            pause.end = at + 1;
            if pause.len() >= longest.len() {
                longest = pause.clone();
            }
        }
        if !longest.is_empty() {
            return longest.start + longest.len() / 2;
        }
        (start..len)
            .min_by(|a, b| frames[*a].db.total_cmp(&frames[*b].db))
            .unwrap_or(len)
    }

    fn segment_from(&self, frames: Vec<Frame>) -> Option<Segment> {
        let speech_ms = frames.iter().filter(|f| f.speech).count() as u32 * self.params.frame_ms;
        if speech_ms < self.params.min_speech_ms || speech_ms == 0 {
            return None;
        }
        let samples = frames.into_iter().flat_map(|f| f.samples).collect();
        Some(Segment { samples, speech_ms })
    }
}
