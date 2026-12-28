//! The command-line side of the lighting: detection, test effects and monitors.

use std::{
    process, thread,
    time::{Duration, Instant},
};

use super::{
    LightingProgram, LightingState, StreamDuration,
    buttons::{decode_hid_report, event_interfaces},
    detect_lighting_device,
    frames::build_vu_frame,
    hex_bytes, hid_api, is_supported_lighting_device, parse_rgb_hex, save_lighting_to_microphone,
    stream_lighting_program, write_lighting_frame_once,
};
use crate::{
    audio::{input_peak_value, mic_status, start_audio_peak_monitor},
    config::{AppConfig, LightingConfig, load_or_create_config},
    hid_caps::hid_caps_for_path,
    logging::log_event,
    model::{Effect, LightTarget},
};

pub(crate) fn print_lighting_detection() {
    match detect_lighting_device() {
        Some(device) => {
            log_event(
                "info",
                "lighting.detect",
                &[
                    ("vendor_id", format!("{:04x}", device.vendor_id)),
                    ("product_id", format!("{:04x}", device.product_id)),
                    ("interface", device.interface_number.to_string()),
                    ("usage_page", format!("{:04x}", device.usage_page)),
                    ("usage", format!("{:04x}", device.usage)),
                ],
            );
            println!("Lighting controller detected:");
            println!(
                "  VID:PID: {:04x}:{:04x}",
                device.vendor_id, device.product_id
            );
            println!("  Interface: {}", device.interface_number);
            println!("  Usage: {:04x}:{:04x}", device.usage_page, device.usage);
            println!("  Name: {} {}", device.manufacturer, device.product);
        }
        None => {
            log_event("warn", "lighting.detect.none", &[]);
            println!("No supported HyperX QuadCast S lighting controller was detected.");
        }
    }
}

pub(crate) fn print_lighting_hid_dump() {
    let api = match hid_api() {
        Ok(api) => api,
        Err(error) => {
            eprintln!("{error}");
            process::exit(1);
        }
    };

    for device in api
        .device_list()
        .filter(|device| is_supported_lighting_device(device))
    {
        println!(
            "{:04x}:{:04x} interface {} usage {:04x}:{:04x}",
            device.vendor_id(),
            device.product_id(),
            device.interface_number(),
            device.usage_page(),
            device.usage()
        );
        println!(
            "  {} {}",
            device.manufacturer_string().unwrap_or(""),
            device.product_string().unwrap_or("")
        );
        match hid_caps_for_path(device.path()) {
            Ok(caps) => {
                println!(
                    "  reports: input={} output={} feature={}",
                    caps.input_report_bytes, caps.output_report_bytes, caps.feature_report_bytes
                );
                println!(
                    "  caps: input-values={} output-values={} feature-values={}",
                    caps.input_value_caps, caps.output_value_caps, caps.feature_value_caps
                );
            }
            Err(error) => println!("  caps: {error}"),
        }
    }
}

pub(crate) fn run_lighting_solid(args: &[String]) {
    let (args, packet_log) = split_packet_log_flag(args);
    if args.is_empty() || args.len() > 2 {
        eprintln!("Usage: hyperx-mic-lite lighting-solid ff0066 [seconds] [--packet-log]");
        process::exit(2);
    }

    let color = parse_rgb_hex(args[0]).unwrap_or_else(|error| {
        eprintln!("{error}");
        process::exit(2);
    });

    let seconds = args
        .get(1)
        .map(|value| value.parse::<u64>())
        .transpose()
        .unwrap_or_else(|_| {
            eprintln!("Duration must be a whole number of seconds.");
            process::exit(2);
        })
        .unwrap_or(3)
        .clamp(1, 60);

    let program = LightingProgram {
        effect: Effect::Solid,
        target: LightTarget::All,
        split_layers: false,
        top_effect: Effect::Solid,
        bottom_effect: Effect::Solid,
        colors: vec![color],
        speed: 75,
        brightness: 100,
        shared_peak_bits: None,
    };

    match stream_lighting_program(
        program,
        StreamDuration::Timed(Duration::from_secs(seconds)),
        packet_log,
    ) {
        Ok(()) => {
            log_event(
                "info",
                "lighting.solid",
                &[
                    (
                        "color",
                        format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2]),
                    ),
                    ("seconds", seconds.to_string()),
                ],
            );
            println!(
                "Streamed solid color #{:02x}{:02x}{:02x} for {seconds}s",
                color[0], color[1], color[2],
            )
        }
        Err(error) => {
            log_event(
                "error",
                "lighting.solid.error",
                &[("message", error.to_string())],
            );
            eprintln!("{error}");
            process::exit(1);
        }
    }
}

const LIGHTING_EFFECT_USAGE: &str = "Usage: hyperx-mic-lite lighting-effect \
<solid|wave|cycle|pulse|blink|lightning|vu_meter> [seconds|forever] [--packet-log]";

pub(crate) fn run_lighting_effect(args: &[String]) {
    let (args, packet_log) = split_packet_log_flag(args);
    if args.is_empty() || args.len() > 2 {
        eprintln!("{LIGHTING_EFFECT_USAGE}");
        process::exit(2);
    }

    let effect = Effect::parse(args[0]).unwrap_or_else(|| {
        eprintln!("Unknown effect '{}'.\n{LIGHTING_EFFECT_USAGE}", args[0]);
        process::exit(2);
    });
    let stream_duration = args
        .get(1)
        .map(|value| parse_stream_duration(value))
        .transpose()
        .unwrap_or_else(|error| {
            eprintln!("{error}");
            process::exit(2);
        })
        .unwrap_or(StreamDuration::Forever);
    let config = load_or_create_config().unwrap_or_else(|_| AppConfig::default());
    let program = effect_program(effect, &config.lighting);

    match stream_lighting_program(program, stream_duration, packet_log) {
        Ok(()) => println!("Streamed {}", effect.label()),
        Err(error) => {
            log_event(
                "error",
                "lighting.effect.error",
                &[("message", error.to_string())],
            );
            eprintln!("{error}");
            process::exit(1);
        }
    }
}

/// The saved lighting with `effect` in place of the saved one, as the app would show it.
fn effect_program(effect: Effect, saved: &LightingConfig) -> LightingProgram {
    LightingProgram {
        split_layers: false,
        ..LightingState {
            effect,
            ..LightingState::from_config(saved)
        }
        .program(None)
    }
}

pub(crate) fn run_lighting_vu_test(args: &[String]) {
    let (args, packet_log) = split_packet_log_flag(args);
    if args.is_empty() || args.len() > 2 {
        eprintln!("Usage: hyperx-mic-lite lighting-vu-test <0-100> [seconds] [--packet-log]");
        process::exit(2);
    }

    let level = args[0].parse::<u8>().unwrap_or_else(|_| {
        eprintln!("Level must be a whole number from 0 to 100.");
        process::exit(2);
    });
    if level > 100 {
        eprintln!("Level must be a whole number from 0 to 100.");
        process::exit(2);
    }
    let seconds = args
        .get(1)
        .map(|value| value.parse::<u64>())
        .transpose()
        .unwrap_or_else(|_| {
            eprintln!("Duration must be a whole number of seconds.");
            process::exit(2);
        })
        .unwrap_or(2)
        .clamp(1, 30);

    let config = load_or_create_config().unwrap_or_else(|_| AppConfig::default());
    let frame = build_vu_frame(level as f32 / 100.0, config.lighting.brightness, 0);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        if let Err(error) = write_lighting_frame_once(frame, packet_log) {
            eprintln!("{error}");
            process::exit(1);
        }
        thread::sleep(Duration::from_millis(80));
    }
    println!("Streamed VU test level {level}% for {seconds}s");
}

pub(crate) fn run_lighting_save(args: &[String]) {
    let (args, packet_log) = split_packet_log_flag(args);
    if !args.is_empty() {
        eprintln!("Usage: hyperx-mic-lite lighting-save [--packet-log]");
        process::exit(2);
    }

    match save_lighting_to_microphone(packet_log) {
        Ok(()) => {
            log_event("info", "lighting.save.done", &[]);
            println!("Sent experimental Save to Microphone command sequence.");
        }
        Err(error) => {
            log_event(
                "error",
                "lighting.save.error",
                &[("message", error.to_string())],
            );
            eprintln!("{error}");
            process::exit(1);
        }
    }
}

fn split_packet_log_flag(args: &[String]) -> (Vec<&str>, bool) {
    let mut packet_log = false;
    let mut filtered = Vec::new();
    for arg in args {
        if arg == "--packet-log" || arg == "--verbose-hid" {
            packet_log = true;
        } else {
            filtered.push(arg.as_str());
        }
    }
    (filtered, packet_log)
}

fn parse_stream_duration(value: &str) -> Result<StreamDuration, String> {
    if value.eq_ignore_ascii_case("forever") {
        return Ok(StreamDuration::Forever);
    }
    let seconds = value
        .parse::<u64>()
        .map_err(|_| "Duration must be seconds or 'forever'.".to_string())?
        .clamp(1, 120);
    Ok(StreamDuration::Timed(Duration::from_secs(seconds)))
}

pub(crate) fn run_hid_monitor(args: &[String]) {
    if args.len() > 1 {
        eprintln!("Usage: hyperx-mic-lite hid-monitor [seconds]");
        process::exit(2);
    }

    let seconds = args
        .first()
        .map(|value| value.parse::<u64>())
        .transpose()
        .unwrap_or_else(|_| {
            eprintln!("Duration must be a whole number of seconds.");
            process::exit(2);
        })
        .unwrap_or(15)
        .clamp(1, 120);

    if let Err(error) = monitor_hid_reports(Duration::from_secs(seconds)) {
        eprintln!("{error}");
        process::exit(1);
    }
}

pub(crate) fn run_level_monitor(args: &[String]) {
    if args.len() > 1 {
        eprintln!("Usage: hyperx-mic-lite level-monitor [seconds]");
        process::exit(2);
    }

    let seconds = args
        .first()
        .map(|value| value.parse::<u64>())
        .transpose()
        .unwrap_or_else(|_| {
            eprintln!("Duration must be a whole number of seconds.");
            process::exit(2);
        })
        .unwrap_or(15)
        .clamp(1, 120);

    let capture_monitor = match start_audio_peak_monitor() {
        Ok(monitor) => {
            println!("Using direct input capture peak monitor.");
            Some(monitor)
        }
        Err(error) => {
            println!("Direct input capture unavailable: {error}");
            println!("Falling back to the endpoint meter.");
            None
        }
    };

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        if let Some(monitor) = &capture_monitor {
            println!(
                "{:>6}ms input-peak={:.3}",
                started.elapsed().as_millis(),
                monitor.peak()
            );
        } else {
            match input_peak_value() {
                Ok(peak) => println!(
                    "{:>6}ms endpoint-peak={:.3}",
                    started.elapsed().as_millis(),
                    peak
                ),
                Err(error) => println!(
                    "{:>6}ms endpoint-peak-error={error}",
                    started.elapsed().as_millis()
                ),
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn monitor_hid_reports(duration: Duration) -> Result<(), String> {
    let api = hid_api().map_err(|error| error.to_string())?;
    let mut devices = Vec::new();

    for info in event_interfaces(&api) {
        if let Ok(device) = api.open_path(info.path()) {
            device
                .set_blocking_mode(false)
                .map_err(|error| error.to_string())?;
            devices.push((
                format!(
                    "{:04x}:{:04x} if{} {:04x}:{:04x}",
                    info.vendor_id(),
                    info.product_id(),
                    info.interface_number(),
                    info.usage_page(),
                    info.usage()
                ),
                device,
                hid_caps_for_path(info.path()).ok(),
            ));
        }
    }

    if devices.is_empty() {
        return Err("No supported QuadCast S HID interfaces could be opened.".to_string());
    }

    println!(
        "Monitoring {} HID interface(s) for {}s.",
        devices.len(),
        duration.as_secs()
    );
    println!(
        "Press one physical control at a time: mute, pattern positions, then turn the gain dial."
    );

    let started = std::time::Instant::now();
    let mut last_volume = mic_status().ok().map(|status| status.volume);
    if let Some(volume) = last_volume {
        println!("{:>6}ms core-audio mic-volume={volume}", 0);
    }

    let mut buffers = devices
        .iter()
        .map(|(_, _, caps)| {
            let len = caps
                .as_ref()
                .map(|caps| caps.input_report_bytes as usize)
                .unwrap_or(65)
                .max(65);
            vec![0u8; len]
        })
        .collect::<Vec<_>>();

    while started.elapsed() < duration {
        for (index, (label, device, _)) in devices.iter().enumerate() {
            match device.read_timeout(&mut buffers[index], 10) {
                Ok(0) => {}
                Ok(count) => {
                    let elapsed = started.elapsed().as_millis();
                    let decoded = decode_hid_report(&buffers[index][..count])
                        .map(|value| format!(" {value}"))
                        .unwrap_or_default();
                    println!(
                        "{elapsed:>6}ms {label} {}{}",
                        hex_bytes(&buffers[index][..count]),
                        decoded
                    );
                }
                Err(error) => {
                    let elapsed = started.elapsed().as_millis();
                    println!("{elapsed:>6}ms {label} read-error: {error}");
                }
            }
        }

        if let Ok(status) = mic_status()
            && last_volume != Some(status.volume)
        {
            let elapsed = started.elapsed().as_millis();
            println!("{elapsed:>6}ms core-audio mic-volume={}", status.volume);
            last_volume = Some(status.volume);
        }

        thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_solid_effect_uses_the_selected_colour() {
        let saved = LightingConfig {
            colors: vec!["#ff0000".to_string(), "#0000ff".to_string()],
            selected_color: 1,
            ..AppConfig::default().lighting
        };

        let program = effect_program(Effect::Solid, &saved);

        assert_eq!(program.colors, [[0, 0, 255]]);
    }

    #[test]
    fn the_named_effect_runs_even_when_split_layers_are_saved() {
        let saved = LightingConfig {
            split_layers: true,
            ..AppConfig::default().lighting
        };

        let program = effect_program(Effect::Pulse, &saved);

        assert_eq!(
            (program.effect, program.split_layers),
            (Effect::Pulse, false)
        );
    }
}
