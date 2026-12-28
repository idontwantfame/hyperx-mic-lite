mod commands;
mod connection;
mod discovery;
mod state;

use std::{
    collections::VecDeque,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::Instant,
};

use rumqttc::{Client, ClientError, Connection, Event, Incoming, LastWill, Publish, QoS};

use crate::{config::MqttConfig, logging::log_event};

use commands::parse_command;
use connection::{BrokerLink, ReconnectBackoff, broker_options};
use discovery::discovery_messages;

pub(crate) use commands::MqttCommand;
pub(crate) use connection::{LinkState, sends_password_unencrypted};
pub(crate) use state::MqttStateSnapshot;

const MQTT_COMMAND_QUEUE_LIMIT: usize = 32;
/// Messages waiting for the MQTT thread. A full state takes about 16.
const MQTT_REQUEST_QUEUE_LIMIT: usize = 64;

pub(crate) struct MqttBridge {
    client: Client,
    topics: MqttTopics,
    qos: QoS,
    retain_state: bool,
    link: BrokerLink,
    /// The last state sent, and the connection it was sent on.
    delivered: Option<(u32, MqttStateSnapshot)>,
    /// Whether the current run of failed sends has been logged.
    failure_logged: bool,
}

pub(crate) struct MqttRuntime {
    pub(crate) bridge: MqttBridge,
    pub(crate) commands: Receiver<MqttCommand>,
}

#[derive(Clone)]
struct MqttTopics {
    base: String,
    discovery_prefix: String,
}

/// Start the MQTT thread, or return `None` when MQTT is switched off.
///
/// Fails only on settings that can never work. An unreachable broker is not an error here:
/// the thread keeps trying, and `MqttBridge::link` tells how that goes.
pub(crate) fn start_mqtt_runtime(config: &MqttConfig) -> Result<Option<MqttRuntime>, String> {
    if !config.enabled {
        return Ok(None);
    }

    let topics = MqttTopics {
        base: trim_topic(&config.base_topic),
        discovery_prefix: trim_topic(&config.discovery_prefix),
    };
    let qos = qos_from_u8(config.qos);
    let mut options = broker_options(config).inspect_err(|error| {
        log_event(
            "error",
            "mqtt.config.url.error",
            &[("message", error.clone())],
        );
    })?;
    if sends_password_unencrypted(config) {
        log_event("warn", "mqtt.password.unencrypted", &[]);
    }
    options.set_last_will(LastWill::new(topics.availability(), "offline", qos, true));

    let (client, connection) = Client::new(options, MQTT_REQUEST_QUEUE_LIMIT);
    let link = BrokerLink::new();
    let bridge = MqttBridge {
        client: client.clone(),
        topics: topics.clone(),
        qos,
        retain_state: config.retain_state,
        link: link.clone(),
        delivered: None,
        failure_logged: false,
    };
    // Bounded so a flooding publisher cannot grow the queue without limit; the GUI
    // drains it every frame, so 32 pending commands is already an abnormal backlog.
    let (commands, receiver) = mpsc::sync_channel(MQTT_COMMAND_QUEUE_LIMIT);
    let session = MqttSession {
        client,
        topics,
        qos,
        discovery_enabled: config.home_assistant_discovery,
        link,
        commands,
        number: 0,
        connected_at: None,
        greeting: VecDeque::new(),
    };
    thread::spawn(move || session.run(connection));

    Ok(Some(MqttRuntime {
        bridge,
        commands: receiver,
    }))
}

/// A message sent at the start of every connection.
enum Greeting {
    Subscribe(String),
    Publish { topic: String, payload: Vec<u8> },
}

/// The MQTT thread's side of the connection.
struct MqttSession {
    client: Client,
    topics: MqttTopics,
    qos: QoS,
    discovery_enabled: bool,
    link: BrokerLink,
    commands: SyncSender<MqttCommand>,
    /// Counts connections, so the GUI can tell a new one from the last.
    number: u32,
    connected_at: Option<Instant>,
    /// What this connection still has to be told before it counts as connected.
    greeting: VecDeque<Greeting>,
}

impl MqttSession {
    fn run(mut self, mut connection: Connection) {
        let mut backoff = ReconnectBackoff::new();
        for event in connection.iter() {
            match event {
                Ok(Event::Incoming(Incoming::ConnAck(_))) => self.begin(),
                Ok(Event::Incoming(Incoming::Publish(publish))) => self.receive(&publish),
                Ok(_) => {}
                Err(error) => {
                    let lasted = self.connected_at.take().map(|since| since.elapsed());
                    self.fail(error.to_string());
                    // The library reconnects as soon as it is polled again.
                    thread::sleep(backoff.after_failure(lasted));
                    continue;
                }
            }
            self.send_greeting();
        }
        self.link.set(LinkState::Failed("stopped".to_string()));
        log_event("warn", "mqtt.connection.closed", &[]);
    }

    /// The broker accepted the connection. It may have forgotten everything, so the
    /// subscription and the retained messages are sent again every time.
    fn begin(&mut self) {
        self.number = self.number.wrapping_add(1);
        self.connected_at = Some(Instant::now());
        self.greeting = greeting(&self.topics, self.discovery_enabled);
        log_event(
            "info",
            "mqtt.connected",
            &[("base_topic", self.topics.base.clone())],
        );
    }

    /// Queue what is left of the greeting. This thread is the one that empties the queue, so
    /// it must never wait for room: the rest follows after the next event.
    fn send_greeting(&mut self) {
        if self.greeting.is_empty() {
            return;
        }
        while let Some(message) = self.greeting.front() {
            let sent = match message {
                Greeting::Subscribe(topic) => self.client.try_subscribe(topic, self.qos),
                Greeting::Publish { topic, payload } => {
                    self.client
                        .try_publish(topic, self.qos, true, payload.clone())
                }
            };
            if sent.is_err() {
                return;
            }
            self.greeting.pop_front();
        }
        self.link.set(LinkState::Connected(self.number));
    }

    fn receive(&self, publish: &Publish) {
        // A retained message was sent at some point in the past and arrives again with every
        // connection. Acting on it would, for example, write the mic's memory each time.
        if publish.retain {
            log_event(
                "warn",
                "mqtt.command.retained.ignored",
                &[("topic", publish.topic.clone())],
            );
            return;
        }
        let payload = String::from_utf8_lossy(&publish.payload);
        if let Some(command) = parse_command(&self.topics, &publish.topic, &payload)
            && let Err(error) = self.commands.try_send(command)
        {
            log_event(
                "warn",
                "mqtt.command.dropped",
                &[("message", error.to_string())],
            );
        }
    }

    /// Record why the connection failed. Repeats of the same reason are not logged: during
    /// an outage there is one with every attempt.
    fn fail(&mut self, reason: String) {
        self.greeting.clear();
        let failed = LinkState::Failed(reason.clone());
        if self.link.state() == failed {
            return;
        }
        log_event("error", "mqtt.connection.error", &[("message", reason)]);
        self.link.set(failed);
    }
}

fn greeting(topics: &MqttTopics, discovery_enabled: bool) -> VecDeque<Greeting> {
    let discovery = if discovery_enabled {
        discovery_messages(topics)
    } else {
        Vec::new()
    };
    let publish = |(topic, payload)| Greeting::Publish { topic, payload };
    std::iter::once(Greeting::Subscribe(topics.command_wildcard()))
        .chain(discovery.into_iter().map(publish))
        .chain(std::iter::once(publish((
            topics.availability(),
            b"online".to_vec(),
        ))))
        .collect()
}

impl MqttBridge {
    /// Where the connection to the broker stands.
    pub(crate) fn link(&self) -> LinkState {
        self.link.state()
    }

    /// Send what changed since the last call, or everything on a new connection.
    ///
    /// Never waits. While there is no connection nothing is queued, and a state that did not
    /// fit in the queue is not recorded as sent, so its changes go out with the next call.
    pub(crate) fn publish_state(&mut self, state: MqttStateSnapshot) {
        let LinkState::Connected(session) = self.link.state() else {
            return;
        };
        let previous = self
            .delivered
            .take()
            .filter(|(delivered_in, _)| *delivered_in == session)
            .map(|(_, previous)| previous);
        // The level stays at zero while muted, so one message is enough.
        let still_muted = state.muted && previous.as_ref().is_some_and(|previous| previous.muted);
        let state = MqttStateSnapshot {
            input_level_percent: state.input_level_percent.filter(|_| !still_muted),
            ..state
        };
        match self.publish_changes(&state, previous.as_ref()) {
            Ok(()) => {
                self.failure_logged = false;
                self.delivered = Some((session, state));
            }
            Err(error) => {
                if !self.failure_logged {
                    self.failure_logged = true;
                    log_event(
                        "warn",
                        "mqtt.publish.error",
                        &[("message", error.to_string())],
                    );
                }
                self.delivered = previous.map(|previous| (session, previous));
            }
        }
    }

    fn publish_changes(
        &self,
        state: &MqttStateSnapshot,
        previous: Option<&MqttStateSnapshot>,
    ) -> Result<(), ClientError> {
        self.publish(self.topics.availability(), "online", true)?;

        let values = state.values();
        let sent = previous.map(MqttStateSnapshot::values).unwrap_or_default();
        if values != sent {
            match serde_json::to_vec(state) {
                Ok(json) => self.publish_value("json", json, self.retain_state)?,
                Err(error) => {
                    log_event("warn", "mqtt.json.error", &[("message", error.to_string())]);
                }
            }
        }
        for value in values.into_iter().filter(|value| !sent.contains(value)) {
            let retain = value.always_retained || self.retain_state;
            self.publish_value(value.key, value.payload, retain)?;
        }
        if let Some(input_level_percent) = state.input_level_percent {
            self.publish_value("input_level", format!("{input_level_percent:.1}"), false)?;
        }
        Ok(())
    }

    fn publish_value<V: Into<Vec<u8>>>(
        &self,
        key: &str,
        value: V,
        retain: bool,
    ) -> Result<(), ClientError> {
        self.publish(self.topics.state(key), value, retain)
    }

    /// Hand one message to the MQTT thread, failing instead of waiting when its queue is
    /// full: this runs on the GUI thread.
    fn publish<V: Into<Vec<u8>>>(
        &self,
        topic: String,
        value: V,
        retain: bool,
    ) -> Result<(), ClientError> {
        self.client.try_publish(topic, self.qos, retain, value)
    }
}

fn qos_from_u8(value: u8) -> QoS {
    match value {
        0 => QoS::AtMostOnce,
        2 => QoS::ExactlyOnce,
        _ => QoS::AtLeastOnce,
    }
}

fn trim_topic(value: &str) -> String {
    value.trim().trim_matches('/').to_string()
}

fn mqtt_url_with_client_id(url: &str, client_id: &str) -> String {
    if url.to_ascii_lowercase().contains("client_id=") {
        return url.to_string();
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!(
        "{url}{separator}client_id={}",
        mqtt_url_component(client_id)
    )
}

fn mqtt_url_component(value: &str) -> String {
    value
        .bytes()
        .flat_map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                vec![byte as char]
            }
            other => format!("%{other:02X}").chars().collect(),
        })
        .collect()
}

impl MqttTopics {
    fn availability(&self) -> String {
        format!("{}/status", self.base)
    }

    fn state(&self, key: &str) -> String {
        format!("{}/state/{key}", self.base)
    }

    fn command(&self, key: &str) -> String {
        format!("{}/command/{key}", self.base)
    }

    fn command_wildcard(&self) -> String {
        format!("{}/command/#", self.base)
    }

    fn discovery(&self, component: &str, key: &str) -> String {
        format!(
            "{}/{}/hyperx_mic_lite_{}/config",
            self.discovery_prefix, component, key
        )
    }
}

#[cfg(test)]
mod runtime_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn topics() -> MqttTopics {
        MqttTopics {
            base: "hyperx/mic".to_string(),
            discovery_prefix: "homeassistant".to_string(),
        }
    }

    #[test]
    fn topic_helpers_build_expected_paths() {
        let topics = topics();

        assert_eq!(topics.availability(), "hyperx/mic/status");
        assert_eq!(topics.state("muted"), "hyperx/mic/state/muted");
        assert_eq!(topics.command("mute"), "hyperx/mic/command/mute");
        assert_eq!(topics.command_wildcard(), "hyperx/mic/command/#");
        assert_eq!(
            topics.discovery("switch", "mute"),
            "homeassistant/switch/hyperx_mic_lite_mute/config"
        );
    }

    #[test]
    fn appends_client_id_to_plain_url() {
        assert_eq!(
            mqtt_url_with_client_id("mqtt://host:1883", "my client"),
            "mqtt://host:1883?client_id=my%20client"
        );
    }

    #[test]
    fn appends_client_id_with_ampersand_when_query_exists() {
        assert_eq!(
            mqtt_url_with_client_id("mqtt://host:1883?x=1", "abc"),
            "mqtt://host:1883?x=1&client_id=abc"
        );
    }

    #[test]
    fn keeps_url_that_already_has_client_id() {
        assert_eq!(
            mqtt_url_with_client_id("mqtt://host:1883?client_id=set", "abc"),
            "mqtt://host:1883?client_id=set"
        );
    }
}
