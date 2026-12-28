//! The lighting controller of the QuadCast S: finding it, its packets and what they show.

mod buttons;
mod cli;
mod frames;
mod worker;

use eframe::egui;
use std::{
    sync::{Arc, Mutex, PoisonError, atomic::AtomicU32},
    thread,
    time::{Duration, Instant},
};

pub(crate) use buttons::spawn_hid_event_listener;
pub(crate) use cli::{
    print_lighting_detection, print_lighting_hid_dump, run_hid_monitor, run_level_monitor,
    run_lighting_effect, run_lighting_save, run_lighting_solid, run_lighting_vu_test,
};
use frames::LightShow;
pub(crate) use frames::{
    FrameSequence, LightingFrame, apply_light_target, build_vu_frame, effect_frame_delay,
    smooth_vu_level, vu_target_level, zone_colors,
};
#[cfg(test)]
pub(crate) use worker::LightingCommand;
pub(crate) use worker::{LightingEvent, LightingWorker, MuteLight};

use crate::{
    config::{AppConfig, LightingConfig},
    lighting_port::LightingPort,
    logging::log_event,
    model::{Effect, LightTarget, LightingDevice, PolarPattern},
};

#[derive(Debug)]
pub(crate) enum LightingError {
    NoDevice,
    Hid(String),
    Invalid(String),
}

impl std::fmt::Display for LightingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDevice => {
                write!(
                    formatter,
                    "No supported QuadCast S lighting HID interface detected."
                )
            }
            Self::Hid(message) | Self::Invalid(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for LightingError {}

pub(crate) struct LightingState {
    pub(crate) effect: Effect,
    pub(crate) target: LightTarget,
    pub(crate) split_layers: bool,
    pub(crate) top_effect: Effect,
    pub(crate) bottom_effect: Effect,
    pub(crate) colors: Vec<egui::Color32>,
    pub(crate) selected_color: usize,
    pub(crate) speed: u8,
    pub(crate) brightness: u8,
    pub(crate) live_when_muted: bool,
}

impl LightingState {
    pub(crate) fn from_config(config: &LightingConfig) -> Self {
        let mut colors = parse_colors(&config.colors);
        if colors.is_empty() {
            colors = parse_colors(&AppConfig::default().lighting.colors);
        }
        Self {
            effect: Effect::from_config(&config.effect),
            target: LightTarget::from_config(&config.target),
            split_layers: config.split_layers,
            top_effect: Effect::from_config(&config.top_effect),
            bottom_effect: Effect::from_config(&config.bottom_effect),
            selected_color: if config.selected_color < colors.len() {
                config.selected_color
            } else {
                0
            },
            colors,
            speed: config.speed,
            brightness: config.brightness,
            live_when_muted: config.live_when_muted,
        }
    }

    pub(crate) fn to_config(&self) -> LightingConfig {
        LightingConfig {
            effect: self.effect.as_config().to_string(),
            target: self.target.as_config().to_string(),
            split_layers: self.split_layers,
            top_effect: self.top_effect.as_config().to_string(),
            bottom_effect: self.bottom_effect.as_config().to_string(),
            colors: self
                .colors
                .iter()
                .map(|color| color_to_hex(*color))
                .collect(),
            selected_color: self.selected_color,
            speed: self.speed,
            brightness: self.brightness,
            live_when_muted: self.live_when_muted,
        }
    }

    /// The program these settings describe. `level` is where a running capture stream puts
    /// the input level; without it the VU Meter opens a stream of its own.
    pub(crate) fn program(&self, level: Option<Arc<AtomicU32>>) -> LightingProgram {
        let rgb = |color: &egui::Color32| [color.r(), color.g(), color.b()];
        let colors = if self.effect == Effect::Solid {
            let selected = self.colors.get(self.selected_color);
            vec![selected.map_or([0, 255, 0], rgb)]
        } else {
            self.colors.iter().map(rgb).collect()
        };
        LightingProgram {
            effect: self.effect,
            target: self.target,
            split_layers: self.split_layers,
            top_effect: self.top_effect,
            bottom_effect: self.bottom_effect,
            colors,
            speed: self.speed,
            brightness: self.brightness,
            shared_peak_bits: level.filter(|_| self.effect == Effect::VuMeter),
        }
    }
}

fn parse_colors(colors: &[String]) -> Vec<egui::Color32> {
    colors
        .iter()
        .filter_map(|color| parse_rgb_hex(color).ok())
        .map(|[red, green, blue]| egui::Color32::from_rgb(red, green, blue))
        .collect()
}

#[derive(Clone)]
pub(crate) struct LightingProgram {
    pub(crate) effect: Effect,
    pub(crate) target: LightTarget,
    pub(crate) split_layers: bool,
    pub(crate) top_effect: Effect,
    pub(crate) bottom_effect: Effect,
    pub(crate) colors: Vec<[u8; 3]>,
    pub(crate) speed: u8,
    pub(crate) brightness: u8,
    pub(crate) shared_peak_bits: Option<Arc<AtomicU32>>,
}

#[derive(Clone, Copy)]
pub(crate) enum StreamDuration {
    Timed(Duration),
    Forever,
}

/// Serializes hidapi enumeration.
///
/// hidapi's macOS backend enumerates through one process-wide IOHIDManager, and the button
/// listener, the hotplug watcher and the startup probe all enumerate around the same time;
/// overlapping calls crashed the app inside `hid_enumerate`.
static HID_ENUMERATION: Mutex<()> = Mutex::new(());

/// A fresh hidapi context, enumerated while no other thread is enumerating.
pub(crate) fn hid_api() -> hidapi::HidResult<hidapi::HidApi> {
    let _enumerating = HID_ENUMERATION
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    hidapi::HidApi::new()
}

/// Initialise hidapi on the calling thread, which must outlive all later HID use.
///
/// hidapi binds its macOS device manager to the run loop of the thread that initialises it.
/// If that thread exits, the next enumeration schedules devices on a freed run loop and the
/// process traps. The GUI calls this on the main thread before its event loop starts, so
/// none of the short-lived threads that enumerate later becomes the owner.
pub(crate) fn init_hid_on_this_thread() -> hidapi::HidResult<()> {
    hid_api().map(drop)
}

/// USB vendor and product IDs of the QuadCast S lighting controller: the Kingston original
/// and the later HP-branded revisions.
pub(crate) const SUPPORTED_LIGHTING_IDS: [(u16, u16); 6] = [
    (0x0951, 0x171f),
    (0x03f0, 0x0f8b),
    (0x03f0, 0x028c),
    (0x03f0, 0x048c),
    (0x03f0, 0x068c),
    (0x03f0, 0x098c),
];

pub(crate) fn detect_lighting_device() -> Option<LightingDevice> {
    let api = hid_api().ok()?;
    api.device_list()
        .filter(|device| is_supported_lighting_device(device))
        .max_by_key(|device| lighting_device_score(device))
        .map(|device| LightingDevice {
            vendor_id: device.vendor_id(),
            product_id: device.product_id(),
            interface_number: device.interface_number(),
            usage_page: device.usage_page(),
            usage: device.usage(),
            manufacturer: device.manufacturer_string().unwrap_or("HyperX").to_string(),
            product: device.product_string().unwrap_or("QuadCast S").to_string(),
        })
}

pub(crate) fn is_supported_lighting_device(device: &hidapi::DeviceInfo) -> bool {
    SUPPORTED_LIGHTING_IDS.contains(&(device.vendor_id(), device.product_id()))
}

pub(crate) fn lighting_device_score(device: &hidapi::DeviceInfo) -> (u8, u8, u8, i32) {
    let rgb_collection = u8::from(device.usage_page() == 0xff90 && device.usage() == 0xff00);
    let vendor_defined = u8::from(
        device.usage_page() == 0xff90
            || device.usage_page() == 0xff00
            || device.usage_page() == 0xffff,
    );
    let controller_pid = u8::from(device.product_id() == 0x171f);
    let interface_preference = if device.interface_number() == 0 { 1 } else { 0 };
    (
        rgb_collection,
        vendor_defined,
        controller_pid,
        interface_preference,
    )
}

pub(crate) fn pattern_description(pattern: PolarPattern) -> &'static str {
    match pattern {
        PolarPattern::Stereo => "Captures left and right channels for wider sources.",
        PolarPattern::Omni => "Captures sound evenly from around the microphone.",
        PolarPattern::Cardioid => "Best for podcasts, streaming, voiceovers and instruments.",
        PolarPattern::Bidirectional => "Captures from the front and back for interviews.",
        PolarPattern::Unknown(_) => "Unrecognized hardware pattern report.",
    }
}

pub(crate) fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn parse_rgb_hex(value: &str) -> Result<[u8; 3], LightingError> {
    let trimmed = value.trim().trim_start_matches('#');
    if trimmed.len() != 6 {
        return Err(LightingError::Invalid(
            "Color must be six hex digits, for example ff0066.".to_string(),
        ));
    }

    let parsed = u32::from_str_radix(trimmed, 16)
        .map_err(|_| LightingError::Invalid("Color must contain only hex digits.".to_string()))?;
    Ok([
        ((parsed >> 16) & 0xff) as u8,
        ((parsed >> 8) & 0xff) as u8,
        (parsed & 0xff) as u8,
    ])
}

pub(crate) fn color_to_hex(color: egui::Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

/// Show a program from this thread for a while, for the command line. The app uses
/// [`LightingWorker`].
pub(crate) fn stream_lighting_program(
    program: LightingProgram,
    duration: StreamDuration,
    packet_log: bool,
) -> Result<(), LightingError> {
    let port = LightingPort::open()?;
    let mut show = LightShow::new(program)?;
    let started = Instant::now();
    while match duration {
        StreamDuration::Timed(duration) => started.elapsed() < duration,
        StreamDuration::Forever => true,
    } {
        send_frame(&port, show.next_frame(), packet_log)?;
        thread::sleep(show.frame_delay());
    }
    Ok(())
}

fn build_display_header_packet() -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[0] = 0x04;
    packet[1] = 0xf2;
    packet[8] = 0x01;
    packet
}

fn build_frame_packet(frame: LightingFrame) -> [u8; 64] {
    let mut packet = [0u8; 64];
    for (index, color) in frame.iter().enumerate() {
        let offset = index * 4;
        packet[offset] = 0x81;
        packet[offset + 1] = color[0];
        packet[offset + 2] = color[1];
        packet[offset + 3] = color[2];
    }
    packet
}

fn build_save_prepare_packet() -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[0] = 0x04;
    packet[1] = 0x53;
    packet[8] = 0x01;
    packet
}

fn build_save_state_packet() -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[0] = 0x04;
    packet[1] = 0x02;
    packet
}

fn build_save_commit_packet() -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[0] = 0x04;
    packet[1] = 0x23;
    packet[8] = 0x01;
    packet
}

fn build_save_sentinel_packet() -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[0] = 0x08;
    packet[59] = 0x28;
    packet[60] = 0x01;
    packet[61] = 0x00;
    packet[62] = 0xaa;
    packet[63] = 0x55;
    packet
}

pub(crate) fn save_lighting_to_microphone(packet_log: bool) -> Result<(), LightingError> {
    save_through(&LightingPort::open()?, packet_log)
}

/// Send the sequence that makes the microphone remember its lighting.
fn save_through(port: &LightingPort, packet_log: bool) -> Result<(), LightingError> {
    port.send_feature(&build_save_prepare_packet(), packet_log)?;
    port.send_feature(&build_save_state_packet(), packet_log)?;
    if let Err(error) = port.read_feature(packet_log) {
        log_event(
            "warn",
            "lighting.save.readback.error",
            &[("message", error)],
        );
    }
    port.send_feature(&build_save_commit_packet(), packet_log)?;
    if let Err(error) = port.read_feature(packet_log) {
        log_event(
            "warn",
            "lighting.save.readback.error",
            &[("message", error)],
        );
    }
    port.send_feature(&build_save_sentinel_packet(), packet_log)?;
    port.send_feature(&build_save_state_packet(), packet_log)?;
    if let Err(error) = port.read_feature(packet_log) {
        log_event(
            "warn",
            "lighting.save.readback.error",
            &[("message", error)],
        );
    }
    Ok(())
}

pub(crate) fn write_lighting_frame_once(
    frame: LightingFrame,
    packet_log: bool,
) -> Result<(), LightingError> {
    send_frame(&LightingPort::open()?, frame, packet_log)
}

fn send_frame(
    port: &LightingPort,
    frame: LightingFrame,
    packet_log: bool,
) -> Result<(), LightingError> {
    port.send_feature(&build_display_header_packet(), packet_log)?;
    port.send_feature(&build_frame_packet(frame), packet_log)
}

fn live_mute_lighting_color(is_live: bool) -> [u8; 3] {
    if is_live { [0, 255, 70] } else { [255, 0, 28] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_color_without_prefix() {
        assert_eq!(parse_rgb_hex("ff0066").expect("valid"), [0xff, 0x00, 0x66]);
    }

    #[test]
    fn parses_hex_color_with_hash_and_uppercase() {
        assert_eq!(parse_rgb_hex("#FF0066").expect("valid"), [0xff, 0x00, 0x66]);
    }

    #[test]
    fn rejects_wrong_length_color() {
        assert!(matches!(
            parse_rgb_hex("ff00"),
            Err(LightingError::Invalid(_))
        ));
    }

    #[test]
    fn rejects_non_hex_digits() {
        assert!(matches!(
            parse_rgb_hex("zzzzzz"),
            Err(LightingError::Invalid(_))
        ));
    }

    #[test]
    fn color_to_hex_round_trips_through_parse() {
        // Arrange
        let color = egui::Color32::from_rgb(255, 0, 102);

        // Act
        let hex = color_to_hex(color);
        let parsed = parse_rgb_hex(&hex).expect("round trip");

        // Assert
        assert_eq!(hex, "#ff0066");
        assert_eq!(parsed, [255, 0, 102]);
    }
}
