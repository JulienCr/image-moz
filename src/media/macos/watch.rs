//! A limit for the tests that decode or encode: a call into the system that never returns cannot
//! be interrupted, only reported and left behind.

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const TEST_LIMIT: Duration = Duration::from_secs(150);

/// Where a test is, to say so if it never ends.
#[derive(Clone, Default)]
pub struct Step(Arc<Mutex<String>>);

impl Step {
    pub fn at(&self, what: impl Into<String>) {
        *self.0.lock().unwrap() = what.into();
    }
}

/// Runs `test` on its own thread and fails past [`TEST_LIMIT`], saying where it was.
pub fn watched(test: impl FnOnce(&Step) + Send + 'static) {
    let step = Step::default();
    let (done, over) = mpsc::channel::<()>();
    let at = step.clone();
    let name = thread::current().name().unwrap_or("test").to_owned();
    let thread = thread::Builder::new().name(name).spawn(move || {
        let _done = done;
        test(&at);
    });
    let thread = thread.unwrap();
    if over.recv_timeout(TEST_LIMIT) == Err(RecvTimeoutError::Timeout) {
        let at = step.0.lock().unwrap().clone();
        stuck(&format!("still running after {TEST_LIMIT:?}, at: {at}"));
    }
    if let Err(panic) = thread.join() {
        std::panic::resume_unwind(panic);
    }
}

/// Fails with `what`, after this process's children and the stacks of its threads. They go to
/// stderr, past libtest's capture: a run cut short never prints what it captured.
pub fn stuck(what: &str) -> ! {
    let _ = writeln!(io::stderr(), "{what}");
    let me = std::process::id().to_string();
    let processes = output(Command::new("/bin/ps").args(["-A", "-o", "pid=,ppid=,stat=,time=,command="]));
    let children: Vec<&str> = processes.lines().filter(|l| l.split_whitespace().nth(1) == Some(&me)).collect();
    let stacks = output(Command::new("/usr/bin/sample").args([&me, "1", "-mayDie"]));
    let stacks: Vec<&str> = stacks.lines().take_while(|l| !l.starts_with("Binary Images")).take(400).collect();
    let dump = format!("{what}\nchildren:\n{}\nstacks:\n{}", children.join("\n"), stacks.join("\n"));
    let _ = writeln!(io::stderr(), "{dump}");
    panic!("{what}");
}

/// What `command` says within 20 s; one that does not end is killed and left.
fn output(command: &mut Command) -> String {
    let mut run = || -> io::Result<String> {
        // A file, not a pipe: nothing to wait for if the command never ends.
        let said = tempfile::NamedTempFile::new()?;
        let mut child = command.stdout(said.reopen()?).stderr(Stdio::null()).spawn()?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while child.try_wait()?.is_none() {
            if Instant::now() > deadline {
                child.kill()?;
                return Ok("(did not end)".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        std::fs::read_to_string(said.path())
    };
    run().unwrap_or_else(|e| e.to_string())
}
