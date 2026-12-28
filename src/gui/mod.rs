#[cfg(test)]
mod app_tests;
mod audio_panel;
mod device_events;
mod file_actions;
mod lighting_panel;
mod lighting_preview;
mod mic_stage;
mod mqtt_panel;
mod settings;
mod shell;
pub(crate) mod theme;

use eframe::egui;
use std::{
    sync::{Arc, atomic::AtomicU32, mpsc::Receiver},
    time::{Duration, Instant},
};

use self::{
    file_actions::{DiagnosticsResult, OpenDialog},
    settings::SettingsFile,
};
use crate::{
    audio::{AudioPeakMonitor, start_audio_peak_monitor_with},
    config::{ConfigError, ConfigStore, MqttConfig},
    devices::{DeviceSnapshot, DeviceWatcher},
    instance::Instance,
    lighting::{LightingState, LightingWorker, MuteLight, spawn_hid_event_listener},
    logging::log_event,
    model::{HidEvent, LightingDevice, MicStatus, PolarPattern, Tab},
    mqtt::{MqttBridge, MqttCommand, MqttRuntime, start_mqtt_runtime},
    tray::TrayHandle,
};

#[derive(Clone, Copy)]
enum NoticeSeverity {
    Good,
    Info,
    Warning,
    Error,
}

struct UiNotice {
    severity: NoticeSeverity,
    message: String,
}

pub(crate) struct MicLiteApp {
    tab: Tab,
    status: Option<MicStatus>,
    status_error: Option<String>,
    mic_volume: u8,
    mic_monitoring: u8,
    headphone_volume: u8,
    /// Whether the two levels above were read from the microphone; otherwise they are the
    /// saved ones.
    monitoring_known: bool,
    headphone_known: bool,
    mute_on_app_start: bool,
    /// The mute at the start of the app is still to be done, as when it started without the
    /// microphone.
    startup_mute_pending: bool,
    /// Muted with the button on the microphone. The system's own mute is in `status`.
    hid_muted: bool,
    /// Readings in a row that carried speech although the microphone should be muted.
    unexpected_sound: u8,
    input_peak: f32,
    input_monitor: Option<AudioPeakMonitor>,
    /// Shared with the capture stream and with any running VU Meter lighting stream. Held
    /// separately from `input_monitor` so the monitor can be rebuilt on a replug without
    /// orphaning a lighting stream that already holds a clone.
    input_peak_bits: Arc<AtomicU32>,
    /// When the capture stream was last opened, so a failed attempt is retried rather than
    /// leaving the meter dead for the rest of the session.
    last_input_monitor_attempt: Instant,
    /// Reason the last attempt failed, kept only to avoid logging the same line on every retry.
    input_monitor_error: Option<String>,
    last_peak_update: Instant,
    last_status_update: Instant,
    polar_pattern: PolarPattern,
    hid_events: Receiver<HidEvent>,
    lighting: LightingState,
    lighting_device: Option<LightingDevice>,
    lighting_worker: LightingWorker,
    /// The run of the effect that is shown now, `None` while the lights are off.
    lighting_run: Option<u64>,
    /// The mute state the lights were last told about.
    mute_light: Option<MuteLight>,
    /// Whether the user wants a lighting stream running. Survives a disconnect so the
    /// effect resumes by itself once the mic is plugged back in.
    lighting_stream_wanted: bool,
    lighting_notice: Option<UiNotice>,
    /// Animates the drawn microphone with the selected lighting settings.
    lighting_preview: lighting_preview::LightingPreview,
    mqtt_bridge: Option<MqttBridge>,
    mqtt_commands: Option<Receiver<MqttCommand>>,
    /// Why the MQTT settings the app started with cannot work.
    mqtt_start_error: Option<String>,
    mqtt_config: MqttConfig,
    /// What the open MQTT settings window shows. It becomes `mqtt_config` when it is saved.
    mqtt_draft: Option<MqttConfig>,
    mqtt_settings_message: Option<UiNotice>,
    mqtt_password_visible: bool,
    last_mqtt_publish: Instant,
    last_mqtt_save: Option<Instant>,
    lighting_autostart_applied: bool,
    minimize_to_tray: bool,
    hidden_to_tray: bool,
    force_exit: bool,
    tray_handle: Option<TrayHandle>,
    start_minimized: bool,
    start_minimized_applied: bool,
    window_x: Option<f32>,
    window_y: Option<f32>,
    last_window_position_save: Instant,
    device_notices: Vec<UiNotice>,
    device_notices_key: u64,
    /// Background USB hotplug watcher; the single source of truth for device presence.
    device_watcher: DeviceWatcher,
    devices: DeviceSnapshot,
    /// Bumped each time a new snapshot is applied, so the notice cache can invalidate
    /// without hashing the whole snapshot.
    device_generation: u64,
    /// The command the login item runs, `None` when there is none. The OS entry is the only
    /// record of the choice, so this is read from it rather than from the config.
    login_item: Option<String>,
    /// Why the last change to the login item failed, shown under its checkbox.
    login_item_error: Option<String>,
    settings_file: SettingsFile,
    file_dialog: Option<OpenDialog>,
    diagnostics_export: Option<Receiver<DiagnosticsResult>>,
    /// Shown in a window until the user confirms it.
    message: Option<UiNotice>,
    /// Makes this the only running copy. `None` if that could not be established.
    instance: Option<Instance>,
}

/// Everything the app talks to outside its own window. Tests put stand-ins here.
struct Surroundings {
    settings_file: SettingsFile,
    settings_error: Option<ConfigError>,
    devices: DeviceSnapshot,
    device_watcher: DeviceWatcher,
    hid_events: Receiver<HidEvent>,
    lighting_worker: LightingWorker,
    mqtt: Result<Option<MqttRuntime>, String>,
    tray_handle: Option<TrayHandle>,
    login_item: Option<String>,
    instance: Option<Instance>,
}

impl Surroundings {
    fn connect(instance: Option<Instance>) -> Self {
        let (settings_file, settings_error) = SettingsFile::open(ConfigStore::current_user());
        let config = settings_file.known();
        // Probe once synchronously so the first frame reflects real hardware. The watcher
        // takes over from there and reports what changes.
        let devices = outside_event_loop(crate::devices::probe);
        Self {
            mqtt: start_mqtt_runtime(&config.mqtt),
            tray_handle: (config.ui.minimize_to_tray || crate::tray::ALWAYS_SHOWN)
                .then(TrayHandle::start),
            settings_file,
            settings_error,
            device_watcher: DeviceWatcher::start(devices.clone()),
            devices,
            hid_events: spawn_hid_event_listener(),
            lighting_worker: LightingWorker::start(),
            login_item: read_login_item(),
            instance,
        }
    }
}

impl MicLiteApp {
    pub(crate) fn new(start_minimized: bool, instance: Option<Instance>) -> Self {
        Self::with(Surroundings::connect(instance), start_minimized)
    }

    fn with(surroundings: Surroundings, start_minimized: bool) -> Self {
        let Surroundings {
            settings_file,
            settings_error,
            devices,
            device_watcher,
            hid_events,
            lighting_worker,
            mqtt,
            tray_handle,
            login_item,
            instance,
        } = surroundings;
        let config = settings_file.known().clone();
        let (mqtt_runtime, mqtt_start_error) = match mqtt {
            Ok(runtime) => (runtime, None),
            Err(error) => (None, Some(error)),
        };
        let (mqtt_bridge, mqtt_commands) = mqtt_runtime
            .map(|runtime| (runtime.bridge, runtime.commands))
            .unzip();
        let input_peak_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let mut app = Self {
            tab: Tab::from_config(&config.ui.selected_tab),
            status: None,
            status_error: None,
            mic_volume: config.audio.mic_volume,
            mic_monitoring: config.audio.mic_monitoring,
            headphone_volume: config.audio.headphone_volume,
            monitoring_known: false,
            headphone_known: false,
            mute_on_app_start: config.audio.mute_on_app_start,
            startup_mute_pending: config.audio.mute_on_app_start,
            hid_muted: false,
            unexpected_sound: 0,
            input_peak: 0.0,
            input_monitor: match start_audio_peak_monitor_with(input_peak_bits.clone()) {
                Ok(monitor) => {
                    log_event("info", "gui.audio.capture.start", &[]);
                    Some(monitor)
                }
                Err(error) => {
                    log_event("warn", "gui.audio.capture.error", &[("message", error)]);
                    None
                }
            },
            input_peak_bits,
            last_input_monitor_attempt: Instant::now(),
            input_monitor_error: None,
            last_peak_update: Instant::now(),
            last_status_update: Instant::now(),
            polar_pattern: PolarPattern::from_config(&config.ui.last_polar_pattern),
            hid_events,
            lighting: LightingState::from_config(&config.lighting),
            lighting_device: devices.lighting.clone(),
            lighting_worker,
            lighting_run: None,
            mute_light: None,
            lighting_stream_wanted: false,
            lighting_notice: None,
            lighting_preview: lighting_preview::LightingPreview::new(),
            mqtt_bridge,
            mqtt_commands,
            mqtt_start_error,
            mqtt_config: config.mqtt.clone(),
            mqtt_draft: None,
            mqtt_settings_message: None,
            mqtt_password_visible: false,
            last_mqtt_publish: Instant::now(),
            last_mqtt_save: None,
            lighting_autostart_applied: false,
            minimize_to_tray: config.ui.minimize_to_tray,
            hidden_to_tray: false,
            force_exit: false,
            tray_handle,
            start_minimized,
            start_minimized_applied: false,
            window_x: config.ui.window_x,
            window_y: config.ui.window_y,
            last_window_position_save: Instant::now(),
            device_notices: Vec::new(),
            device_notices_key: 0,
            device_watcher,
            devices,
            device_generation: 0,
            login_item,
            login_item_error: None,
            settings_file,
            file_dialog: None,
            diagnostics_export: None,
            message: None,
            instance,
        };
        if let Some(error) = settings_error {
            log_event(
                "error",
                "config.load.error",
                &[("message", error.to_string())],
            );
            app.show_error(format!(
                "Your settings could not be read, so the app uses the defaults: {error}. \
                 Your file is kept as config.invalid.<time>.json when settings are saved."
            ));
        }
        app.refresh_status();
        app.apply_startup_mute();
        app
    }

    /// Muted in the system, which the app can undo.
    fn system_muted(&self) -> bool {
        self.status.as_ref().is_some_and(|status| status.muted)
    }

    /// Muted with the button on the microphone alone, which only that button can undo.
    fn muted_on_device(&self) -> bool {
        self.hid_muted && !self.system_muted()
    }

    fn is_muted(&self) -> bool {
        self.system_muted() || self.hid_muted
    }
}

/// Run `work`, which enumerates HID devices, without letting it re-enter the event loop.
///
/// hidapi on macOS spins the calling thread's run loop while it enumerates. On the GUI
/// thread that dispatches winit's queued events from inside the one being handled, and
/// winit aborts the process. A helper thread has a run loop of its own; the caller still
/// waits for the result. On Windows the work stays on the GUI thread, whose COM apartment
/// the audio queries need.
fn outside_event_loop<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    #[cfg(target_os = "macos")]
    return std::thread::scope(|scope| {
        scope
            .spawn(work)
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    });
    #[cfg(not(target_os = "macos"))]
    work()
}

/// The installed login item's command; an unreadable one is logged and shown as off.
fn read_login_item() -> Option<String> {
    crate::startup::login_item_command().unwrap_or_else(|error| {
        log_event("warn", "startup.gui.status.error", &[("message", error)]);
        None
    })
}

fn notice_color(severity: NoticeSeverity) -> egui::Color32 {
    match severity {
        NoticeSeverity::Good => theme::GOOD,
        NoticeSeverity::Info => theme::INFO,
        NoticeSeverity::Warning => theme::WARNING,
        NoticeSeverity::Error => theme::ERROR,
    }
}

impl eframe::App for MicLiteApp {
    /// Everything that has to keep running while the window is hidden in the tray.
    ///
    /// eframe only calls `ui` while the window is visible, but calls this before every frame
    /// and also while hidden, as long as a repaint is pending. The repaint requested at the
    /// end is what keeps the tray, the mic buttons, MQTT and hotplug serviced in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let asked_by_another_start = self
            .instance
            .as_ref()
            .is_some_and(Instance::take_show_request);
        if crate::tray::show_requested() || asked_by_another_start {
            self.restore_from_tray(ctx);
        }
        if crate::tray::exit_requested() {
            self.force_exit = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            log_event("info", "tray.exit.request", &[]);
        }
        while let Some(command) = crate::tray::take_command() {
            self.apply_tray_command(command);
        }
        if ctx.input(|input| input.viewport().close_requested())
            && self.minimize_to_tray
            && !self.force_exit
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
            log_event("info", "gui.close_to_tray", &[]);
        }
        if self.minimize_to_tray
            && !self.hidden_to_tray
            && self.tray_icon_reachable()
            && ctx.input(|input| input.viewport().minimized == Some(true))
        {
            self.hide_to_tray(ctx);
            log_event("info", "gui.minimize_to_tray", &[]);
        }
        if !self.lighting_autostart_applied {
            self.lighting_autostart_applied = true;
            if self.lighting_device.is_some() {
                self.apply_lighting_to_microphone();
                log_event("info", "lighting.apply.autostart", &[]);
            } else {
                // Record the intent anyway: if the GUI started before the mic was plugged
                // in, the effect should begin as soon as it appears.
                self.lighting_stream_wanted = true;
                log_event("info", "lighting.apply.autostart.deferred", &[]);
            }
        }
        if self.start_minimized && !self.start_minimized_applied {
            if self.minimize_to_tray {
                self.hide_to_tray(ctx);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            self.start_minimized_applied = true;
            log_event("info", "gui.start_minimized", &[]);
        }
        self.tick_background();
        if self.hidden_to_tray && !self.tray_icon_reachable() {
            log_event("warn", "tray.icon.missing.show_window", &[]);
            self.restore_from_tray(ctx);
        }
        let tray_state = self.tray_state();
        if let Some(tray) = self.tray_handle.as_mut() {
            tray.update(&tray_state);
        }
        self.remember_window_position(ctx);
        // Tick slower while hidden in the tray: only tray/MQTT/HID plumbing needs
        // servicing there, and 4 Hz keeps those responsive at a fraction of the CPU.
        let repaint_delay = if self.hidden_to_tray {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(50)
        };
        ctx.request_repaint_after(repaint_delay);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_settings();
        // Takes the icon out of the notification area, where it would otherwise stay until
        // the pointer moves over it.
        self.tray_handle = None;
    }
}

impl MicLiteApp {
    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, theme::BACKGROUND);
        egui::Frame::new()
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                self.ui_top_bar(ui);
                ui.add_space(12.0);
                self.ui_dashboard(ui);
            });
        self.ui_mqtt_settings_window(&ctx);
        self.ui_message_window(&ctx);
    }
}
