use std::{
    backtrace::Backtrace,
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    panic::PanicHookInfo,
    path::{Path, PathBuf},
    process, thread,
};

#[cfg(windows)]
use windows::{
    Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE,
        EVENTLOG_WARNING_TYPE, RegisterEventSourceW, ReportEventW,
    },
    core::{PCWSTR, w},
};

#[cfg(windows)]
use crate::constants::EVENTLOG_MESSAGE_ID;
use crate::{
    paths::{app_data_dir, config_path, log_file_path},
    time::unix_timestamp_seconds,
};

/// Crash reports kept in the crashes folder. launchd relaunches the GUI after a crash, so a
/// build that crashes on every start would otherwise add a report each time.
const CRASH_REPORTS_KEPT: usize = 20;

/// What the panic hook records about a panic.
struct PanicReport {
    message: String,
    location: String,
    thread: String,
    backtrace: String,
}

impl PanicReport {
    fn capture(panic_info: &PanicHookInfo<'_>) -> Self {
        let payload = panic_info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("panic");
        let location = panic_info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_else(|| "unknown".to_string());
        Self {
            message: message.to_string(),
            location,
            thread: thread::current().name().unwrap_or("unnamed").to_string(),
            // Captured whatever RUST_BACKTRACE says: a login item has no environment to set
            // it in, and without frames a panic in a dependency cannot be traced back.
            backtrace: Backtrace::force_capture().to_string(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ts": log_timestamp(),
            "message": self.message,
            "location": self.location,
            "thread": self.thread,
            // `args()` panics on an argument that is not UTF-8, and a panic in the panic hook
            // aborts without a report.
            "args": env::args_os()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            "version": env!("HYPERX_BUILD_VERSION"),
            "log_path": log_file_path(),
            "config_path": config_path(),
            "backtrace": self.backtrace.lines().map(str::trim_end).collect::<Vec<_>>(),
        })
    }
}

pub(crate) fn install_panic_hook() {
    std::panic::set_hook(Box::new(|panic_info| {
        let report = PanicReport::capture(panic_info);
        let report_path = match write_crash_report(&report) {
            Ok(path) => path.display().to_string(),
            Err(error) => format!("not written: {error}"),
        };
        log_event(
            "error",
            "app.panic",
            &[
                ("message", report.message),
                ("location", report.location),
                ("thread", report.thread),
                ("report_path", report_path),
            ],
        );
    }));
}

pub(crate) fn log_event(level: &str, event: &str, fields: &[(&str, String)]) {
    let path = log_file_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut object = serde_json::Map::new();
    object.insert("ts".to_string(), serde_json::Value::String(log_timestamp()));
    object.insert(
        "level".to_string(),
        serde_json::Value::String(level.to_string()),
    );
    object.insert(
        "event".to_string(),
        serde_json::Value::String(event.to_string()),
    );
    object.insert(
        "pid".to_string(),
        serde_json::Value::Number(serde_json::Number::from(process::id())),
    );
    for (key, value) in fields {
        object.insert((*key).to_string(), serde_json::Value::String(value.clone()));
    }

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        // One write per line: `writeln!` may issue several, and lines logged at the same
        // moment from different threads then interleave into invalid JSON.
        let line = format!("{}\n", serde_json::Value::Object(object));
        let _ = file.write_all(line.as_bytes());
    }

    // macOS has no Event Viewer counterpart wired up; the log file is the only sink there.
    #[cfg(windows)]
    if should_write_event_log(level, event) {
        write_windows_event(level, event, fields);
    }
}

#[cfg(windows)]
fn should_write_event_log(level: &str, event: &str) -> bool {
    matches!(level, "warn" | "error")
        || matches!(event, "app.start" | "app.exit" | "gui.start" | "gui.exit")
}

#[cfg(windows)]
fn write_windows_event(level: &str, event: &str, fields: &[(&str, String)]) {
    let event_type = match level {
        "error" => EVENTLOG_ERROR_TYPE,
        "warn" => EVENTLOG_WARNING_TYPE,
        _ => EVENTLOG_INFORMATION_TYPE,
    };

    let mut lines = vec![
        format!("event={event}"),
        format!("level={level}"),
        format!("pid={}", process::id()),
        format!("log_path={}", log_file_path().display()),
    ];
    for (key, value) in fields {
        lines.push(format!("{key}={value}"));
    }
    let message = lines.join("\r\n");
    let wide_message = message.encode_utf16().chain([0]).collect::<Vec<_>>();
    let strings = [PCWSTR(wide_message.as_ptr())];

    // SAFETY: the source name is a static null-terminated wide literal; strings points at
    // wide_message, a null-terminated UTF-16 buffer that outlives ReportEventW, and the
    // handle returned by RegisterEventSourceW is deregistered exactly once before leaving.
    unsafe {
        if let Ok(handle) = RegisterEventSourceW(None, w!("HyperXMicLite")) {
            let _ = ReportEventW(
                handle,
                event_type,
                0,
                EVENTLOG_MESSAGE_ID,
                None,
                0,
                Some(&strings),
                None,
            );
            let _ = DeregisterEventSource(handle);
        }
    }
}

fn write_crash_report(report: &PanicReport) -> Result<PathBuf, String> {
    let dir = app_data_dir().join("crashes");
    fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let path = dir.join(format!("panic-{}.json", unix_timestamp_seconds()));
    fs::write(
        &path,
        serde_json::to_string_pretty(&report.to_json()).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("{}: {error}", path.display()))?;
    if let Err(error) = prune_crash_reports(&dir, CRASH_REPORTS_KEPT) {
        log_event(
            "warn",
            "app.panic.prune.error",
            &[("message", format!("{}: {error}", dir.display()))],
        );
    }
    Ok(path)
}

/// Delete all but the newest `keep` crash reports. Their names carry the Unix time in
/// seconds, which stays ten digits long until 2286, so name order is age order.
fn prune_crash_reports(dir: &Path, keep: usize) -> io::Result<()> {
    // An entry that cannot be read cannot be deleted either; skip it rather than stop.
    let mut reports = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| is_crash_report(path))
        .collect::<Vec<_>>();
    reports.sort();
    let excess = reports.len().saturating_sub(keep);
    // Attempt every deletion, so one stuck report does not keep the rest; report the first
    // failure.
    let failures = reports[..excess]
        .iter()
        .filter_map(|path| fs::remove_file(path).err())
        .collect::<Vec<_>>();
    failures.into_iter().next().map_or(Ok(()), Err)
}

fn is_crash_report(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("panic-") && name.ends_with(".json"))
}

pub(crate) fn log_timestamp() -> String {
    let seconds = unix_timestamp_seconds();
    format!("{seconds}")
}

pub(crate) fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names = fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.expect("dir entry").file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn pruning_keeps_the_newest_reports_and_leaves_other_files_alone() {
        let dir = TempDir::new();
        for seconds in [1794307463, 1794836709, 1795019312, 1795182150] {
            fs::write(dir.path().join(format!("panic-{seconds}.json")), "{}").expect("write");
        }
        fs::write(dir.path().join("notes.txt"), "").expect("write");

        prune_crash_reports(dir.path(), 2).expect("prune");

        assert_eq!(
            file_names(dir.path()),
            [
                "notes.txt",
                "panic-1795019312.json",
                "panic-1795182150.json"
            ]
        );
    }

    #[test]
    fn a_report_that_cannot_be_deleted_does_not_keep_the_others() {
        let dir = TempDir::new();
        // remove_file refuses a directory, standing in for a report it cannot delete.
        fs::create_dir(dir.path().join("panic-1000000001.json")).expect("mkdir");
        for seconds in [1000000002, 1000000003] {
            fs::write(dir.path().join(format!("panic-{seconds}.json")), "{}").expect("write");
        }

        let result = prune_crash_reports(dir.path(), 1);

        assert!(result.is_err(), "the failed deletion is still reported");
        assert_eq!(
            file_names(dir.path()),
            ["panic-1000000001.json", "panic-1000000003.json"]
        );
    }

    #[test]
    fn report_names_the_thread_and_lists_the_backtrace_line_by_line() {
        let report = PanicReport {
            message: "boom".to_string(),
            location: "src/audio/mod.rs:338".to_string(),
            thread: "main".to_string(),
            backtrace: "   0: first::frame\n   1: second::frame\n".to_string(),
        };

        let json = report.to_json();

        assert_eq!(json["message"], "boom");
        assert_eq!(json["thread"], "main");
        assert_eq!(
            json["backtrace"],
            serde_json::json!(["   0: first::frame", "   1: second::frame"])
        );
    }
}
