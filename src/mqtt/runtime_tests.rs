//! Drives the MQTT runtime against a small broker on the loopback interface.

use std::{
    io::{self, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use super::*;

/// Generous, because CI machines stall; a healthy run needs a fraction of it.
const PATIENCE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

/// What the broker received, tagged with the number of the connection it arrived on.
#[derive(Clone, Debug, PartialEq)]
enum Received {
    Subscribe {
        session: u32,
        topic: String,
    },
    Publish {
        session: u32,
        topic: String,
        payload: String,
    },
}

/// A broker that accepts every client, acknowledges what it is sent and records it.
struct TestBroker {
    address: SocketAddr,
    received: Arc<Mutex<Vec<Received>>>,
    client: Arc<Mutex<Option<TcpStream>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TestBroker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let broker = Self {
            address: listener.local_addr().expect("local address"),
            received: Arc::default(),
            client: Arc::default(),
        };
        let received = broker.received.clone();
        let client = broker.client.clone();
        thread::spawn(move || {
            for (session, stream) in (1..).zip(listener.incoming()) {
                let stream = stream.expect("accept");
                *lock(&client) = Some(stream.try_clone().expect("clone stream"));
                // An error only means that this client is gone; wait for the next one.
                let _ = serve(stream, session, &received);
            }
        });
        broker
    }

    fn wait_until(&self, what: &str, met: impl Fn(&[Received]) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !met(&lock(&self.received)) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; received {:#?}",
                lock(&self.received)
            );
            thread::sleep(POLL);
        }
    }

    fn drop_client(&self) {
        if let Some(client) = lock(&self.client).as_ref() {
            client
                .shutdown(std::net::Shutdown::Both)
                .expect("close the client connection");
        }
    }

    /// Deliver a QoS 0 message to the connected client.
    fn deliver(&self, topic: &str, payload: &str, retained: bool) {
        let mut body = Vec::from((topic.len() as u16).to_be_bytes());
        body.extend_from_slice(topic.as_bytes());
        body.extend_from_slice(payload.as_bytes());
        let mut packet = vec![0x30 | u8::from(retained), body.len() as u8];
        packet.extend_from_slice(&body);
        lock(&self.client)
            .as_mut()
            .expect("a connected client")
            .write_all(&packet)
            .expect("deliver message");
    }
}

fn read_packet(reader: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    let header = byte[0];
    let mut length = 0usize;
    for shift in [0, 7, 14, 21] {
        reader.read_exact(&mut byte)?;
        length |= usize::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok((header, body))
}

fn text_at(body: &[u8], offset: usize) -> (String, usize) {
    let length = usize::from(u16::from_be_bytes([body[offset], body[offset + 1]]));
    let end = offset + 2 + length;
    let text = String::from_utf8_lossy(&body[offset + 2..end]).into_owned();
    (text, end)
}

fn serve(stream: TcpStream, session: u32, received: &Mutex<Vec<Received>>) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        let (header, body) = read_packet(&mut reader)?;
        match header >> 4 {
            // CONNECT: accepted, no stored session.
            1 => writer.write_all(&[0x20, 2, 0, 0])?,
            3 => {
                let (topic, mut payload_start) = text_at(&body, 0);
                if header & 0b110 != 0 {
                    writer.write_all(&[0x40, 2, body[payload_start], body[payload_start + 1]])?;
                    payload_start += 2;
                }
                lock(received).push(Received::Publish {
                    session,
                    topic,
                    payload: String::from_utf8_lossy(&body[payload_start..]).into_owned(),
                });
            }
            8 => {
                let (topic, _) = text_at(&body, 2);
                writer.write_all(&[0x90, 3, body[0], body[1], 1])?;
                lock(received).push(Received::Subscribe { session, topic });
            }
            12 => writer.write_all(&[0xd0, 0])?,
            _ => {}
        }
    }
}

fn config_for(address: SocketAddr) -> MqttConfig {
    MqttConfig {
        enabled: true,
        url: format!("mqtt://{address}"),
        base_topic: "test/mic".to_string(),
        ..MqttConfig::default()
    }
}

fn start(address: SocketAddr) -> MqttRuntime {
    start_mqtt_runtime(&config_for(address))
        .expect("valid settings")
        .expect("MQTT is enabled")
}

fn state(mic_volume: u8) -> MqttStateSnapshot {
    MqttStateSnapshot {
        available: true,
        device_name: "HyperX QuadCast S".to_string(),
        device_state: "active".to_string(),
        muted: false,
        mic_volume,
        mic_monitoring: Some(71),
        headphone_volume: Some(5),
        input_level_percent: Some(12.5),
        polar_pattern: "cardioid".to_string(),
        lighting_available: true,
        effect: "wave".to_string(),
        target: "all".to_string(),
        brightness: 100,
        speed: 75,
        live_when_muted: true,
    }
}

/// Publish `state` every few milliseconds, as the GUI does once a second, for the rest of
/// the test process.
fn publish_continuously(mut bridge: MqttBridge, state: MqttStateSnapshot) {
    thread::spawn(move || {
        loop {
            bridge.publish_state(state.clone());
            thread::sleep(POLL);
        }
    });
}

fn has_publish(received: &[Received], in_session: u32, name: &str, value: &str) -> bool {
    received.iter().any(|entry| {
        matches!(entry, Received::Publish { session, topic, payload }
            if *session == in_session && topic == name && payload == value)
    })
}

fn has_subscription(received: &[Received], in_session: u32) -> bool {
    received.contains(&Received::Subscribe {
        session: in_session,
        topic: "test/mic/command/#".to_string(),
    })
}

fn has_full_state(received: &[Received], session: u32) -> bool {
    [
        ("test/mic/status", "online"),
        ("test/mic/state/availability", "online"),
        ("test/mic/state/mute", "OFF"),
        ("test/mic/state/mic_volume", "42"),
        ("test/mic/state/effect", "wave"),
    ]
    .iter()
    .all(|(topic, payload)| has_publish(received, session, topic, payload))
}

fn has_discovery(received: &[Received], in_session: u32) -> bool {
    received.iter().any(|entry| {
        matches!(entry, Received::Publish { session, topic, .. }
            if *session == in_session
                && topic == "homeassistant/switch/hyperx_mic_lite_mute/config")
    })
}

/// A loopback port nothing listens on.
fn closed_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.local_addr().expect("local address")
}

#[test]
fn publishing_never_blocks_while_the_broker_is_unreachable() {
    let mut bridge = start(closed_address()).bridge;
    let (done, finished) = mpsc::channel();

    thread::spawn(move || {
        for round in 0..200u32 {
            bridge.publish_state(state((round % 100) as u8));
        }
        let _ = done.send(());
    });

    assert!(
        finished.recv_timeout(Duration::from_secs(5)).is_ok(),
        "publishing blocked on the full request queue"
    );
}

#[test]
fn publishing_never_blocks_when_the_queue_is_full() {
    let options = rumqttc::MqttOptions::new("test", "127.0.0.1", 1883);
    // Nobody works on this connection, so nothing ever leaves the queue.
    let (client, _connection) = Client::new(options, MQTT_REQUEST_QUEUE_LIMIT);
    let link = BrokerLink::new();
    link.set(LinkState::Connected(1));
    let mut bridge = MqttBridge {
        client,
        topics: MqttTopics {
            base: "test/mic".to_string(),
            discovery_prefix: "homeassistant".to_string(),
        },
        qos: QoS::AtLeastOnce,
        retain_state: true,
        link,
        delivered: None,
        failure_logged: false,
    };
    let (done, finished) = mpsc::channel();

    thread::spawn(move || {
        for round in 0..200u32 {
            bridge.publish_state(state((round % 100) as u8));
        }
        let _ = done.send(bridge.failure_logged);
    });

    let queue_was_full = finished
        .recv_timeout(Duration::from_secs(5))
        .expect("publishing blocked on the full request queue");
    assert!(queue_was_full);
}

#[test]
fn a_refused_connection_is_not_retried_in_a_tight_loop() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let attempts = Arc::new(AtomicU32::new(0));
    let counter = attempts.clone();
    thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });

    let _runtime = start(address);
    thread::sleep(Duration::from_millis(2500));

    let attempts = attempts.load(Ordering::Relaxed);
    assert!(
        (1..=4).contains(&attempts),
        "expected a few attempts in 2.5 s, saw {attempts}"
    );
}

#[test]
fn every_connection_gets_the_subscription_discovery_and_full_state() {
    let broker = TestBroker::start();
    let runtime = start(broker.address);
    publish_continuously(runtime.bridge, state(42));
    broker.wait_until("the first session", |received| {
        has_subscription(received, 1) && has_discovery(received, 1) && has_full_state(received, 1)
    });

    broker.drop_client();

    broker.wait_until("the second session", |received| {
        has_subscription(received, 2) && has_discovery(received, 2) && has_full_state(received, 2)
    });
    broker.deliver("test/mic/command/mute", "ON", false);
    let command = runtime.commands.recv_timeout(PATIENCE);
    assert!(
        matches!(command, Ok(MqttCommand::SetMute(true))),
        "remote control must work after a broker restart, got {command:?}"
    );
}

#[test]
fn retained_commands_are_not_replayed() {
    let broker = TestBroker::start();
    let runtime = start(broker.address);
    broker.wait_until("the subscription", |received| has_subscription(received, 1));

    broker.deliver("test/mic/command/save", "", true);
    broker.deliver("test/mic/command/mute", "ON", false);

    let first = runtime.commands.recv_timeout(PATIENCE);
    assert!(
        matches!(first, Ok(MqttCommand::SetMute(true))),
        "the retained save must be skipped, got {first:?}"
    );
}

#[test]
fn the_link_reports_connected_only_once_the_broker_answered() {
    let broker = TestBroker::start();
    let connected = start(broker.address).bridge;
    let refused = start(closed_address()).bridge;

    let deadline = Instant::now() + PATIENCE;
    while !matches!(connected.link(), LinkState::Connected(1))
        || !matches!(refused.link(), LinkState::Failed(_))
    {
        assert!(
            Instant::now() < deadline,
            "unexpected states {:?} and {:?}",
            connected.link(),
            refused.link()
        );
        thread::sleep(POLL);
    }
}

#[test]
fn nothing_is_queued_while_there_is_no_connection() {
    // Bound but never accepted from, so the client keeps waiting for an answer.
    let silent = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let mut bridge = start(silent.local_addr().expect("local address")).bridge;

    bridge.publish_state(state(42));

    assert!(!matches!(bridge.link(), LinkState::Connected(_)));
    assert!(bridge.delivered.is_none(), "the state counts as not sent");
}

#[test]
fn settings_that_cannot_work_are_reported() {
    let config = MqttConfig {
        enabled: true,
        url: "mqtt://broker?inflight_num=0".to_string(),
        ..MqttConfig::default()
    };

    assert!(start_mqtt_runtime(&config).is_err());
}

#[test]
fn a_disabled_integration_starts_nothing() {
    let runtime = start_mqtt_runtime(&MqttConfig::default());

    assert!(matches!(runtime, Ok(None)));
}
