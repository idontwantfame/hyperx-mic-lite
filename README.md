# HyperX Mic Lite

Lightweight Windows and macOS control software for the HyperX QuadCast S. It replaces the useful microphone, lighting, startup, diagnostics, service, and Home Assistant pieces without needing the full NGENUITY stack.

![HyperX Mic Lite GUI](assets/hyperx-mic-lite.png)

## Features

- Native Windows GUI for audio, lighting, device status, tray behavior, config import/export, diagnostics, and MQTT settings.
- Microphone mute/unmute/toggle and input volume control through Windows Core Audio.
- QuadCast S USB Audio Class topology controls for mic volume, mic monitoring, headphone volume, and mute toggles.
- Physical mute and polar-pattern HID event monitoring.
- Live USB connect/disconnect detection. Plugging the mic in or pulling it out is picked up while the app runs, and status, lighting HID, the input meter, and MQTT availability reattach on their own — including when the app starts with the mic unplugged.
- Lighting writer for Solid, Wave, Cycle, Pulse, Blink, Lightning, and VU Meter effects.
- 16-cell lighting frame rendering, top/bottom/all targets, optional split-layer effects, and explicit `Save to Mic`.
- VU Meter lighting using direct input capture with smoothed flame-style output.
- Per-user GUI startup, close/minimize-to-tray behavior, and saved window position.
- Tray icon that is slashed while the mic is muted, with a right-click menu to mute or unmute, turn the lights on or off, pick the effect, open the window, and exit.
- Structured app logs, panic reports, diagnostics bundle export, and Windows Event Viewer source registration.
- Optional Windows service for boot-time audio restore and service health reporting.
- Optional MQTT and Home Assistant MQTT discovery for read/write control.

## Supported Device

The app targets the HyperX QuadCast S lighting controller:

- USB VID: `0951`
- USB PID: `171f`

Audio controls use the current Windows default communications capture endpoint plus QuadCast S USB topology controls where available. If Windows points at the wrong default microphone, the GUI shows a warning.

## Quick Start

Build the release binary:

```powershell
cargo build --release --locked
```

Run the GUI:

```powershell
.\target\release\hyperx-mic-lite.exe
```

Running with no arguments starts the GUI. If launched from a terminal, it also prints useful command examples.

On macOS, build the app bundle instead (see [macOS](#macos)):

```sh
scripts/bundle-macos.sh
open "dist/HyperX Mic Lite.app"
```

The CLI commands below work the same on macOS with `./target/release/hyperx-mic-lite`, or with the binary inside the bundle at `"dist/HyperX Mic Lite.app/Contents/MacOS/hyperx-mic-lite"`.

## Useful CLI Commands

```powershell
.\target\release\hyperx-mic-lite.exe help
.\target\release\hyperx-mic-lite.exe status
.\target\release\hyperx-mic-lite.exe list
.\target\release\hyperx-mic-lite.exe mute
.\target\release\hyperx-mic-lite.exe unmute
.\target\release\hyperx-mic-lite.exe toggle
.\target\release\hyperx-mic-lite.exe volume 75
```

Lighting:

```powershell
.\target\release\hyperx-mic-lite.exe lighting-detect
.\target\release\hyperx-mic-lite.exe lighting-hid-dump
.\target\release\hyperx-mic-lite.exe hid-monitor 30
.\target\release\hyperx-mic-lite.exe level-monitor 10
.\target\release\hyperx-mic-lite.exe lighting-solid 00ff00 10
.\target\release\hyperx-mic-lite.exe lighting-effect wave forever
.\target\release\hyperx-mic-lite.exe lighting-effect vu_meter 30
.\target\release\hyperx-mic-lite.exe lighting-save --packet-log
```

Config and logs:

```powershell
.\target\release\hyperx-mic-lite.exe config path
.\target\release\hyperx-mic-lite.exe config dump
.\target\release\hyperx-mic-lite.exe config export .\hyperx-config.json
.\target\release\hyperx-mic-lite.exe config import .\hyperx-config.json
.\target\release\hyperx-mic-lite.exe config validate
.\target\release\hyperx-mic-lite.exe logs path
.\target\release\hyperx-mic-lite.exe logs tail 100
```

`config dump` and `config export` leave the MQTT password out and say so; add `--include-secrets` to include it. Importing a file without a password keeps the saved one, as long as it is for the same broker and user. An export cannot replace the app's own settings file.

The settings file can be changed while the app runs, by a text editor or by `config import`: the app takes over what changed. A file that cannot be read is kept as `config.invalid.<time>.json`, and `config import` and `config reset` keep the earlier settings as `config.backup.<time>.json`.

`lighting-effect` ends with an error for an effect it does not know.

Diagnostics:

```powershell
.\target\release\hyperx-mic-lite.exe diagnostics export
.\target\release\hyperx-mic-lite.exe eventlog register
.\target\release\hyperx-mic-lite.exe eventlog status
```

`eventlog register` should be run from an elevated terminal once if you want friendly Event Viewer messages. It uses the program copy in Program Files, and creates it if there is none. `service install` also registers the provider.

## GUI

The GUI is the normal way to use the app. It includes:

- Audio controls and input level meter.
- Lighting controls, targets, color swatches, split top/bottom effects, Apply, Stop Stream, and Save to Mic.
- Physical polar-pattern display.
- Device status warnings for missing lighting HID, wrong default microphone, unsupported input meter, and write failures.
- Settings menu for tray behavior, mute-on-start, MQTT settings, config import/export, diagnostics export, and log tailing.

Only one copy of the GUI runs at a time. Starting it again brings the window of the running copy to the front.

The microphone has two mutes: the one of the operating system, which the app switches, and its own, which the button on its top switches. The app shows "Muted" while either is on. If only the button's mute is left, it says so, because only another tap ends that one.

"Show mute state" turns the lights red while the microphone is muted; the effect returns afterwards. Without a running effect the lights turn green when you unmute.

Lighting streams run while the app is open. Persistent device writes are explicit: normal Apply does not write the preset into microphone memory; `Save to Mic` does.

## MQTT And Home Assistant

MQTT is optional and disabled by default. Configure it from the GUI settings menu or by editing the JSON config.

Supported broker URL schemes:

- `mqtt://` or `tcp://` for plain MQTT.
- `mqtts://` or `ssl://` for TLS using system root certificates.
- `ws://` for WebSocket.
- `wss://` for secure WebSocket.

Without a port in the URL, the app uses 1883 for MQTT, 8883 for TLS, 80 for WebSocket and 443 for secure WebSocket. `mqtt://`, `tcp://` and `ws://` send the password unencrypted, and the settings window warns about it. The password is stored as plain text in the settings file, which other standard accounts on the computer cannot read.

The settings window shows whether the app is connected. If the broker cannot be reached, the app keeps trying.

Example config:

```json
{
  "mqtt": {
    "enabled": true,
    "url": "mqtt://192.168.0.24:1883",
    "client_id": "hyperx-mic-lite",
    "username": "hyperx-mic-lite",
    "password": "hyperx-mic-lite",
    "base_topic": "hyperx_mic_lite/quadcast_s",
    "discovery_prefix": "homeassistant",
    "home_assistant_discovery": true,
    "retain_state": true,
    "qos": 1,
    "keep_alive_secs": 30,
    "clean_session": true
  }
}
```

State topics are published under:

```text
hyperx_mic_lite/quadcast_s/state/...
```

Command topics are subscribed under:

```text
hyperx_mic_lite/quadcast_s/command/...
```

Writable command keys:

- `mute`
- `mic_volume`
- `mic_monitoring`
- `headphone_volume`
- `effect`
- `target`
- `brightness`
- `speed`
- `live_when_muted`
- `apply`
- `stop`
- `save`

Commands sent with the retain flag are ignored, because the broker would repeat them at every connection. `save` works at most once in 10 seconds, to protect the microphone's memory. `mic_monitoring` and `headphone_volume` are published only once they have been read from the microphone.

When Home Assistant discovery is enabled, the app publishes MQTT discovery entities for switches, number sliders, sensors, selects, and buttons. They are unavailable while the app is not connected or the microphone is unplugged; only "Device State" stays available then, to say so.

## Startup

Turn startup on or off from **Settings → Start at login** (**Start with Windows** on Windows) or from the same entry in the tray / menu bar menu. Hovering the checkbox shows which program the login item starts. The same per-user entry is available from the command line and does not need admin:

```powershell
.\target\release\hyperx-mic-lite.exe startup install
.\target\release\hyperx-mic-lite.exe startup install --normal
.\target\release\hyperx-mic-lite.exe startup status
.\target\release\hyperx-mic-lite.exe startup uninstall
```

Default startup mode is minimized. Use `--normal` to open visibly at login.

On Windows this writes the per-user `Run` registry key. On macOS it writes the LaunchAgent `~/Library/LaunchAgents/local.hyperx-mic-lite.gui.plist`, which launches whichever binary turned it on, so do that from the app bundle you intend to keep. Both take effect at the next login.

The checkbox and the menu entry always set up the minimized form, for the binary that is running; use the command line for `--normal`.

On macOS the LaunchAgent also relaunches the app if it crashes (at most every 30 seconds), but not after you choose Quit. Turning startup off takes effect for this too right away, even though launchd keeps the job loaded until logout: a relaunch of a removed login item quits at once. A LaunchAgent written by an older version lacks the relaunch; turn startup off and on again to rewrite it.

A crash writes a report with a backtrace to the `crashes` folder in the app data directory (see [Diagnostics And Logs](#diagnostics-and-logs)); the newest 20 are kept.

## Windows Service

Windows only; `service` and `eventlog` report an error on macOS.

The service is intentionally narrow. It owns boot-time microphone restore, lifecycle/status, health heartbeat, and Event Viewer setup. The logged-in user session owns GUI rendering, tray behavior, interactive lighting streams, and HID events used by the UI.

```powershell
.\target\release\hyperx-mic-lite.exe service install
.\target\release\hyperx-mic-lite.exe service restore on
.\target\release\hyperx-mic-lite.exe service start
.\target\release\hyperx-mic-lite.exe service status
.\target\release\hyperx-mic-lite.exe service plan
.\target\release\hyperx-mic-lite.exe service stop
.\target\release\hyperx-mic-lite.exe service uninstall
```

Install/uninstall normally require an elevated terminal. Windows services run in Session 0, so they do not show desktop UI.

`service install` copies the program to `C:\Program Files\HyperXMicLite` and runs that copy, because the service has full rights on the machine and only administrators can replace files there. After updating the app, run `service install` again to update the copy; this also repairs a service installed by version 1.2.1 or older, which runs from wherever the program was at the time. `service status` shows as `protected_location` whether that is still the case.

`service restore on` makes the service set the saved input volume and the "mute on start" choice at boot. It uses the settings of the user who installed the service. If an administrator installs it for someone else, name that user's file: `service install --config C:\Users\<name>\AppData\Roaming\HyperXMicLite\config.json`. That user then runs `service restore on`. For safety the service does not follow links in that path. The service waits up to two minutes after boot for the microphone to appear.

## Diagnostics And Logs

The app writes structured JSONL logs under the user app data directory: `%APPDATA%\HyperXMicLite` on Windows, `~/Library/Application Support/HyperXMicLite` on macOS. Diagnostics export includes:

- Manifest with app version and paths, where your home folder is shown as `~`.
- Redacted config.
- The app log and the one before it.
- Service health JSON (Windows).
- Audio device/status JSON.
- HID interface details for supported lighting interfaces (report sizes on Windows).

MQTT user names, passwords, tokens, secrets, local paths, and device IDs are redacted in every file of a diagnostics export. Device names, the broker address and MQTT topics are not.

When `app.log` reaches 5 MB it is renamed to `app.1.log`, which replaces the previous one, and a new log begins.

## macOS

Requirements: macOS 11 or later, a Rust toolchain, and the Xcode command line tools (`xcode-select --install`). The bundle script uses only tools that ship with macOS.

```sh
scripts/bundle-macos.sh                      # dist/HyperX Mic Lite.app for this Mac
scripts/bundle-macos.sh --universal --zip    # Apple silicon + Intel, plus a zip
```

`--universal` needs both targets: `rustup target add aarch64-apple-darwin x86_64-apple-darwin`.

Run the GUI from the bundle rather than the bare binary. The bundle carries the microphone usage description macOS requires before the input meter and VU Meter lighting can read the mic; on first launch macOS asks for microphone access. The bundle is ad-hoc signed and not notarized, so a downloaded copy has to be opened once with right-click > Open.

How the platforms differ:

- Audio controls use CoreAudio. macOS shows the QuadCast S as two devices with the same name, an input and an output, and exposes the same USB Audio Class controls as properties: mic level and mute on the input, monitoring (sidetone) as the play-through level and mute, and headphone level and mute on the output. Levels are written in dB over the same ranges as on Windows.
- Lighting packets go to the controller as raw USB `SET_REPORT` control transfers through IOUSBHost. macOS's HID driver declines the lighting interface (it has no interrupt-in endpoint), so hidapi cannot see it there. Mute and polar-pattern button events still come through hidapi.
- The GUI runs as a menu bar app: there is no Dock icon. The menu bar mic is slashed while the mic is muted, and its menu mutes or unmutes, turns the lights on or off, picks the effect, opens the window, and quits. "Keep running in the menu bar" (the Windows "Minimize to tray" setting) decides whether closing the window hides it or quits. "Open logs" opens the log in Console.app.
- There is no background service, Event Viewer source, or input endpoint meter; the meter always reads from the capture stream.

## Developer Notes

The project builds on Windows and macOS. Platform code lives in per-platform modules (`audio/wasapi.rs` and `audio/core_audio.rs`, `devices/`, `tray/`, `startup/`, `lighting_port/`) behind the same functions.

Recommended local toolchain:

```powershell
cargo fmt --all -- --check
cargo check --all-targets --locked
cargo test --all-targets --locked
cargo build --release --locked
```

The build script embeds `resources/hyperx_messages.mc` when `windmc` and `windres` are available on PATH. If those tools are missing, the app still builds and Event Viewer falls back to registered provider records.

## Release Process

Use the `Release` GitHub Actions workflow. It releases the snapshot version that `master` has, and you choose which part of the version to raise for the next snapshot: `patch`, `minor` or `major`. The workflow tests that commit and builds the Windows program and a universal macOS app bundle from it, with zip packages and SHA-256 checksum files. Only when all of that worked does it commit `Release vX.Y.Z`, tag it, commit the next snapshot version, and publish the GitHub Release. If publishing is the only step that failed, choose "Re-run failed jobs".

The programs are not signed with a paid certificate, so Windows and macOS warn about an unknown publisher. Instead, each zip gets an attestation that proves this repository's workflow built it. Check a download with the [GitHub CLI](https://cli.github.com):

```sh
gh attestation verify hyperx-mic-lite-vX.Y.Z-windows-x86_64-msvc.zip --repo idontwantfame/hyperx-mic-lite
```

Release artifacts:

- `hyperx-mic-lite-vX.Y.Z-windows-x86_64-msvc.zip`
- `hyperx-mic-lite-vX.Y.Z-windows-x86_64-msvc.zip.sha256`
- `hyperx-mic-lite-vX.Y.Z-macos-universal.zip`
- `hyperx-mic-lite-vX.Y.Z-macos-universal.zip.sha256`

The Windows zip contains only `hyperx-mic-lite.exe`; the macOS zip contains `HyperX Mic Lite.app`.

## Protocol Notes

The `captures/` directory documents USBPcap/Wireshark analysis for native lighting, audio slider, mode dial, save, reset-default, and startup-only behavior. Reset-default is intentionally documented but not implemented because the capture did not isolate a safe reset command.
