//! The connection to the broker: its options, its state and how retries are paced.

use std::{
    net::IpAddr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use rumqttc::{
    MqttOptions, TlsConfiguration, Transport,
    tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs::default_provider},
};
use rustls_native_certs::{CertificateResult, load_native_certs};
use url::Url;

use super::mqtt_url_with_client_id;
use crate::{config::MqttConfig, logging::log_event};

const DEFAULT_TLS_PORT: u16 = 8883;
const MISSING_HOST: &str = "The broker URL has no host name.";

const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const LONGEST_RETRY_DELAY: Duration = Duration::from_secs(60);
/// A connection that lasted this long counts as healthy, so the next failure starts again
/// from the first delay. A broker that accepts and drops the client at once keeps backing off.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);

/// Where the connection to the broker stands.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LinkState {
    Connecting,
    /// Connected and subscribed. The number changes with every connection.
    Connected(u32),
    /// The last attempt failed for this reason; another one follows.
    Failed(String),
}

/// The connection's state, shared by the MQTT thread and the GUI.
#[derive(Clone)]
pub(super) struct BrokerLink(Arc<Mutex<LinkState>>);

impl BrokerLink {
    pub(super) fn new() -> Self {
        Self(Arc::new(Mutex::new(LinkState::Connecting)))
    }

    pub(super) fn state(&self) -> LinkState {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set(&self, state: LinkState) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }
}

/// How long to wait before the next connection attempt: doubling from one second to a minute.
pub(super) struct ReconnectBackoff {
    next: Duration,
}

impl ReconnectBackoff {
    pub(super) fn new() -> Self {
        Self {
            next: FIRST_RETRY_DELAY,
        }
    }

    /// The delay after a failure. `connected_for` is how long the lost connection had lasted,
    /// or `None` if the attempt never got through.
    pub(super) fn after_failure(&mut self, connected_for: Option<Duration>) -> Duration {
        let delay = if connected_for.is_some_and(|lasted| lasted >= HEALTHY_AFTER) {
            FIRST_RETRY_DELAY
        } else {
            self.next
        };
        self.next = (delay * 2).min(LONGEST_RETRY_DELAY);
        delay
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scheme {
    Tcp,
    Tls,
    WebSocket,
    SecureWebSocket,
}

impl Scheme {
    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "mqtt" | "tcp" => Some(Self::Tcp),
            "mqtts" | "ssl" => Some(Self::Tls),
            "ws" => Some(Self::WebSocket),
            "wss" => Some(Self::SecureWebSocket),
            _ => None,
        }
    }

    fn is_websocket(self) -> bool {
        matches!(self, Self::WebSocket | Self::SecureWebSocket)
    }
}

/// Translate the saved settings into client options, or explain what is wrong with them.
///
/// Some settings made rumqttc panic, which closed the app at every start: a zero
/// `inflight_num`, an empty `client_id` in the URL, and, for TLS, a system certificate it
/// could not read. They are turned into errors here, before the library sees them.
pub(super) fn broker_options(config: &MqttConfig) -> Result<MqttOptions, String> {
    let (scheme, mut url) = parse_broker_url(&config.url)?;
    if url.port().is_none() && scheme == Scheme::Tls {
        url.set_port(Some(DEFAULT_TLS_PORT))
            .map_err(|()| MISSING_HOST.to_string())?;
    }
    // Always parsed as plain MQTT, so the library never builds its own TLS configuration;
    // the transport is set below.
    let parsed = MqttOptions::parse_url(mqtt_url_with_client_id(url.as_str(), &config.client_id))
        .map_err(|error| error.to_string())?;
    let mut options = if scheme.is_websocket() {
        websocket_options(scheme, &url, &parsed)?
    } else {
        parsed
    };
    match scheme {
        Scheme::Tcp => {}
        Scheme::Tls => {
            let tls = tls_configuration(load_native_certs())?;
            options.set_transport(Transport::tls_with_config(tls));
        }
        Scheme::WebSocket => {
            options.set_transport(Transport::Ws);
        }
        Scheme::SecureWebSocket => {
            let tls = tls_configuration(load_native_certs())?;
            options.set_transport(Transport::wss_with_config(tls));
        }
    }
    options.set_client_id(config.client_id.clone());
    options.set_keep_alive(Duration::from_secs(config.keep_alive_secs));
    options.set_clean_session(config.clean_session);
    if let Some(username) = config.username.as_ref().filter(|value| !value.is_empty()) {
        options.set_credentials(username, config.password.clone().unwrap_or_default());
    }
    Ok(options)
}

/// Whether anyone on the way to the broker could read the password.
pub(crate) fn sends_password_unencrypted(config: &MqttConfig) -> bool {
    let Ok((scheme, url)) = parse_broker_url(&config.url) else {
        return false;
    };
    let is_set = |value: &Option<String>| value.as_ref().is_some_and(|value| !value.is_empty());
    let has_password =
        url.password().is_some() || (is_set(&config.username) && is_set(&config.password));
    let host = url.host_str().unwrap_or_default();
    let stays_on_this_computer = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    has_password && !stays_on_this_computer && matches!(scheme, Scheme::Tcp | Scheme::WebSocket)
}

/// Split the scheme off a broker URL and check the parts the library trusts blindly. The
/// returned URL has the scheme `mqtt`.
fn parse_broker_url(text: &str) -> Result<(Scheme, Url), String> {
    let (scheme, rest) = text
        .trim()
        .split_once("://")
        .and_then(|(name, rest)| Some((Scheme::parse(name)?, rest)))
        .ok_or("The broker URL must start with mqtt://, mqtts://, ws:// or wss://.")?;
    let url = Url::parse(&format!("mqtt://{rest}"))
        .map_err(|error| format!("The broker URL is not valid: {error}."))?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(MISSING_HOST.to_string());
    }
    for (name, value) in url.query_pairs() {
        if name == "inflight_num" && value.parse() == Ok(0u16) {
            return Err("inflight_num in the broker URL must be at least 1.".to_string());
        }
        if name == "client_id" && value.is_empty() {
            return Err("client_id in the broker URL must not be empty.".to_string());
        }
    }
    Ok((scheme, url))
}

/// Options for a WebSocket broker. For those the library expects the whole URL as the broker
/// address, but its own URL parser passes only the host, so it never connects.
fn websocket_options(
    scheme: Scheme,
    url: &Url,
    parsed: &MqttOptions,
) -> Result<MqttOptions, String> {
    if let Some((name, _)) = url.query_pairs().find(|(name, _)| name != "client_id") {
        return Err(format!(
            "The option {name} is not supported in a WebSocket broker URL."
        ));
    }
    let (name, default_port) = if scheme == Scheme::SecureWebSocket {
        ("wss", 443)
    } else {
        ("ws", 80)
    };
    let host = url.host_str().unwrap_or_default();
    let port = url.port().unwrap_or(default_port);
    let address = format!("{name}://{host}:{port}{}", url.path());
    let mut options = MqttOptions::new(parsed.client_id(), address, port);
    if let Some(login) = parsed.credentials() {
        options.set_credentials(login.username, login.password);
    }
    Ok(options)
}

/// A TLS configuration trusting every system root certificate that can be read. Unreadable
/// ones are skipped and logged: other roots usually cover the broker.
fn tls_configuration(system: CertificateResult) -> Result<TlsConfiguration, String> {
    let mut roots = RootCertStore::empty();
    let (_, rejected) = roots.add_parsable_certificates(system.certs);
    let skipped = rejected + system.errors.len();
    if skipped > 0 {
        let first_error = system.errors.first().map(ToString::to_string);
        log_event(
            "warn",
            "mqtt.tls.certificates.skipped",
            &[
                ("count", skipped.to_string()),
                ("message", first_error.unwrap_or_default()),
            ],
        );
    }
    if roots.is_empty() {
        return Err("No usable root certificate was found on this system.".to_string());
    }
    let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConfiguration::from(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn config_with_url(url: &str) -> MqttConfig {
        MqttConfig {
            url: url.to_string(),
            ..MqttConfig::default()
        }
    }

    #[test]
    fn a_password_on_an_unencrypted_connection_is_noticed() {
        let with_login = |url: &str| MqttConfig {
            username: Some("mic".to_string()),
            password: Some("secret".to_string()),
            ..config_with_url(url)
        };

        for url in [
            "mqtt://broker",
            "tcp://192.168.0.24:1883",
            "ws://broker/mqtt",
        ] {
            assert!(sends_password_unencrypted(&with_login(url)), "{url}");
            assert!(!sends_password_unencrypted(&config_with_url(url)), "{url}");
        }
        for url in [
            "mqtts://broker",
            "wss://broker/mqtt",
            "mqtt://localhost",
            "mqtt://127.0.0.1",
            "mqtt://[::1]:1883",
        ] {
            assert!(!sends_password_unencrypted(&with_login(url)), "{url}");
        }
        assert!(sends_password_unencrypted(&config_with_url(
            "mqtt://mic:secret@broker"
        )));
    }

    #[test]
    fn retries_slow_down_to_once_a_minute() {
        let mut backoff = ReconnectBackoff::new();

        let delays = (0..8)
            .map(|_| backoff.after_failure(None).as_secs())
            .collect::<Vec<_>>();

        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn losing_a_healthy_connection_retries_soon() {
        let mut backoff = ReconnectBackoff::new();
        for _ in 0..8 {
            backoff.after_failure(None);
        }

        assert_eq!(backoff.after_failure(Some(HEALTHY_AFTER)).as_secs(), 1);
        assert_eq!(backoff.after_failure(None).as_secs(), 2);
    }

    #[test]
    fn a_broker_that_drops_every_client_at_once_keeps_backing_off() {
        let mut backoff = ReconnectBackoff::new();

        let delays = (0..4)
            .map(|_| {
                backoff
                    .after_failure(Some(Duration::from_millis(5)))
                    .as_secs()
            })
            .collect::<Vec<_>>();

        assert_eq!(delays, [1, 2, 4, 8]);
    }

    #[test]
    fn urls_that_made_the_library_panic_are_reported_instead() {
        for url in [
            "mqtt://broker?inflight_num=0",
            "mqtt://broker?inflight%5Fnum=0",
            "mqtt://broker?client_id=&clean_session=false",
            "mqtt://",
            "mqtt://?client_id=x",
            "broker:1883",
            "http://broker",
            "",
        ] {
            assert!(
                broker_options(&config_with_url(url)).is_err(),
                "{url:?} must be rejected"
            );
        }
    }

    #[test]
    fn tcp_urls_keep_their_address_and_options() {
        let options = broker_options(&config_with_url(
            "MQTT://user:pw@broker:1884?inflight_num=7",
        ))
        .expect("options");

        assert_eq!(options.broker_address(), ("broker".to_string(), 1884));
        assert_eq!(options.inflight(), 7);
        assert_eq!(options.client_id(), MqttConfig::default().client_id);
        assert_eq!(options.credentials().expect("login").username, "user");
        assert!(matches!(options.transport(), Transport::Tcp));
    }

    #[test]
    fn default_ports_follow_the_scheme() {
        for (url, port) in [
            ("tcp://broker", 1883),
            ("mqtts://broker", 8883),
            ("ssl://broker", 8883),
            ("ws://broker/mqtt", 80),
            ("wss://broker/mqtt", 443),
        ] {
            let options = broker_options(&config_with_url(url)).expect(url);
            assert_eq!(options.broker_address().1, port, "{url}");
        }
    }

    #[test]
    fn websocket_brokers_are_addressed_by_url() {
        let options =
            broker_options(&config_with_url("ws://user:pw@broker:9001/mqtt")).expect("options");

        assert_eq!(options.broker_address().0, "ws://broker:9001/mqtt");
        assert_eq!(options.credentials().expect("login").password, "pw");
        assert!(matches!(options.transport(), Transport::Ws));
    }

    #[test]
    fn the_configured_username_replaces_the_one_in_the_url() {
        let config = MqttConfig {
            username: Some("saved".to_string()),
            password: Some("secret".to_string()),
            ..config_with_url("mqtt://user:pw@broker")
        };

        let login = broker_options(&config)
            .expect("options")
            .credentials()
            .expect("login");

        assert_eq!(login.username, "saved");
        assert_eq!(login.password, "secret");
    }

    #[test]
    fn an_unreadable_certificate_store_is_an_error_and_not_a_panic() {
        let dir = TempDir::new();
        let broken = dir.path().join("broken.pem");
        let body = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        std::fs::write(&broken, body).expect("write");
        let missing = dir.path().join("missing.pem");

        for file in [broken, missing] {
            let system = rustls_native_certs::load_certs_from_paths(Some(&file), None);
            assert!(tls_configuration(system).is_err(), "{}", file.display());
        }
    }

    #[test]
    fn one_bad_certificate_does_not_disable_tls() {
        let mut system = load_native_certs();
        assert!(
            !system.certs.is_empty(),
            "this system has root certificates"
        );
        system.certs.insert(0, vec![0u8; 4].into());

        assert!(tls_configuration(system).is_ok());
    }
}
