//! The log file: appending within a size limit, and reading its end.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// Size at which the log is set aside and a new one begins. Together with the one that is
/// set aside, the logs take up to twice as much.
pub(crate) const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// The log that was set aside last, next to the current one.
pub(crate) fn older_log_path(path: &Path) -> PathBuf {
    path.with_extension("1.log")
}

/// Append `line`, which ends with a newline.
pub(crate) fn append_line(path: &Path, line: &str) -> io::Result<()> {
    append_within(path, line, MAX_LOG_BYTES)
}

fn append_within(path: &Path, line: &str, max_bytes: u64) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A log that cannot be set aside, as while another program holds it, is still written.
    let set_aside = set_full_log_aside(path, max_bytes);
    // One write per line: `writeln!` may issue several, and lines logged at the same moment
    // from different threads then interleave into invalid JSON.
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())?;
    set_aside
}

fn set_full_log_aside(path: &Path, max_bytes: u64) -> io::Result<()> {
    let is_full = || fs::metadata(path).is_ok_and(|metadata| metadata.len() >= max_bytes);
    if !is_full() {
        return Ok(());
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        // Another thread or process is at it.
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    // Someone may have been faster just before this one got the lock. The new log would then
    // replace the old one that was only just set aside.
    if is_full() {
        fs::rename(path, older_log_path(path))?;
    }
    Ok(())
}

/// The whole lines among the last `max_bytes` of the file. Bytes that are not UTF-8 become
/// replacement characters.
pub(crate) fn read_tail(path: &Path, max_bytes: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max_bytes);
    // From one byte earlier, to see whether the first line is a whole one.
    file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let first_line = if start == 0 {
        0
    } else {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1)
    };
    Ok(String::from_utf8_lossy(&bytes[first_line..]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::thread;

    #[test]
    fn a_full_log_is_set_aside_and_a_new_one_begins() {
        let dir = TempDir::new();
        let path = dir.path().join("app.log");

        for line in ["one\n", "two\n", "three\n", "four\n"] {
            append_within(&path, line, 8).expect("append");
        }

        assert_eq!(fs::read_to_string(&path).expect("read"), "three\nfour\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("app.1.log")).expect("read"),
            "one\ntwo\n"
        );
    }

    #[test]
    fn the_logs_stay_within_twice_the_limit() {
        let dir = TempDir::new();
        let path = dir.path().join("app.log");

        for _ in 0..500 {
            append_within(&path, "0123456789\n", 100).expect("append");
        }

        let size = |path: &Path| fs::metadata(path).expect("metadata").len();
        assert!(size(&path) + size(&older_log_path(&path)) <= 2 * (100 + 11));
    }

    #[test]
    fn threads_that_log_at_once_write_whole_lines() {
        let dir = TempDir::new();
        let path = dir.path().join("app.log");

        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        append_within(&path, "0123456789\n", 2_000).expect("append");
                    }
                });
            }
        });

        let text = [older_log_path(&path), path]
            .map(|path| fs::read_to_string(path).expect("read"))
            .concat();
        assert!(text.lines().all(|line| line == "0123456789"));
    }

    #[test]
    fn a_tail_that_starts_inside_a_character_is_read() {
        let dir = TempDir::new();
        let path = dir.path().join("app.log");
        fs::write(&path, "żółć\nżółć\n").expect("write");

        // Each line is 9 bytes, so this starts in the middle of the last letter of line one.
        let tail = read_tail(&path, 11).expect("read");

        assert_eq!(tail, "żółć\n");
    }

    #[test]
    fn a_tail_keeps_a_line_that_starts_exactly_at_its_beginning() {
        let dir = TempDir::new();
        let path = dir.path().join("app.log");
        fs::write(&path, "one\ntwo\n").expect("write");

        assert_eq!(read_tail(&path, 4).expect("read"), "two\n");
        assert_eq!(read_tail(&path, 100).expect("read"), "one\ntwo\n");
    }
}
