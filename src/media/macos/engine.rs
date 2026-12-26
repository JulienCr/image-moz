//! Playback on macOS: every player fails at once.

use super::NOT_YET;
use crate::media::player::{Job, fail};

/// No engine, so no engine event.
pub(in crate::media) type Event = ();

pub(in crate::media) fn run(job: Job) {
    fail(&job.shared, &job.wake, NOT_YET.into());
}
