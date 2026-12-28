//! Tests of the app as a whole, without a window: an in-memory microphone, and channels in
//! place of the device watcher, the buttons, the lights and MQTT.

use eframe::egui;
use std::{
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

use super::{MicLiteApp, Surroundings, file_actions::FileAction, settings::SettingsFile};
use crate::{
    audio::fake::{self, FakeMic},
    config::{AppConfig, ConfigStore, MqttConfig},
    devices::{DeviceEvent, DeviceSnapshot, DeviceWatcher},
    lighting::{LightingCommand, LightingEvent, LightingWorker, MuteLight},
    model::{DeviceInfo, Effect, HidEvent, LightingDevice, Tab},
    mqtt::MqttCommand,
    test_support::TempDir,
    tray::TrayCommand,
};

const MIC: FakeMic = FakeMic {
    muted: false,
    volume: 70,
    monitoring: 30,
    headphone: 40,
    peak: 0.0,
    broken: false,
};
/// A peak well above what the noise of a quiet room reaches.
const SPEECH_PEAK: f32 = 0.5;
/// The noise of a quiet room. The same sound gives much smaller peaks on Windows, see
/// `vu_target_level`; there, this is an assumption that fits its scale.
#[cfg(windows)]
const QUIET_NOISE_PEAK: f32 = 0.0001;
/// The loudest peak measured in a quiet room.
#[cfg(target_os = "macos")]
const QUIET_NOISE_PEAK: f32 = 0.0024;

fn unplugged() -> DeviceSnapshot {
    DeviceSnapshot::default()
}

fn plugged_in_without_lights() -> DeviceSnapshot {
    DeviceSnapshot {
        capture: Some(DeviceInfo {
            id: "fake-endpoint".to_string(),
            name: "HyperX QuadCast S".to_string(),
            state: "active".to_string(),
            is_default: true,
        }),
        ..DeviceSnapshot::default()
    }
}

fn plugged_in() -> DeviceSnapshot {
    DeviceSnapshot {
        lighting: Some(LightingDevice {
            vendor_id: 0x0951,
            product_id: 0x171f,
            interface_number: 0,
            usage_page: 0xff90,
            usage: 0xff00,
            manufacturer: "Kingston".to_string(),
            product: "HyperX QuadCast S".to_string(),
        }),
        ..plugged_in_without_lights()
    }
}

struct Fixture {
    app: MicLiteApp,
    devices: Sender<DeviceEvent>,
    buttons: Sender<HidEvent>,
    mqtt: Sender<MqttCommand>,
    lights: Receiver<LightingCommand>,
    light_events: Sender<LightingEvent>,
    dir: TempDir,
}

impl Fixture {
    fn start(devices: DeviceSnapshot, config: &AppConfig) -> Self {
        let dir = TempDir::new();
        let store = ConfigStore::in_dir(dir.path().to_path_buf());
        store.replace(config).expect("write the settings");
        let (settings_file, settings_error) = SettingsFile::open(store);
        let (device_watcher, device_sender) = DeviceWatcher::detached();
        let (buttons, hid_events) = mpsc::channel();
        let (lighting_worker, lights, light_events) = LightingWorker::detached();
        let (mqtt, mqtt_commands) = mpsc::channel();
        let mut app = MicLiteApp::with(
            Surroundings {
                settings_file,
                settings_error,
                devices,
                device_watcher,
                hid_events,
                lighting_worker,
                mqtt: Ok(None),
                tray_handle: None,
                login_item: None,
                instance: None,
            },
            false,
        );
        app.mqtt_commands = Some(mqtt_commands);
        // The first tick tells the lights the mute state; tests look at what comes after it.
        app.tick_background();
        lights.try_iter().for_each(drop);
        Self {
            app,
            devices: device_sender,
            buttons,
            mqtt,
            lights,
            light_events,
            dir,
        }
    }

    fn with_mic() -> Self {
        fake::connect(Some(MIC));
        Self::start(plugged_in(), &AppConfig::default())
    }

    fn device_event(&mut self, event: DeviceEvent) {
        self.devices.send(event).expect("send a device event");
        self.app.tick_background();
    }

    /// Press the button on the microphone, which reports the state it changes to.
    fn tap(&mut self, live: bool) {
        self.buttons
            .send(HidEvent::Mute(live))
            .expect("send a button event");
        self.app.tick_background();
    }

    fn mqtt_command(&mut self, command: MqttCommand) {
        self.mqtt.send(command).expect("send an MQTT command");
        self.app.tick_background();
    }

    fn light_event(&mut self, event: LightingEvent) {
        self.light_events.send(event).expect("send a light event");
        self.app.tick_background();
    }

    /// Let the app take `readings` readings of a microphone that hears `peak`.
    fn hear(&mut self, peak: f32, readings: usize) {
        fake::connect(Some(FakeMic {
            peak,
            ..fake::connected()
        }));
        for _ in 0..readings {
            self.app.last_peak_update = ago(Duration::from_secs(1));
            self.app.refresh_input_peak();
        }
    }

    /// The regular check of the microphone, which is due every two seconds.
    fn check_status(&mut self) {
        self.app.last_status_update = ago(Duration::from_secs(3));
        self.app.tick_background();
    }

    /// The settings in the file, once everything that waits to be saved is.
    fn saved(&mut self) -> AppConfig {
        self.app.flush_settings();
        self.app
            .settings_file
            .store()
            .load()
            .expect("load the settings")
    }

    /// All text in the window.
    fn window_text(&mut self) -> String {
        let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(700.0, 598.0));
        let input = || egui::RawInput {
            screen_rect: Some(window),
            ..egui::RawInput::default()
        };
        let ctx = egui::Context::default();
        // A new window is laid out invisibly first, so the second frame counts.
        let _ = ctx.run_ui(input(), |ui| self.app.draw(ui));
        let output = ctx.run_ui(input(), |ui| self.app.draw(ui));
        output
            .shapes
            .iter()
            .flat_map(|clipped| texts(&clipped.shape))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// What the lights were told since the last call.
    fn told_lights(&self) -> Vec<String> {
        self.lights
            .try_iter()
            .map(|command| match command {
                LightingCommand::Show { run, .. } => format!("show {run}"),
                LightingCommand::Stop => "stop".to_string(),
                LightingCommand::ShowMute(None) => "leave to the effect".to_string(),
                LightingCommand::ShowMute(Some(MuteLight { muted: true, .. })) => {
                    "muted".to_string()
                }
                LightingCommand::ShowMute(Some(MuteLight { muted: false, .. })) => {
                    "live".to_string()
                }
                LightingCommand::Save => "save".to_string(),
            })
            .collect()
    }
}

fn texts(shape: &egui::Shape) -> Vec<String> {
    match shape {
        egui::Shape::Text(text) => vec![text.galley.text().to_string()],
        egui::Shape::Vec(shapes) => shapes.iter().flat_map(texts).collect(),
        _ => Vec::new(),
    }
}

fn ago(time: Duration) -> Instant {
    Instant::now()
        .checked_sub(time)
        .expect("the computer has run for longer than that")
}

fn with_startup_mute() -> AppConfig {
    let mut config = AppConfig::default();
    config.audio.mute_on_app_start = true;
    config
}

/// A tray icon can only be created on the main thread, where no test runs. Settings that are
/// applied while the app runs would create one.
fn without_tray() -> AppConfig {
    let mut config = AppConfig::default();
    config.ui.minimize_to_tray = false;
    config
}

fn with_mute_lights() -> AppConfig {
    let mut config = AppConfig::default();
    config.lighting.live_when_muted = true;
    config
}

// ---- Mute

#[test]
fn unmuting_in_the_app_after_a_tap_says_that_the_microphone_is_still_muted() {
    let mut fixture = Fixture::with_mic();
    fixture.tap(false);
    assert!(fake::connected().muted);

    fixture.app.toggle_mute();

    assert!(!fake::connected().muted);
    assert!(fixture.app.is_muted());
    assert!(fixture.app.tray_state().muted_on_device);
}

#[test]
fn the_app_can_mute_again_after_a_tap() {
    let mut fixture = Fixture::with_mic();
    fixture.tap(false);
    fixture.app.toggle_mute();

    fixture.app.toggle_mute();

    assert!(fake::connected().muted);
    assert!(!fixture.app.tray_state().muted_on_device);
}

#[test]
fn a_second_tap_unmutes_everything() {
    let mut fixture = Fixture::with_mic();
    fixture.tap(false);

    fixture.tap(true);

    assert!(!fake::connected().muted);
    assert!(!fixture.app.is_muted());
}

#[test]
fn speech_that_comes_through_ends_the_muted_display() {
    let mut fixture = Fixture::with_mic();
    fixture.tap(false);
    fixture.app.toggle_mute();

    fixture.hear(SPEECH_PEAK, 2);
    assert!(fixture.app.is_muted());
    fixture.hear(SPEECH_PEAK, 1);

    assert!(!fixture.app.is_muted());
}

#[test]
fn a_single_knock_or_quiet_noise_does_not_end_the_muted_display() {
    let mut fixture = Fixture::with_mic();
    fixture.tap(false);
    fixture.app.toggle_mute();

    fixture.hear(SPEECH_PEAK, 1);
    fixture.hear(0.0, 1);
    fixture.hear(SPEECH_PEAK, 2);
    fixture.hear(QUIET_NOISE_PEAK, 10);

    assert!(fixture.app.is_muted());
}

#[test]
fn the_mute_at_start_waits_for_the_microphone() {
    fake::connect(None);
    let mut fixture = Fixture::start(unplugged(), &with_startup_mute());

    fake::connect(Some(MIC));
    fixture.device_event(DeviceEvent::Connected(plugged_in()));

    assert!(fake::connected().muted);
}

#[test]
fn the_mute_at_start_is_tried_again_when_the_microphone_was_not_ready() {
    fake::connect(Some(FakeMic {
        broken: true,
        ..MIC
    }));
    let mut fixture = Fixture::start(plugged_in(), &with_startup_mute());

    fake::connect(Some(MIC));
    fixture.check_status();

    assert!(fake::connected().muted);
}

#[test]
fn the_mute_at_start_can_be_called_off_before_the_microphone_is_there() {
    fake::connect(None);
    let mut fixture = Fixture::start(unplugged(), &with_startup_mute());
    fixture.app.mute_on_app_start = false;

    fake::connect(Some(MIC));
    fixture.device_event(DeviceEvent::Connected(plugged_in()));
    fixture.check_status();

    assert!(!fake::connected().muted);
}

#[test]
fn the_mute_at_start_happens_only_once() {
    fake::connect(Some(MIC));
    let mut fixture = Fixture::start(plugged_in(), &with_startup_mute());
    fixture.app.toggle_mute();

    fixture.device_event(DeviceEvent::Disconnected(unplugged()));
    fixture.device_event(DeviceEvent::Connected(plugged_in()));
    fixture.check_status();

    assert!(!fake::connected().muted);
}

// ---- Levels

#[test]
fn levels_changed_outside_the_app_are_shown_and_published() {
    let mut fixture = Fixture::with_mic();

    fake::connect(Some(FakeMic {
        monitoring: 55,
        headphone: 65,
        ..MIC
    }));
    fixture.check_status();

    let state = fixture.app.mqtt_state();
    assert_eq!(state.mic_monitoring, Some(55));
    assert_eq!(state.headphone_volume, Some(65));
}

#[test]
fn levels_that_were_not_read_are_not_published() {
    fake::connect(None);
    let fixture = Fixture::start(unplugged(), &AppConfig::default());

    let state = fixture.app.mqtt_state();

    assert_eq!(state.mic_monitoring, None);
    assert_eq!(state.headphone_volume, None);
}

// ---- Lights

#[test]
fn lights_that_appear_after_the_microphone_get_their_effect() {
    fake::connect(Some(MIC));
    let mut fixture = Fixture::start(plugged_in_without_lights(), &AppConfig::default());
    fixture.app.lighting_stream_wanted = true;

    fixture.device_event(DeviceEvent::Changed(plugged_in()));

    assert!(fixture.told_lights().contains(&"show 1".to_string()));
}

#[test]
fn an_effect_that_failed_starts_again_when_the_lights_come_back() {
    let mut fixture = Fixture::with_mic();
    fixture.app.apply_lighting_to_microphone();
    fixture.light_event(LightingEvent::Failed(1, "in use".to_string()));
    fixture.device_event(DeviceEvent::Changed(plugged_in_without_lights()));
    fixture.told_lights();

    fixture.device_event(DeviceEvent::Changed(plugged_in()));

    assert!(fixture.told_lights().contains(&"show 2".to_string()));
}

#[test]
fn an_effect_that_runs_is_not_started_again_by_other_device_changes() {
    let mut fixture = Fixture::with_mic();
    fixture.app.apply_lighting_to_microphone();
    fixture.told_lights();

    fixture.device_event(DeviceEvent::Changed(plugged_in()));

    assert!(fixture.told_lights().is_empty());
}

#[test]
fn a_replug_stops_the_effect_and_starts_it_again() {
    let mut fixture = Fixture::with_mic();
    fixture.app.apply_lighting_to_microphone();
    fixture.told_lights();

    fixture.device_event(DeviceEvent::Disconnected(unplugged()));
    let on_disconnect = fixture.told_lights();
    fixture.device_event(DeviceEvent::Connected(plugged_in()));

    assert_eq!(on_disconnect, ["stop"]);
    assert!(fixture.told_lights().contains(&"show 2".to_string()));
}

#[test]
fn lights_turned_off_stay_off_after_a_replug() {
    let mut fixture = Fixture::with_mic();
    fixture.app.apply_lighting_to_microphone();
    fixture.app.stop_lighting_stream();
    fixture.told_lights();

    fixture.device_event(DeviceEvent::Disconnected(unplugged()));
    fixture.device_event(DeviceEvent::Connected(plugged_in()));

    let told = fixture.told_lights();
    assert!(!told.iter().any(|told| told.starts_with("show")));
}

#[test]
fn a_late_failure_of_a_replaced_effect_leaves_the_new_one_running() {
    let mut fixture = Fixture::with_mic();
    fixture.app.apply_lighting_to_microphone();
    fixture.app.apply_lighting_to_microphone();

    fixture.light_event(LightingEvent::Failed(1, "gone".to_string()));
    assert!(fixture.app.tray_state().lighting_on);
    fixture.light_event(LightingEvent::Failed(2, "gone".to_string()));

    assert!(!fixture.app.tray_state().lighting_on);
}

#[test]
fn muting_is_shown_without_ending_the_effect() {
    fake::connect(Some(MIC));
    let mut fixture = Fixture::start(plugged_in(), &with_mute_lights());
    fixture.app.apply_lighting_to_microphone();
    fixture.told_lights();

    fixture.app.toggle_mute();
    fixture.app.tick_background();
    fixture.app.tick_background();

    assert_eq!(fixture.told_lights(), ["muted"]);
    assert!(fixture.app.tray_state().lighting_on);
}

#[test]
fn lights_that_come_back_are_told_the_mute_state_again() {
    fake::connect(Some(MIC));
    let mut fixture = Fixture::start(plugged_in(), &with_mute_lights());
    fixture.device_event(DeviceEvent::Changed(plugged_in_without_lights()));
    assert!(fixture.told_lights().is_empty());

    fixture.device_event(DeviceEvent::Changed(plugged_in()));

    assert_eq!(fixture.told_lights(), ["live"]);
}

#[test]
fn repeated_saves_over_mqtt_reach_the_microphone_once() {
    let mut fixture = Fixture::with_mic();

    fixture.mqtt_command(MqttCommand::SaveLighting);
    fixture.mqtt_command(MqttCommand::SaveLighting);
    assert_eq!(fixture.told_lights(), ["save"]);

    fixture.app.last_mqtt_save = Some(ago(Duration::from_secs(11)));
    fixture.mqtt_command(MqttCommand::SaveLighting);
    assert_eq!(fixture.told_lights(), ["save"]);
}

#[test]
fn lights_stopped_over_mqtt_stay_off_after_a_replug() {
    let mut fixture = Fixture::with_mic();
    fixture.app.apply_lighting_to_microphone();
    fixture.mqtt_command(MqttCommand::StopLighting);
    fixture.told_lights();

    fixture.device_event(DeviceEvent::Disconnected(unplugged()));
    fixture.device_event(DeviceEvent::Connected(plugged_in()));

    let told = fixture.told_lights();
    assert!(!told.iter().any(|told| told.starts_with("show")));
}

// ---- Settings

/// Change the file the way a text editor does while the app runs, and let the app notice.
fn edit_file(fixture: &mut Fixture, change: impl FnOnce(&mut AppConfig)) {
    let store = fixture.app.settings_file.store();
    let mut config = store.load().expect("load the settings");
    change(&mut config);
    store.replace(&config).expect("write the settings");
    fixture.app.adopt_outside_settings();
}

#[test]
fn an_edit_of_the_file_leaves_levels_it_did_not_change() {
    fake::connect(Some(MIC));
    let mut fixture = Fixture::start(plugged_in(), &without_tray());
    fixture.saved();
    // The user turns all three down in the system's own settings.
    fake::connect(Some(FakeMic {
        volume: 11,
        monitoring: 12,
        headphone: 13,
        ..MIC
    }));
    fixture.check_status();

    edit_file(&mut fixture, |config| {
        config.lighting.brightness = 9;
        config.audio.headphone_volume = 50;
    });

    let mic = fake::connected();
    assert_eq!((mic.volume, mic.monitoring, mic.headphone), (11, 12, 50));
    assert_eq!(fixture.app.lighting.brightness, 9);
}

#[test]
fn an_import_sets_every_level_even_if_the_file_had_the_same() {
    fake::connect(Some(MIC));
    let mut fixture = Fixture::start(plugged_in(), &without_tray());
    let saved = fixture.saved().audio;
    let source = fixture.dir.path().join("import.json");
    fixture
        .app
        .settings_file
        .store()
        .export(&source, false)
        .expect("export");
    fake::connect(Some(FakeMic { volume: 11, ..MIC }));
    fixture.check_status();

    fixture
        .app
        .run_file_action(FileAction::ImportConfig, &source);

    assert_ne!(saved.mic_volume, 11);
    assert_eq!(fake::connected().volume, saved.mic_volume);
}

#[test]
fn imported_settings_are_used_and_survive_the_next_save() {
    let mut fixture = Fixture::with_mic();
    let mut imported = without_tray();
    imported.audio.mic_volume = 33;
    imported.lighting.brightness = 12;
    let dir = TempDir::new();
    let source = dir.path().join("import.json");
    let other = ConfigStore::in_dir(dir.path().to_path_buf());
    other.replace(&imported).expect("write the settings");
    other.export(&source, false).expect("export");

    fixture
        .app
        .run_file_action(FileAction::ImportConfig, &source);
    fixture
        .app
        .apply_tray_command(TrayCommand::SelectEffect(Effect::Pulse));

    assert_eq!(fake::connected().volume, 33);
    let saved = fixture.saved();
    assert_eq!(saved.audio.mic_volume, 33);
    assert_eq!(saved.lighting.brightness, 12);
    assert_eq!(saved.lighting.effect, "pulse");
}

#[test]
fn typed_mqtt_settings_are_not_saved_until_asked_and_do_not_block_others() {
    let mut fixture = Fixture::with_mic();
    let before = fixture.saved().mqtt;
    fixture.app.mqtt_draft = Some(MqttConfig {
        enabled: true,
        url: "not a broker".to_string(),
        ..before.clone()
    });

    fixture
        .app
        .apply_tray_command(TrayCommand::SelectEffect(Effect::Pulse));

    let saved = fixture.saved();
    assert_eq!(saved.lighting.effect, "pulse");
    assert!(saved.mqtt == before);
}

// ---- Window

#[test]
fn the_window_says_how_to_end_a_mute_made_on_the_microphone() {
    let mut fixture = Fixture::with_mic();
    fixture.tap(false);
    fixture.app.toggle_mute();
    fixture.app.tab = Tab::Audio;

    let text = fixture.window_text();

    assert!(text.contains("Tap its top to unmute it"), "{text}");
    assert!(text.contains("Mute microphone"), "{text}");
    assert!(!text.contains("Unmute microphone"), "{text}");
}

#[test]
fn levels_that_were_not_read_are_marked_as_saved_ones() {
    let mut fixture = Fixture::with_mic();
    fixture.app.tab = Tab::Audio;
    assert!(!fixture.window_text().contains("(saved)"));

    fake::connect(None);
    fixture.check_status();

    let text = fixture.window_text();
    assert!(text.contains("Monitoring (saved)"), "{text}");
    assert!(text.contains("Headphones (saved)"), "{text}");
}

#[test]
fn the_mqtt_settings_warn_about_an_unencrypted_password() {
    let mut fixture = Fixture::with_mic();
    let login = MqttConfig {
        url: "mqtt://broker".to_string(),
        username: Some("mic".to_string()),
        password: Some("secret".to_string()),
        ..MqttConfig::default()
    };

    fixture.app.mqtt_draft = Some(login.clone());
    let unencrypted = fixture.window_text();
    fixture.app.mqtt_draft = Some(MqttConfig {
        url: "mqtts://broker".to_string(),
        ..login
    });
    let encrypted = fixture.window_text();

    assert!(unencrypted.contains("sent unencrypted"), "{unencrypted}");
    assert!(!encrypted.contains("sent unencrypted"), "{encrypted}");
}

#[test]
fn the_lights_tab_and_messages_are_drawn() {
    let mut fixture = Fixture::with_mic();
    fixture.app.tab = Tab::Lights;
    fixture.app.apply_lighting_to_microphone();
    fixture.light_event(LightingEvent::Interrupted(1, "in use".to_string()));
    fixture.app.show_message("Settings exported.".to_string());

    let text = fixture.window_text();

    assert!(text.contains("trying again: in use"), "{text}");
    assert!(text.contains("Settings exported."), "{text}");
}
