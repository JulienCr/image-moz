//! Audio and video on macOS: read by AVFoundation, playback not available yet.

mod engine;
pub(super) mod reader;

pub(super) use engine::{Event, run};

use super::NOT_YET;

