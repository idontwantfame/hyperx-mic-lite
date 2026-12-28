//! An in-memory microphone that stands in for the platform backend in tests, so that no test
//! reads or changes a real device.
//!
//! Each test thread has its own. Until a test connects one, every call fails the way it does
//! without a QuadCast S.

use std::{cell::RefCell, error::Error, fmt};

use super::{AudioClassControl, EndpointFlow};
use crate::model::{DeviceInfo, MicStatus};

pub(crate) type AudioResult<T> = Result<T, FakeError>;

#[derive(Debug)]
pub(crate) struct FakeError(&'static str);

impl fmt::Display for FakeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl Error for FakeError {}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FakeMic {
    pub(crate) muted: bool,
    pub(crate) volume: u8,
    pub(crate) monitoring: u8,
    pub(crate) headphone: u8,
    pub(crate) peak: f32,
    /// Every call fails while set, as for a device that is not ready yet.
    pub(crate) broken: bool,
}

thread_local! {
    static CONNECTED: RefCell<Option<FakeMic>> = const { RefCell::new(None) };
}

/// Plug in `mic`, or pull the plug with `None`.
pub(crate) fn connect(mic: Option<FakeMic>) {
    CONNECTED.with_borrow_mut(|connected| *connected = mic);
}

/// What the connected microphone is set to now.
pub(crate) fn connected() -> FakeMic {
    CONNECTED
        .with_borrow(|connected| connected.clone())
        .expect("a fake microphone is connected")
}

fn with_mic<T>(action: impl FnOnce(&mut FakeMic) -> T) -> AudioResult<T> {
    CONNECTED.with_borrow_mut(|connected| match connected {
        Some(mic) if mic.broken => Err(FakeError("the microphone does not answer")),
        Some(mic) => Ok(action(mic)),
        None => Err(FakeError("HyperX QuadCast S is not connected")),
    })
}

fn endpoint() -> DeviceInfo {
    DeviceInfo {
        id: "fake-endpoint".to_string(),
        name: "HyperX QuadCast S".to_string(),
        state: "active".to_string(),
        is_default: true,
    }
}

pub(super) fn write_mic_mute(muted: bool) -> AudioResult<()> {
    with_mic(|mic| mic.muted = muted)
}

pub(super) fn toggle_mic_mute() -> AudioResult<()> {
    with_mic(|mic| mic.muted = !mic.muted)
}

pub(super) fn write_mic_volume(percent: u8) -> AudioResult<()> {
    with_mic(|mic| mic.volume = percent)
}

pub(super) fn write_control_volume(control: AudioClassControl, percent: u8) -> AudioResult<()> {
    with_mic(|mic| match control {
        AudioClassControl::Mic => mic.volume = percent,
        AudioClassControl::Monitoring => mic.monitoring = percent,
        AudioClassControl::Headphone => mic.headphone = percent,
    })
}

pub(super) fn write_control_mute(_control: AudioClassControl, _muted: bool) -> AudioResult<()> {
    with_mic(|_| ())
}

pub(super) fn read_control_volume(control: AudioClassControl) -> AudioResult<u8> {
    with_mic(|mic| match control {
        AudioClassControl::Mic => mic.volume,
        AudioClassControl::Monitoring => mic.monitoring,
        AudioClassControl::Headphone => mic.headphone,
    })
}

pub(super) fn print_audio_topology(_flow: EndpointFlow) -> AudioResult<()> {
    with_mic(|_| ())
}

pub(crate) fn hyperx_endpoint_info(_flow: EndpointFlow) -> AudioResult<Option<DeviceInfo>> {
    Ok(with_mic(|_| endpoint()).ok())
}

pub(crate) fn input_peak_value() -> AudioResult<f32> {
    with_mic(|mic| mic.peak)
}

pub(crate) fn mic_status() -> AudioResult<MicStatus> {
    with_mic(|mic| MicStatus {
        device: endpoint(),
        volume: mic.volume,
        muted: mic.muted,
    })
}

pub(crate) fn list_capture_devices() -> AudioResult<Vec<DeviceInfo>> {
    with_mic(|_| vec![endpoint()])
}
