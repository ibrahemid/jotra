//! Microphone capture for the Jotra editor, with no Tauri in it.
//!
//! [`Recorder`] opens the system's default input device and delivers
//! [`AudioFrame`]s of 16 kHz mono samples. [`Converter`] does the mix to one
//! channel, the resample and the sample conversion, and [`CaptureError`] names
//! what went wrong in terms the dictation session maps to its own errors.

mod capture;
mod convert;
mod error;
mod mixer;

pub use capture::{AudioFrame, Framer, Recorder, FRAME_MS, FRAME_SAMPLES};
pub use convert::Converter;
pub use error::{is_fatal_stream_error, CaptureError};
