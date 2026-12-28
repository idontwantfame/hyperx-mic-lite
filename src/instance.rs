//! Keeps the app to one running copy per user.
//!
//! Two copies would both drive the lights and the mute state. The first one holds a file
//! lock, which the system releases however the process ends. A later start asks the first
//! copy to show its window, through a file that it looks for on every tick.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

const LOCK_FILE: &str = "gui.lock";
const SHOW_REQUEST_FILE: &str = "show.request";

pub(crate) enum Claim {
    /// This is the only copy, for as long as the instance is kept.
    First(Instance),
    AlreadyRunning,
}

pub(crate) struct Instance {
    _lock: File,
    show_request: PathBuf,
}

/// Become the running copy for the data folder `dir`, unless there is one.
pub(crate) fn claim(dir: &Path) -> Result<Claim, String> {
    fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let path = dir.join(LOCK_FILE);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    match lock.try_lock() {
        Ok(()) => {
            let instance = Instance {
                _lock: lock,
                show_request: dir.join(SHOW_REQUEST_FILE),
            };
            // One left from an earlier run is not meant for this copy.
            instance.take_show_request();
            Ok(Claim::First(instance))
        }
        Err(TryLockError::WouldBlock) => Ok(Claim::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(format!("{}: {error}", path.display())),
    }
}

/// Ask the running copy to show its window.
pub(crate) fn request_show(dir: &Path) -> Result<(), String> {
    let path = dir.join(SHOW_REQUEST_FILE);
    fs::write(&path, "").map_err(|error| format!("{}: {error}", path.display()))
}

impl Instance {
    /// Whether another start asked for the window since the last call.
    pub(crate) fn take_show_request(&self) -> bool {
        fs::remove_file(&self.show_request).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn first(dir: &TempDir) -> Instance {
        match claim(dir.path()).expect("claim") {
            Claim::First(instance) => instance,
            Claim::AlreadyRunning => panic!("another copy holds the lock"),
        }
    }

    #[test]
    fn a_second_copy_is_turned_away_while_the_first_runs() {
        let dir = TempDir::new();
        let _running = first(&dir);

        assert!(matches!(claim(dir.path()), Ok(Claim::AlreadyRunning)));
    }

    #[test]
    fn a_new_copy_can_start_after_the_first_has_ended() {
        let dir = TempDir::new();
        drop(first(&dir));

        first(&dir);
    }

    #[test]
    fn a_later_start_can_ask_for_the_window_once() {
        let dir = TempDir::new();
        let running = first(&dir);

        request_show(dir.path()).expect("request");

        assert!(running.take_show_request());
        assert!(!running.take_show_request());
    }

    #[test]
    fn a_request_from_an_earlier_run_is_ignored() {
        let dir = TempDir::new();
        request_show(dir.path()).expect("request");

        assert!(!first(&dir).take_show_request());
    }
}
