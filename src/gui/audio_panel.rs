use eframe::egui;
use std::time::{Duration, Instant};

use crate::{
    audio::{
        AudioClassControl, audio_control_volume, input_peak_value, mic_status,
        set_audio_control_volume, set_mic_mute, set_mic_volume_percent,
    },
    gui_widgets::{level_meter, secondary_button, value_row, value_slider},
    lighting::vu_target_level,
    logging::log_event,
};

use super::{MicLiteApp, theme};

/// Meter level that only speech reaches, not the noise of a quiet room.
const SPEECH_LEVEL: f32 = 0.5;
/// Readings in a row at that level, 80 ms apart, that count as sound coming through.
const SOUND_READINGS: u8 = 3;

/// The saved level says nothing about the microphone, so it is marked as such.
fn level_label(name: &str, known: bool) -> String {
    if known {
        name.to_string()
    } else {
        format!("{name} (saved)")
    }
}

impl MicLiteApp {
    pub(super) fn refresh_input_peak(&mut self) {
        if self.last_peak_update.elapsed() < Duration::from_millis(80) {
            return;
        }
        self.last_peak_update = Instant::now();
        // A failed stream keeps reporting its last sample, so fall through to the endpoint
        // meter rather than showing a frozen level until the retry reopens the stream.
        match self
            .input_monitor
            .as_ref()
            .filter(|_| self.input_monitor_alive())
        {
            Some(monitor) => self.input_peak = monitor.peak().clamp(0.0, 1.0),
            None => {
                if let Ok(peak) = input_peak_value() {
                    self.input_peak = peak.clamp(0.0, 1.0);
                }
            }
        }
        self.notice_sound_while_muted();
    }

    /// Stop showing "Muted" when speech comes through all the same.
    ///
    /// The button on the microphone only reports being pressed. Whether unmuting in the
    /// system also ends its mute is up to the firmware, and showing "Muted" while others
    /// can hear the user would be the worse mistake.
    fn notice_sound_while_muted(&mut self) {
        let hears_speech =
            self.muted_on_device() && vu_target_level(self.input_peak) >= SPEECH_LEVEL;
        if !hears_speech {
            self.unexpected_sound = 0;
            return;
        }
        self.unexpected_sound += 1;
        if self.unexpected_sound >= SOUND_READINGS {
            self.unexpected_sound = 0;
            self.hid_muted = false;
            log_event("warn", "gui.hid.mute.sound_heard", &[]);
        }
    }

    pub(super) fn refresh_status(&mut self) {
        match mic_status() {
            Ok(status) => {
                self.mic_volume = status.volume;
                self.status = Some(status);
                self.status_error = None;
                self.refresh_output_levels();
            }
            Err(error) => {
                self.monitoring_known = false;
                self.headphone_known = false;
                // Clear the old status rather than keeping it alongside the error. A stale
                // `Some` outranks the error in every consumer (notices, the stage header,
                // MQTT availability), which is how an unplugged mic used to keep being
                // reported as present.
                self.status = None;
                self.status_error = Some(error.to_string());
            }
        }
    }

    /// Read the levels that can also be changed outside the app.
    fn refresh_output_levels(&mut self) {
        let read = |control, known: bool| {
            audio_control_volume(control)
                .inspect_err(|error| {
                    // Once per loss: this runs every two seconds.
                    if known {
                        log_event(
                            "warn",
                            "audio.level.read.error",
                            &[("message", error.to_string())],
                        );
                    }
                })
                .ok()
        };
        let monitoring = read(AudioClassControl::Monitoring, self.monitoring_known);
        let headphone = read(AudioClassControl::Headphone, self.headphone_known);
        self.monitoring_known = monitoring.is_some();
        self.headphone_known = headphone.is_some();
        self.mic_monitoring = monitoring.unwrap_or(self.mic_monitoring);
        self.headphone_volume = headphone.unwrap_or(self.headphone_volume);
    }

    /// Mute for "Mute microphone when app starts", as soon as there is a microphone.
    pub(super) fn apply_startup_mute(&mut self) {
        if self.startup_mute_pending && self.mute_on_app_start && self.devices.connected() {
            self.set_mute(true);
        }
    }

    pub(super) fn refresh_status_periodic(&mut self) {
        if self.last_status_update.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_status_update = Instant::now();
        self.refresh_status();
        self.apply_startup_mute();
    }

    pub(super) fn set_mute(&mut self, muted: bool) {
        match set_mic_mute(muted) {
            Ok(()) => {
                // Whoever set the mute, the one from the start must not override it later.
                self.startup_mute_pending = false;
                self.refresh_status();
            }
            Err(error) => self.status_error = Some(error.to_string()),
        }
    }

    /// Switch the system's mute, the one the app can change. A mute made with the button on
    /// the microphone stays until that button is pressed.
    pub(super) fn toggle_mute(&mut self) {
        self.set_mute(!self.system_muted());
    }

    pub(super) fn set_volume(&mut self) {
        match set_mic_volume_percent(self.mic_volume) {
            Ok(()) => self.refresh_status(),
            Err(error) => self.status_error = Some(error.to_string()),
        }
    }

    pub(super) fn set_mic_monitoring(&mut self) {
        match set_audio_control_volume(AudioClassControl::Monitoring, self.mic_monitoring) {
            Ok(()) => self.status_error = None,
            Err(error) => self.status_error = Some(error.to_string()),
        }
    }

    pub(super) fn set_headphone_volume(&mut self) {
        match set_audio_control_volume(AudioClassControl::Headphone, self.headphone_volume) {
            Ok(()) => self.status_error = None,
            Err(error) => self.status_error = Some(error.to_string()),
        }
    }

    pub(super) fn ui_audio_panel(&mut self, ui: &mut egui::Ui) {
        if value_slider(ui, "Mic level", &mut self.mic_volume).changed() {
            self.set_volume();
            self.save_config_snapshot();
        }

        ui.add_space(6.0);
        let display_peak = self.input_peak.sqrt().clamp(0.0, 1.0);
        value_row(ui, "Input", &format!("{:.0}%", display_peak * 100.0));
        level_meter(ui, display_peak).on_hover_text("The dial on the mic sets hardware gain.");

        ui.add_space(8.0);
        let label = level_label("Monitoring", self.monitoring_known);
        if value_slider(ui, &label, &mut self.mic_monitoring).changed() {
            self.set_mic_monitoring();
            self.save_config_snapshot();
        }

        ui.add_space(6.0);
        let label = level_label("Headphones", self.headphone_known);
        if value_slider(ui, &label, &mut self.headphone_volume).changed() {
            self.set_headphone_volume();
            self.save_config_snapshot();
        }

        ui.add_space(12.0);
        let width = ui.available_width();
        let clicked = if self.system_muted() {
            ui.add_sized(
                [width, 30.0],
                egui::Button::new(
                    egui::RichText::new("Unmute microphone")
                        .strong()
                        .color(egui::Color32::WHITE),
                )
                .fill(theme::ERROR.gamma_multiply(0.7)),
            )
            .clicked()
        } else {
            secondary_button(ui, "Mute microphone", width).clicked()
        };
        if clicked {
            self.toggle_mute();
        }

        if let Some(error) = &self.status_error {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(error).size(11.5).color(theme::ERROR));
        }
    }
}
