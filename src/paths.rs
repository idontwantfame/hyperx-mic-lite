use std::{env, path::PathBuf};

use crate::constants::APP_NAME;

/// Per-user application data: `%APPDATA%\HyperXMicLite` on Windows and
/// `~/Library/Application Support/HyperXMicLite` on macOS.
pub(crate) fn app_data_dir() -> PathBuf {
    data_root()
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        .join(APP_NAME)
}

/// Tests get a folder of their own, so they never touch the settings or the log of an
/// installed copy.
#[cfg(test)]
fn data_root() -> Option<PathBuf> {
    Some(env::temp_dir().join(format!("hyperx-mic-lite-test-data-{}", std::process::id())))
}

#[cfg(all(windows, not(test)))]
fn data_root() -> Option<PathBuf> {
    env::var_os("APPDATA").map(PathBuf::from)
}

#[cfg(all(target_os = "macos", not(test)))]
fn data_root() -> Option<PathBuf> {
    home_dir().map(|home| home.join("Library").join("Application Support"))
}

/// The user's home directory, from `$HOME` as every macOS login session sets it.
#[cfg(target_os = "macos")]
pub(crate) fn home_dir() -> Option<PathBuf> {
    home_from(env::var_os("HOME"))
}

#[cfg(target_os = "macos")]
fn home_from(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    value.filter(|home| !home.is_empty()).map(PathBuf::from)
}

pub(crate) fn config_dir() -> PathBuf {
    app_data_dir()
}

pub(crate) fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub(crate) fn log_file_path() -> PathBuf {
    app_data_dir().join("logs").join("app.log")
}

/// The Program Files folder. Asked from Windows rather than read from `%ProgramFiles%`, which
/// the user can set to a folder of their own.
#[cfg(windows)]
pub(crate) fn program_files_dir() -> Result<PathBuf, String> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };

    // SAFETY: the folder id is a static GUID and no token is passed; on success the call
    // returns a null-terminated string that this function owns.
    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }
        .map_err(|error| format!("Program Files folder: {error}"))?;
    // SAFETY: raw is the null-terminated string returned above, read before it is freed.
    let text = unsafe { raw.to_string() };
    // SAFETY: raw was allocated with CoTaskMemAlloc and is not used after this.
    unsafe { CoTaskMemFree(Some(raw.as_ptr() as *const _)) };
    text.map(PathBuf::from)
        .map_err(|error| format!("Program Files folder: {error}"))
}

/// Health of a worker running in a console. The service itself reports in the registry.
#[cfg(windows)]
pub(crate) fn service_health_path() -> PathBuf {
    app_data_dir().join("service-health.json")
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn home_comes_from_the_environment_value() {
        assert_eq!(
            home_from(Some("/Users/someone".into())),
            Some(PathBuf::from("/Users/someone"))
        );
    }

    #[test]
    fn missing_or_empty_home_is_rejected() {
        assert_eq!(home_from(None), None);
        assert_eq!(home_from(Some("".into())), None);
    }
}
