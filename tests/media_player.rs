//! The media player tests, with a harness of their own: on macOS `AVPlayer` loads nothing unless
//! the main thread runs its run loop, and libtest keeps every test off that thread.

#[path = "media_player/cases.rs"]
mod cases;
#[cfg(target_os = "macos")]
#[path = "media_player/conversion.rs"]
mod conversion;
#[cfg(target_os = "macos")]
#[path = "media_player/macos.rs"]
mod macos;
#[path = "media_player/preview.rs"]
mod preview;

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use libtest_mimic::{Arguments, Conclusion, Trial};

/// Far above what the slowest case needs: past it, something waits for ever.
const CASE_TIMEOUT: Duration = Duration::from_secs(120);

fn main() {
    let converted = tempfile::tempdir().expect("a folder for the converted files");
    // SAFETY: no other thread runs yet.
    unsafe { std::env::set_var("IMAGE_MOZ_MEDIA_CACHE_DIR", converted.path()) };
    let mut args = Arguments::from_args();
    // One player at a time on macOS.
    if cfg!(target_os = "macos") {
        args.test_threads = Some(1);
    }
    let all = cases::ALL.iter().chain(preview::ALL);
    #[cfg(target_os = "macos")]
    let all = all.chain(macos::ALL).chain(conversion::ALL);
    let trials = all.map(|&(name, case)| {
        Trial::test(name, move || {
            bounded(name, case);
            Ok(())
        })
    });
    let trials = trials.collect();
    let runner = thread::spawn(move || libtest_mimic::run(&args, trials));
    serve_main_thread(&runner);
    let conclusion = runner.join().expect("the test runner panicked");
    // `exit` runs no destructor.
    drop(converted);
    conclusion.exit();
}

/// Runs `case` on a thread of its own, so that one that never returns fails instead of hanging.
/// The harness reports its panic, and that timeout, as a failure.
fn bounded(name: &str, case: fn()) {
    let (done, finished) = mpsc::channel();
    let body = move || {
        case();
        let _ = done.send(());
    };
    let thread = thread::Builder::new().name(name.into()).spawn(body).expect("a thread for the case");
    if finished.recv_timeout(CASE_TIMEOUT) == Err(RecvTimeoutError::Timeout) {
        panic!("still running after {CASE_TIMEOUT:?}");
    }
    if let Err(panic) = thread.join() {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(target_os = "macos")]
fn serve_main_thread(runner: &thread::JoinHandle<Conclusion>) {
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};

    while !runner.is_finished() {
        // SAFETY: a constant of CoreFoundation, set before `main`.
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.01, false);
    }
}

/// Elsewhere the players need nothing from the main thread, which just waits.
#[cfg(not(target_os = "macos"))]
fn serve_main_thread(_: &thread::JoinHandle<Conclusion>) {}
