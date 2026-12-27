//! Audio and video on macOS, with AVFoundation.

mod av_player;
mod engine;
pub(super) mod reader;

pub(super) use engine::{Event, run};

