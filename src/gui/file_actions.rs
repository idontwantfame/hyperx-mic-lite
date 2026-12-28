//! Import and export from the settings menu, and the message window that reports the result.
//!
//! Dialogs and the diagnostics export take seconds. They run beside the GUI thread, which
//! keeps serving the mute button, MQTT and the tray meanwhile.

use eframe::egui;
use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::mpsc::{self, TryRecvError},
    task::{Context, Poll, Waker},
    thread,
};

use super::{MicLiteApp, NoticeSeverity, UiNotice, notice_color};
use crate::{diagnostics::export_diagnostics_bundle, logging::log_event};

#[derive(Clone, Copy)]
pub(super) enum FileAction {
    ExportConfig,
    ImportConfig,
    ExportDiagnostics,
}

type Choice = Pin<Box<dyn Future<Output = Option<rfd::FileHandle>>>>;

/// A file dialog the user has not answered yet.
pub(super) struct OpenDialog {
    action: FileAction,
    choice: Choice,
}

/// The folder a finished diagnostics export wrote to, or why it failed.
pub(super) type DiagnosticsResult = Result<PathBuf, String>;

impl MicLiteApp {
    pub(super) fn open_file_dialog(&mut self, action: FileAction) {
        if self.file_dialog.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new();
        let choice: Choice = match action {
            FileAction::ExportConfig => Box::pin(
                dialog
                    .set_title("Export configuration")
                    .set_file_name("hyperx-config.json")
                    .add_filter("JSON", &["json"])
                    .save_file(),
            ),
            FileAction::ImportConfig => Box::pin(
                dialog
                    .set_title("Import configuration")
                    .add_filter("JSON", &["json"])
                    .pick_file(),
            ),
            FileAction::ExportDiagnostics => Box::pin(
                dialog
                    .set_title("Choose a folder for the diagnostics bundle")
                    .pick_folder(),
            ),
        };
        self.file_dialog = Some(OpenDialog { action, choice });
    }

    /// Act on an answered dialog and report a finished diagnostics export. Runs every tick,
    /// which is why the dialog needs no waker.
    pub(super) fn poll_file_actions(&mut self) {
        if let Some(dialog) = &mut self.file_dialog
            && let Poll::Ready(choice) = dialog
                .choice
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
        {
            let action = dialog.action;
            self.file_dialog = None;
            if let Some(file) = choice {
                self.run_file_action(action, file.path());
            }
        }
        self.report_diagnostics_export();
    }

    pub(super) fn run_file_action(&mut self, action: FileAction, path: &Path) {
        match action {
            FileAction::ExportConfig => self.export_config(path),
            FileAction::ImportConfig => self.import_config(path),
            FileAction::ExportDiagnostics => self.export_diagnostics(path),
        }
    }

    fn export_config(&mut self, destination: &Path) {
        self.flush_settings();
        if let Err(error) = self.settings_file.store().export(destination, false) {
            self.report_failure("config.export.error", "Export failed", error.to_string());
            return;
        }
        let password = if self.mqtt_config.password.is_some() {
            " The MQTT password is not included."
        } else {
            ""
        };
        self.show_message(format!(
            "Settings exported to {}.{password}",
            destination.display()
        ));
    }

    fn import_config(&mut self, source: &Path) {
        // Saved first, so the backup the import makes is complete.
        self.flush_settings();
        let imported = match self.settings_file.import(source) {
            Ok(imported) => imported,
            Err(error) => {
                self.report_failure("config.import.error", "Import failed", error.to_string());
                return;
            }
        };
        let mqtt_before = self.mqtt_config.clone();
        self.apply_settings(&imported, None);
        let restart = if self.mqtt_config != mqtt_before {
            " Restart the app to use the new MQTT settings."
        } else {
            ""
        };
        self.show_message(format!(
            "Settings imported. The earlier ones are kept as config.backup.<time>.json.{restart}"
        ));
    }

    fn export_diagnostics(&mut self, folder: &Path) {
        if self.diagnostics_export.is_some() {
            return;
        }
        let destination = folder.join("hyperx-diagnostics");
        let (sender, receiver) = mpsc::channel();
        self.diagnostics_export = Some(receiver);
        thread::spawn(move || {
            let result = collect_diagnostics(&destination).map(|()| destination);
            // The receiver is only gone when the app is exiting.
            let _ = sender.send(result);
        });
    }

    fn report_diagnostics_export(&mut self) {
        let Some(export) = &self.diagnostics_export else {
            return;
        };
        let result = match export.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the export stopped unexpectedly".to_string()),
        };
        self.diagnostics_export = None;
        match result {
            Ok(path) => self.show_message(format!("Diagnostics saved in {}.", path.display())),
            Err(error) => {
                self.report_failure("diagnostics.export.error", "Diagnostics failed", error);
            }
        }
    }

    fn report_failure(&mut self, event: &str, summary: &str, error: String) {
        self.show_error(format!("{summary}: {error}"));
        log_event("error", event, &[("message", error)]);
    }

    pub(super) fn show_message(&mut self, message: String) {
        self.message = Some(UiNotice {
            severity: NoticeSeverity::Info,
            message,
        });
    }

    pub(super) fn show_error(&mut self, message: String) {
        self.message = Some(UiNotice {
            severity: NoticeSeverity::Error,
            message,
        });
    }

    pub(super) fn ui_message_window(&mut self, ctx: &egui::Context) {
        let Some(message) = &self.message else {
            return;
        };
        let mut dismissed = false;
        egui::Window::new("HyperX Mic Lite")
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.colored_label(notice_color(message.severity), &message.message);
                ui.add_space(8.0);
                dismissed = ui.button("OK").clicked();
            });
        if dismissed {
            self.message = None;
        }
    }
}

#[cfg(windows)]
fn collect_diagnostics(destination: &Path) -> Result<(), String> {
    // The audio queries need COM on the thread they run on.
    let _com = crate::com::ComApartment::init().map_err(|error| error.to_string())?;
    export_diagnostics_bundle(destination)
}

#[cfg(not(windows))]
fn collect_diagnostics(destination: &Path) -> Result<(), String> {
    export_diagnostics_bundle(destination)
}
