//! The parts of the Windows service that do not need Windows: where its program may live and
//! how long it keeps trying to restore the microphone. Kept apart so every platform tests them.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    config::{AppConfig, ConfigError, read_config},
    constants::APP_NAME,
};

const EXECUTABLE_NAME: &str = "hyperx-mic-lite.exe";

/// How long after its start the service waits for the microphone. USB audio can appear a good
/// while after the service at boot. Later than this the logged-in user may have changed the
/// settings, so an old value must not come back.
const RESTORE_WINDOW: Duration = Duration::from_secs(120);

/// The copy of the program the service runs, given the Program Files folder.
///
/// The service runs as LocalSystem, so whoever can change its program controls the machine.
/// Only administrators can write below Program Files.
pub(crate) fn protected_executable(program_files: &Path) -> PathBuf {
    program_files.join(APP_NAME).join(EXECUTABLE_NAME)
}

/// Copy the program at `source` to `target`, replacing an older copy in one step.
pub(crate) fn place_executable(source: &Path, target: &Path) -> Result<(), String> {
    let describe = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let already_there = fs::canonicalize(target)
        .and_then(|target| Ok(target == fs::canonicalize(source)?))
        .unwrap_or(false);
    if already_there {
        return Ok(());
    }
    if let Some(folder) = target.parent() {
        fs::create_dir_all(folder).map_err(|error| describe(folder, error))?;
    }
    let partial = target.with_extension("new");
    fs::copy(source, &partial).map_err(|error| describe(&partial, error))?;
    fs::rename(&partial, target).map_err(|error| describe(target, error))
}

/// Whether the program a service command line starts is below `folder`. Windows paths ignore
/// case and accept both slashes.
pub(crate) fn runs_from(folder: &Path, command_line: &str) -> bool {
    let normalized = |text: &str| text.replace('/', "\\").to_lowercase();
    let program = match command_line.trim().strip_prefix('"') {
        Some(quoted) => quoted.split('"').next().unwrap_or_default(),
        None => command_line.trim(),
    };
    let program = normalized(program);
    let folder = normalized(&folder.to_string_lossy());
    let folder = folder.trim_end_matches('\\');
    !folder.is_empty()
        && !program.split('\\').any(|part| part == "..")
        && program
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('\\'))
}

/// Read the settings the service restores.
///
/// The user controls this file and the service has full rights, so the service does not let
/// the user send it anywhere else: it follows no link and reads nothing but a plain file.
pub(crate) fn load_restored_config(path: &Path) -> Result<AppConfig, String> {
    if let Some(link) = link_in(path) {
        return Err(format!(
            "{} is a link, which the service does not follow.",
            link.display()
        ));
    }
    let read = || {
        let file = open_without_lending_rights(path)?;
        if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    };
    read()
        .map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
        .and_then(|file| read_config(path, file))
        .map_err(|error| config_problem(&error))
}

/// The first part of `path` that is a link or a Windows junction.
fn link_in(path: &Path) -> Option<&Path> {
    let mut parts = path.ancestors().collect::<Vec<_>>();
    parts.reverse();
    parts
        .into_iter()
        .find(|part| fs::symlink_metadata(part).is_ok_and(|data| data.is_symlink()))
}

/// Open a file for reading. If it turns out to be a pipe, the program at its other end cannot
/// act with the rights of this one.
fn open_without_lending_rights(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
        options.security_qos_flags(SECURITY_IDENTIFICATION);
    }
    options.open(path)
}

/// Why the user's settings could not be loaded, without quoting them: the service can read
/// files the people reading its log cannot.
fn config_problem(error: &ConfigError) -> String {
    match error {
        ConfigError::Io { path, source } => {
            format!("{} cannot be read: {}", path.display(), source.kind())
        }
        _ => "The settings file is not valid.".to_string(),
    }
}

/// What to do after an attempt to restore the microphone settings.
#[derive(Debug, PartialEq)]
pub(crate) enum RestoreStep {
    Done,
    TryAgain,
    GiveUp,
}

pub(crate) fn after_restore_attempt(succeeded: bool, since_start: Duration) -> RestoreStep {
    if succeeded {
        RestoreStep::Done
    } else if since_start < RESTORE_WINDOW {
        RestoreStep::TryAgain
    } else {
        RestoreStep::GiveUp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    const PROGRAM_FILES: &str = r"C:\Program Files";

    fn protected(command_line: &str) -> bool {
        runs_from(Path::new(PROGRAM_FILES), command_line)
    }

    #[test]
    fn the_restored_settings_are_read_from_a_plain_file() {
        let dir = TempDir::new();
        let folder = fs::canonicalize(dir.path()).expect("real folder");
        let file = folder.join("config.json");
        fs::write(&file, "{}").expect("write");

        assert!(load_restored_config(&file).is_ok());
        assert!(load_restored_config(&folder).is_err(), "a folder");
        assert!(load_restored_config(&folder.join("missing.json")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_restored_settings_are_not_read_through_a_link() {
        let dir = TempDir::new();
        let folder = fs::canonicalize(dir.path()).expect("real folder");
        fs::create_dir(folder.join("real")).expect("create a folder");
        fs::write(folder.join("real/config.json"), "{}").expect("write");
        std::os::unix::fs::symlink(folder.join("real"), folder.join("folder")).expect("link");
        std::os::unix::fs::symlink(folder.join("real/config.json"), folder.join("file.json"))
            .expect("link");

        for path in ["folder/config.json", "file.json"] {
            let error = load_restored_config(&folder.join(path))
                .err()
                .expect("links are refused");
            assert!(error.contains("is a link"), "{error}");
        }
    }

    #[test]
    fn a_program_below_program_files_is_protected() {
        for command_line in [
            r#""C:\Program Files\HyperXMicLite\hyperx-mic-lite.exe" service-run"#,
            r#""c:/program files/HyperXMicLite/hyperx-mic-lite.exe" service-run"#,
            r"C:\Program Files\HyperXMicLite\hyperx-mic-lite.exe",
        ] {
            assert!(protected(command_line), "{command_line}");
        }
    }

    #[test]
    fn a_program_a_user_can_replace_is_not_protected() {
        for command_line in [
            r#""C:\Users\someone\Downloads\hyperx-mic-lite.exe" service-run"#,
            r"C:\Tools\hyperx-mic-lite.exe service-run",
            r#""C:\Program Files Other\hyperx-mic-lite.exe" service-run"#,
            r#""C:\Program Files\..\Users\someone\hyperx-mic-lite.exe" service-run"#,
            r#""" service-run"#,
            "",
        ] {
            assert!(!protected(command_line), "{command_line}");
        }
    }

    #[test]
    fn placing_the_program_creates_the_folder_and_replaces_an_older_copy() {
        let dir = TempDir::new();
        let source = dir.path().join("download.exe");
        let target = protected_executable(&dir.path().join("Program Files"));
        fs::write(&source, "version 1").expect("write");
        place_executable(&source, &target).expect("first copy");
        fs::write(&source, "version 2").expect("write");

        place_executable(&source, &target).expect("second copy");

        assert_eq!(fs::read_to_string(&target).expect("read"), "version 2");
        let folder = target.parent().expect("folder");
        assert_eq!(
            fs::read_dir(folder).expect("read dir").count(),
            1,
            "no partial copy may stay behind"
        );
    }

    #[test]
    fn placing_the_installed_copy_onto_itself_keeps_it() {
        let dir = TempDir::new();
        let target = protected_executable(dir.path());
        fs::create_dir_all(target.parent().expect("folder")).expect("mkdir");
        fs::write(&target, "program").expect("write");

        place_executable(&target, &target).expect("same file");

        assert_eq!(fs::read_to_string(&target).expect("read"), "program");
    }

    #[test]
    fn restoring_is_retried_until_the_window_closes() {
        let early = Duration::from_secs(5);

        assert_eq!(after_restore_attempt(true, early), RestoreStep::Done);
        assert_eq!(after_restore_attempt(false, early), RestoreStep::TryAgain);
        assert_eq!(
            after_restore_attempt(false, RESTORE_WINDOW),
            RestoreStep::GiveUp
        );
    }

    #[test]
    fn a_config_problem_does_not_quote_the_file() {
        let error = ConfigError::InvalidConfig {
            path: PathBuf::from("config.json"),
            message: "invalid type: string \"hunter2\"".to_string(),
        };

        assert!(!config_problem(&error).contains("hunter2"));
    }
}
