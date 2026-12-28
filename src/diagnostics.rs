mod redaction;

use std::{
    env,
    fmt::Display,
    fs,
    path::{Path, PathBuf},
    process,
};

use serde::Serialize;

use self::redaction::{redact_json_value, redact_log, shorten_home};
use crate::{
    audio::{list_capture_devices, mic_status},
    constants::APP_NAME,
    hid_caps::hid_caps_for_path,
    lighting::{
        detect_lighting_device, hid_api, is_supported_lighting_device, lighting_device_score,
    },
    log_file::{MAX_LOG_BYTES, older_log_path, read_tail},
    logging::{log_event, log_timestamp},
    paths::{app_data_dir, config_path, log_file_path},
    time::unix_timestamp_seconds,
};
pub(crate) fn run_diagnostics_command(args: &[String]) {
    if args.is_empty() {
        diagnostics_usage();
        process::exit(2);
    }

    let result = match args[0].as_str() {
        "export" => {
            let destination = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(default_diagnostics_dir);
            export_diagnostics_bundle(&destination).map(|()| {
                println!("Exported diagnostics bundle to {}", destination.display());
            })
        }
        _ => {
            diagnostics_usage();
            process::exit(2);
        }
    };

    if let Err(error) = result {
        eprintln!("{error}");
        log_event("error", "diagnostics.export.error", &[("message", error)]);
        process::exit(1);
    }
}

fn diagnostics_usage() {
    eprintln!("Usage:\n  hyperx-mic-lite diagnostics export [directory]");
}

pub(crate) fn default_diagnostics_dir() -> PathBuf {
    app_data_dir()
        .join("diagnostics")
        .join(format!("diagnostics-{}", unix_timestamp_seconds()))
}

pub(crate) fn export_diagnostics_bundle(destination: &Path) -> Result<(), String> {
    write_bundle(destination, collect_bundle())?;
    log_event(
        "info",
        "diagnostics.export",
        &[("path", destination.display().to_string())],
    );
    Ok(())
}

/// What goes into one file of the bundle, before redaction.
enum Content {
    Json(serde_json::Value),
    Log(String),
}

impl Content {
    fn redacted(self) -> Result<String, String> {
        match self {
            Self::Json(value) => serde_json::to_string_pretty(&redact_json_value(value))
                .map_err(|error| error.to_string()),
            Self::Log(text) => Ok(redact_log(&text)),
        }
    }
}

/// Write the files. Each of them is redacted here, so that none can be forgotten.
fn write_bundle(destination: &Path, files: Vec<(String, Content)>) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|error| format!("{}: {error}", destination.display()))?;
    for (name, content) in files {
        let path = destination.join(name);
        fs::write(&path, content.redacted()?)
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

fn collect_bundle() -> Vec<(String, Content)> {
    let json = |name: &str, value| (name.to_string(), Content::Json(value));
    let mut files = vec![
        json("manifest.json", manifest(env::home_dir().as_deref())),
        json("config.redacted.json", saved_config()),
        json("audio-devices.json", value_or_error(list_capture_devices())),
        json("mic-status.json", value_or_error(mic_status())),
        json("lighting-hid.json", collect_lighting_hid_diagnostics()),
    ];
    // The background service, and so its health file, only exists on Windows.
    #[cfg(windows)]
    files.push(json(
        "service-health.json",
        value_or_error(crate::service::read_service_health()),
    ));
    files.extend(collect_logs());
    files
}

fn manifest(home: Option<&Path>) -> serde_json::Value {
    let shorten = |path: &Path| shorten_home(path, home);
    serde_json::json!({
        "schema_version": 1,
        "app": APP_NAME,
        "version": env!("HYPERX_BUILD_VERSION"),
        "generated_at": log_timestamp(),
        "binary": env::current_exe().map(|path| shorten(&path)).unwrap_or_default(),
        "config_path": shorten(&config_path()),
        "log_path": shorten(&log_file_path()),
    })
}

fn saved_config() -> serde_json::Value {
    let parsed = fs::read_to_string(config_path())
        .map_err(|error| error.to_string())
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(&text).map_err(|error| error.to_string())
        });
    value_or_error(parsed)
}

fn value_or_error<T: Serialize>(result: Result<T, impl Display>) -> serde_json::Value {
    match result {
        Ok(value) => serde_json::json!(value),
        Err(error) => serde_json::json!({ "error": error.to_string() }),
    }
}

/// The current log and the one before it, as far as there are any.
fn collect_logs() -> Vec<(String, Content)> {
    let current = log_file_path();
    [older_log_path(&current), current]
        .iter()
        .filter(|path| path.exists())
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            let text = read_tail(path, MAX_LOG_BYTES)
                .unwrap_or_else(|error| format!("This log could not be read: {error}"));
            Some((name, Content::Log(text)))
        })
        .collect()
}

fn collect_lighting_hid_diagnostics() -> serde_json::Value {
    let api = match hid_api() {
        Ok(api) => api,
        Err(error) => return serde_json::json!({ "error": error.to_string() }),
    };

    let devices = api
        .device_list()
        .filter(|device| is_supported_lighting_device(device))
        .map(|device| {
            let caps = match hid_caps_for_path(device.path()) {
                Ok(caps) => serde_json::json!({
                    "input_report_bytes": caps.input_report_bytes,
                    "output_report_bytes": caps.output_report_bytes,
                    "feature_report_bytes": caps.feature_report_bytes,
                    "input_button_caps": caps.input_button_caps,
                    "input_value_caps": caps.input_value_caps,
                    "output_button_caps": caps.output_button_caps,
                    "output_value_caps": caps.output_value_caps,
                    "feature_button_caps": caps.feature_button_caps,
                    "feature_value_caps": caps.feature_value_caps,
                }),
                Err(error) => serde_json::json!({ "error": error }),
            };

            serde_json::json!({
                "vendor_id": format!("{:04x}", device.vendor_id()),
                "product_id": format!("{:04x}", device.product_id()),
                "interface": device.interface_number(),
                "usage_page": format!("{:04x}", device.usage_page()),
                "usage": format!("{:04x}", device.usage()),
                "manufacturer": device.manufacturer_string().unwrap_or(""),
                "product": device.product_string().unwrap_or(""),
                "score": {
                    "tuple": format!("{:?}", lighting_device_score(device)),
                },
                "caps": caps,
            })
        })
        .collect::<Vec<_>>();

    serde_json::json!({
        "detected": detect_lighting_device(),
        "interfaces": devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use serde_json::json;

    #[test]
    fn no_file_of_the_bundle_names_the_user_or_the_device() {
        // Arrange
        let dir = TempDir::new();
        let device = json!([{ "id": "endpoint-marker", "name": "QuadCast S" }]);
        let health = json!({ "last_error": "/Users/home-marker/config.json: not found" });
        let log = "{\"event\":\"config.import\",\"source\":\"/Users/home-marker/a.json\"}\n";
        let files = vec![
            ("audio-devices.json".to_string(), Content::Json(device)),
            ("service-health.json".to_string(), Content::Json(health)),
            ("app.log".to_string(), Content::Log(log.to_string())),
        ];

        // Act
        write_bundle(dir.path(), files).expect("write the bundle");

        // Assert
        for name in ["audio-devices.json", "service-health.json", "app.log"] {
            let text = fs::read_to_string(dir.path().join(name)).expect("read");
            assert!(!text.contains("marker"), "{name}: {text}");
        }
    }

    #[test]
    fn the_manifest_shows_paths_without_the_home_folder() {
        let config = config_path();
        let home = config.ancestors().nth(2).expect("a folder above the app's");

        // Looked at as it is and as it is written: the redaction must leave it readable.
        for manifest in [
            manifest(Some(home)),
            redact_json_value(manifest(Some(home))),
        ] {
            let expected = Path::new("~").join(APP_NAME).join("config.json");
            assert_eq!(manifest["config_path"], expected.display().to_string());
        }
    }
}
