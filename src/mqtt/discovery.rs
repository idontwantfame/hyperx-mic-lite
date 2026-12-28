//! The messages that announce the app's entities to Home Assistant.

use serde_json::{Value, json};

use super::MqttTopics;
use crate::model::{Effect, LightTarget};

/// What an entity is in Home Assistant, which decides the rest of its definition.
enum Kind {
    Switch,
    BinarySensor,
    /// A percentage that can be set.
    Percentage,
    /// A value that can only be read, with its unit.
    Sensor(Option<&'static str>),
    Select(Vec<&'static str>),
    Button,
}

struct Entity {
    /// The last part of its topics, and of its id.
    key: &'static str,
    name: &'static str,
    icon: &'static str,
    kind: Kind,
}

const fn entity(key: &'static str, name: &'static str, icon: &'static str, kind: Kind) -> Entity {
    Entity {
        key,
        name,
        icon,
        kind,
    }
}

/// Reports whether the microphone is there, so it stays available while that is not the case.
const DEVICE_STATE: &str = "device_state";

fn entities() -> [Entity; 16] {
    const TAP: &str = "gesture-tap-button";
    const FORM: &str = "form-select";
    let effects = Effect::ALL.map(Effect::as_config).to_vec();
    let targets = LightTarget::ALL.map(LightTarget::as_config).to_vec();
    [
        entity("mute", "Microphone Muted", "microphone", Kind::Switch),
        entity(
            "live_when_muted",
            "Lights Show Live State",
            "light",
            Kind::Switch,
        ),
        entity(
            "lighting_available",
            "Lighting Available",
            "light",
            Kind::BinarySensor,
        ),
        entity("mic_volume", "Mic Volume", "volume", Kind::Percentage),
        entity(
            "mic_monitoring",
            "Mic Monitoring",
            "volume",
            Kind::Percentage,
        ),
        entity(
            "headphone_volume",
            "Headphone Volume",
            "volume",
            Kind::Percentage,
        ),
        entity(
            "brightness",
            "Lighting Brightness",
            "light",
            Kind::Percentage,
        ),
        entity("speed", "Lighting Speed", "speedometer", Kind::Percentage),
        entity(
            "input_level",
            "Input Level",
            "sound-pressure",
            Kind::Sensor(Some("%")),
        ),
        entity(
            DEVICE_STATE,
            "Device State",
            "information",
            Kind::Sensor(None),
        ),
        entity(
            "polar_pattern",
            "Polar Pattern",
            "microphone",
            Kind::Sensor(None),
        ),
        entity("effect", "Lighting Effect", FORM, Kind::Select(effects)),
        entity("target", "Lighting Target", FORM, Kind::Select(targets)),
        entity("apply", "Apply Lighting", TAP, Kind::Button),
        entity("stop", "Stop Lighting Stream", TAP, Kind::Button),
        entity("save", "Save Lighting To Mic", TAP, Kind::Button),
    ]
}

/// The retained messages that announce the entities to Home Assistant, and empty ones that
/// remove those of earlier versions.
pub(super) fn discovery_messages(topics: &MqttTopics) -> Vec<(String, Vec<u8>)> {
    let retired = retired_topics(topics)
        .into_iter()
        .map(|topic| (topic, Vec::new()));
    entities()
        .iter()
        .map(|entity| {
            (
                topics.discovery(entity.kind.component(), entity.key),
                definition(topics, entity).to_string().into_bytes(),
            )
        })
        .chain(retired)
        .collect()
}

/// Topics to clear for retired entities. Discovery configs and retained state stay on the
/// broker after the app stops publishing them, and Home Assistant only removes an entity
/// once its config topic is cleared with an empty retained payload.
fn retired_topics(topics: &MqttTopics) -> Vec<String> {
    vec![
        topics.discovery("number", "opacity"),
        topics.state("opacity"),
        // A binary sensor now, which still uses the same state topic.
        topics.discovery("switch", "lighting_available"),
    ]
}

impl Kind {
    fn component(&self) -> &'static str {
        match self {
            Self::Switch => "switch",
            Self::BinarySensor => "binary_sensor",
            Self::Percentage => "number",
            Self::Sensor(_) => "sensor",
            Self::Select(_) => "select",
            Self::Button => "button",
        }
    }
}

fn definition(topics: &MqttTopics, entity: &Entity) -> Value {
    let id = format!("hyperx_mic_lite_{}", entity.key);
    let mut definition = json!({
        "name": entity.name,
        "unique_id": id,
        "object_id": id,
        "availability": availability(topics, entity),
        "availability_mode": "all",
        "icon": format!("mdi:{}", entity.icon),
        "device": {
            "identifiers": ["hyperx_mic_lite_quadcast_s"],
            "name": "HyperX QuadCast S",
            "manufacturer": "HyperX",
            "model": "QuadCast S",
        },
    });
    if !matches!(entity.kind, Kind::Button) {
        definition["state_topic"] = json!(topics.state(entity.key));
    }
    if !matches!(entity.kind, Kind::BinarySensor | Kind::Sensor(_)) {
        definition["command_topic"] = json!(topics.command(entity.key));
    }
    match &entity.kind {
        Kind::Switch | Kind::BinarySensor => {
            definition["payload_on"] = json!("ON");
            definition["payload_off"] = json!("OFF");
        }
        Kind::Percentage => {
            definition["min"] = json!(0);
            definition["max"] = json!(100);
            definition["step"] = json!(1);
            definition["mode"] = json!("slider");
        }
        Kind::Sensor(Some(unit)) => definition["unit_of_measurement"] = json!(unit),
        Kind::Select(options) => definition["options"] = json!(options),
        Kind::Sensor(None) | Kind::Button => {}
    }
    definition
}

/// The topics that all have to say "online": the app's own, which the broker sets to
/// "offline" when the connection breaks, and the microphone's.
fn availability(topics: &MqttTopics, entity: &Entity) -> Vec<Value> {
    let microphone = (entity.key != DEVICE_STATE).then(|| topics.state("availability"));
    std::iter::once(topics.availability())
        .chain(microphone)
        .map(|topic| {
            json!({
                "topic": topic,
                "payload_available": "online",
                "payload_not_available": "offline",
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{super::tests::topics, *};

    /// The definitions that are not empty, by topic.
    fn definitions() -> Vec<(String, Value)> {
        discovery_messages(&topics())
            .into_iter()
            .filter(|(_, payload)| !payload.is_empty())
            .map(|(topic, payload)| (topic, serde_json::from_slice(&payload).expect("JSON")))
            .collect()
    }

    fn definition_of(component: &str, key: &str) -> Value {
        let topic = topics().discovery(component, key);
        definitions()
            .into_iter()
            .find_map(|(defined, definition)| (defined == topic).then_some(definition))
            .expect("a definition")
    }

    fn availability_topics(definition: &Value) -> Vec<&str> {
        definition["availability"]
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|entry| entry["topic"].as_str())
            .collect()
    }

    #[test]
    fn entities_need_both_the_app_and_the_microphone() {
        for (component, key) in [
            ("switch", "mute"),
            ("number", "mic_volume"),
            ("button", "save"),
        ] {
            let definition = definition_of(component, key);

            assert_eq!(
                availability_topics(&definition),
                ["hyperx/mic/status", "hyperx/mic/state/availability"]
            );
            assert_eq!(definition["availability_mode"], "all");
        }
    }

    #[test]
    fn the_device_state_can_say_that_the_microphone_is_gone() {
        let definition = definition_of("sensor", "device_state");

        assert_eq!(availability_topics(&definition), ["hyperx/mic/status"]);
    }

    #[test]
    fn everything_that_can_be_operated_has_a_command_topic() {
        for (topic, definition) in definitions() {
            let is_read_only = topic.contains("sensor/");

            assert_eq!(
                definition["command_topic"].is_null(),
                is_read_only,
                "{topic}"
            );
        }
    }

    #[test]
    fn entities_of_earlier_versions_are_cleared() {
        assert_eq!(
            retired_topics(&topics()),
            [
                "homeassistant/number/hyperx_mic_lite_opacity/config",
                "hyperx/mic/state/opacity",
                "homeassistant/switch/hyperx_mic_lite_lighting_available/config",
            ]
        );
    }

    #[test]
    fn no_entity_in_use_is_cleared() {
        let used = definitions()
            .into_iter()
            .flat_map(|(topic, definition)| {
                [
                    Some(topic),
                    definition["state_topic"].as_str().map(str::to_string),
                ]
            })
            .flatten()
            .collect::<Vec<_>>();

        assert!(
            retired_topics(&topics())
                .iter()
                .all(|topic| !used.contains(topic))
        );
    }
}
