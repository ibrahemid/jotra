//! The default input device, read on its own thread.
//!
//! The device callback copies each buffer into a bounded queue without
//! blocking ([`ChunkFeed`]). A worker thread mixes it to mono, resamples to
//! 16 kHz, cuts 20 ms frames and sends them on. The cpal stream stays on the
//! thread that built it, since it cannot move between threads on every
//! platform.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample, StreamConfig};
use jotra_core::dictation::{frame_level, samples_for_ms};

use crate::convert::Converter;
use crate::error::{is_fatal_stream_error, CaptureError};

/// Length of one [`AudioFrame`].
pub const FRAME_MS: u32 = 20;
/// Samples in one full [`AudioFrame`] at 16 kHz.
pub const FRAME_SAMPLES: usize = samples_for_ms(FRAME_MS);

/// Device buffers held while the worker is busy, about 20 s of audio.
const QUEUE_CHUNKS: usize = 1_000;
/// Emptied buffers kept for the device's callback to fill again.
const SPARE_CHUNKS: usize = 8;
/// How much audio each of them starts with room for.
const SPARE_MS: u32 = 100;
/// Frames held for a consumer that has not read them yet.
const FRAME_QUEUE: usize = 1_000;

/// 20 ms of 16 kHz mono audio and its level for a meter.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFrame {
    /// 16 kHz mono samples; the last frame of a recording can be shorter.
    pub samples: Vec<i16>,
    /// Loudness from 0 (silence) to 1 (full scale).
    pub level: f32,
}

impl AudioFrame {
    /// A frame holding `samples`, with its level computed.
    pub fn from_samples(samples: Vec<i16>) -> Self {
        let level = frame_level(&samples);
        Self { samples, level }
    }
}

/// Cuts a stream of 16 kHz samples into [`AudioFrame`]s.
#[derive(Debug, Default)]
pub struct Framer {
    pending: Vec<i16>,
}

impl Framer {
    /// Adds `samples` and returns the full frames they complete.
    pub fn push(&mut self, samples: &[i16]) -> Vec<AudioFrame> {
        self.pending.extend_from_slice(samples);
        let full = self.pending.len() / FRAME_SAMPLES * FRAME_SAMPLES;
        let frames = self
            .pending
            .drain(..full)
            .collect::<Vec<_>>()
            .chunks(FRAME_SAMPLES)
            .map(|chunk| AudioFrame::from_samples(chunk.to_vec()))
            .collect();
        frames
    }

    /// The samples left over, as one short frame.
    pub fn finish(self) -> Option<AudioFrame> {
        (!self.pending.is_empty()).then(|| AudioFrame::from_samples(self.pending))
    }
}

enum Control {
    Stop,
    Failed(CaptureError),
}

/// A recording from the system's default input device. Dropping it stops
/// the recording; the frame channel then closes after the last frame.
pub struct Recorder {
    control: Sender<Control>,
    thread: Option<JoinHandle<()>>,
    failure: Arc<Mutex<Option<CaptureError>>>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

impl Recorder {
    /// Opens the default input device and starts recording. Blocks until the
    /// stream runs or fails, so async callers run it off the async runtime.
    pub fn start() -> Result<(Recorder, tokio::sync::mpsc::Receiver<AudioFrame>), CaptureError> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), CaptureError>>(1);
        let (control_tx, control_rx) = mpsc::channel::<Control>();
        let (frame_tx, frame_rx) = tokio::sync::mpsc::channel(FRAME_QUEUE);
        let failure = Arc::new(Mutex::new(None));

        let stream_control = control_tx.clone();
        let thread_failure = Arc::clone(&failure);
        let thread = std::thread::Builder::new()
            .name("jotra-audio-capture".to_string())
            .spawn(move || {
                run_capture(
                    ready_tx,
                    control_rx,
                    stream_control,
                    frame_tx,
                    thread_failure,
                )
            })
            .map_err(|e| CaptureError::Backend(e.to_string()))?;

        let ready = ready_rx.recv();
        match ready {
            Ok(Ok(())) => Ok((
                Recorder {
                    control: control_tx,
                    thread: Some(thread),
                    failure,
                },
                frame_rx,
            )),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(CaptureError::Backend(
                    "the capture thread ended before the stream started".to_string(),
                ))
            }
        }
    }

    /// Stops the recording. The frames captured so far are still delivered.
    pub fn stop(self) {
        drop(self);
    }

    /// The failure that ended the recording early, once the frame channel
    /// has closed without a stop.
    pub fn failure(&self) -> Option<CaptureError> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_capture(
    ready: SyncSender<Result<(), CaptureError>>,
    control: Receiver<Control>,
    stream_control: Sender<Control>,
    frames: tokio::sync::mpsc::Sender<AudioFrame>,
    failure: Arc<Mutex<Option<CaptureError>>>,
) {
    let opened = open_stream(stream_control, frames, &failure);
    let (stream, worker, dropped) = match opened {
        Ok(parts) => parts,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if let Err(error) = stream.play() {
        drop(stream);
        let _ = worker.join();
        let _ = ready.send(Err(error.into()));
        return;
    }
    let _ = ready.send(Ok(()));

    if let Ok(Control::Failed(error)) = control.recv() {
        tracing::warn!(error = %error, "audio capture: the stream failed");
        record_failure(&failure, error);
    }
    drop(stream);
    let _ = worker.join();
    let dropped = dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        tracing::warn!(
            dropped,
            "audio capture: buffers dropped while the worker was busy"
        );
    }
}

/// A stream, the converter thread it feeds, and the count of buffers that
/// found the converter's queue full.
type Running<S> = (S, JoinHandle<()>, Arc<AtomicU64>);

fn open_stream(
    stream_control: Sender<Control>,
    frames: tokio::sync::mpsc::Sender<AudioFrame>,
    failure: &Arc<Mutex<Option<CaptureError>>>,
) -> Result<Running<cpal::Stream>, CaptureError> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or(CaptureError::NoInputDevice)?;
    let supported = device.default_input_config()?;
    let format = supported.sample_format();
    check_sample_format(format)?;
    let config: StreamConfig = supported.config();
    let converter = Converter::new(config.sample_rate, config.channels)?;
    tracing::info!(
        rate = config.sample_rate,
        channels = config.channels,
        format = %format,
        "audio capture: opening the default input"
    );

    let errors = StreamErrors {
        control: stream_control,
        failure: Arc::clone(failure),
    };
    spawn_worker_then(converter, frames, |feed| match format {
        SampleFormat::I8 => build::<i8>(&device, &config, feed, errors),
        SampleFormat::I16 => build::<i16>(&device, &config, feed, errors),
        SampleFormat::I24 => build::<cpal::I24>(&device, &config, feed, errors),
        SampleFormat::I32 => build::<i32>(&device, &config, feed, errors),
        SampleFormat::I64 => build::<i64>(&device, &config, feed, errors),
        SampleFormat::U8 => build::<u8>(&device, &config, feed, errors),
        SampleFormat::U16 => build::<u16>(&device, &config, feed, errors),
        SampleFormat::U24 => build::<cpal::U24>(&device, &config, feed, errors),
        SampleFormat::U32 => build::<u32>(&device, &config, feed, errors),
        SampleFormat::U64 => build::<u64>(&device, &config, feed, errors),
        SampleFormat::F32 => build::<f32>(&device, &config, feed, errors),
        SampleFormat::F64 => build::<f64>(&device, &config, feed, errors),
        other => Err(unsupported_format(other)),
    })
}

/// Fails for a sample format this crate cannot read, before any thread starts.
fn check_sample_format(format: SampleFormat) -> Result<(), CaptureError> {
    match format {
        SampleFormat::I8
        | SampleFormat::I16
        | SampleFormat::I24
        | SampleFormat::I32
        | SampleFormat::I64
        | SampleFormat::U8
        | SampleFormat::U16
        | SampleFormat::U24
        | SampleFormat::U32
        | SampleFormat::U64
        | SampleFormat::F32
        | SampleFormat::F64 => Ok(()),
        other => Err(unsupported_format(other)),
    }
}

fn unsupported_format(format: SampleFormat) -> CaptureError {
    CaptureError::Unsupported(format!("the input uses the {format} sample format"))
}

/// Starts the converter thread, then hands `build` the only feed of its queue.
/// Whatever `build` does not keep is dropped when it returns, so a failed
/// build always ends the thread before it is joined.
fn spawn_worker_then<S>(
    converter: Converter,
    frames: tokio::sync::mpsc::Sender<AudioFrame>,
    build: impl FnOnce(ChunkFeed) -> Result<S, CaptureError>,
) -> Result<Running<S>, CaptureError> {
    let (chunks, chunk_rx) = mpsc::sync_channel::<Vec<f32>>(QUEUE_CHUNKS);
    let (emptied, spare) = mpsc::sync_channel::<Vec<f32>>(SPARE_CHUNKS);
    for _ in 0..SPARE_CHUNKS {
        let _ = emptied.try_send(Vec::with_capacity(converter.input_samples(SPARE_MS)));
    }
    let feed = ChunkFeed::new(chunks, spare);
    let dropped = Arc::clone(&feed.dropped);
    let worker = std::thread::Builder::new()
        .name("jotra-audio-convert".to_string())
        .spawn(move || convert_chunks(chunk_rx, emptied, converter, frames))
        .map_err(|e| CaptureError::Backend(e.to_string()))?;
    match build(feed) {
        Ok(stream) => Ok((stream, worker, dropped)),
        Err(error) => {
            let _ = worker.join();
            Err(error)
        }
    }
}

/// The device's side of the converter's queue. It runs on the device's own
/// thread, which may not wait: each buffer is copied into a `Vec` the
/// converter has emptied and sent back. Nothing is allocated or freed there
/// but for a buffer longer than [`SPARE_MS`], or when the converter is more
/// than [`SPARE_CHUNKS`] buffers behind.
struct ChunkFeed {
    chunks: SyncSender<Vec<f32>>,
    spare: Receiver<Vec<f32>>,
    /// The `Vec` a full queue handed back.
    kept: Option<Vec<f32>>,
    dropped: Arc<AtomicU64>,
}

impl ChunkFeed {
    fn new(chunks: SyncSender<Vec<f32>>, spare: Receiver<Vec<f32>>) -> Self {
        Self {
            chunks,
            spare,
            kept: None,
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Queues one buffer of interleaved samples. One that finds the queue full
    /// is dropped and counted.
    fn push<T>(&mut self, data: &[T])
    where
        T: SizedSample,
        f32: cpal::FromSample<T>,
    {
        let mut chunk = self
            .kept
            .take()
            .or_else(|| self.spare.try_recv().ok())
            .unwrap_or_default();
        chunk.clear();
        chunk.extend(data.iter().map(|s| s.to_sample::<f32>()));
        match self.chunks.try_send(chunk) {
            Ok(()) => {}
            Err(TrySendError::Full(chunk)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.kept = Some(chunk);
            }
            Err(TrySendError::Disconnected(chunk)) => self.kept = Some(chunk),
        }
    }
}

/// What the device's error callback reports to.
struct StreamErrors {
    control: Sender<Control>,
    failure: Arc<Mutex<Option<CaptureError>>>,
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut feed: ChunkFeed,
    errors: StreamErrors,
) -> Result<cpal::Stream, CaptureError>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    let StreamErrors { control, failure } = errors;
    let on_data = move |data: &[T], _: &cpal::InputCallbackInfo| feed.push(data);
    let on_error = move |error: cpal::Error| report_stream_error(&error, &failure, &control);
    device
        .build_input_stream::<T, _, _>(*config, on_data, on_error, None)
        .map_err(CaptureError::from)
}

/// Stores a fatal stream error before anything else, since a backend can
/// drop the data callback (closing the frame channel) right after it.
fn report_stream_error(
    error: &cpal::Error,
    failure: &Mutex<Option<CaptureError>>,
    control: &Sender<Control>,
) {
    if !is_fatal_stream_error(error.kind()) {
        tracing::debug!(kind = ?error.kind(), "audio capture: stream notice");
        return;
    }
    let error = CaptureError::from_stream(error);
    if record_failure(failure, error.clone()) {
        let _ = control.send(Control::Failed(error));
    }
}

/// Keeps the first failure; returns whether `error` was the first.
fn record_failure(failure: &Mutex<Option<CaptureError>>, error: CaptureError) -> bool {
    let mut held = failure.lock().unwrap_or_else(PoisonError::into_inner);
    if held.is_some() {
        return false;
    }
    *held = Some(error);
    true
}

fn convert_chunks(
    chunks: Receiver<Vec<f32>>,
    emptied: SyncSender<Vec<f32>>,
    mut converter: Converter,
    frames: tokio::sync::mpsc::Sender<AudioFrame>,
) {
    let mut framer = Framer::default();
    let mut delivered: u64 = 0;
    for chunk in chunks.iter() {
        for frame in framer.push(&converter.push(&chunk)) {
            if frames.blocking_send(frame).is_err() {
                return;
            }
            delivered += 1;
        }
        let _ = emptied.try_send(chunk);
    }
    let mut last = framer.push(&converter.finish());
    last.extend(framer.finish());
    for frame in last {
        if frames.blocking_send(frame).is_err() {
            return;
        }
        delivered += 1;
    }
    tracing::debug!(
        ms = delivered * u64::from(FRAME_MS),
        "audio capture: recording ended"
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cpal::{Error, ErrorKind};

    use super::*;

    #[test]
    fn a_format_this_crate_cannot_read_is_refused_before_any_thread_starts() {
        for format in [
            SampleFormat::DsdU8,
            SampleFormat::DsdU16,
            SampleFormat::DsdU32,
        ] {
            assert!(
                matches!(
                    check_sample_format(format),
                    Err(CaptureError::Unsupported(_))
                ),
                "{format}"
            );
        }
        for format in [
            SampleFormat::I64,
            SampleFormat::U24,
            SampleFormat::U64,
            SampleFormat::I16,
            SampleFormat::F32,
        ] {
            assert_eq!(check_sample_format(format), Ok(()), "{format}");
        }
    }

    #[test]
    fn a_failed_build_ends_the_converter_thread() {
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (frames, _frame_rx) = tokio::sync::mpsc::channel(FRAME_QUEUE);
            let converter = Converter::new(48_000, 1).expect("converter");
            let result = spawn_worker_then(converter, frames, |_chunks| {
                Err::<(), _>(unsupported_format(SampleFormat::DsdU8))
            });
            let _ = done_tx.send(result.map(|_| ()));
        });
        let result = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the failed build returns instead of waiting on the converter");
        assert!(matches!(result, Err(CaptureError::Unsupported(_))));
    }

    #[test]
    fn a_built_stream_feeds_the_converter() {
        let (frames, mut frame_rx) = tokio::sync::mpsc::channel(FRAME_QUEUE);
        let converter = Converter::new(48_000, 1).expect("converter");
        let (mut feed, worker, dropped) =
            spawn_worker_then(converter, frames, Ok::<_, CaptureError>).expect("starts");
        feed.push(&[0.25f32; 48_000]);
        drop(feed);
        worker.join().expect("the converter ends");
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let mut samples = 0;
        while let Ok(frame) = frame_rx.try_recv() {
            samples += frame.samples.len();
        }
        assert!((15_000..=16_500).contains(&samples), "{samples} samples");
    }

    /// A feed over queues of these lengths, with the ends the converter holds.
    #[allow(clippy::type_complexity)]
    fn feed_over(
        queued: usize,
        spares: Vec<Vec<f32>>,
    ) -> (ChunkFeed, Receiver<Vec<f32>>, SyncSender<Vec<f32>>) {
        let (chunks, chunk_rx) = mpsc::sync_channel(queued);
        let (emptied, spare) = mpsc::sync_channel(SPARE_CHUNKS);
        for vec in spares {
            emptied.try_send(vec).expect("the spares fit");
        }
        (ChunkFeed::new(chunks, spare), chunk_rx, emptied)
    }

    #[test]
    fn a_buffer_the_converter_emptied_is_filled_again() {
        let (mut feed, chunks, emptied) = feed_over(4, vec![Vec::with_capacity(4)]);
        feed.push(&[i16::MAX, 0, i16::MIN]);
        let first = chunks.try_recv().expect("queued");
        assert_eq!(first.len(), 3);
        let allocation = first.as_ptr();
        emptied.try_send(first).expect("handed back");

        feed.push(&[0i16, 0]);
        let second = chunks.try_recv().expect("queued");
        assert_eq!(second, [0.0, 0.0], "nothing of the first buffer is left");
        assert_eq!(second.as_ptr(), allocation, "a new buffer was allocated");
    }

    #[test]
    fn a_buffer_a_full_queue_refuses_is_kept_for_the_next() {
        let (mut feed, chunks, _emptied) =
            feed_over(1, vec![Vec::with_capacity(4), Vec::with_capacity(4)]);
        feed.push(&[0.1f32]);
        feed.push(&[0.2f32]);
        assert_eq!(feed.dropped.load(Ordering::Relaxed), 1);
        let refused = feed.kept.as_ref().map(|kept| kept.as_ptr());
        assert!(refused.is_some(), "the refused buffer was freed");

        assert_eq!(chunks.try_recv().expect("the first"), [0.1]);
        feed.push(&[0.3f32]);
        let next = chunks.try_recv().expect("the third");
        assert_eq!(next, [0.3]);
        assert_eq!(Some(next.as_ptr()), refused);
        assert_eq!(feed.dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_feed_with_no_spare_buffer_still_queues_the_audio() {
        let (mut feed, chunks, _emptied) = feed_over(2, Vec::new());
        feed.push(&[0.1f32, 0.2]);
        assert_eq!(chunks.try_recv().expect("queued"), [0.1, 0.2]);
    }

    #[test]
    fn the_converter_hands_back_each_buffer_it_has_emptied() {
        let (frames, _frame_rx) = tokio::sync::mpsc::channel(FRAME_QUEUE);
        let converter = Converter::new(16_000, 2).expect("converter");
        let (mut feed, worker, _) =
            spawn_worker_then(converter, frames, Ok::<_, CaptureError>).expect("starts");
        for _ in 0..SPARE_CHUNKS {
            feed.push(&[0.25f32; 640]);
        }
        for _ in 0..SPARE_CHUNKS {
            let spare = feed.spare.recv_timeout(Duration::from_secs(10));
            let spare = spare.expect("every buffer comes back");
            assert_eq!(spare.len(), 640, "a buffer that was never filled");
            assert_eq!(spare.capacity(), 3_200, "100 ms of two inputs at 16 kHz");
        }
        drop(feed);
        worker.join().expect("the converter ends");
    }

    #[test]
    fn a_fatal_stream_error_is_stored_when_it_is_reported() {
        let failure = Mutex::new(None);
        let (control, control_rx) = mpsc::channel();
        report_stream_error(
            &Error::new(ErrorKind::DeviceNotAvailable),
            &failure,
            &control,
        );
        assert!(matches!(
            *failure.lock().unwrap(),
            Some(CaptureError::DeviceLost(_))
        ));
        assert!(matches!(
            control_rx.try_recv(),
            Ok(Control::Failed(CaptureError::DeviceLost(_)))
        ));

        report_stream_error(
            &Error::with_message(ErrorKind::BackendError, "later"),
            &failure,
            &control,
        );
        assert!(matches!(
            *failure.lock().unwrap(),
            Some(CaptureError::DeviceLost(_))
        ));
        assert!(control_rx.try_recv().is_err());
    }

    #[test]
    fn a_stream_notice_is_not_a_failure() {
        let failure = Mutex::new(None);
        let (control, control_rx) = mpsc::channel();
        for kind in [ErrorKind::Xrun, ErrorKind::DeviceChanged] {
            report_stream_error(&Error::new(kind), &failure, &control);
        }
        assert_eq!(*failure.lock().unwrap(), None);
        assert!(control_rx.try_recv().is_err());
    }

    #[test]
    fn the_first_failure_is_kept() {
        let failure = Mutex::new(None);
        assert!(record_failure(&failure, CaptureError::PermissionDenied));
        assert!(!record_failure(
            &failure,
            CaptureError::Backend("later".to_string())
        ));
        assert_eq!(
            *failure.lock().unwrap(),
            Some(CaptureError::PermissionDenied)
        );
    }
}
