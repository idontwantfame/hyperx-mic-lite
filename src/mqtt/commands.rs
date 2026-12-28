//! The commands that other programs can send over MQTT.

use super::MqttTopics;
use crate::model::{Effect, LightTarget};

#[derive(Debug)]
pub(crate) enum MqttCommand {
    SetMute(bool),
    ToggleMute,
    SetMicVolume(u8),
    SetMonitoringVolume(u8),
    SetHeadphoneVolume(u8),
    SetEffect(Effect),
    SetTarget(LightTarget),
    SetBrightness(u8),
    SetSpeed(u8),
    SetLiveWhenMuted(bool),
    ApplyLighting,
    StopLighting,
    SaveLighting,
}

/// The command that a message on `topic` gives, or `None` if it is not a valid one.
pub(super) fn parse_command(
    topics: &MqttTopics,
    topic: &str,
    payload: &str,
) -> Option<MqttCommand> {
    let key = topic.strip_prefix(&format!("{}/command/", topics.base))?;
    let payload = payload.trim();
    match key {
        "mute" => parse_bool_command(payload)
            .map(MqttCommand::SetMute)
            .or_else(|| {
                if payload.eq_ignore_ascii_case("toggle") {
                    Some(MqttCommand::ToggleMute)
                } else {
                    None
                }
            }),
        "mic_volume" => parse_percent(payload).map(MqttCommand::SetMicVolume),
        "mic_monitoring" => parse_percent(payload).map(MqttCommand::SetMonitoringVolume),
        "headphone_volume" => parse_percent(payload).map(MqttCommand::SetHeadphoneVolume),
        "brightness" => parse_percent(payload).map(MqttCommand::SetBrightness),
        "speed" => parse_percent(payload).map(MqttCommand::SetSpeed),
        "effect" => Effect::parse(payload).map(MqttCommand::SetEffect),
        "target" => LightTarget::parse(payload).map(MqttCommand::SetTarget),
        "live_when_muted" => parse_bool_command(payload).map(MqttCommand::SetLiveWhenMuted),
        "apply" => Some(MqttCommand::ApplyLighting),
        "stop" => Some(MqttCommand::StopLighting),
        "save" => Some(MqttCommand::SaveLighting),
        _ => None,
    }
}

fn parse_bool_command(payload: &str) -> Option<bool> {
    match payload.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "muted" | "yes" => Some(true),
        "off" | "false" | "0" | "live" | "no" => Some(false),
        _ => None,
    }
}

fn parse_percent(payload: &str) -> Option<u8> {
    payload.parse::<u8>().ok().filter(|value| *value <= 100)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::topics, *};

    #[test]
    fn parses_mute_on_off_and_toggle() {
        let topics = topics();

        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/mute", "ON"),
            Some(MqttCommand::SetMute(true))
        ));
        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/mute", "off"),
            Some(MqttCommand::SetMute(false))
        ));
        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/mute", "toggle"),
            Some(MqttCommand::ToggleMute)
        ));
    }

    #[test]
    fn parses_volume_commands_within_range() {
        let topics = topics();

        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/mic_volume", "55"),
            Some(MqttCommand::SetMicVolume(55))
        ));
        assert!(parse_command(&topics, "hyperx/mic/command/mic_volume", "101").is_none());
        assert!(parse_command(&topics, "hyperx/mic/command/mic_volume", "loud").is_none());
    }

    #[test]
    fn trims_payload_whitespace() {
        let topics = topics();

        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/brightness", " 42 "),
            Some(MqttCommand::SetBrightness(42))
        ));
    }

    #[test]
    fn parses_effect_and_target() {
        let topics = topics();

        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/effect", "wave"),
            Some(MqttCommand::SetEffect(Effect::Wave))
        ));
        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/target", "top"),
            Some(MqttCommand::SetTarget(LightTarget::Top))
        ));
        assert!(parse_command(&topics, "hyperx/mic/command/effect", "disco").is_none());
    }

    #[test]
    fn parses_button_commands() {
        let topics = topics();

        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/apply", ""),
            Some(MqttCommand::ApplyLighting)
        ));
        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/stop", ""),
            Some(MqttCommand::StopLighting)
        ));
        assert!(matches!(
            parse_command(&topics, "hyperx/mic/command/save", ""),
            Some(MqttCommand::SaveLighting)
        ));
    }

    #[test]
    fn returns_none_for_unknown_command_key() {
        assert!(parse_command(&topics(), "hyperx/mic/command/reboot", "1").is_none());
    }

    #[test]
    fn returns_none_for_foreign_topic_prefix() {
        assert!(parse_command(&topics(), "other/device/command/mute", "on").is_none());
    }

    #[test]
    fn opacity_is_no_longer_a_command() {
        assert!(parse_command(&topics(), "hyperx/mic/command/opacity", "50").is_none());
    }
}
