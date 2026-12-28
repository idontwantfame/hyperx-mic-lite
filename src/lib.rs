#![cfg(any(windows, target_os = "macos"))]

mod app;
mod audio;
#[cfg(windows)]
mod com;
mod config;
mod config_cli;
mod constants;
mod devices;
mod diagnostics;
#[cfg(windows)]
mod eventlog;
mod gui;
mod gui_widgets;
mod hid_caps;
mod instance;
mod lighting;
mod lighting_port;
mod log_file;
mod logging;
mod logs;
mod model;
mod mqtt;
mod paths;
#[cfg(windows)]
mod service;
#[cfg(any(windows, test))]
mod service_support;
mod startup;
#[cfg(test)]
mod test_support;
mod time;
mod tray;

pub use app::run_app;
