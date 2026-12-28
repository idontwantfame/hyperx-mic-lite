//! Reading and replacing the settings file.
//!
//! The GUI, the command line and the user's editor all change the same file. Every change
//! therefore reads the file again under a lock, and a file that cannot be used is kept
//! before anything takes its place.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant, SystemTime},
};

use super::{AppConfig, ConfigError, load_config_from_path};
use crate::{logging::log_event, paths::config_dir, time::unix_timestamp_seconds};

/// Another process holds the lock for a few milliseconds. The GUI waits on its own thread,
/// so a stuck one must not freeze the window for long.
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The folder with the settings file, its lock and the copies kept of earlier files.
pub(crate) struct ConfigStore {
    dir: PathBuf,
}

impl ConfigStore {
    pub(crate) fn current_user() -> Self {
        Self::in_dir(config_dir())
    }

    pub(crate) fn in_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    /// When the file last changed, `None` when there is none.
    pub(crate) fn modified(&self) -> Option<SystemTime> {
        fs::metadata(self.path())
            .and_then(|data| data.modified())
            .ok()
    }

    pub(crate) fn load(&self) -> Result<AppConfig, ConfigError> {
        load_config_from_path(&self.path())
    }

    pub(crate) fn load_or_create(&self) -> Result<AppConfig, ConfigError> {
        if self.path().exists() {
            self.load()
        } else {
            self.update(Option::unwrap_or_default)
        }
    }

    /// Replace the settings with what `change` makes of the stored ones; it gets `None` when
    /// there are none it could use. Returns what was written.
    ///
    /// Invalid settings are copied to `config.invalid.<time>.json` first. When the file
    /// cannot be read at all nothing is written, since there is no way to keep it.
    pub(crate) fn update(
        &self,
        change: impl FnOnce(Option<AppConfig>) -> AppConfig,
    ) -> Result<AppConfig, ConfigError> {
        let _lock = self.lock()?;
        let (stored, invalid) = match self.load() {
            Ok(config) => (Some(config), None),
            Err(ConfigError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                (None, None)
            }
            Err(error @ ConfigError::Io { .. }) => return Err(error),
            Err(error) => (None, Some(error)),
        };
        let config = change(stored);
        config.validate()?;
        if let Some(error) = invalid {
            log_event("error", "config.invalid", &[("message", error.to_string())]);
            self.keep_copy("invalid")?;
        }
        self.write(&config)?;
        Ok(config)
    }

    /// Replace the settings whatever they were, keeping them as `config.backup.<time>.json`.
    pub(crate) fn replace(&self, config: &AppConfig) -> Result<(), ConfigError> {
        config.validate()?;
        let _lock = self.lock()?;
        self.keep_copy("backup")?;
        self.write(config)
    }

    /// Take over the settings in `source` and return them.
    pub(crate) fn import(&self, source: &Path) -> Result<AppConfig, ConfigError> {
        let imported = load_config_from_path(source)?;
        // An exported file has no login, so importing one's own export would lose it.
        let config = match self.load() {
            Ok(stored) => imported.with_login_of(&stored),
            Err(_) => imported,
        };
        self.replace(&config)?;
        log_event(
            "info",
            "config.import",
            &[("source", source.display().to_string())],
        );
        Ok(config)
    }

    /// Write the settings to `destination`, readable only by this user.
    pub(crate) fn export(
        &self,
        destination: &Path,
        include_secrets: bool,
    ) -> Result<(), ConfigError> {
        let stored = self.load_or_create()?;
        // The file behind a link, so that the link itself stays.
        let target = fs::canonicalize(destination).unwrap_or_else(|_| destination.to_path_buf());
        if fs::canonicalize(self.path()).is_ok_and(|settings| settings == target) {
            let source = io::Error::new(
                io::ErrorKind::InvalidInput,
                "these are the settings the app uses, so export to another file",
            );
            return Err(io_error(destination, source));
        }
        let config = if include_secrets {
            stored
        } else {
            stored.without_secrets()
        };
        let text = to_text(&config)?;
        if fs::metadata(&target).is_ok_and(|data| !data.is_file()) {
            // Such as /dev/stdout, which cannot be replaced.
            fs::write(&target, text).map_err(|source| io_error(destination, source))?;
        } else {
            replace_file(&target, &text)?;
        }
        log_event(
            "info",
            "config.export",
            &[("path", destination.display().to_string())],
        );
        Ok(())
    }

    /// Hold the lock that lets one process at a time change the settings.
    fn lock(&self) -> Result<Option<File>, ConfigError> {
        fs::create_dir_all(&self.dir).map_err(|source| io_error(&self.dir, source))?;
        let path = self.dir.join("config.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| io_error(&path, source))?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::WouldBlock) if started.elapsed() < LOCK_TIMEOUT => {
                    thread::sleep(LOCK_POLL_INTERVAL);
                }
                Err(TryLockError::WouldBlock) => {
                    let source = io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another program is changing the settings",
                    );
                    return Err(io_error(&path, source));
                }
                // Some network folders have no locks. Saving still works there, as before.
                Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Unsupported => {
                    return Ok(None);
                }
                Err(TryLockError::Error(source)) => return Err(io_error(&path, source)),
            }
        }
    }

    /// Copy the current file, if there is one, to `config.<label>.<time>.json`.
    fn keep_copy(&self, label: &str) -> Result<(), ConfigError> {
        let path = self.path();
        if !path.exists() {
            return Ok(());
        }
        let copy = self.unused_name(label);
        fs::copy(&path, &copy).map_err(|source| io_error(&copy, source))?;
        log_event(
            "info",
            "config.copy",
            &[("path", copy.display().to_string())],
        );
        Ok(())
    }

    /// A name no earlier copy has, also for two copies made in the same second.
    fn unused_name(&self, label: &str) -> PathBuf {
        let name = format!("config.{label}.{}", unix_timestamp_seconds());
        let first = self.dir.join(format!("{name}.json"));
        if !first.exists() {
            return first;
        }
        (2..)
            .map(|number: u32| self.dir.join(format!("{name}-{number}.json")))
            .find(|path| !path.exists())
            .unwrap_or(first)
    }

    fn write(&self, config: &AppConfig) -> Result<(), ConfigError> {
        replace_file(&self.path(), &to_text(config)?)
    }
}

/// Write a separate file and rename it, so a crash cannot leave half a file behind.
fn replace_file(target: &Path, text: &str) -> Result<(), ConfigError> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}.{}.tmp",
        process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let partial = target.with_file_name(name);
    let written = write_private(&partial, text)
        .map_err(|source| io_error(&partial, source))
        .and_then(|()| fs::rename(&partial, target).map_err(|source| io_error(target, source)));
    if written.is_err() {
        // It may not exist, and the first error is the one worth reporting.
        let _ = fs::remove_file(&partial);
    }
    written
}

fn io_error(path: &Path, source: io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn to_text(config: &AppConfig) -> Result<String, ConfigError> {
    serde_json::to_string_pretty(config)
        .map(|text| format!("{text}\n"))
        .map_err(|error| ConfigError::Serialize(error.to_string()))
}

/// Write a new file that may hold the broker password: on macOS it is readable only by this
/// user, and on Windows it inherits the folder's permissions.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{constants::CONFIG_SCHEMA_VERSION, test_support::TempDir};

    fn store(dir: &TempDir) -> ConfigStore {
        ConfigStore::in_dir(dir.path().to_path_buf())
    }

    fn with_volume(mic_volume: u8) -> AppConfig {
        let mut config = AppConfig::default();
        config.audio.mic_volume = mic_volume;
        config
    }

    fn with_password() -> AppConfig {
        let mut config = AppConfig::default();
        config.mqtt.username = Some("mic".to_string());
        config.mqtt.password = Some("hunter2".to_string());
        config
    }

    /// `expect_err` needs a printable config, which would make its password printable too.
    fn error_of<T>(result: Result<T, ConfigError>) -> ConfigError {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(error) => error,
        }
    }

    fn copies(dir: &TempDir, label: &str) -> Vec<String> {
        let prefix = format!("config.{label}.");
        fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
            .map(|path| fs::read_to_string(path).expect("read copy"))
            .collect()
    }

    #[test]
    fn settings_that_cannot_be_used_are_kept_when_new_ones_are_saved() {
        let newer = format!(r#"{{ "schema_version": {} }}"#, CONFIG_SCHEMA_VERSION + 1);
        for contents in [r#"{ "mqtt": { "url": "mqtt://home" "#, newer.as_str()] {
            let dir = TempDir::new();
            fs::write(store(&dir).path(), contents).expect("write");

            store(&dir)
                .update(|stored| {
                    assert!(stored.is_none(), "nothing usable is stored");
                    with_volume(33)
                })
                .expect("save");

            assert_eq!(copies(&dir, "invalid"), [contents]);
            assert_eq!(store(&dir).load().expect("load").audio.mic_volume, 33);
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let dir = TempDir::new();
        // A folder in its place fails to read on every platform.
        fs::create_dir(store(&dir).path()).expect("mkdir");

        let error = error_of(store(&dir).update(Option::unwrap_or_default));

        assert!(matches!(error, ConfigError::Io { .. }));
        assert!(store(&dir).path().is_dir());
    }

    #[test]
    fn invalid_new_settings_change_nothing() {
        let dir = TempDir::new();
        store(&dir).update(|_| with_volume(20)).expect("save");

        let error = error_of(store(&dir).update(|_| with_volume(101)));

        assert!(matches!(error, ConfigError::Validation(_)));
        assert_eq!(store(&dir).load().expect("load").audio.mic_volume, 20);
    }

    #[test]
    fn parallel_changes_are_all_kept() {
        const CHANGES: u8 = 50;
        let dir = TempDir::new();
        store(&dir).update(|_| with_volume(0)).expect("save");

        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..CHANGES {
                        store(&dir)
                            .update(|stored| {
                                with_volume(stored.expect("stored").audio.mic_volume + 1)
                            })
                            .expect("save");
                    }
                });
            }
        });

        let stored = store(&dir).load().expect("load");
        assert_eq!(stored.audio.mic_volume, 2 * CHANGES);
        let files = fs::read_dir(dir.path()).expect("read dir").count();
        assert_eq!(files, 2, "only the settings and the lock file remain");
    }

    #[test]
    fn two_replacements_in_one_second_keep_both_earlier_files() {
        let dir = TempDir::new();
        store(&dir).update(|_| with_volume(1)).expect("save");

        store(&dir).replace(&with_volume(2)).expect("replace");
        store(&dir).replace(&with_volume(3)).expect("replace");

        assert_eq!(copies(&dir, "backup").len(), 2);
    }

    #[test]
    fn exports_leave_the_password_out_unless_asked() {
        let dir = TempDir::new();
        store(&dir).update(|_| with_password()).expect("save");
        let shared = dir.path().join("shared.json");
        let complete = dir.path().join("complete.json");

        store(&dir).export(&shared, false).expect("export");
        store(&dir).export(&complete, true).expect("export");

        let read = |path: &Path| fs::read_to_string(path).expect("read");
        assert!(!read(&shared).contains("hunter2"));
        assert!(read(&complete).contains("hunter2"));
    }

    #[cfg(unix)]
    #[test]
    fn files_with_a_password_are_readable_by_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let exported = dir.path().join("exported.json");
        store(&dir).update(|_| with_password()).expect("save");
        fs::write(&exported, "an older file others can read").expect("write");
        store(&dir).export(&exported, true).expect("export");

        for path in [store(&dir).path(), exported] {
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
    }

    #[test]
    fn importing_an_own_export_keeps_the_password() {
        let dir = TempDir::new();
        let exported = dir.path().join("exported.json");
        store(&dir).update(|_| with_password()).expect("save");
        store(&dir).export(&exported, false).expect("export");

        let imported = store(&dir).import(&exported).expect("import");

        assert_eq!(imported.mqtt.password.as_deref(), Some("hunter2"));
        assert!(store(&dir).load().expect("load") == imported);
    }

    #[test]
    fn importing_an_own_export_keeps_a_login_inside_the_broker_address() {
        let dir = TempDir::new();
        let exported = dir.path().join("exported.json");
        let mut config = AppConfig::default();
        config.mqtt.url = "mqtt://mic:hunter2@home:1883".to_string();
        store(&dir).update(|_| config).expect("save");
        store(&dir).export(&exported, false).expect("export");

        let imported = store(&dir).import(&exported).expect("import");

        assert_eq!(imported.mqtt.url, "mqtt://mic:hunter2@home:1883");
    }

    #[test]
    fn an_export_never_replaces_the_settings_themselves() {
        let dir = TempDir::new();
        store(&dir).update(|_| with_password()).expect("save");
        let detour = dir.path().join("sub").join("..").join("config.json");
        fs::create_dir(dir.path().join("sub")).expect("create a folder");

        for destination in [store(&dir).path(), detour] {
            error_of(store(&dir).export(&destination, false));
        }

        assert!(store(&dir).load().expect("load") == with_password());
    }

    #[cfg(unix)]
    #[test]
    fn an_export_through_a_link_keeps_the_link() {
        let dir = TempDir::new();
        let (real, link) = (dir.path().join("real.json"), dir.path().join("link.json"));
        fs::write(&real, "older").expect("write");
        std::os::unix::fs::symlink(&real, &link).expect("link");

        store(&dir).export(&link, false).expect("export");

        assert!(fs::symlink_metadata(&link).expect("link").is_symlink());
        assert_ne!(fs::read_to_string(&real).expect("read"), "older");
    }

    #[test]
    fn a_password_is_not_carried_over_to_another_broker() {
        let dir = TempDir::new();
        let source = dir.path().join("source.json");
        store(&dir).update(|_| with_password()).expect("save");
        let mut other = with_password();
        other.mqtt.password = None;
        other.mqtt.url = "mqtt://elsewhere:1883".to_string();
        fs::write(&source, to_text(&other).expect("text")).expect("write");

        let imported = store(&dir).import(&source).expect("import");

        assert_eq!(imported.mqtt.password, None);
    }
}
