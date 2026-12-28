use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use windows_service::{
    define_windows_service,
    service::{
        Service, ServiceAccess, ServiceControl, ServiceControlAccept, ServiceDependency,
        ServiceErrorControl, ServiceExitCode, ServiceInfo, ServiceStartType, ServiceState,
        ServiceStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};
use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE};

use crate::{
    audio::{set_mic_mute, set_mic_volume_percent},
    com::ComApartment,
    config::{AppConfig, ConfigStore, ServiceConfig, load_config_from_path, load_or_create_config},
    constants::{SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME, SERVICE_STATE_KEY},
    eventlog::register_event_log_source,
    logging::{log_event, log_timestamp},
    model::ServiceHealth,
    paths::{config_path, program_files_dir, service_health_path},
    service_support::{
        RestoreStep, after_restore_attempt, load_restored_config, place_executable,
        protected_executable, runs_from,
    },
};

/// Values of the machine-wide state key.
const CONFIG_PATH_VALUE: &str = "ConfigPath";
const HEALTH_VALUE: &str = "Health";
/// The Windows audio service, without which no endpoint exists yet.
const AUDIO_SERVICE_NAME: &str = "Audiosrv";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

define_windows_service!(ffi_service_main, service_main);

impl ServiceHealth {
    fn new(state: &str) -> Self {
        Self {
            schema_version: 1,
            service_name: SERVICE_NAME.to_string(),
            state: state.to_string(),
            pid: process::id(),
            updated_at: log_timestamp(),
            heartbeat_count: 0,
            restore_on_startup: false,
            last_restore: None,
            last_error: None,
        }
    }
}

pub(crate) fn run_service_command(args: &[String]) {
    if args.is_empty() {
        service_usage();
        process::exit(2);
    }

    let result = match args[0].as_str() {
        "install" => install_windows_service(&args[1..]),
        "restore" => set_restore_on_startup(&args[1..]),
        "uninstall" | "delete" => uninstall_windows_service(),
        "start" => start_installed_service(),
        "stop" => stop_installed_service(),
        "status" => print_installed_service_status(),
        "plan" => print_service_ownership_plan(),
        "run" => run_service_worker_console(),
        _ => {
            service_usage();
            process::exit(2);
        }
    };

    if let Err(error) = result {
        eprintln!("{error}");
        log_event("error", "service.command.error", &[("message", error)]);
        process::exit(1);
    }
}

fn service_usage() {
    eprintln!(
        "Usage:\n\
  hyperx-mic-lite service install [--config <file>]\n\
  hyperx-mic-lite service restore <on|off>\n\
  hyperx-mic-lite service uninstall\n\
  hyperx-mic-lite service start\n\
  hyperx-mic-lite service stop\n\
  hyperx-mic-lite service status\n\
  hyperx-mic-lite service plan\n\
  hyperx-mic-lite service run"
    );
}

pub(crate) fn service_main(_arguments: Vec<OsString>) {
    if let Err(error) = run_service_worker() {
        log_event(
            "error",
            "service.worker.error",
            &[("message", error.to_string())],
        );
    }
}

/// Install the service, or repair one that is installed already.
///
/// The service runs a copy of the program that only administrators can replace, and restores
/// the settings of the user who installs it: its own account has no settings of its own.
fn install_windows_service(args: &[String]) -> Result<(), String> {
    let restored_config = match args {
        [] => {
            load_or_create_config().map_err(|error| error.to_string())?;
            own_config_path()?
        }
        [flag, file] if flag == "--config" => {
            let file = fs::canonicalize(file).map_err(|error| format!("{file}: {error}"))?;
            load_config_from_path(&file).map_err(|error| error.to_string())?;
            file
        }
        _ => return Err("Usage: hyperx-mic-lite service install [--config <file>]".to_string()),
    };
    // A terminal without administrator rights stops here, before anything is changed.
    let manager =
        service_manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let existing = open_for_repair(&manager)?;
    let was_running = match &existing {
        Some(service) => stop_and_wait(service)?,
        None => false,
    };
    let executable = place_and_register(&manager, existing, &restored_config).map_err(|error| {
        if was_running {
            format!("{error}\nThe service was stopped for this. Start it with `service start`.")
        } else {
            error
        }
    })?;
    if args.is_empty() {
        update_service_config(true)?;
    }
    let event_message_file = register_event_log_source(&executable)?;
    println!(
        "Installed {SERVICE_DISPLAY_NAME} as auto-start service. The service and Event Viewer use {event_message_file}. Start it with `service start`."
    );
    let restores = load_config_from_path(&restored_config)
        .is_ok_and(|config| config.service.restore_on_startup);
    if !restores {
        let who = if args.is_empty() {
            "Turn that on"
        } else {
            "The user of that settings file turns it on"
        };
        println!("It does not restore anything yet. {who} with `service restore on`.");
    }
    log_event("info", "service.install", &[]);
    Ok(())
}

/// Copy the program and let the service, a new or the `existing` one, run the copy. Returns
/// where the copy is.
fn place_and_register(
    manager: &ServiceManager,
    existing: Option<Service>,
    restored_config: &Path,
) -> Result<PathBuf, String> {
    let executable = install_protected_executable()?;
    let info = service_info(executable.clone());
    let service = match existing {
        Some(service) => service.change_config(&info).map(|()| service),
        None => manager.create_service(
            &info,
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS,
        ),
    }
    .map_err(windows_service_error)?;
    service
        .set_description(SERVICE_DESCRIPTION)
        .map_err(windows_service_error)?;
    write_service_state(CONFIG_PATH_VALUE, &restored_config.display().to_string())?;
    Ok(executable)
}

/// This user's settings file without any links in its path, which the service would refuse.
fn own_config_path() -> Result<PathBuf, String> {
    let path = config_path();
    fs::canonicalize(&path).map_err(|error| format!("{}: {error}", path.display()))
}

fn service_info(executable_path: PathBuf) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path,
        launch_arguments: vec![OsString::from("service-run")],
        dependencies: vec![ServiceDependency::Service(OsString::from(
            AUDIO_SERVICE_NAME,
        ))],
        account_name: None,
        account_password: None,
    }
}

/// The program copy in Program Files, installed first if there is none. An existing one is
/// left alone, since a running service keeps it in use.
pub(crate) fn protected_executable_or_install() -> Result<PathBuf, String> {
    let installed = protected_executable(&program_files_dir()?);
    if installed.exists() {
        return Ok(installed);
    }
    install_protected_executable()
}

/// Copy the running program to Program Files, where only administrators can replace it.
fn install_protected_executable() -> Result<PathBuf, String> {
    let source = env::current_exe().map_err(|error| error.to_string())?;
    let target = protected_executable(&program_files_dir()?);
    place_executable(&source, &target)?;
    Ok(target)
}

/// The installed service, or `None` when there is none.
fn open_for_repair(manager: &ServiceManager) -> Result<Option<Service>, String> {
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS | ServiceAccess::STOP;
    match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => Ok(Some(service)),
        Err(windows_service::Error::Winapi(error))
            if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
        {
            Ok(None)
        }
        Err(error) => Err(windows_service_error(error)),
    }
}

/// Stop the service and wait until its program is no longer in use. Returns whether it ran.
fn stop_and_wait(service: &Service) -> Result<bool, String> {
    let state = || {
        service
            .query_status()
            .map(|status| status.current_state)
            .map_err(windows_service_error)
    };
    if state()? == ServiceState::Stopped {
        return Ok(false);
    }
    service.stop().map_err(windows_service_error)?;
    let started = Instant::now();
    while state()? != ServiceState::Stopped {
        if started.elapsed() > STOP_TIMEOUT {
            return Err("The running service did not stop. Try again later.".to_string());
        }
        thread::sleep(STOP_POLL_INTERVAL);
    }
    Ok(true)
}

/// Choose whether the service restores this user's microphone settings at boot.
fn set_restore_on_startup(args: &[String]) -> Result<(), String> {
    let restore = match args {
        [value] if value == "on" => true,
        [value] if value == "off" => false,
        _ => return Err("Usage: hyperx-mic-lite service restore <on|off>".to_string()),
    };
    change_service_config(|service| ServiceConfig {
        restore_on_startup: restore,
        ..service
    })?;
    println!(
        "Restoring the microphone at boot is {}.",
        if restore { "on" } else { "off" }
    );
    if let Ok(restored) = read_service_state(CONFIG_PATH_VALUE)
        && Path::new(&restored) != own_config_path()?
    {
        eprintln!(
            "Warning: this changed your settings, but the installed service uses those in {restored}."
        );
    }
    Ok(())
}

fn uninstall_windows_service() -> Result<(), String> {
    let manager = service_manager(ServiceManagerAccess::CONNECT)?;
    let service = manager
        .open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .map_err(windows_service_error)?;

    // Windows deletes a running service once it stops, so this is no reason to give up.
    if let Err(error) = stop_and_wait(&service) {
        eprintln!("{error}");
    }
    service.delete().map_err(windows_service_error)?;
    // Without the service, uninstalling cannot be repeated, so the rest must not depend on
    // the user's settings being valid.
    remove_service_state()?;
    if let Err(error) = update_service_config(false) {
        eprintln!("Warning: the settings still call the service enabled: {error}");
    }
    println!("Uninstalled {SERVICE_DISPLAY_NAME}. It may disappear after it fully stops.");
    println!(
        "Its program copy stays because Event Viewer uses it: {}",
        protected_executable(&program_files_dir()?).display()
    );
    log_event("info", "service.uninstall", &[]);
    Ok(())
}

fn start_installed_service() -> Result<(), String> {
    let service = open_installed_service(ServiceAccess::START | ServiceAccess::QUERY_STATUS)?;
    service.start::<&str>(&[]).map_err(windows_service_error)?;
    println!("Start requested for {SERVICE_DISPLAY_NAME}.");
    log_event("info", "service.start.request", &[]);
    Ok(())
}

fn stop_installed_service() -> Result<(), String> {
    let service = open_installed_service(ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)?;
    let status = service.stop().map_err(windows_service_error)?;
    println!(
        "Stop requested for {SERVICE_DISPLAY_NAME}; current state: {}.",
        service_state_label(status.current_state)
    );
    log_event("info", "service.stop.request", &[]);
    Ok(())
}

fn print_installed_service_status() -> Result<(), String> {
    let service =
        open_installed_service(ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)?;
    let status = service.query_status().map_err(windows_service_error)?;
    let command_line = service
        .query_config()
        .map_err(windows_service_error)?
        .executable_path
        .display()
        .to_string();
    let protected = runs_from(&program_files_dir()?, &command_line);
    if !protected {
        eprintln!(
            "Warning: the service runs a program outside Program Files that others may be able to replace. Run `service install` again from an elevated terminal."
        );
    }
    let output = serde_json::json!({
        "name": SERVICE_NAME,
        "display_name": SERVICE_DISPLAY_NAME,
        "state": service_state_label(status.current_state),
        "pid": status.process_id.unwrap_or(0),
        "command_line": command_line,
        "protected_location": protected,
        "ownership": service_ownership_plan_json(),
        "health": read_service_health().ok(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn print_service_ownership_plan() -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(&service_ownership_plan_json())
            .map_err(|error| error.to_string())?
    );
    Ok(())
}

fn service_ownership_plan_json() -> serde_json::Value {
    let config = load_or_create_config().unwrap_or_else(|_| AppConfig::default());
    serde_json::json!({
        "service_owns_now": [
            "install/start/stop/status lifecycle",
            "boot-time microphone restore when service.restore_on_startup is enabled",
            "service health heartbeat",
            "Event Viewer source registration during service install"
        ],
        "user_session_owns_now": [
            "GUI rendering and user interaction",
            "per-user GUI startup",
            "interactive lighting effect streams",
            "physical HID mute/pattern monitoring for UI refresh"
        ],
        "planned_service_candidates": [
            "lighting loop/effects only if we want effects without the GUI running",
            "HID monitoring only if a future background policy needs physical control events",
            "tray/GUI handoff via a separate per-user tray process, not directly from the service"
        ],
        "current_flags": {
            "enabled": config.service.enabled,
            "restore_on_startup": config.service.restore_on_startup,
            "owns_startup_restore": config.service.owns_startup_restore,
            "owns_lighting_loop": config.service.owns_lighting_loop,
            "owns_hid_monitoring": config.service.owns_hid_monitoring,
            "owns_tray_handoff": config.service.owns_tray_handoff
        },
        "decision": "Keep the Windows service small: boot restore and health only. Keep GUI, lighting streams, HID UI refresh, and tray behavior in the logged-in user session until there is a clear reason to move them."
    })
}

pub(crate) fn run_windows_service() -> Result<(), windows_service::Error> {
    log_event("info", "service.dispatcher.start", &[]);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

pub(crate) fn run_service_worker_console() -> Result<(), String> {
    println!("Running service worker in console mode. Press Ctrl+C to stop.");
    load_or_create_config().map_err(|error| error.to_string())?;
    let mut health = ServiceHealth::new("console_running");
    health.restore_on_startup = restore_service_settings(&own_config_path()?)?;
    health.last_restore = Some(log_timestamp());
    write_console_health(&health);
    log_event("info", "service.console.running", &[]);
    loop {
        thread::sleep(HEARTBEAT_INTERVAL);
        health.heartbeat_count += 1;
        health.updated_at = log_timestamp();
        write_console_health(&health);
    }
}

fn run_service_worker() -> Result<(), windows_service::Error> {
    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        match control_event {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = shutdown_tx.send(());
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)?;
    set_service_status(
        &status_handle,
        ServiceState::StartPending,
        1,
        Duration::from_secs(10),
    )?;

    let started = Instant::now();
    let settings = restored_config_path();
    let mut health = ServiceHealth::new("starting");
    persist_service_health(&health);
    let mut restore_pending = attempt_restore(&settings, started, &mut health);

    set_service_status(
        &status_handle,
        ServiceState::Running,
        0,
        Duration::default(),
    )?;
    health.state = "running".to_string();
    health.updated_at = log_timestamp();
    persist_service_health(&health);
    log_event("info", "service.running", &[]);

    loop {
        match shutdown_rx.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if restore_pending {
                    restore_pending = attempt_restore(&settings, started, &mut health);
                }
                health.heartbeat_count += 1;
                health.updated_at = log_timestamp();
                persist_service_health(&health);
            }
        }
    }

    set_service_status(
        &status_handle,
        ServiceState::StopPending,
        1,
        Duration::from_secs(5),
    )?;
    health.state = "stop_pending".to_string();
    health.updated_at = log_timestamp();
    persist_service_health(&health);
    log_event("info", "service.stopping", &[]);
    // Everything is written before Windows hears "stopped": it may end the process then, and
    // an uninstall removes the health report.
    health.state = "stopped".to_string();
    health.updated_at = log_timestamp();
    persist_service_health(&health);
    log_event("info", "service.stopped", &[]);
    set_service_status(
        &status_handle,
        ServiceState::Stopped,
        0,
        Duration::default(),
    )
}

/// Try to restore the microphone and record the result. Returns whether to try again: at
/// boot the service can run before Windows has found the microphone.
fn attempt_restore(settings: &Path, started: Instant, health: &mut ServiceHealth) -> bool {
    let result = restore_service_settings(settings);
    let step = after_restore_attempt(result.is_ok(), started.elapsed());
    match result {
        Ok(restored) => {
            health.restore_on_startup = restored;
            health.last_restore = Some(log_timestamp());
            health.last_error = None;
        }
        Err(error) => {
            let first_failure = health.last_error.is_none();
            if first_failure || step == RestoreStep::GiveUp {
                log_event(
                    "error",
                    "service.restore.error",
                    &[
                        ("message", error.clone()),
                        ("retrying", (step == RestoreStep::TryAgain).to_string()),
                    ],
                );
            }
            health.last_error = Some(error);
        }
    }
    step == RestoreStep::TryAgain
}

/// Apply the saved volume and mute if the user asked for it; returns whether they did.
///
/// Only ever reads `settings`. The file is in the user's folder, and a service writing there
/// could be tricked into writing somewhere else.
fn restore_service_settings(settings: &Path) -> Result<bool, String> {
    let _com = ComApartment::init().map_err(|error| error.to_string())?;
    let config = load_restored_config(settings)?;
    if !config.service.restore_on_startup {
        log_event("info", "service.restore.skipped", &[]);
        return Ok(false);
    }
    set_mic_volume_percent(config.audio.mic_volume).map_err(|error| error.to_string())?;
    set_mic_mute(config.audio.mute_on_app_start).map_err(|error| error.to_string())?;
    log_event(
        "info",
        "service.restore.audio",
        &[
            ("mic_volume", config.audio.mic_volume.to_string()),
            ("muted", config.audio.mute_on_app_start.to_string()),
        ],
    );
    Ok(true)
}

/// The settings file chosen at installation. A service installed by an older version has none
/// and keeps using its own account's.
fn restored_config_path() -> PathBuf {
    read_service_state(CONFIG_PATH_VALUE).map_or_else(|_| config_path(), PathBuf::from)
}

fn read_service_state(value: &str) -> Result<String, String> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(SERVICE_STATE_KEY)
        .and_then(|key| key.get_value(value))
        .map_err(|error| format!("HKLM\\{SERVICE_STATE_KEY}\\{value}: {error}"))
}

fn write_service_state(value: &str, text: &str) -> Result<(), String> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .create_subkey(SERVICE_STATE_KEY)
        .and_then(|(key, _)| key.set_value(value, &text))
        .map_err(|error| format!("HKLM\\{SERVICE_STATE_KEY}\\{value}: {error}"))
}

fn remove_service_state() -> Result<(), String> {
    match RegKey::predef(HKEY_LOCAL_MACHINE).delete_subkey_all(SERVICE_STATE_KEY) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("HKLM\\{SERVICE_STATE_KEY}: {error}"))
        }
        _ => Ok(()),
    }
}

fn set_service_status(
    status_handle: &service_control_handler::ServiceStatusHandle,
    current_state: ServiceState,
    checkpoint: u32,
    wait_hint: Duration,
) -> Result<(), windows_service::Error> {
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state,
        controls_accepted: if current_state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(0),
        checkpoint,
        wait_hint,
        process_id: None,
    })
}

fn service_manager(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
    ServiceManager::local_computer(None::<&str>, access).map_err(windows_service_error)
}

fn open_installed_service(access: ServiceAccess) -> Result<Service, String> {
    service_manager(ServiceManagerAccess::CONNECT)?
        .open_service(SERVICE_NAME, access)
        .map_err(windows_service_error)
}

fn update_service_config(enabled: bool) -> Result<(), String> {
    change_service_config(|service| ServiceConfig { enabled, ..service })
}

/// Change the service part of this user's settings and leave the rest as it is.
fn change_service_config(
    change: impl FnOnce(ServiceConfig) -> ServiceConfig,
) -> Result<(), String> {
    let store = ConfigStore::current_user();
    // Invalid settings are for the user to repair, not for this command to replace.
    store.load_or_create().map_err(|error| error.to_string())?;
    store
        .update(|stored| {
            let config = stored.unwrap_or_default();
            AppConfig {
                service: change(config.service),
                ..config
            }
        })
        .map(drop)
        .map_err(|error| error.to_string())
}

/// The service's last report, or that of a worker running in a console.
pub(crate) fn read_service_health() -> Result<ServiceHealth, String> {
    let path = service_health_path();
    let text = read_service_state(HEALTH_VALUE).or_else(|_| {
        fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))
    })?;
    serde_json::from_str(&text).map_err(|error| format!("service health: {error}"))
}

/// Health reports are best effort, but a failing write should still leave a trace.
fn persist_service_health(health: &ServiceHealth) {
    let written = serde_json::to_string(health)
        .map_err(|error| error.to_string())
        .and_then(|text| write_service_state(HEALTH_VALUE, &text));
    if let Err(error) = written {
        log_event("warn", "service.health.write.error", &[("message", error)]);
    }
}

fn write_console_health(health: &ServiceHealth) {
    let path = service_health_path();
    let written = serde_json::to_string_pretty(health)
        .map_err(|error| error.to_string())
        .and_then(|text| {
            fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))
        });
    if let Err(error) = written {
        log_event("warn", "service.health.write.error", &[("message", error)]);
    }
}

fn service_state_label(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Stopped => "stopped",
        ServiceState::StartPending => "start_pending",
        ServiceState::StopPending => "stop_pending",
        ServiceState::Running => "running",
        ServiceState::ContinuePending => "continue_pending",
        ServiceState::PausePending => "pause_pending",
        ServiceState::Paused => "paused",
    }
}

pub(crate) fn windows_service_error(error: windows_service::Error) -> String {
    match error {
        windows_service::Error::Winapi(io_error) => match io_error.raw_os_error() {
            Some(5) => "Access denied. Run this command from an elevated terminal.".to_string(),
            Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
                format!("{SERVICE_DISPLAY_NAME} is not installed.")
            }
            _ => format!("{io_error}"),
        },
        other => format!("{other}"),
    }
}
