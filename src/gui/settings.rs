//! Keeps the running settings and the settings file in step.
//!
//! The file can change while the app runs: `config import`, `service restore` and a text
//! editor all write it. The app picks such changes up instead of writing over them.

use std::{
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use super::MicLiteApp;
use crate::{
    config::{AppConfig, AudioConfig, ConfigError, ConfigStore, UiConfig},
    constants::CONFIG_SCHEMA_VERSION,
    lighting::LightingState,
    logging::log_event,
};

/// Changes are saved once nothing has changed for this long, so dragging a slider writes the
/// file once.
const SAVE_DELAY: Duration = Duration::from_millis(500);
/// Changes that never pause, such as those of an automation, are still saved this often.
const LONGEST_SAVE_DELAY: Duration = Duration::from_secs(5);
/// How often the file is checked for changes made outside the app.
const FILE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// When the unsaved changes were made.
struct UnsavedChanges {
    first: Instant,
    last: Instant,
}

/// How long a failed save waits before the next attempt, as each one can block for a moment
/// and shows an error.
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Settings somebody else put into the file, and those it had before.
pub(super) struct OutsideChange {
    before: AppConfig,
    now: AppConfig,
}

/// The settings file as this app last saw it.
pub(super) struct SettingsFile {
    store: ConfigStore,
    known: AppConfig,
    modified: Option<SystemTime>,
    last_check: Instant,
    unsaved: Option<UnsavedChanges>,
    /// Set after a failed save.
    retry_at: Option<Instant>,
}

impl SettingsFile {
    /// Load the settings. When they cannot be used this gives the defaults and the reason;
    /// the file itself is kept, see [`ConfigStore::update`].
    pub(super) fn open(store: ConfigStore) -> (Self, Option<ConfigError>) {
        // Taken first: a change between these two steps is then noticed later.
        let modified = store.modified();
        let (known, error) = match store.load_or_create() {
            Ok(config) => (config, None),
            Err(error) => (AppConfig::default(), Some(error)),
        };
        let file = Self {
            store,
            known,
            modified,
            last_check: Instant::now(),
            unsaved: None,
            retry_at: None,
        };
        (file, error)
    }

    pub(super) fn known(&self) -> &AppConfig {
        &self.known
    }

    pub(super) fn store(&self) -> &ConfigStore {
        &self.store
    }

    fn request_save(&mut self, now: Instant) {
        self.unsaved = Some(match self.unsaved.take() {
            Some(changes) => UnsavedChanges {
                last: now,
                ..changes
            },
            None => UnsavedChanges {
                first: now,
                last: now,
            },
        });
    }

    fn save_is_due(&self, now: Instant) -> bool {
        if self.retry_at.is_some_and(|retry_at| now < retry_at) {
            return false;
        }
        self.unsaved.as_ref().is_some_and(|changes| {
            now.duration_since(changes.last) >= SAVE_DELAY
                || now.duration_since(changes.first) >= LONGEST_SAVE_DELAY
        })
    }

    /// Save the running settings. If somebody else changed the file since it was last read,
    /// their settings stay and are returned for the app to take over. Changes that could not
    /// be saved stay unsaved.
    fn save(&mut self, running: AppConfig) -> Result<Option<OutsideChange>, ConfigError> {
        self.retry_at = Some(Instant::now() + SAVE_RETRY_DELAY);
        let known = &self.known;
        let mut changed_outside = false;
        let written = self.store.update(|stored| match stored {
            Some(stored) if !same_app_settings(&stored, known) => {
                changed_outside = true;
                stored
            }
            stored => with_command_line_settings(running, stored.as_ref().unwrap_or(known)),
        })?;
        self.unsaved = None;
        self.retry_at = None;
        self.modified = self.store.modified();
        let before = std::mem::replace(&mut self.known, written.clone());
        Ok(changed_outside.then_some(OutsideChange {
            before,
            now: written,
        }))
    }

    /// The settings somebody else put into the file since it was last read, if any.
    fn changed_outside(&mut self) -> Option<Result<OutsideChange, ConfigError>> {
        let modified = self.store.modified();
        if modified == self.modified {
            return None;
        }
        self.modified = modified;
        // A deleted file holds no settings to take over; the next save writes it again.
        modified?;
        let stored = match self.store.load() {
            Ok(stored) => stored,
            Err(error) => return Some(Err(error)),
        };
        let changed = !same_app_settings(&stored, &self.known);
        let before = std::mem::replace(&mut self.known, stored.clone());
        if changed {
            self.unsaved = None;
        }
        changed.then_some(Ok(OutsideChange {
            before,
            now: stored,
        }))
    }

    /// Replace the settings with those in `source` and return them.
    pub(super) fn import(&mut self, source: &Path) -> Result<AppConfig, ConfigError> {
        let imported = self.store.import(source)?;
        self.unsaved = None;
        self.modified = self.store.modified();
        self.known = imported.clone();
        Ok(imported)
    }
}

/// `config` with the sections only the command line changes, taken from `source`.
fn with_command_line_settings(config: AppConfig, source: &AppConfig) -> AppConfig {
    AppConfig {
        service: source.service.clone(),
        device: source.device.clone(),
        ..config
    }
}

/// Whether two configs agree on everything the window can change.
fn same_app_settings(one: &AppConfig, other: &AppConfig) -> bool {
    with_command_line_settings(one.clone(), other) == *other
}

impl MicLiteApp {
    /// Note that the settings changed. They are saved once the changes pause.
    pub(super) fn save_config_snapshot(&mut self) {
        self.settings_file.request_save(Instant::now());
    }

    /// Take over outside changes and save pending ones. Runs every tick.
    pub(super) fn sync_settings_file(&mut self) {
        if self.settings_file.last_check.elapsed() >= FILE_CHECK_INTERVAL {
            self.settings_file.last_check = Instant::now();
            self.adopt_outside_settings();
        }
        if self.settings_file.save_is_due(Instant::now()) {
            self.save_settings_or_report();
        }
    }

    /// Save changes that are still waiting, before the app exits or the file is read.
    pub(super) fn flush_settings(&mut self) {
        if self.settings_file.unsaved.is_some() {
            self.save_settings_or_report();
        }
    }

    fn save_settings_or_report(&mut self) {
        if let Err(message) = self.save_settings_now() {
            log_event(
                "error",
                "config.save.error",
                &[("message", message.clone())],
            );
            self.show_error(format!("Your settings could not be saved: {message}"));
        }
    }

    pub(super) fn save_settings_now(&mut self) -> Result<(), String> {
        let running = self.running_settings();
        let outside = self
            .settings_file
            .save(running)
            .map_err(|error| error.to_string())?;
        if let Some(change) = outside {
            self.apply_settings(&change.now, Some(&change.before));
        }
        Ok(())
    }

    /// Use the file's settings if somebody else changed it. A change made in the window
    /// within the last moments is given up for them.
    pub(super) fn adopt_outside_settings(&mut self) {
        match self.settings_file.changed_outside() {
            None => {}
            Some(Ok(change)) => {
                log_event("info", "config.reload", &[]);
                self.apply_settings(&change.now, Some(&change.before));
            }
            Some(Err(error)) => {
                log_event(
                    "error",
                    "config.reload.error",
                    &[("message", error.to_string())],
                );
                self.show_error(format!(
                    "The changed settings file is not used: {error}. The app keeps its settings; \
                     when it saves them, your file is kept as config.invalid.<time>.json."
                ));
            }
        }
    }

    /// Make the running app follow `config`. Window position and polar pattern stay: they
    /// describe this window and the knob on the microphone.
    ///
    /// With `before`, the settings the file had until now, a level that is the same in both
    /// stays as it is on the microphone, where the system's own settings may have changed it.
    pub(super) fn apply_settings(&mut self, config: &AppConfig, before: Option<&AppConfig>) {
        let is_new = |level: fn(&AudioConfig) -> u8| {
            before.is_none_or(|before| level(&before.audio) != level(&config.audio))
        };
        self.mute_on_app_start = config.audio.mute_on_app_start;
        self.minimize_to_tray = config.ui.minimize_to_tray;
        if self.minimize_to_tray {
            self.ensure_tray_started();
        }
        self.mqtt_config = config.mqtt.clone();
        if is_new(|audio| audio.mic_volume) && self.mic_volume != config.audio.mic_volume {
            self.mic_volume = config.audio.mic_volume;
            self.set_volume();
        }
        if is_new(|audio| audio.mic_monitoring)
            && self.mic_monitoring != config.audio.mic_monitoring
        {
            self.mic_monitoring = config.audio.mic_monitoring;
            self.set_mic_monitoring();
        }
        if is_new(|audio| audio.headphone_volume)
            && self.headphone_volume != config.audio.headphone_volume
        {
            self.headphone_volume = config.audio.headphone_volume;
            self.set_headphone_volume();
        }
        if self.lighting.to_config() != config.lighting {
            self.lighting = LightingState::from_config(&config.lighting);
            if self.lighting_run.is_some() {
                self.apply_lighting_to_microphone();
            }
        }
    }

    fn running_settings(&self) -> AppConfig {
        let known = self.settings_file.known();
        AppConfig {
            schema_version: CONFIG_SCHEMA_VERSION,
            audio: AudioConfig {
                mic_volume: self.mic_volume,
                mic_monitoring: self.mic_monitoring,
                headphone_volume: self.headphone_volume,
                mute_on_app_start: self.mute_on_app_start,
            },
            lighting: self.lighting.to_config(),
            ui: UiConfig {
                selected_tab: self.tab.as_config().to_string(),
                // Without effect, as the window has one fixed size. Kept so that the file's
                // format stays the same.
                window_width: 1120.0,
                window_height: 760.0,
                window_x: self.window_x,
                window_y: self.window_y,
                minimize_to_tray: self.minimize_to_tray,
                last_polar_pattern: self.polar_pattern.as_config().to_string(),
            },
            service: known.service.clone(),
            device: known.device.clone(),
            mqtt: self.mqtt_config.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::fs;

    fn store(dir: &TempDir) -> ConfigStore {
        ConfigStore::in_dir(dir.path().to_path_buf())
    }

    fn opened(dir: &TempDir) -> SettingsFile {
        let (file, error) = SettingsFile::open(store(dir));
        assert!(error.is_none(), "a new folder loads");
        file
    }

    fn with_volume(mic_volume: u8) -> AppConfig {
        let mut config = AppConfig::default();
        config.audio.mic_volume = mic_volume;
        config
    }

    /// Change the file the way `config import` does while the app runs.
    fn import_elsewhere(dir: &TempDir, config: &AppConfig) {
        store(dir).replace(config).expect("replace");
        // Two writes within one clock tick would carry the same time.
        let file = fs::File::options()
            .write(true)
            .open(store(dir).path())
            .expect("open");
        file.set_modified(SystemTime::now() + Duration::from_secs(1))
            .expect("set time");
    }

    #[test]
    fn a_config_imported_elsewhere_survives_the_next_save() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        import_elsewhere(&dir, &with_volume(12));

        let outside = file.save(with_volume(80)).expect("save");

        assert!(
            outside.is_some_and(|change| change.now == with_volume(12)),
            "the app takes it over"
        );
        assert!(store(&dir).load().expect("load") == with_volume(12));
    }

    #[test]
    fn a_config_imported_elsewhere_is_noticed_once() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        import_elsewhere(&dir, &with_volume(12));

        let first = file.changed_outside().and_then(Result::ok);

        assert!(first.is_some_and(|change| change.now == with_volume(12)));
        assert!(file.changed_outside().is_none());
    }

    #[test]
    fn the_app_does_not_mistake_its_own_saves_for_outside_changes() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        for x in [100.333_336_f32, 0.1, -1_234.567_9] {
            let mut config = with_volume(40);
            config.ui.window_x = Some(x);

            let outside = file.save(config).expect("save");

            assert!(outside.is_none(), "saving {x}");
        }
        assert!(file.changed_outside().is_none());
    }

    #[test]
    fn a_service_setting_from_the_command_line_is_kept_and_not_an_outside_change() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        let mut config = AppConfig::default();
        config.service.restore_on_startup = true;
        import_elsewhere(&dir, &config);

        let outside = file.save(with_volume(80)).expect("save");

        assert!(outside.is_none());
        let stored = store(&dir).load().expect("load");
        assert!(stored.service.restore_on_startup);
        assert_eq!(stored.audio.mic_volume, 80);
    }

    #[test]
    fn settings_that_cannot_be_read_give_the_defaults_and_a_reason() {
        let dir = TempDir::new();
        fs::write(store(&dir).path(), "{ broken").expect("write");

        let (mut file, error) = SettingsFile::open(store(&dir));

        assert!(error.is_some());
        assert!(*file.known() == AppConfig::default());
        let running = with_volume(66);
        assert!(file.save(running).expect("save").is_none());
        assert_eq!(store(&dir).load().expect("load").audio.mic_volume, 66);
    }

    #[test]
    fn a_half_finished_edit_does_not_reset_the_running_settings() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        file.save(with_volume(66)).expect("save");
        fs::write(store(&dir).path(), "{ half").expect("write");

        assert!(file.changed_outside().is_some_and(|change| change.is_err()));
        assert!(file.save(with_volume(67)).expect("save").is_none());

        assert_eq!(store(&dir).load().expect("load").audio.mic_volume, 67);
    }

    #[cfg(unix)]
    #[test]
    fn changes_that_could_not_be_saved_are_tried_again_later() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let set_mode = |mode| {
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).expect("set mode");
        };
        let mut file = opened(&dir);
        let start = Instant::now();
        file.request_save(start);
        set_mode(0o500);

        let failed = file.save(with_volume(80)).is_err();
        set_mode(0o700);

        assert!(failed, "the folder cannot be written to");
        assert!(!file.save_is_due(start + Duration::from_secs(10)));
        assert!(file.save_is_due(start + SAVE_RETRY_DELAY * 2));
        file.save(with_volume(80)).expect("save");
        assert!(!file.save_is_due(start + SAVE_RETRY_DELAY * 2));
        assert_eq!(store(&dir).load().expect("load").audio.mic_volume, 80);
    }

    #[test]
    fn dragging_a_slider_saves_once() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        let start = Instant::now();
        let mut saves = 0;
        // 100 changes, one per 20 ms, then two quiet seconds.
        for step in 0..200 {
            let now = start + Duration::from_millis(20 * step);
            if step < 100 {
                file.request_save(now);
            }
            if file.save_is_due(now) {
                file.save(with_volume(50)).expect("save");
                saves += 1;
            }
        }

        assert_eq!(saves, 1);
    }

    #[test]
    fn changes_that_never_pause_are_still_saved() {
        let dir = TempDir::new();
        let mut file = opened(&dir);
        let start = Instant::now();

        let due = (0..60).any(|step| {
            let now = start + Duration::from_millis(100 * step);
            file.request_save(now);
            file.save_is_due(now)
        });

        assert!(due);
    }

    #[test]
    fn lighting_settings_survive_being_applied() {
        let mut config = AppConfig::default().lighting;
        config.effect = "pulse".to_string();
        config.target = "top".to_string();
        config.split_layers = true;
        config.colors = vec!["#010203".to_string(), "#ff00ff".to_string()];
        config.selected_color = 1;
        config.speed = 3;

        assert!(LightingState::from_config(&config).to_config() == config);
    }
}
