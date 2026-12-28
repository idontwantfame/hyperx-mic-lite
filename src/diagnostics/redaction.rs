//! Takes out of the diagnostics what identifies the user or gives access to something.

use std::path::Path;

use serde_json::Value;

const REDACTED: &str = "<redacted>";

/// Redact a JSON value: sensitive fields as a whole, and paths and credentials in any text.
pub(super) fn redact_json_value(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let value = redact_field(&key, value);
                    (key, value)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.into_iter().map(redact_json_value).collect()),
        Value::String(text) => Value::String(redact_text(&text)),
        other => other,
    }
}

/// Redact a log, which has one JSON object per line.
pub(super) fn redact_log(log: &str) -> String {
    log.lines()
        .map(|line| match serde_json::from_str::<Value>(line) {
            Ok(entry) => format!("{}\n", redact_json_value(entry)),
            Err(_) => format!("{}\n", redact_text(line)),
        })
        .collect()
}

/// `path` with the home folder, which names the user, written as `~`.
pub(super) fn shorten_home(path: &Path, home: Option<&Path>) -> String {
    home.filter(|home| home.parent().is_some())
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |rest| Path::new("~").join(rest).display().to_string(),
        )
}

fn redact_field(key: &str, value: Value) -> Value {
    let key = key.to_ascii_lowercase();
    let text = value.as_str().unwrap_or_default();
    let is_shortened = key.ends_with("path") && (text.starts_with("~/") || text.starts_with(r"~\"));
    // Without a value there is nothing to hide, and that can matter in support.
    if !value.is_null() && !is_shortened && is_sensitive(&key) {
        return Value::String(REDACTED.to_string());
    }
    // An address that lacks its scheme can still have a login.
    if key.ends_with("url")
        && !text.contains("://")
        && let Some(at) = text.rfind('@')
    {
        return Value::String(format!("{REDACTED}@{}", &text[at + 1..]));
    }
    redact_json_value(value)
}

fn is_sensitive(key: &str) -> bool {
    // The same for every microphone of this model.
    let names_a_product = key.ends_with("vendor_id") || key.ends_with("product_id");
    let names_a_device = key == "id" || key.ends_with("_id") || key.contains("endpoint_id");
    (names_a_device && !names_a_product)
        || ["path", "username", "password", "token", "secret"]
            .iter()
            .any(|word| key.contains(word))
}

fn redact_text(text: &str) -> String {
    redact_paths(&redact_url_credentials(text))
}

/// Broker URLs may embed credentials (scheme://user:pass@host); strip the userinfo part.
fn redact_url_credentials(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(scheme_end), Some(at)) if at > scheme_end => {
            format!("{}{REDACTED}@{}", &url[..scheme_end + 3], &url[at + 1..])
        }
        _ => url.to_string(),
    }
}

/// Replace every absolute path. Paths may contain spaces, so each one is taken to reach to
/// the `": "` in front of an error message, a double quote, or the end of the line.
fn redact_paths(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = path_start(rest) {
        redacted.push_str(&rest[..start]);
        redacted.push_str(REDACTED);
        let path = &rest[start..];
        let end = [": ", "\"", "\n"]
            .iter()
            .filter_map(|end| path.find(end))
            .min()
            .unwrap_or(path.len());
        rest = &path[end..];
    }
    redacted + rest
}

/// Where the first absolute path begins. A slash inside a word, as in a URL or an MQTT
/// topic, does not begin one.
fn path_start(text: &str) -> Option<usize> {
    let mut at_word_start = true;
    for (index, character) in text.char_indices() {
        if at_word_start && begins_path(&text[index..]) {
            return Some(index);
        }
        at_word_start = character.is_whitespace() || "\"'(=[<".contains(character);
    }
    None
}

fn begins_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let unix = bytes[0] == b'/' && bytes.get(1).is_some_and(|next| !next.is_ascii_whitespace());
    let drive = bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    unix || drive || text.starts_with(r"\\") || text.starts_with("file://")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tilde_only_excuses_a_shortened_path() {
        let redacted = redact_json_value(json!({
            "password": "~s3cret",
            "username": "~/mic",
            "config_path": "~/Library/config.json",
        }));

        assert_eq!(redacted["password"], REDACTED);
        assert_eq!(redacted["username"], REDACTED);
        assert_eq!(redacted["config_path"], "~/Library/config.json");
    }

    #[test]
    fn a_login_in_an_address_without_a_scheme_is_redacted() {
        let redacted = redact_json_value(json!({ "url": "mic:hunter2@home:1883" }));

        assert_eq!(redacted["url"], format!("{REDACTED}@home:1883"));
    }

    #[test]
    fn redacts_sensitive_keys() {
        // Arrange
        let value = json!({
            "password": "hunter2",
            "api_token": "tok",
            "client_secret": "sec",
            "config_path": "C:\\Users\\someone",
            "endpoint_id": "abc",
            "device_id": "def",
            "id": "{0.0.1.00000000}.{ab12}",
            "username": "someone",
        });

        // Act
        let redacted = redact_json_value(value);

        // Assert
        for key in [
            "password",
            "api_token",
            "client_secret",
            "config_path",
            "endpoint_id",
            "device_id",
            "id",
            "username",
        ] {
            assert_eq!(redacted[key], "<redacted>", "key {key} must be redacted");
        }
    }

    #[test]
    fn keeps_non_sensitive_keys_untouched() {
        let value = json!({ "volume": 50, "name": "QuadCast S" });

        let redacted = redact_json_value(value);

        assert_eq!(redacted["volume"], 50);
        assert_eq!(redacted["name"], "QuadCast S");
    }

    #[test]
    fn keeps_what_support_needs() {
        let value = json!({
            "vendor_id": "0951",
            "lighting_product_id": 5919,
            "username": null,
            "base_topic": "home/desk/mic",
            "log_path": "~/Library/Logs/app.log",
            "message": "read/write error on mqtt://broker:1883",
        });

        assert_eq!(redact_json_value(value.clone()), value);
    }

    #[test]
    fn traverses_nested_objects_and_arrays() {
        let value = json!({
            "mqtt": { "password": "x" },
            "entries": [ { "token": "y" }, { "plain": "z" } ],
        });

        let redacted = redact_json_value(value);

        assert_eq!(redacted["mqtt"]["password"], "<redacted>");
        assert_eq!(redacted["entries"][0]["token"], "<redacted>");
        assert_eq!(redacted["entries"][1]["plain"], "z");
    }

    #[test]
    fn redacts_credentials_embedded_in_url_values() {
        let value = json!({ "url": "mqtt://user:pass@host:1883" });

        let redacted = redact_json_value(value);

        assert_eq!(redacted["url"], "mqtt://<redacted>@host:1883");
    }

    #[test]
    fn redact_url_credentials_strips_userinfo() {
        assert_eq!(
            redact_url_credentials("mqtt://user:pass@host:1883"),
            "mqtt://<redacted>@host:1883"
        );
    }

    #[test]
    fn redact_url_credentials_leaves_plain_urls_unchanged() {
        assert_eq!(
            redact_url_credentials("mqtt://host:1883"),
            "mqtt://host:1883"
        );
    }

    #[test]
    fn redact_url_credentials_ignores_at_without_scheme() {
        assert_eq!(redact_url_credentials("user@host"), "user@host");
    }

    #[test]
    fn redacts_paths_in_any_text() {
        for (text, expected) in [
            (
                "/Users/someone/My Files/a.json: permission denied",
                "<redacted>: permission denied",
            ),
            (
                r"C:\Users\someone\config.json: access denied",
                "<redacted>: access denied",
            ),
            (
                r#""C:\Users\someone\app.exe" gui --start-minimized"#,
                r#""<redacted>" gui --start-minimized"#,
            ),
            (
                r"config import \\server\someone\a.json",
                "config import <redacted>",
            ),
            ("path=/Volumes/Work/a.json", "path=<redacted>"),
            ("see file:///Users/someone/a.json", "see <redacted>"),
        ] {
            assert_eq!(redact_text(text), expected);
        }
    }

    #[test]
    fn log_lines_are_redacted_whether_or_not_they_are_json() {
        let log = "{\"event\":\"config.export\",\"path\":\"/Users/someone/a.json\"}\n\
                   cut off /Users/someone\n";

        assert_eq!(
            redact_log(log),
            "{\"event\":\"config.export\",\"path\":\"<redacted>\"}\ncut off <redacted>\n"
        );
    }

    #[test]
    fn the_home_folder_is_shortened() {
        let home = Path::new("/Users/someone");

        assert_eq!(
            shorten_home(&home.join("app"), Some(home)),
            Path::new("~").join("app").display().to_string()
        );
        assert_eq!(shorten_home(Path::new("/opt/app"), Some(home)), "/opt/app");
        assert_eq!(
            shorten_home(Path::new("/opt/app"), Some(Path::new("/"))),
            "/opt/app"
        );
    }
}
