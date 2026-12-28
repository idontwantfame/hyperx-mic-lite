use std::{
    path::{Path, PathBuf},
    process,
};

use crate::{
    config::{AppConfig, ConfigStore, load_config_from_path, load_or_create_config},
    logging::log_event,
    paths::config_path,
};

const INCLUDE_SECRETS_FLAG: &str = "--include-secrets";

pub(crate) fn run_config_command(args: &[String]) {
    if args.is_empty() {
        config_usage();
        process::exit(2);
    }

    let result = match args[0].as_str() {
        "path" => {
            println!("{}", config_path().display());
            Ok(())
        }
        "dump" => dump_config(&args[1..]),
        "export" => export_config(&args[1..]),
        "import" => import_config(&args[1..]),
        "validate" => validate_config(&args[1..]),
        "reset" => reset_config(),
        _ => {
            config_usage();
            process::exit(2);
        }
    };

    if let Err(error) = result {
        eprintln!("{error}");
        process::exit(1);
    }
}

fn config_usage() {
    eprintln!(
        "Usage:\n\
  hyperx-mic-lite config path\n\
  hyperx-mic-lite config dump [--include-secrets]\n\
  hyperx-mic-lite config export <file> [--include-secrets]\n\
  hyperx-mic-lite config import <file>\n\
  hyperx-mic-lite config validate [file]\n\
  hyperx-mic-lite config reset"
    );
}

/// Split off the flag that keeps the broker password in the output.
fn split_secrets_flag(args: &[String]) -> (Vec<&str>, bool) {
    let (flags, rest): (Vec<&str>, Vec<&str>) = args
        .iter()
        .map(String::as_str)
        .partition(|arg| *arg == INCLUDE_SECRETS_FLAG);
    (rest, !flags.is_empty())
}

fn dump_config(args: &[String]) -> Result<(), String> {
    let (rest, include_secrets) = split_secrets_flag(args);
    if !rest.is_empty() {
        return Err(format!(
            "Usage: hyperx-mic-lite config dump [{INCLUDE_SECRETS_FLAG}]"
        ));
    }
    let config = load_or_create_config().map_err(|error| error.to_string())?;
    if include_secrets {
        return print_config_json(&config);
    }
    note_missing_password(&config);
    print_config_json(&config.without_secrets())
}

fn export_config(args: &[String]) -> Result<(), String> {
    let (rest, include_secrets) = split_secrets_flag(args);
    let [destination] = rest[..] else {
        return Err(format!(
            "Usage: hyperx-mic-lite config export <file> [{INCLUDE_SECRETS_FLAG}]"
        ));
    };
    let store = ConfigStore::current_user();
    store
        .export(Path::new(destination), include_secrets)
        .map_err(|error| error.to_string())?;
    println!("Exported config to {destination}");
    if !include_secrets {
        note_missing_password(&store.load().map_err(|error| error.to_string())?);
    }
    Ok(())
}

/// On stderr, so that piping the output of `config dump` still gives plain JSON.
fn note_missing_password(config: &AppConfig) {
    if config.clone().without_secrets() != *config {
        eprintln!("The MQTT password is left out. Add {INCLUDE_SECRETS_FLAG} to include it.");
    }
}

fn import_config(args: &[String]) -> Result<(), String> {
    let [source] = args else {
        return Err("Usage: hyperx-mic-lite config import <file>".to_string());
    };
    ConfigStore::current_user()
        .import(Path::new(source))
        .map_err(|error| error.to_string())?;
    println!("Imported config from {source}");
    Ok(())
}

fn validate_config(args: &[String]) -> Result<(), String> {
    let path = match args {
        [file] => PathBuf::from(file),
        _ => config_path(),
    };
    load_config_from_path(&path).map_err(|error| error.to_string())?;
    println!("Config is valid: {}", path.display());
    Ok(())
}

fn reset_config() -> Result<(), String> {
    ConfigStore::current_user()
        .replace(&AppConfig::default())
        .map_err(|error| error.to_string())?;
    log_event("info", "config.reset", &[]);
    println!("Reset config to defaults at {}", config_path().display());
    Ok(())
}

fn print_config_json(config: &AppConfig) -> Result<(), String> {
    let text = serde_json::to_string_pretty(config).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secrets_flag_may_stand_anywhere() {
        let args = ["--include-secrets", "file.json"].map(String::from);
        let reversed = ["file.json", "--include-secrets"].map(String::from);

        assert_eq!(split_secrets_flag(&args), (vec!["file.json"], true));
        assert_eq!(split_secrets_flag(&reversed), (vec!["file.json"], true));
        assert_eq!(split_secrets_flag(&args[1..]), (vec!["file.json"], false));
    }
}
