//! When a file to convert has been left alone enough. The app drops a player and opens another at
//! each change it sees, so what was seen of a source is kept here, outside them.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// The quiet asked of a source never seen to change after a conversion.
const QUIET: Duration = Duration::from_secs(3);
/// It doubles at each new conversion of a changing source, up to this: beyond it a writer starts one
/// FFmpeg a minute at most, and a finished recording still converts within a minute.
const LONGEST: Duration = Duration::from_secs(60);
/// A source not seen to change for this long is new again. Above [`LONGEST`], or a slow writer
/// would be forgotten between two of its writes.
const FORGET: Duration = Duration::from_secs(120);
/// A wait shorter than this is not worth telling.
const TOLD_AFTER: Duration = Duration::from_secs(1);
const CAPACITY: usize = 64;

/// The size and date of a file, which change while it is written.
pub type Stamp = Option<(u64, Option<SystemTime>)>;

pub fn stamp(path: &Path) -> Stamp {
    fs::metadata(path).ok().map(|meta| (meta.len(), meta.modified().ok()))
}

struct Source {
    path: PathBuf,
    /// The stamp and the quiet of the last conversion started.
    converted: Option<(Stamp, Duration)>,
    /// Since when players have been waiting to convert it.
    waiting_since: Option<Instant>,
    seen_at: Instant,
}

/// One player's wait for its source.
pub struct Wait {
    stamp: Stamp,
    since: Instant,
    /// When the wait for this source began, in this player or an earlier one.
    began: Instant,
    quiet: Duration,
    /// An old date says enough; not of a source that changed since its last conversion.
    trust_date: bool,
}

impl Wait {
    pub fn is_worth_telling(&self, now: Instant) -> bool {
        now.duration_since(self.began) >= TOLD_AFTER
    }
}

/// What the latest sources to convert have been doing.
pub struct Memory(Vec<Source>);

static MEMORY: Mutex<Memory> = Mutex::new(Memory::new());

/// The memory all players share.
pub fn memory() -> MutexGuard<'static, Memory> {
    MEMORY.lock().unwrap_or_else(|e| e.into_inner())
}

impl Memory {
    const fn new() -> Self {
        Self(Vec::new())
    }

    fn source(&mut self, path: &Path, now: Instant) -> &mut Source {
        self.0.retain(|s| now.duration_since(s.seen_at) < FORGET);
        let found = self.0.iter().position(|s| s.path == path);
        let at = found.unwrap_or_else(|| {
            if self.0.len() >= CAPACITY
                && let Some(oldest) = (0..self.0.len()).min_by_key(|&i| self.0[i].seen_at)
            {
                self.0.swap_remove(oldest);
            }
            let path = path.to_path_buf();
            self.0.push(Source { path, converted: None, waiting_since: None, seen_at: now });
            self.0.len() - 1
        });
        &mut self.0[at]
    }

    /// What converting `path`, now as `stamp`, has to wait for.
    pub fn wait(&mut self, path: &Path, stamp: Stamp, now: Instant) -> Wait {
        let source = self.source(path, now);
        let (quiet, trust_date) = match source.converted {
            Some((converted, quiet)) if converted != stamp => {
                source.seen_at = now;
                ((quiet * 2).min(LONGEST), false)
            }
            Some((_, quiet)) => (quiet, true),
            None => (QUIET, true),
        };
        let began = *source.waiting_since.get_or_insert(now);
        Wait { stamp, since: now, began, quiet, trust_date }
    }

    /// Looks at the source again. True once it can be converted, which counts as started.
    pub fn is_over(&mut self, path: &Path, wait: &mut Wait, stamp: Stamp, now: Instant) -> bool {
        if stamp != wait.stamp {
            (wait.stamp, wait.since) = (stamp, now);
            self.source(path, now).seen_at = now;
        }
        // A date ahead of the clock, as a share may give, waits like a recent one.
        let age = stamp.and_then(|(_, at)| at?.elapsed().ok());
        let old = wait.trust_date && age.is_some_and(|age| age >= wait.quiet);
        let over = old || now.duration_since(wait.since) >= wait.quiet;
        if over {
            let source = self.source(path, now);
            (source.converted, source.waiting_since, source.seen_at) = (Some((stamp, wait.quiet)), None, now);
        }
        over
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    /// A file of `size` bytes whose date reads `age` old.
    fn file(size: u64, age: Duration) -> Stamp {
        Some((size, Some(SystemTime::now() - age)))
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Waits for a source left as `stamp` from `from` on, and says when it was converted.
    fn converted_at(memory: &mut Memory, path: &str, stamp: Stamp, from: Instant) -> Instant {
        let path = Path::new(path);
        let mut wait = memory.wait(path, stamp, from);
        let over = (0..=600).map(|i| from + Duration::from_millis(i * 100));
        over.into_iter().find(|&now| memory.is_over(path, &mut wait, stamp, now)).expect("converted within a minute")
    }

    #[test]
    fn an_old_file_converts_at_once_and_a_recent_one_after_a_quiet() {
        let (mut memory, now) = (Memory::new(), Instant::now());
        assert_eq!(converted_at(&mut memory, "old", file(1, HOUR), now), now);
        assert_eq!(converted_at(&mut memory, "new", file(1, Duration::ZERO), now), now + QUIET);
        // Its date is ahead of the clock.
        let ahead = Some((1, Some(SystemTime::now() + HOUR)));
        assert_eq!(converted_at(&mut memory, "ahead", ahead, now), now + QUIET);
    }

    #[test]
    fn writes_closer_than_the_quiet_never_convert() {
        let (mut memory, start, path) = (Memory::new(), Instant::now(), Path::new("a"));
        let mut wait = memory.wait(path, file(0, Duration::ZERO), start);
        for i in 1..300 {
            let now = start + secs(i * 2);
            assert!(!memory.is_over(path, &mut wait, file(i, Duration::ZERO), now), "{i}");
        }
    }

    #[test]
    fn each_conversion_of_a_changing_file_asks_for_a_longer_quiet() {
        let (mut memory, mut now) = (Memory::new(), Instant::now());
        now = converted_at(&mut memory, "a", file(0, HOUR), now);
        // The date still reads old, as with a server whose clock is behind.
        for (size, quiet) in (1..).zip([6, 12, 24, 48, 60, 60]) {
            let changed = now + secs(10);
            now = converted_at(&mut memory, "a", file(size, HOUR), changed);
            assert_eq!(now - changed, secs(quiet), "change {size}");
        }
        // Unchanged, so opened again at once.
        let same = memory.0[0].converted.unwrap().0;
        assert_eq!(converted_at(&mut memory, "a", same, now), now);
    }

    /// Players replaced at each write, the writes further apart than the first quiet.
    #[test]
    fn a_writer_that_flushes_in_bursts_stops_being_converted() {
        for period in [5, 10, 20, 45] {
            let (mut memory, start, path) = (Memory::new(), Instant::now(), Path::new("a"));
            let mut conversions = 0;
            for write in 0..100 {
                let stamp = file(write, Duration::ZERO);
                let from = start + secs(write * period);
                let mut wait = memory.wait(path, stamp, from);
                let mut over = false;
                for i in 0..period {
                    over = over || memory.is_over(path, &mut wait, stamp, from + secs(i));
                }
                conversions += u32::from(over);
            }
            assert!(conversions <= 4, "every {period} s: {conversions}");
        }
    }

    #[test]
    fn a_source_is_forgotten_and_the_memory_stays_small() {
        let (mut memory, now) = (Memory::new(), Instant::now());
        converted_at(&mut memory, "a", file(0, HOUR), now);
        let later = now + FORGET;
        assert_eq!(converted_at(&mut memory, "a", file(1, HOUR), later), later, "new again");
        for i in 0..CAPACITY * 2 {
            memory.wait(Path::new(&i.to_string()), None, later);
        }
        assert_eq!(memory.0.len(), CAPACITY);
    }

    #[test]
    fn a_wait_is_told_after_a_second_even_across_players() {
        let (mut memory, start, path) = (Memory::new(), Instant::now(), Path::new("a"));
        let first = memory.wait(path, file(0, Duration::ZERO), start);
        assert!(!first.is_worth_telling(start) && first.is_worth_telling(start + TOLD_AFTER));
        let next = memory.wait(path, file(1, Duration::ZERO), start + secs(1));
        assert!(next.is_worth_telling(start + secs(1)));
    }
}
