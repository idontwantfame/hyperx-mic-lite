//! The colours of every effect, frame by frame.

use std::time::Duration;

use super::{LightingError, LightingProgram};
use crate::{
    audio::{AudioPeakMonitor, input_peak_value, peak_from_bits, start_audio_peak_monitor},
    logging::log_event,
    model::{Effect, LightTarget},
};

pub(super) const LIGHTING_CELL_COUNT: usize = 16;

pub(crate) type LightingFrame = [[u8; 3]; LIGHTING_CELL_COUNT];

/// A program being shown: a fixed sequence of frames, or the live level for the VU Meter.
pub(super) struct LightShow {
    program: LightingProgram,
    source: FrameSource,
}

enum FrameSource {
    Sequence(FrameSequence),
    VuMeter(VuMeterState),
}

impl LightShow {
    pub(super) fn new(program: LightingProgram) -> Result<Self, LightingError> {
        let source = if program.effect == Effect::VuMeter && !program.split_layers {
            FrameSource::VuMeter(VuMeterState::new(&program))
        } else {
            FrameSource::Sequence(FrameSequence::new(&program)?)
        };
        Ok(Self { program, source })
    }

    pub(super) fn next_frame(&mut self) -> LightingFrame {
        match &mut self.source {
            FrameSource::Sequence(sequence) => sequence.next_frame(),
            FrameSource::VuMeter(meter) => {
                apply_light_target(meter.next_frame(&self.program), self.program.target)
            }
        }
    }

    pub(super) fn frame_delay(&self) -> Duration {
        effect_frame_delay(self.program.speed)
    }
}

type ProgramFrames = (Vec<LightingFrame>, Vec<LightingFrame>, Vec<LightingFrame>);

/// A program's frames in the order the stream sends them, already narrowed to its target.
///
/// The device stream and the GUI preview both step through this, so the preview shows
/// exactly what the mic is sent. The VU Meter follows live input instead of a sequence.
pub(crate) struct FrameSequence {
    frames: Vec<LightingFrame>,
    top_frames: Vec<LightingFrame>,
    bottom_frames: Vec<LightingFrame>,
    split_layers: bool,
    target: LightTarget,
    index: usize,
}

impl FrameSequence {
    pub(crate) fn new(program: &LightingProgram) -> Result<Self, LightingError> {
        let (frames, top_frames, bottom_frames) = build_program_frames(program)?;
        Ok(Self {
            frames,
            top_frames,
            bottom_frames,
            split_layers: program.split_layers,
            target: program.target,
            index: 0,
        })
    }

    pub(crate) fn next_frame(&mut self) -> LightingFrame {
        let index = self.index;
        self.index = self.index.wrapping_add(1);
        if self.split_layers {
            combine_zone_frames(
                self.top_frames[index % self.top_frames.len()],
                self.bottom_frames[index % self.bottom_frames.len()],
            )
        } else {
            apply_light_target(self.frames[index % self.frames.len()], self.target)
        }
    }
}

/// The colours the mic shows: cell 0 drives the top zone and cell 1 the bottom zone.
pub(crate) fn zone_colors(frame: &LightingFrame) -> ([u8; 3], [u8; 3]) {
    (frame[0], frame[1])
}

fn build_program_frames(program: &LightingProgram) -> Result<ProgramFrames, LightingError> {
    let frames = if program.split_layers {
        Vec::new()
    } else {
        build_effect_frames(program.effect, program)
    };
    if !program.split_layers && frames.is_empty() {
        return Err(LightingError::Invalid(
            "No lighting frames were generated.".to_string(),
        ));
    }
    let top_frames = if program.split_layers {
        build_effect_frames(program.top_effect, program)
    } else {
        Vec::new()
    };
    let bottom_frames = if program.split_layers {
        build_effect_frames(program.bottom_effect, program)
    } else {
        Vec::new()
    };
    if program.split_layers && (top_frames.is_empty() || bottom_frames.is_empty()) {
        return Err(LightingError::Invalid(
            "No layered lighting frames were generated.".to_string(),
        ));
    }
    Ok((frames, top_frames, bottom_frames))
}

fn start_vu_capture_monitor(program: &LightingProgram) -> Option<AudioPeakMonitor> {
    if program.shared_peak_bits.is_some() {
        log_event("info", "lighting.vu.capture.shared", &[]);
        return None;
    }
    match start_audio_peak_monitor() {
        Ok(monitor) => {
            log_event("info", "lighting.vu.capture.start", &[]);
            Some(monitor)
        }
        Err(error) => {
            log_event("warn", "lighting.vu.capture.error", &[("message", error)]);
            None
        }
    }
}

/// The level the VU Meter shows, which follows the input with some inertia.
struct VuMeterState {
    /// The meter's own capture stream, used when the program does not share a level.
    capture: Option<AudioPeakMonitor>,
    level: f32,
    tick: u32,
    meter_error_logged: bool,
}

impl VuMeterState {
    fn new(program: &LightingProgram) -> Self {
        Self {
            capture: start_vu_capture_monitor(program),
            level: 0.18,
            tick: 0,
            meter_error_logged: false,
        }
    }

    fn next_frame(&mut self, program: &LightingProgram) -> LightingFrame {
        let direct_peak = if let Some(peak_bits) = &program.shared_peak_bits {
            peak_from_bits(peak_bits)
        } else if let Some(monitor) = &self.capture {
            monitor.peak()
        } else {
            0.0
        };
        // The per-frame endpoint meter query is expensive (fresh COM objects
        // each call); only fall back to it when no direct capture is available.
        let endpoint_peak = if program.shared_peak_bits.is_none() && self.capture.is_none() {
            match input_peak_value() {
                Ok(peak) => peak,
                Err(error) => {
                    if !self.meter_error_logged {
                        log_event(
                            "warn",
                            "lighting.vu.meter.error",
                            &[("message", error.to_string())],
                        );
                        self.meter_error_logged = true;
                    }
                    0.0
                }
            }
        } else {
            0.0
        };
        let target = vu_target_level(direct_peak.max(endpoint_peak));
        self.level = smooth_vu_level(self.level, target);
        self.tick = self.tick.wrapping_add(1);
        build_vu_frame(self.level, program.brightness, self.tick)
    }
}

pub(crate) fn apply_light_target(mut frame: LightingFrame, target: LightTarget) -> LightingFrame {
    match target {
        LightTarget::All => frame,
        LightTarget::Top => {
            frame[1] = [0, 0, 0];
            for color in frame.iter_mut().skip(2) {
                *color = [0, 0, 0];
            }
            frame
        }
        LightTarget::Bottom => {
            frame[0] = [0, 0, 0];
            for color in frame.iter_mut().skip(2) {
                *color = [0, 0, 0];
            }
            frame
        }
    }
}

fn combine_zone_frames(top: LightingFrame, bottom: LightingFrame) -> LightingFrame {
    let mut frame = [[0, 0, 0]; LIGHTING_CELL_COUNT];
    frame[0] = top[0];
    frame[1] = bottom[0];
    frame
}

fn build_effect_frames(effect: Effect, program: &LightingProgram) -> Vec<LightingFrame> {
    let colors = normalized_colors(program);
    match effect {
        Effect::Solid => vec![solid_frame(colors[0])],
        Effect::Cycle => cycle_frames(&colors, program.speed, false),
        Effect::Wave => cycle_frames(&colors, program.speed, true),
        Effect::Pulse => pulse_frames(&colors, program.speed),
        Effect::Blink => blink_frames(&colors, program.speed),
        Effect::Lightning => lightning_frames(&colors, program.speed),
        Effect::VuMeter => vec![solid_frame([0, 0, 0])],
    }
}

fn normalized_colors(program: &LightingProgram) -> Vec<[u8; 3]> {
    let colors = if program.colors.is_empty() {
        vec![[0, 255, 0]]
    } else {
        program.colors.clone()
    };
    colors
        .into_iter()
        .map(|color| scale_color(color, program.brightness))
        .collect()
}

pub(crate) fn effect_frame_delay(speed: u8) -> Duration {
    let millis = 140u64.saturating_sub(speed as u64);
    Duration::from_millis(millis.clamp(24, 140))
}

fn transition_steps(speed: u8, min: usize, max: usize) -> usize {
    let span = max.saturating_sub(min);
    max.saturating_sub((span * speed as usize) / 100).max(min)
}

pub(super) fn solid_frame(color: [u8; 3]) -> LightingFrame {
    [color; LIGHTING_CELL_COUNT]
}

fn cycle_frames(colors: &[[u8; 3]], speed: u8, wave: bool) -> Vec<LightingFrame> {
    let steps = transition_steps(speed, 8, 48);
    let mut sequence = Vec::new();
    for index in 0..colors.len() {
        let start = colors[index];
        let end = colors[(index + 1) % colors.len()];
        for step in 0..steps {
            sequence.push(lerp_color(start, end, step, steps));
        }
    }

    if sequence.is_empty() {
        return vec![solid_frame([0, 0, 0])];
    }

    let wave_span = (sequence.len() / 2).max(1);
    sequence
        .iter()
        .enumerate()
        .map(|(index, color)| {
            let mut frame = solid_frame(*color);
            if wave {
                for (cell, slot) in frame.iter_mut().enumerate() {
                    let offset = (cell * wave_span) / LIGHTING_CELL_COUNT;
                    *slot = sequence[(index + offset) % sequence.len()];
                }
            }
            frame
        })
        .collect()
}

fn pulse_frames(colors: &[[u8; 3]], speed: u8) -> Vec<LightingFrame> {
    let steps = transition_steps(speed, 6, 36);
    let mut frames = Vec::new();
    for &color in colors {
        for step in 0..steps {
            let value = lerp_color([0, 0, 0], color, step, steps);
            frames.push(solid_frame(value));
        }
        for step in 0..steps {
            let value = lerp_color(color, [0, 0, 0], step, steps);
            frames.push(solid_frame(value));
        }
    }
    frames
}

fn blink_frames(colors: &[[u8; 3]], speed: u8) -> Vec<LightingFrame> {
    let lit = transition_steps(speed, 2, 16);
    let dark = transition_steps(speed, 2, 24);
    let mut frames = Vec::new();
    for &color in colors {
        for _ in 0..lit {
            frames.push(solid_frame(color));
        }
        for _ in 0..dark {
            frames.push(solid_frame([0, 0, 0]));
        }
    }
    frames
}

fn lightning_frames(colors: &[[u8; 3]], speed: u8) -> Vec<LightingFrame> {
    let flash = transition_steps(speed, 1, 6);
    let fade = transition_steps(speed, 8, 42);
    let mut frames = Vec::new();
    for &color in colors {
        for _ in 0..flash {
            let mut frame = solid_frame([0, 0, 0]);
            for cell in (0..LIGHTING_CELL_COUNT).step_by(3) {
                frame[cell] = color;
            }
            frames.push(frame);
        }
        for step in 0..fade {
            let value = lerp_color(color, [0, 0, 0], step, fade);
            frames.push(solid_frame(value));
        }
        frames.push(solid_frame([0, 0, 0]));
    }
    frames
}

pub(crate) fn smooth_vu_level(current: f32, target: f32) -> f32 {
    let coefficient = if target > current { 0.42 } else { 0.14 };
    current + (target - current) * coefficient
}

/// Map a raw capture peak onto the 0-1 meter range.
///
/// The platforms deliver very different sample scales for the same voice, so each has its
/// own mapping. This one was tuned against the much smaller peaks the Windows capture
/// stream produces; applied to CoreAudio samples it saturates below the mic's own noise
/// floor and pins the meter at full.
#[cfg(windows)]
pub(crate) fn vu_target_level(raw_peak: f32) -> f32 {
    let normalized = ((raw_peak - 0.00002).max(0.0) * 1200.0).clamp(0.0, 1.0);
    normalized.powf(0.48)
}

/// Peak, in dBFS, that leaves the macOS meter empty: the silence floor of a QuadCast S at
/// 80 % gain in a quiet room (measured -58 to -52 dBFS).
#[cfg(target_os = "macos")]
const VU_FLOOR_DBFS: f32 = -50.0;

/// Peak that fills the macOS meter. Conversational speech peaked at -34 to -21 dBFS, so
/// ordinary talking drives the flame near the top, as the Windows mapping does.
#[cfg(target_os = "macos")]
const VU_CEILING_DBFS: f32 = -30.0;

/// Map a raw capture peak onto the 0-1 meter range, linearly in dB between the floor and
/// the ceiling. CoreAudio hands cpal ordinary full-scale floats.
#[cfg(target_os = "macos")]
pub(crate) fn vu_target_level(raw_peak: f32) -> f32 {
    if raw_peak.is_nan() || raw_peak <= 0.0 {
        return 0.0;
    }
    let dbfs = 20.0 * raw_peak.log10();
    ((dbfs - VU_FLOOR_DBFS) / (VU_CEILING_DBFS - VU_FLOOR_DBFS)).clamp(0.0, 1.0)
}

pub(crate) fn build_vu_frame(level: f32, brightness: u8, tick: u32) -> LightingFrame {
    let level = level.clamp(0.0, 1.0);
    let visible_level = level.powf(0.55).max(0.04);
    let lit_cells = ((visible_level * LIGHTING_CELL_COUNT as f32).ceil() as usize)
        .clamp(1, LIGHTING_CELL_COUNT);
    let mut frame = solid_frame(scale_color([10, 0, 0], brightness.max(70)));

    for cell in 0..LIGHTING_CELL_COUNT {
        let active = cell < lit_cells;
        let physical_cell = LIGHTING_CELL_COUNT - 1 - cell;
        if active {
            let position = if lit_cells <= 1 {
                0.0
            } else {
                cell as f32 / (lit_cells - 1) as f32
            };
            let shimmer = ((flame_wave(cell, tick) + 1.0) * 0.5).clamp(0.0, 1.0);
            frame[physical_cell] = vu_flame_color(position, shimmer, brightness.max(95));
        } else {
            let distance = cell.saturating_sub(lit_cells) as f32;
            if distance < 2.0 {
                let afterglow = (2.0 - distance) / 2.0;
                frame[physical_cell] = scale_color([80, 4, 0], (afterglow * 35.0) as u8);
            }
        }
    }
    frame
}

fn flame_wave(cell: usize, tick: u32) -> f32 {
    let phase_a = tick as f32 * 0.18 + cell as f32 * 0.72;
    let phase_b = tick as f32 * 0.11 + cell as f32 * 1.37;
    (phase_a.sin() * 0.65 + phase_b.sin() * 0.35).clamp(-1.0, 1.0)
}

fn vu_flame_color(position: f32, shimmer: f32, brightness: u8) -> [u8; 3] {
    let base = if position < 0.45 {
        lerp_color_float([255, 245, 120], [255, 170, 0], position / 0.45)
    } else if position < 0.78 {
        lerp_color_float([255, 170, 0], [255, 38, 0], (position - 0.45) / 0.33)
    } else {
        lerp_color_float([255, 38, 0], [160, 0, 0], (position - 0.78) / 0.22)
    };
    let effective = ((0.78 + shimmer * 0.22) * brightness as f32).round() as u8;
    scale_color(base, effective)
}

fn lerp_color(start: [u8; 3], end: [u8; 3], step: usize, steps: usize) -> [u8; 3] {
    let denominator = steps.saturating_sub(1).max(1) as f32;
    let t = step as f32 / denominator;
    [
        (start[0] as f32 + (end[0] as f32 - start[0] as f32) * t).round() as u8,
        (start[1] as f32 + (end[1] as f32 - start[1] as f32) * t).round() as u8,
        (start[2] as f32 + (end[2] as f32 - start[2] as f32) * t).round() as u8,
    ]
}

fn lerp_color_float(start: [u8; 3], end: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (start[0] as f32 + (end[0] as f32 - start[0] as f32) * t).round() as u8,
        (start[1] as f32 + (end[1] as f32 - start[1] as f32) * t).round() as u8,
        (start[2] as f32 + (end[2] as f32 - start[2] as f32) * t).round() as u8,
    ]
}

pub(super) fn scale_color(color: [u8; 3], percent: u8) -> [u8; 3] {
    [
        ((color[0] as u16 * percent as u16) / 100) as u8,
        ((color[1] as u16 * percent as u16) / 100) as u8,
        ((color[2] as u16 * percent as u16) / 100) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(effect: Effect) -> LightingProgram {
        LightingProgram {
            effect,
            target: LightTarget::All,
            split_layers: false,
            top_effect: Effect::Solid,
            bottom_effect: Effect::Solid,
            colors: vec![[255, 0, 0], [0, 0, 255]],
            speed: 50,
            brightness: 100,
            shared_peak_bits: None,
        }
    }

    #[test]
    fn solid_program_lights_both_zones_with_the_first_color() {
        let mut sequence = FrameSequence::new(&program(Effect::Solid)).expect("frames");

        let frame = sequence.next_frame();

        assert_eq!(zone_colors(&frame), ([255, 0, 0], [255, 0, 0]));
    }

    #[test]
    fn top_target_leaves_the_bottom_zone_dark() {
        let mut solid_top = program(Effect::Solid);
        solid_top.target = LightTarget::Top;
        let mut sequence = FrameSequence::new(&solid_top).expect("frames");

        let frame = sequence.next_frame();

        assert_eq!(zone_colors(&frame), ([255, 0, 0], [0, 0, 0]));
    }

    #[test]
    fn split_layers_drive_each_zone_from_its_own_effect() {
        let mut split = program(Effect::VuMeter);
        split.split_layers = true;
        split.colors = vec![[0, 255, 0]];
        let mut sequence = FrameSequence::new(&split).expect("frames");

        let frame = sequence.next_frame();

        assert_eq!(zone_colors(&frame), ([0, 255, 0], [0, 255, 0]));
        assert!(frame[2..].iter().all(|cell| *cell == [0, 0, 0]));
    }

    #[test]
    fn sequence_starts_over_after_the_last_frame() {
        let blink = program(Effect::Blink);
        let length = build_effect_frames(Effect::Blink, &blink).len();
        let mut sequence = FrameSequence::new(&blink).expect("frames");

        let first = sequence.next_frame();
        for _ in 1..length {
            sequence.next_frame();
        }

        assert_eq!(sequence.next_frame(), first);
    }

    #[test]
    fn vu_target_level_is_monotonic() {
        // 0.1 sits inside both platforms' ranges; 0.01 is at the macOS floor.
        assert!(vu_target_level(0.0001) < vu_target_level(0.1));
    }

    #[test]
    fn vu_target_level_stays_in_unit_range() {
        assert_eq!(vu_target_level(0.0), 0.0);
        assert!((vu_target_level(1.0) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn smooth_vu_level_rises_faster_than_it_falls() {
        // Arrange / Act
        let rise = smooth_vu_level(0.0, 1.0);
        let fall = 1.0 - smooth_vu_level(1.0, 0.0);

        // Assert: attack coefficient 0.42 vs release 0.14
        assert!((rise - 0.42).abs() < 1e-6);
        assert!((fall - 0.14).abs() < 1e-6);
        assert!(rise > fall);
    }

    /// Levels measured on a QuadCast S under macOS at 80 % mic gain.
    #[cfg(target_os = "macos")]
    mod macos_vu_calibration {
        use super::*;

        #[test]
        fn silence_noise_floor_reads_empty() {
            // Quiet-room silence: 0.0012-0.0024 (-58 to -52 dBFS).
            assert_eq!(vu_target_level(0.0024), 0.0);
        }

        #[test]
        fn quiet_speech_lands_mid_scale() {
            // -40 dBFS, halfway between floor and ceiling.
            let level = vu_target_level(0.01);
            assert!((0.4..0.6).contains(&level), "quiet speech level {level}");
        }

        #[test]
        fn conversational_speech_fills_the_meter() {
            // Talking peaked at 0.02-0.03 (-34 to -30 dBFS) and louder.
            assert!(vu_target_level(0.02) > 0.75);
            assert!(vu_target_level(0.032) > 0.99);
        }

        #[test]
        fn silent_or_invalid_samples_read_empty() {
            assert_eq!(vu_target_level(0.0), 0.0);
            assert_eq!(vu_target_level(f32::NAN), 0.0);
        }
    }
}
