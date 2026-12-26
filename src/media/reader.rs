//! Thumbnails and metadata of audio and video files, read by the backend of the OS.

pub use super::backend::reader::{video_dimensions, video_frame, waveform};
pub use super::peaks::WAVEFORM_SIZE;
