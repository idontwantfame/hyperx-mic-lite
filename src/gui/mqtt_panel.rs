use eframe::egui;
use std::time::{Duration, Instant};

use crate::{
    config::MqttConfig,
    gui_widgets::section_label,
    logging::log_event,
    mqtt::{LinkState, MqttCommand, MqttStateSnapshot, sends_password_unencrypted},
};

use super::{MicLiteApp, NoticeSeverity, UiNotice, notice_color};

/// Shortest time between two saves to the microphone's memory asked for over MQTT.
const MQTT_SAVE_INTERVAL: Duration = Duration::from_secs(10);

impl MicLiteApp {
    pub(super) fn drain_mqtt_commands(&mut self) {
        let mut commands = Vec::new();
        if let Some(receiver) = &self.mqtt_commands {
            while let Ok(command) = receiver.try_recv() {
                commands.push(command);
            }
        }
        for command in commands {
            self.apply_mqtt_command(command);
        }
    }

    fn apply_mqtt_command(&mut self, command: MqttCommand) {
        log_event(
            "info",
            "mqtt.command",
            &[("command", format!("{command:?}"))],
        );
        match command {
            MqttCommand::SetMute(muted) => self.set_mute(muted),
            MqttCommand::ToggleMute => self.toggle_mute(),
            MqttCommand::SetMicVolume(value) => {
                self.mic_volume = value;
                self.set_volume();
                self.save_config_snapshot();
            }
            MqttCommand::SetMonitoringVolume(value) => {
                self.mic_monitoring = value;
                self.set_mic_monitoring();
                self.save_config_snapshot();
            }
            MqttCommand::SetHeadphoneVolume(value) => {
                self.headphone_volume = value;
                self.set_headphone_volume();
                self.save_config_snapshot();
            }
            MqttCommand::SetEffect(effect) => {
                self.lighting.effect = effect;
                self.save_config_snapshot();
                self.apply_lighting_to_microphone();
            }
            MqttCommand::SetTarget(target) => {
                self.lighting.target = target;
                self.save_config_snapshot();
                self.apply_lighting_to_microphone();
            }
            MqttCommand::SetBrightness(value) => {
                self.lighting.brightness = value;
                self.save_config_snapshot();
                self.apply_lighting_to_microphone();
            }
            MqttCommand::SetSpeed(value) => {
                self.lighting.speed = value;
                self.save_config_snapshot();
                self.apply_lighting_to_microphone();
            }
            MqttCommand::SetLiveWhenMuted(enabled) => {
                self.lighting.live_when_muted = enabled;
                self.save_config_snapshot();
            }
            MqttCommand::ApplyLighting => self.apply_lighting_to_microphone(),
            MqttCommand::StopLighting => {
                self.stop_lighting_stream();
                self.lighting_notice = Some(UiNotice {
                    severity: NoticeSeverity::Info,
                    message: "Lighting stream stopped from MQTT.".to_string(),
                });
            }
            MqttCommand::SaveLighting => self.save_lighting_for_mqtt(),
        }
        self.publish_mqtt_state();
    }

    /// Save, but not again right away: an automation that repeats the command would wear out
    /// the microphone's memory.
    fn save_lighting_for_mqtt(&mut self) {
        let too_soon = self
            .last_mqtt_save
            .is_some_and(|last| last.elapsed() < MQTT_SAVE_INTERVAL);
        if too_soon {
            log_event("warn", "mqtt.command.save.too_soon", &[]);
            return;
        }
        self.last_mqtt_save = Some(Instant::now());
        self.save_lighting_to_microphone();
    }

    pub(super) fn publish_mqtt_state_periodic(&mut self) {
        if self.last_mqtt_publish.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.publish_mqtt_state();
    }

    fn publish_mqtt_state(&mut self) {
        self.last_mqtt_publish = Instant::now();
        if self.mqtt_bridge.is_none() {
            return;
        }
        let state = self.mqtt_state();
        if let Some(bridge) = &mut self.mqtt_bridge {
            bridge.publish_state(state);
        }
    }

    pub(super) fn mqtt_state(&self) -> MqttStateSnapshot {
        // Availability tracks the QuadCast S itself, not whatever endpoint Windows happens
        // to have promoted to default. Home Assistant should show the mic as unavailable
        // when it is unplugged, even though another microphone answered the status call.
        let available = self.devices.connected();
        let (device_name, device_state, muted, mic_volume) =
            match (&self.devices.capture, &self.status) {
                (Some(capture), status) => (
                    capture.name.clone(),
                    capture.state.clone(),
                    self.is_muted(),
                    status
                        .as_ref()
                        .map_or(self.mic_volume, |status| status.volume),
                ),
                (None, _) => (
                    "Unavailable".to_string(),
                    self.status_error
                        .clone()
                        .unwrap_or_else(|| "disconnected".to_string()),
                    self.is_muted(),
                    self.mic_volume,
                ),
            };
        let input_level_percent = if muted {
            0.0
        } else {
            self.input_peak.sqrt().clamp(0.0, 1.0) * 100.0
        };

        MqttStateSnapshot {
            available,
            device_name,
            device_state,
            muted,
            mic_volume,
            mic_monitoring: self.monitoring_known.then_some(self.mic_monitoring),
            headphone_volume: self.headphone_known.then_some(self.headphone_volume),
            input_level_percent: Some(input_level_percent),
            polar_pattern: self.polar_pattern.as_config().to_string(),
            lighting_available: self.lighting_device.is_some(),
            effect: self.lighting.effect.as_config().to_string(),
            target: self.lighting.target.as_config().to_string(),
            brightness: self.lighting.brightness,
            speed: self.lighting.speed,
            live_when_muted: self.lighting.live_when_muted,
        }
    }

    /// The connection line of the settings window.
    fn mqtt_status(&self) -> (String, NoticeSeverity) {
        if let Some(error) = &self.mqtt_start_error {
            return (format!("Not started: {error}"), NoticeSeverity::Error);
        }
        let Some(bridge) = &self.mqtt_bridge else {
            return if self.mqtt_config.enabled {
                (
                    "Enabled; restart the app to connect".to_string(),
                    NoticeSeverity::Warning,
                )
            } else {
                ("Disabled".to_string(), NoticeSeverity::Info)
            };
        };
        match bridge.link() {
            LinkState::Connecting => ("Connecting...".to_string(), NoticeSeverity::Info),
            LinkState::Connected(_) => ("Connected".to_string(), NoticeSeverity::Good),
            LinkState::Failed(reason) => (
                format!("Not connected, retrying: {reason}"),
                NoticeSeverity::Warning,
            ),
        }
    }

    pub(super) fn ui_mqtt_settings_window(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.mqtt_draft.take() else {
            return;
        };
        let mut open = true;
        let mut closed = false;
        egui::Window::new("MQTT Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        section_label(ui, "STATUS");
                        ui.add_space(8.0);
                        let (text, severity) = self.mqtt_status();
                        ui.colored_label(notice_color(severity), text);
                    });
                    ui.small("Changes apply when you save them and restart the app.");
                    ui.add_space(8.0);

                    ui.checkbox(&mut draft.enabled, "Enable MQTT integration");
                    ui.checkbox(
                        &mut draft.home_assistant_discovery,
                        "Publish Home Assistant discovery",
                    );
                    ui.checkbox(&mut draft.retain_state, "Retain state topics");
                    ui.checkbox(&mut draft.clean_session, "Clean session");

                    ui.add_space(8.0);
                    section_label(ui, "BROKER");
                    labeled_text_edit(ui, "URL", &mut draft.url, false);
                    labeled_text_edit(ui, "Client ID", &mut draft.client_id, false);
                    ui.horizontal(|ui| {
                        ui.set_width(500.0);
                        ui.add_sized([115.0, 20.0], egui::Label::new("Username"));
                        let username = draft.username.get_or_insert_with(String::new);
                        ui.add_sized([340.0, 20.0], egui::TextEdit::singleline(username));
                    });
                    ui.horizontal(|ui| {
                        ui.set_width(500.0);
                        ui.add_sized([115.0, 20.0], egui::Label::new("Password"));
                        let password = draft.password.get_or_insert_with(String::new);
                        ui.add_sized(
                            [255.0, 20.0],
                            egui::TextEdit::singleline(password)
                                .password(!self.mqtt_password_visible),
                        );
                        ui.checkbox(&mut self.mqtt_password_visible, "show");
                    });
                    if sends_password_unencrypted(&draft) {
                        ui.colored_label(
                            notice_color(NoticeSeverity::Warning),
                            "The password is sent unencrypted. Use mqtts:// or wss:// if the \
                             broker supports it.",
                        );
                    }

                    ui.add_space(8.0);
                    section_label(ui, "TOPICS");
                    labeled_text_edit(ui, "Base topic", &mut draft.base_topic, false);
                    labeled_text_edit(ui, "Discovery prefix", &mut draft.discovery_prefix, false);

                    ui.add_space(8.0);
                    section_label(ui, "SESSION");
                    ui.horizontal(|ui| {
                        ui.add_sized([115.0, 20.0], egui::Label::new("QoS"));
                        ui.add(egui::DragValue::new(&mut draft.qos).range(0..=2).speed(1));
                    });
                    ui.horizontal(|ui| {
                        ui.add_sized([115.0, 20.0], egui::Label::new("Keep alive"));
                        ui.add(
                            egui::DragValue::new(&mut draft.keep_alive_secs)
                                .range(5..=3600)
                                .speed(5),
                        );
                        ui.label("seconds");
                    });

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Save").clicked() {
                            self.mqtt_settings_message =
                                Some(match self.save_mqtt_settings(&draft) {
                                    Ok(()) => UiNotice {
                                        severity: NoticeSeverity::Good,
                                        message:
                                            "MQTT settings saved. Restart the GUI to reconnect."
                                                .to_string(),
                                    },
                                    Err(message) => UiNotice {
                                        severity: NoticeSeverity::Error,
                                        message,
                                    },
                                });
                        }
                        if ui.button("Reset defaults").clicked() {
                            draft = MqttConfig::default();
                            self.mqtt_settings_message = Some(UiNotice {
                                severity: NoticeSeverity::Info,
                                message: "Defaults loaded. Click Save to persist them.".to_string(),
                            });
                        }
                        if ui.button("Close").clicked() {
                            closed = true;
                        }
                    });
                    if let Some(message) = &self.mqtt_settings_message {
                        ui.add_space(6.0);
                        ui.colored_label(notice_color(message.severity), &message.message);
                    }
                });
            });
        // Closing the window drops what was not saved.
        self.mqtt_draft = (open && !closed).then_some(draft);
    }

    /// Make `draft` the settings and save them. When that fails the earlier ones stay, so an
    /// invalid field cannot block the saving of everything else.
    fn save_mqtt_settings(&mut self, draft: &MqttConfig) -> Result<(), String> {
        self.adopt_outside_settings();
        let previous = std::mem::replace(&mut self.mqtt_config, tidied(draft));
        if let Err(error) = self.save_settings_now() {
            self.mqtt_config = previous;
            return Err(error);
        }
        log_event("info", "mqtt.settings.save", &[]);
        Ok(())
    }
}

/// The typed settings without stray spaces and slashes; an empty login counts as none.
fn tidied(draft: &MqttConfig) -> MqttConfig {
    let topic = |text: &str| text.trim().trim_matches('/').to_string();
    MqttConfig {
        url: draft.url.trim().to_string(),
        client_id: draft.client_id.trim().to_string(),
        base_topic: topic(&draft.base_topic),
        discovery_prefix: topic(&draft.discovery_prefix),
        username: draft
            .username
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(String::from),
        password: draft
            .password
            .clone()
            .filter(|password| !password.is_empty()),
        qos: draft.qos.min(2),
        keep_alive_secs: draft.keep_alive_secs.clamp(5, 3600),
        ..draft.clone()
    }
}

fn labeled_text_edit(ui: &mut egui::Ui, label: &str, value: &mut String, password: bool) {
    ui.horizontal(|ui| {
        ui.set_width(500.0);
        ui.add_sized([115.0, 20.0], egui::Label::new(label));
        ui.add_sized(
            [340.0, 20.0],
            egui::TextEdit::singleline(value).password(password),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_settings_are_tidied_before_they_are_saved() {
        let draft = MqttConfig {
            url: " mqtt://home:1883 ".to_string(),
            base_topic: "/mic/desk/".to_string(),
            username: Some("  ".to_string()),
            password: Some(String::new()),
            ..MqttConfig::default()
        };

        let tidy = tidied(&draft);

        assert_eq!(tidy.url, "mqtt://home:1883");
        assert_eq!(tidy.base_topic, "mic/desk");
        assert_eq!((tidy.username, tidy.password), (None, None));
    }

    #[test]
    fn a_password_keeps_its_spaces() {
        let draft = MqttConfig {
            password: Some(" pass word ".to_string()),
            ..MqttConfig::default()
        };

        assert_eq!(tidied(&draft).password.as_deref(), Some(" pass word "));
    }
}
