//! Single instance on macOS: not wired up yet, every launch runs on its own.

use std::path::Path;
use std::sync::Arc;

use super::{Claim, Forwarded};

/// Cannot be built yet, so none of its methods can run.
pub enum Primary {}

impl Primary {
    pub fn set_wake(&self, _wake: Arc<dyn Fn() + Send + Sync>) {
        match *self {}
    }

    pub fn set_target_window(&self, _hwnd: isize) {
        match *self {}
    }

    pub fn try_iter(&self) -> Vec<Forwarded> {
        match *self {}
    }
}

pub fn claim(_cli: Option<&Path>) -> Claim {
    Claim::Run(None)
}
