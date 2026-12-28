//! What the app reports over MQTT.

use serde::Serialize;

#[derive(Clone, Serialize)]
pub(crate) struct MqttStateSnapshot {
    pub(crate) available: bool,
    pub(crate) device_name: String,
    pub(crate) device_state: String,
    pub(crate) muted: bool,
    pub(crate) mic_volume: u8,
    /// `None` while the level could not be read from the microphone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mic_monitoring: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) headphone_volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input_level_percent: Option<f32>,
    pub(crate) polar_pattern: String,
    pub(crate) lighting_available: bool,
    pub(crate) effect: String,
    pub(crate) target: String,
    pub(crate) brightness: u8,
    pub(crate) speed: u8,
    pub(crate) live_when_muted: bool,
}

/// One value with a topic of its own.
#[derive(Debug, PartialEq)]
pub(super) struct StateValue {
    pub(super) key: &'static str,
    pub(super) payload: String,
    /// Whether the broker always keeps it, whatever the settings say.
    pub(super) always_retained: bool,
}

impl MqttStateSnapshot {
    /// The values that are sent when they change. The input level is not one of them, as it
    /// changes all the time.
    pub(super) fn values(&self) -> Vec<StateValue> {
        let value = |key, payload: String| StateValue {
            key,
            payload,
            always_retained: false,
        };
        let retained = |key, payload: String| StateValue {
            always_retained: true,
            ..value(key, payload)
        };
        let level = |key, level: Option<u8>| level.map(|level| value(key, level.to_string()));
        let availability = if self.available { "online" } else { "offline" };
        [
            Some(retained("availability", availability.to_string())),
            Some(retained("device_name", self.device_name.clone())),
            Some(retained("device_state", self.device_state.clone())),
            Some(value("mute", on_off(self.muted))),
            Some(value("mic_volume", self.mic_volume.to_string())),
            level("mic_monitoring", self.mic_monitoring),
            level("headphone_volume", self.headphone_volume),
            Some(value("polar_pattern", self.polar_pattern.clone())),
            Some(value("lighting_available", on_off(self.lighting_available))),
            Some(value("effect", self.effect.clone())),
            Some(value("target", self.target.clone())),
            Some(value("brightness", self.brightness.to_string())),
            Some(value("speed", self.speed.to_string())),
            Some(value("live_when_muted", on_off(self.live_when_muted))),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

fn on_off(on: bool) -> String {
    if on { "ON" } else { "OFF" }.to_string()
}
