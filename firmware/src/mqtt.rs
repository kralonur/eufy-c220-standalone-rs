//! MQTT control, telemetry and optional Home Assistant discovery.
//!
//! The broker is contacted only when a host is configured, so a camera that has
//! never been provisioned makes no outbound connection at all. Credentials and the
//! broker's CA live in NVRAM; the password file is checked the same way the RTSP
//! password is, because a world-readable secret is not a secret.
//!
//! Commands take the same path as the HTTP control API: this module calls the same
//! handlers rather than reimplementing them, so a PTZ command over MQTT cannot
//! behave differently from the same command over HTTPS.

#[cfg(test)]
mod tests;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, QoS};
use tokio::time::{interval, sleep};
use tracing::{info, warn};

use crate::control::{
    ControlInner, night_mode, ptz_center, ptz_move, ptz_rotate_owned, ptz_stop, status_response,
    talkback_start, talkback_status_response, talkback_stop,
};
use crate::security;

/// Broker host, mapped from the boot script. Without it there is no MQTT at all.
const HOST_ENV: &str = "MQTT_HOST";
const PORT_ENV: &str = "MQTT_PORT";
const USERNAME_ENV: &str = "MQTT_USERNAME";
const PASSWORD_FILE_ENV: &str = "MQTT_PASSWORD_FILE";
const CA_FILE_ENV: &str = "MQTT_CA_FILE";
const TOPIC_PREFIX_ENV: &str = "MQTT_TOPIC_PREFIX";
const DISCOVERY_PREFIX_ENV: &str = "MQTT_DISCOVERY_PREFIX";
const DISCOVERY_ENV: &str = "MQTT_DISCOVERY";

/// IANA MQTT-over-TLS port, used when the configuration does not name one.
const DEFAULT_TLS_PORT: u16 = 8883;

/// Prefix used when the configuration does not name one.
const DEFAULT_TOPIC_PREFIX: &str = "eufy_c220";
const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";

/// How long a `ptz/hold` may drive toward a calibrated limit without a release
/// message. Its generation-owned stop cannot interrupt a newer command.
const HOLD_TIMEOUT: Duration = Duration::from_secs(10);
/// Poll interval for superseded holds; service closure wakes them immediately.
const HOLD_STEP_INTERVAL: Duration = Duration::from_millis(200);
/// PTZ speed used for every MQTT command, on the 0-10 scale.
const COMMAND_SPEED: u8 = 5;

/// How often telemetry is published.
const TELEMETRY_INTERVAL: Duration = Duration::from_secs(10);
/// Delay before reconnecting after a broker or connection failure.
const RECONNECT_DELAY: Duration = Duration::from_secs(10);

/// Broker settings read from the environment.
pub struct MqttConfig {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<Zeroizing<String>>,
    ca_file: PathBuf,
    topic_prefix: String,
    discovery_prefix: String,
    discovery_enabled: bool,
    client_id: String,
}

impl MqttConfig {
    /// Read the broker settings, or `None` when no host is configured.
    pub fn from_env() -> io::Result<Option<Self>> {
        let Some(host) = environment(HOST_ENV)? else {
            return Ok(None);
        };
        let ca_file = require_ca_file(environment(CA_FILE_ENV)?.map(PathBuf::from))?;
        let port = match environment(PORT_ENV)? {
            Some(value) => value.trim().parse::<u16>().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{PORT_ENV} must be a port number: {error}"),
                )
            })?,
            None => DEFAULT_TLS_PORT,
        };
        let username = environment(USERNAME_ENV)?;
        let password = security::secret_file(PASSWORD_FILE_ENV)?
            .map(|password| Zeroizing::new(password.trim().to_string()));
        if username.is_some() != password.is_some()
            || password
                .as_deref()
                .is_some_and(|password| password.is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MQTT username and nonempty password file must be configured together",
            ));
        }
        // The camera's own derived name makes the client id unique per camera, which
        // is what keeps two cameras from displacing each other on the broker.
        let host_label = security::host_label("HOST_NAME", "c220")?;
        let client_id = format!("eufy-c220-{host_label}");
        let prefix = topic_prefix(TOPIC_PREFIX_ENV, DEFAULT_TOPIC_PREFIX)?;
        // The boot script names each camera from its board serial, so this only
        // happens with no board identity at all. Two such cameras would share one
        // client id - the broker disconnects each in turn - and one set of topics.
        if host_label == "c220" && prefix == DEFAULT_TOPIC_PREFIX {
            warn!(
                "MQTT is using the default camera name and topic prefix; a second camera \
                 configured the same way would displace this one on the broker"
            );
        }
        Ok(Some(Self {
            host,
            port,
            username,
            password,
            ca_file,
            topic_prefix: prefix,
            discovery_prefix: topic_prefix(DISCOVERY_PREFIX_ENV, DEFAULT_DISCOVERY_PREFIX)?,
            discovery_enabled: security::flag(DISCOVERY_ENV, false)?,
            client_id,
        }))
    }
}

/// A topic prefix from the environment, or `default`.
///
/// The prefix is used in subscriptions and pasted into the discovery JSON, so it is
/// held to plain topic levels: a `+` or `#` would subscribe to wildcards, an empty
/// level or surrounding `/` would publish to topics the broker refuses - failing
/// the session every reconnect - and a `"` would break every discovery document.
fn topic_prefix(variable: &str, default: &str) -> io::Result<String> {
    parse_topic_prefix(variable, default, environment(variable)?.as_deref())
}

fn parse_topic_prefix(variable: &str, default: &str, value: Option<&str>) -> io::Result<String> {
    let Some(value) = value else {
        return Ok(default.to_string());
    };
    let value = value.trim();
    let valid = value.split('/').all(|level| {
        !level.is_empty()
            && level
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    });
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{variable} must be topic levels of A-Z a-z 0-9 _ - . joined by /"),
        ));
    }
    Ok(value.to_string())
}

fn require_ca_file(ca_file: Option<PathBuf>) -> io::Result<PathBuf> {
    let path = ca_file.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{CA_FILE_ENV} is required when {HOST_ENV} is configured"),
        )
    })?;
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MQTT CA path must be absolute",
        ));
    }
    Ok(path)
}

fn environment(variable: &str) -> io::Result<Option<String>> {
    match std::env::var(variable) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{variable} is not valid UTF-8"),
        )),
    }
}

/// Queue one retained publish without waiting for room. See
/// [`MqttTask::publish_state`] for why it must not wait.
fn publish(client: &AsyncClient, topic: String, payload: impl Into<Vec<u8>>) {
    if client
        .try_publish(topic, QoS::AtLeastOnce, true, payload)
        .is_err()
    {
        warn!("MQTT request queue full; this update is dropped and resent next tick");
    }
}

/// The body of an HTTP-style response produced by the shared control handlers.
fn response_body(response: &[u8]) -> &str {
    let text = std::str::from_utf8(response).unwrap_or_default();
    match text.find("\r\n\r\n") {
        Some(index) => text[index + 4..].trim(),
        None => text.trim(),
    }
}

/// The MQTT session, sharing the control plane the HTTP API uses.
pub(crate) struct MqttTask {
    config: MqttConfig,
    control: Arc<ControlInner>,
    /// Set while a `ptz/hold` stepping loop is running, so a second hold replaces it
    /// rather than racing it.
    holding: Arc<AtomicU64>,
}

impl MqttTask {
    pub(crate) fn new(config: MqttConfig, control: Arc<ControlInner>) -> Self {
        Self {
            config,
            control,
            holding: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Run until the process ends, reconnecting after failures.
    pub(crate) async fn run(self) {
        let mut shutdown = self.control.shutdown();
        loop {
            let result = tokio::select! {
                biased;
                _ = shutdown.wait() => return,
                result = self.session() => result,
            };
            if let Err(error) = result {
                warn!(%error, "MQTT session ended; reconnecting");
            }
            tokio::select! {
                biased;
                _ = shutdown.wait() => return,
                _ = sleep(RECONNECT_DELAY) => {},
            }
        }
    }

    async fn session(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let prefix = &self.config.topic_prefix;
        let mut options =
            MqttOptions::new(&self.config.client_id, &self.config.host, self.config.port);
        options.set_keep_alive(Duration::from_secs(30));

        let ca_file = &self.config.ca_file;
        let ca = std::fs::read(ca_file).map_err(|error| {
            io::Error::other(format!(
                "MQTT CA file {} is unreadable: {error}",
                ca_file.display()
            ))
        })?;
        options.set_transport(rumqttc::Transport::tls_with_config(
            rumqttc::TlsConfiguration::Simple {
                ca,
                alpn: None,
                client_auth: None,
            },
        ));
        info!(ca = %ca_file.display(), port = self.config.port, "MQTT over TLS");

        // Anything watching the broker learns the camera is gone even if it loses
        // power, because the broker publishes this on the camera's behalf.
        options.set_last_will(rumqttc::LastWill::new(
            format!("{prefix}/availability"),
            "offline",
            QoS::AtLeastOnce,
            true,
        ));
        if let Some(username) = &self.config.username {
            options.set_credentials(
                username,
                self.config
                    .password
                    .as_ref()
                    .map_or("", |password| password.as_str()),
            );
        }

        let (client, mut eventloop) = AsyncClient::new(options, 64);
        for topic in [
            format!("{prefix}/ptz/set"),
            format!("{prefix}/ptz/hold"),
            format!("{prefix}/ptz/center"),
            // The dashboard's PTZ card drives these two; without them a held button
            // and a recentre command go nowhere at all.
            format!("{prefix}/ptz/move"),
            format!("{prefix}/ptz/calibrate"),
            format!("{prefix}/night_mode/set"),
            format!("{prefix}/talkback/set"),
        ] {
            client.subscribe(topic, QoS::AtLeastOnce).await?;
        }

        let mut ticker = interval(TELEMETRY_INTERVAL);
        loop {
            tokio::select! {
                event = eventloop.poll() => match event? {
                    Event::Incoming(Incoming::ConnAck(_)) => {
                        info!(host = %self.config.host, port = self.config.port, "MQTT connected");
                        client.try_publish(
                            format!("{prefix}/availability"),
                            QoS::AtLeastOnce,
                            true,
                            "online",
                        )?;
                        // Every connection, not just the first: the messages are retained
                        // and idempotent, so a broker that lost its retained store - or that
                        // was only just granted write access to the discovery prefix - repairs
                        // itself on the camera's next reconnect instead of waiting for a reboot.
                        if self.config.discovery_enabled {
                            self.publish_discovery(&client);
                        }
                        self.publish_state(&client).await;
                    }
                    // A retained command would run again on every reconnect - a
                    // calibration sweep after each restart - so only live ones count.
                    Event::Incoming(Incoming::Publish(publish)) if publish.retain => {
                        warn!(topic = %publish.topic, "ignoring a retained MQTT command");
                    }
                    Event::Incoming(Incoming::Publish(publish)) => {
                        self.handle_command(&publish.topic, &publish.payload).await;
                        self.publish_state(&client).await;
                    }
                    _ => {}
                },
                _ = ticker.tick() => {
                    self.publish_state(&client).await;
                }
            }
        }
    }

    async fn handle_command(&self, topic: &str, payload: &[u8]) {
        let payload = String::from_utf8_lossy(payload);
        let command = payload.trim();
        let prefix = &self.config.topic_prefix;
        let (name, value) = match topic
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            Some(name) => (name, command),
            None => {
                warn!(%topic, "MQTT command outside the camera's topic prefix");
                return;
            }
        };
        match name {
            "ptz/set" => {
                self.cancel_hold();
                // Checked before it is formatted into JSON, so a payload cannot add
                // fields of its own.
                let direction = value.to_ascii_lowercase();
                let ("left" | "right" | "up" | "down" | "stop") = direction.as_str() else {
                    warn!(%value, "ptz/set takes left, right, up, down or stop");
                    return;
                };
                let body = format!(
                    r#"{{"direction":"{direction}","degrees":30,"speed":{COMMAND_SPEED}}}"#
                );
                self.report("ptz/set", ptz_move(&self.control, body.as_bytes()).await);
            }
            "ptz/hold" => match value {
                "stop" => {
                    self.cancel_hold();
                    self.report("ptz/hold", ptz_stop(&self.control).await);
                }
                direction @ ("left" | "right" | "up" | "down") => {
                    self.start_hold(direction.to_string()).await;
                }
                other => warn!(%other, "ptz/hold takes left, right, up, down or stop"),
            },
            "ptz/move" => match value {
                "stop" | "off" | "" => {
                    self.cancel_hold();
                    self.report("ptz/move", ptz_stop(&self.control).await);
                }
                direction @ ("left" | "right" | "up" | "down") => {
                    self.start_hold(direction.to_string()).await;
                }
                other => warn!(%other, "ptz/move takes left, right, up, down or stop"),
            },
            "ptz/calibrate" => {
                self.cancel_hold();
                self.report("ptz/calibrate", ptz_center(&self.control).await);
            }
            "ptz/center" => {
                self.cancel_hold();
                self.report("ptz/center", ptz_center(&self.control).await);
            }
            "night_mode/set" => {
                let mode = match value {
                    "auto" => 0,
                    "night" => 1,
                    "day" => 2,
                    other => match other.parse::<u8>() {
                        Ok(mode @ 0..=2) => mode,
                        _ => {
                            warn!(%other, "night_mode/set takes auto, night, day, 0, 1 or 2");
                            return;
                        }
                    },
                };
                let body = format!(r#"{{"mode":{mode}}}"#);
                self.report(
                    "night_mode/set",
                    night_mode(&self.control, body.as_bytes()).await,
                );
            }
            "talkback/set" => match value.to_ascii_uppercase().as_str() {
                "ON" | "START" => self.report("talkback/set", talkback_start(&self.control).await),
                "OFF" | "STOP" => self.report("talkback/set", talkback_stop(&self.control).await),
                other => warn!(%other, "talkback/set takes ON or OFF"),
            },
            other => warn!(%other, "unrecognised MQTT command topic"),
        }
    }

    /// Rotate while the button is held: one continuous motor command, ended by
    /// `ptz/hold stop`, any other movement command, or [`HOLD_TIMEOUT`] as a safety
    /// net in case the release message never arrives.
    async fn start_hold(&self, direction: String) {
        let generation = self.holding.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let body = format!(r#"{{"direction":"{direction}","speed":{COMMAND_SPEED}}}"#);
        let (response, motion) = ptz_rotate_owned(&self.control, body.as_bytes()).await;
        self.report("ptz/hold", response);
        let Some(motion) = motion else {
            return;
        };
        let mut shutdown = self.control.shutdown();
        let holding = Arc::clone(&self.holding);
        tokio::spawn(async move {
            let deadline = Instant::now() + HOLD_TIMEOUT;
            while holding.load(Ordering::Acquire) == generation && Instant::now() < deadline {
                tokio::select! {
                    biased;
                    _ = shutdown.wait() => break,
                    _ = sleep(HOLD_STEP_INTERVAL) => {},
                }
            }
            // An old release/timeout never stops a newer HTTP or MQTT move.
            let _ = tokio::task::spawn_blocking(move || motion.stop()).await;
        });
    }

    fn cancel_hold(&self) {
        self.holding.fetch_add(1, Ordering::AcqRel);
    }

    /// Log what a command answered; the HTTP status line is enough to tell success.
    fn report(&self, topic: &str, response: Vec<u8>) {
        let line = String::from_utf8_lossy(&response)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        if line.contains(" 200 ") {
            info!(topic, "MQTT command applied");
        } else {
            warn!(topic, response = %line, "MQTT command rejected");
        }
    }

    /// Publish availability, human status, state topics and telemetry.
    ///
    /// Telemetry is the same document `/status` serves, so the card and the Home
    /// Assistant integration cannot be told different things about one camera.
    ///
    /// Publishes are queued without waiting. The request queue is only drained by
    /// the event loop this task polls, so awaiting room in it from here deadlocked
    /// the session after a burst of commands. Every state topic is retained and
    /// republished on the next tick, so a round dropped because the queue is full
    /// costs at most one telemetry interval.
    async fn publish_state(&self, client: &AsyncClient) {
        let prefix = &self.config.topic_prefix;
        let telemetry = response_body(&status_response(&self.control).await).to_string();
        let streaming = telemetry.contains(r#""status":"streaming""#);
        publish(
            client,
            format!("{prefix}/status"),
            if streaming { "streaming" } else { "starting" },
        );

        let talkback = response_body(&talkback_status_response(&self.control)).to_string();
        publish(
            client,
            format!("{prefix}/talkback/state"),
            if talkback.contains(r#""talking":true"#) {
                "ON"
            } else {
                "OFF"
            },
        );

        // Reported from the same document, so the state topic cannot disagree with
        // the telemetry about what the camera was last told.
        let mode = telemetry
            .split(r#""mode":""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or("auto")
            .to_string();
        publish(client, format!("{prefix}/night_mode/state"), mode);

        // What the infrared is doing, as opposed to what it was told to do: in
        // automatic mode the mode above stays `auto` all night, so a switch
        // built on it would never light up.
        let night_vision = telemetry
            .split(r#""night_vision":{"active":"#)
            .nth(1)
            .is_some_and(|rest| rest.starts_with("true"));
        publish(
            client,
            format!("{prefix}/night_vision/state"),
            if night_vision { "ON" } else { "OFF" },
        );

        publish(client, format!("{prefix}/status/json"), telemetry);
    }

    /// Publish Home Assistant discovery documents, one per entity.
    fn publish_discovery(&self, client: &AsyncClient) {
        let discovery = &self.config.discovery_prefix;
        for (topic, payload) in Self::discovery_messages(discovery, &self.config.topic_prefix) {
            publish(client, topic, payload);
        }
        info!(prefix = %discovery, "published Home Assistant discovery");
    }

    fn discovery_messages(discovery: &str, prefix: &str) -> impl Iterator<Item = (String, String)> {
        // HA needs a single [A-Za-z0-9_-] node level. Reserve the encoding
        // marker to avoid collisions, leaving ordinary node names unchanged.
        let node = if prefix.contains(['/', '.']) || prefix.starts_with("b64_") {
            format!("b64_{}", URL_SAFE_NO_PAD.encode(prefix))
        } else {
            prefix.to_owned()
        };
        let device = format!(
            r#""device":{{"identifiers":["{prefix}"],"name":"Eufy C220","manufacturer":"eufy","model":"C220"}}"#
        );
        let entities = [
            (
                "binary_sensor",
                "status",
                format!(
                    r#"{{"unique_id":"{prefix}_status","name":"Camera","state_topic":"{prefix}/availability","payload_on":"online","payload_off":"offline","device_class":"connectivity",{device}}}"#
                ),
            ),
            (
                "switch",
                "talkback",
                format!(
                    r#"{{"unique_id":"{prefix}_talkback","name":"Talkback","state_topic":"{prefix}/talkback/state","command_topic":"{prefix}/talkback/set","payload_on":"ON","payload_off":"OFF",{device}}}"#
                ),
            ),
            // Home Assistant defaults `state_on`/`state_off` to the command payloads, so
            // this switch would look for "night"/"day" on the state topic, ignore the
            // ON/OFF the daemon publishes there, and sit at "unknown" forever. Spell out
            // that the state payloads are ON/OFF while the commands stay night/day.
            (
                "switch",
                "infrared",
                format!(
                    r#"{{"unique_id":"{prefix}_infrared","name":"Infrared","state_topic":"{prefix}/night_vision/state","command_topic":"{prefix}/night_mode/set","payload_on":"night","payload_off":"day","state_on":"ON","state_off":"OFF",{device}}}"#
                ),
            ),
            (
                "select",
                "night_mode",
                format!(
                    r#"{{"unique_id":"{prefix}_night_mode","name":"Night mode","state_topic":"{prefix}/night_mode/state","command_topic":"{prefix}/night_mode/set","options":["auto","night","day"],{device}}}"#
                ),
            ),
            (
                "button",
                "ptz_left",
                format!(
                    r#"{{"unique_id":"{prefix}_ptz_left","name":"PTZ left","command_topic":"{prefix}/ptz/set","payload_press":"left",{device}}}"#
                ),
            ),
            (
                "button",
                "ptz_right",
                format!(
                    r#"{{"unique_id":"{prefix}_ptz_right","name":"PTZ right","command_topic":"{prefix}/ptz/set","payload_press":"right",{device}}}"#
                ),
            ),
            (
                "button",
                "ptz_up",
                format!(
                    r#"{{"unique_id":"{prefix}_ptz_up","name":"PTZ up","command_topic":"{prefix}/ptz/set","payload_press":"up",{device}}}"#
                ),
            ),
            (
                "button",
                "ptz_down",
                format!(
                    r#"{{"unique_id":"{prefix}_ptz_down","name":"PTZ down","command_topic":"{prefix}/ptz/set","payload_press":"down",{device}}}"#
                ),
            ),
            (
                "button",
                "ptz_center",
                format!(
                    r#"{{"unique_id":"{prefix}_ptz_center","name":"PTZ center","command_topic":"{prefix}/ptz/center","payload_press":"center",{device}}}"#
                ),
            ),
        ];
        // `unique_id` is not optional in practice: Home Assistant registers an entity
        // only when it has one, and a device is formed from registered entities, so
        // without it the entities exist but no camera ever appears under the MQTT
        // integration. The id has to stay stable across restarts, because it is what
        // the registry keys on.
        entities
            .into_iter()
            .map(move |(component, object, payload)| {
                (
                    format!("{discovery}/{component}/{node}/{object}/config"),
                    payload,
                )
            })
    }
}
