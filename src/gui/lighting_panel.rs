use eframe::egui;

use crate::{
    gui_widgets::{
        color_swatch, primary_button, secondary_button, section_label, segmented, value_slider,
    },
    lighting::{LightingEvent, LightingProgram, MuteLight},
    logging::log_event,
    model::{Effect, LightTarget},
};

use super::{MicLiteApp, NoticeSeverity, UiNotice, notice_color, theme};

impl MicLiteApp {
    /// Tell the lights about the mute state when it has changed.
    pub(super) fn sync_mute_light(&mut self) {
        if self.lighting_device.is_some() && self.mute_light != self.current_mute_light() {
            self.send_mute_light();
        }
    }

    /// Tell the lights about the mute state even if it is unchanged, as lights that have
    /// just been plugged in show something else.
    pub(super) fn send_mute_light(&mut self) {
        self.mute_light = self.current_mute_light();
        self.lighting_worker.show_mute(self.mute_light);
    }

    fn current_mute_light(&self) -> Option<MuteLight> {
        self.lighting.live_when_muted.then(|| MuteLight {
            muted: self.is_muted(),
            brightness: self.lighting.brightness,
        })
    }

    /// Whether the microphone shows the mute colour in place of the effect.
    pub(super) fn shows_mute_colour(&self) -> bool {
        self.lighting_run.is_some() && self.mute_light.is_some_and(|mute| mute.muted)
    }

    /// The program the current lighting settings describe, exactly as Apply streams it.
    pub(super) fn lighting_program(&self) -> LightingProgram {
        // Share the GUI's cell rather than the monitor's own handle, so the effect keeps
        // reading levels after a replug rebuilds the monitor.
        let level = self
            .input_monitor
            .is_some()
            .then(|| self.input_peak_bits.clone());
        self.lighting.program(level)
    }

    pub(super) fn apply_lighting_to_microphone(&mut self) {
        if self.lighting_device.is_none() {
            log_event("warn", "lighting.apply.no_device", &[]);
            self.lighting_notice = Some(UiNotice {
                severity: NoticeSeverity::Warning,
                message:
                    "Lighting controller not detected. Connect the QuadCast S and close NGENUITY."
                        .to_string(),
            });
            return;
        }

        let program = self.lighting_program();
        log_event(
            "info",
            "lighting.apply.start",
            &[
                ("effect", program.effect.as_config().to_string()),
                ("target", program.target.as_config().to_string()),
                ("split_layers", program.split_layers.to_string()),
                ("top_effect", program.top_effect.as_config().to_string()),
                (
                    "bottom_effect",
                    program.bottom_effect.as_config().to_string(),
                ),
            ],
        );

        self.lighting_stream_wanted = true;
        self.lighting_notice = Some(UiNotice {
            severity: NoticeSeverity::Info,
            message: format!("Applying {} lighting.", program.effect.label()),
        });
        self.lighting_run = Some(self.lighting_worker.show(program));
    }

    /// Stop the running stream at the user's request.
    pub(super) fn stop_lighting_stream(&mut self) {
        self.lighting_worker.stop();
        self.lighting_run = None;
        // Explicit stop, so do not bring the stream back on the next reconnect.
        self.lighting_stream_wanted = false;
        self.lighting_notice = Some(UiNotice {
            severity: NoticeSeverity::Info,
            message: "Lighting stopped.".to_string(),
        });
        log_event("info", "lighting.apply.stop", &[]);
    }

    pub(super) fn save_lighting_to_microphone(&mut self) {
        if self.lighting_device.is_none() {
            log_event("warn", "lighting.save.no_device", &[]);
            self.lighting_notice = Some(UiNotice {
                severity: NoticeSeverity::Warning,
                message: "Lighting controller not detected. Persistent save is unavailable."
                    .to_string(),
            });
            return;
        }
        self.lighting_notice = Some(UiNotice {
            severity: NoticeSeverity::Info,
            message: "Saving lighting to microphone memory.".to_string(),
        });
        self.lighting_worker.save();
    }

    pub(super) fn drain_lighting_events(&mut self) {
        while let Some(event) = self.lighting_worker.try_event() {
            self.apply_lighting_event(event);
        }
    }

    fn apply_lighting_event(&mut self, event: LightingEvent) {
        let (severity, message) = match event {
            // About an effect that has been stopped or replaced in the meantime.
            LightingEvent::Started(run)
            | LightingEvent::Interrupted(run, _)
            | LightingEvent::Failed(run, _)
                if self.lighting_run != Some(run) =>
            {
                return;
            }
            LightingEvent::Started(_) => (
                NoticeSeverity::Good,
                "Lighting stream is running.".to_string(),
            ),
            LightingEvent::Interrupted(_, error) => (
                NoticeSeverity::Warning,
                format!("Lighting write failed, trying again: {error}"),
            ),
            LightingEvent::Failed(_, error) => {
                // Still wanted, so it starts again when the lights reappear.
                self.lighting_run = None;
                (
                    NoticeSeverity::Error,
                    format!("Lighting write failed: {error}"),
                )
            }
            LightingEvent::Saved => (
                NoticeSeverity::Good,
                "Lighting saved to microphone memory.".to_string(),
            ),
            LightingEvent::SaveFailed(error) => (
                NoticeSeverity::Error,
                format!("Persistent save failed: {error}"),
            ),
        };
        self.lighting_notice = Some(UiNotice { severity, message });
    }

    /// Effect choice. Split mode replaces the whole-mic effect with one per half, so the
    /// two never appear together and the one that will run is always the one on screen.
    pub(super) fn ui_effect_panel(&mut self, ui: &mut egui::Ui) {
        if segmented(
            ui,
            "lighting_mode",
            &mut self.lighting.split_layers,
            &[(false, "Whole mic"), (true, "Split")],
        ) {
            self.save_config_snapshot();
        }
        ui.add_space(8.0);

        if self.lighting.split_layers {
            self.ui_layer_effect_picker(ui, "Top half", true);
            ui.add_space(4.0);
            self.ui_layer_effect_picker(ui, "Bottom half", false);
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new("VU Meter needs Whole mic.")
                    .size(11.0)
                    .color(theme::TEXT_DIM),
            );
        } else {
            self.ui_effect_grid(ui);
            ui.add_space(8.0);
            section_label(ui, "Target");
            if segmented(
                ui,
                "lighting_target",
                &mut self.lighting.target,
                &[LightTarget::All, LightTarget::Top, LightTarget::Bottom]
                    .map(|target| (target, target.label())),
            ) {
                self.save_config_snapshot();
            }
        }

        ui.add_space(10.0);
        if ui
            .checkbox(&mut self.lighting.live_when_muted, "Show mute state")
            .on_hover_text(
                "Turn the lights red while muted. Without an effect they turn green when you unmute.",
            )
            .changed()
        {
            self.save_config_snapshot();
        }
    }

    fn ui_effect_grid(&mut self, ui: &mut egui::Ui) {
        let gap = 6.0;
        let full_width = ui.available_width();
        for row in Effect::ALL.chunks(2) {
            // A lone last effect spans the row instead of leaving a hole beside it.
            let chip_width = (full_width - gap * (row.len() - 1) as f32) / row.len() as f32;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for &effect in row {
                    let selected = self.lighting.effect == effect;
                    if ui
                        .add_sized(
                            [chip_width, 28.0],
                            egui::Button::new(effect.label()).selected(selected),
                        )
                        .clicked()
                    {
                        self.lighting.effect = effect;
                        self.save_config_snapshot();
                    }
                }
            });
        }
    }

    pub(super) fn ui_color_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for index in 0..self.lighting.colors.len() {
                let color = self.lighting.colors[index];
                let selected = self.lighting.selected_color == index;
                let response = color_swatch(ui, color, selected);
                let popup_id = response.id.with("color_picker");
                if response.double_clicked() {
                    self.lighting.selected_color = index;
                    egui::Popup::open_id(ui.ctx(), popup_id);
                    self.save_config_snapshot();
                } else if response.clicked() {
                    self.lighting.selected_color = index;
                    self.save_config_snapshot();
                }

                let mut color_changed = false;
                egui::Popup::from_response(&response)
                    .id(popup_id)
                    .open_memory(None)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.spacing_mut().slider_width = 275.0;
                        color_changed = egui::color_picker::color_picker_color32(
                            ui,
                            &mut self.lighting.colors[index],
                            egui::color_picker::Alpha::Opaque,
                        );
                    });
                if color_changed {
                    self.lighting.selected_color = index;
                    self.save_config_snapshot();
                }
            }
        });
        ui.label(
            egui::RichText::new("Double-click a color to change it.")
                .size(11.0)
                .color(theme::TEXT_DIM),
        );

        ui.add_space(4.0);
        if value_slider(ui, "Brightness", &mut self.lighting.brightness).changed() {
            self.save_config_snapshot();
        }
        ui.add_space(4.0);
        if value_slider(ui, "Speed", &mut self.lighting.speed).changed() {
            self.save_config_snapshot();
        }

        ui.add_space(8.0);
        let width = ui.available_width();
        if primary_button(ui, "Apply", width).clicked() {
            self.apply_lighting_to_microphone();
        }
        ui.horizontal(|ui| {
            let gap = 6.0;
            ui.spacing_mut().item_spacing.x = gap;
            let half = (width - gap) / 2.0;
            if secondary_button(ui, "Stop", half).clicked() {
                self.stop_lighting_stream();
            }
            if secondary_button(ui, "Save to mic", half)
                .on_hover_text("Write the effect into the mic's memory (experimental)")
                .clicked()
            {
                self.save_lighting_to_microphone();
            }
        });
        if let Some(notice) = &self.lighting_notice {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(&notice.message)
                    .size(11.5)
                    .color(notice_color(notice.severity)),
            );
        } else if self.lighting_device.is_none() {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Lighting needs the QuadCast S controller.")
                    .size(11.5)
                    .color(notice_color(NoticeSeverity::Warning)),
            );
        }
    }

    fn ui_layer_effect_picker(&mut self, ui: &mut egui::Ui, label: &str, top: bool) {
        let mut value = if top {
            self.lighting.top_effect
        } else {
            self.lighting.bottom_effect
        };
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(label).color(theme::TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt(("layer_effect", label))
                    .selected_text(value.label())
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        for effect in [
                            Effect::Solid,
                            Effect::Wave,
                            Effect::Cycle,
                            Effect::Pulse,
                            Effect::Blink,
                            Effect::Lightning,
                        ] {
                            ui.selectable_value(&mut value, effect, effect.label());
                        }
                    });
            });
        });
        if top && value != self.lighting.top_effect {
            self.lighting.top_effect = value;
            self.save_config_snapshot();
        } else if !top && value != self.lighting.bottom_effect {
            self.lighting.bottom_effect = value;
            self.save_config_snapshot();
        }
    }
}
