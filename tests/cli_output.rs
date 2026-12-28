//! Runs the program the way a shell does when its output goes to a file or another program.

use std::{env, fs, path::PathBuf, process::Command};

/// A home folder of its own, so the program does not write to the user's log.
fn scratch_home() -> PathBuf {
    let home = env::temp_dir().join(format!("hyperx-mic-lite-cli-{}", std::process::id()));
    fs::create_dir_all(&home).expect("create the scratch home folder");
    home
}

#[test]
fn output_can_be_redirected() {
    let home = scratch_home();

    let output = Command::new(env!("CARGO_BIN_EXE_hyperx-mic-lite"))
        .args(["logs", "path"])
        .env("HOME", &home)
        .env("APPDATA", &home)
        .output()
        .expect("run the program");

    let _ = fs::remove_dir_all(&home);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(printed.trim_end().ends_with("app.log"), "{printed:?}");
}
