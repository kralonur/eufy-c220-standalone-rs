use std::error::Error;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use control::{ControlServer, ControlServerConfig, MediaEngineSlot};
use digest::Lockout;
use media::RecordKind;
use media_engine::{MediaEngine, MediaEngineConfig, MediaEngineStopHandle};
use ptz::PtzController;
use rtsp::{RtspServer, RtspServerConfig, RtspsConfig};
use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;

pub mod clock;
pub mod control;
pub mod digest;
pub mod discovery;
pub mod identity;
pub mod media;
pub mod media_engine;
pub mod mqtt;
pub mod ptz;
pub mod rtsp;
pub mod security;
mod shutdown;
pub mod tls;

/// Environment override for the plaintext RTSP port. Port 0 retires it.
const RTSP_PORT_ENV: &str = "RTSP_PORT";

/// Environment override for development and board-specific bind selection.
const RTSP_BIND_ADDRESS_ENV: &str = "RTSP_BIND_ADDRESS";

/// Environment override for the camera-local HTTP control listener.
const CONTROL_BIND_ADDRESS_ENV: &str = "CONTROL_BIND_ADDRESS";

/// Environment override for the encrypted RTSP listener.
const RTSPS_PORT_ENV: &str = "RTSPS_PORT";

/// PEM certificate and private-key paths shared by RTSPS and the control API.
const RTSP_CERT_FILE_ENV: &str = "RTSP_CERT_FILE";
const RTSP_KEY_FILE_ENV: &str = "RTSP_KEY_FILE";
/// Whether the control API should use the shared TLS acceptor when available.
const API_TLS_ENV: &str = "API_TLS";
/// Explicit, one-boot escape hatch for board bring-up. Production startup never
/// sets this variable; without it the listener policy below is fail-closed.
const INSECURE_BRINGUP_ENV: &str = "STANDALONE_INSECURE_BRINGUP";
/// Digest credential environment names populated by the boot hook.
const RTSP_USERNAME_ENV: &str = "RTSP_USERNAME";
const RTSP_PASSWORD_FILE_ENV: &str = "RTSP_PASSWORD_FILE";
const HTTP_USERNAME_ENV: &str = "HTTP_USERNAME";
const HTTP_PASSWORD_FILE_ENV: &str = "HTTP_PASSWORD_FILE";

/// Explicit audio enable override used during board bring-up.
const STANDALONE_AUDIO_ENV: &str = "STANDALONE_AUDIO";

/// Optional LAN time server for the SNTP clock sync. Without it the default
/// gateway is asked, which is the only other thing guaranteed to be on the LAN.
const NTP_HOST_ENV: &str = "NTP_HOST";

/// The camera's own name, used for mDNS and for a generated certificate.
const HOST_NAME_ENV: &str = "HOST_NAME";

/// Name used when nothing is configured, so a camera that has only been flashed
/// is still reachable by name and still generates a certificate that names it.
const DEFAULT_HOST_LABEL: &str = "c220";

/// How long to wait for an address before advertising the name without one. The
/// firmware starts before Wi-Fi has associated, and an advertisement carrying no
/// address is close to useless: the responder's own refresh took minutes.
const DISCOVERY_ADDRESS_WAIT: Duration = Duration::from_secs(30);

/// How often the address is re-checked while waiting for one.
const DISCOVERY_ADDRESS_POLL: Duration = Duration::from_millis(500);

/// Persistent marker that opts deployed camera boots into microphone RTSP.
const STANDALONE_AUDIO_MARKER: &str = "/home/nvram/system/.standalone_audio_enable";

fn main() {
    // Card recovery must check the staged pair before publishing any files.
    // Do not start a runtime, touch hardware or generate a replacement identity.
    let mut args = std::env::args_os().skip(1);
    if let Some(mode) = args.next() {
        if mode == "--check-tls"
            && let (Some(cert), Some(key), None) = (args.next(), args.next(), args.next())
        {
            if tls::build_acceptor(Path::new(&cert), Path::new(&key)).is_err() {
                std::process::exit(1);
            }
            return;
        }
        std::process::exit(2);
    }
    initialize_logging();
    install_crypto_provider();
    if let Err(error) = run() {
        tracing::error!(%error, "camera firmware stopped");
        std::process::exit(1);
    }
}

/// Install the process-wide rustls provider. The TLS listener builds its own with
/// ring explicitly; the MQTT client asks rustls for the default one, so it has to
/// exist before that connection is made.
fn install_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // A second install from another thread simply loses the race; the provider
        // is already there, which is all this needs.
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

fn initialize_logging() {
    // `RUST_LOG` takes the same `target=level` directives as before. Parsing
    // them with `Targets` rather than `EnvFilter` avoids the regex directive
    // engine, which costs a quarter of the binary for syntax this daemon does
    // not use; malformed values fall back to `info`, as they did with
    // `EnvFilter`.
    let filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse::<tracing_subscriber::filter::Targets>().ok())
        .unwrap_or_else(|| {
            tracing_subscriber::filter::Targets::new()
                .with_default(tracing_subscriber::filter::LevelFilter::INFO)
        });
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_filter(filter),
        )
        .try_init();
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run_firmware())
}

async fn run_firmware() -> Result<(), Box<dyn Error + Send + Sync>> {
    // The board has no RTC and boots with a time restored from NVRAM, which can
    // be hours stale. Start the sync first: it retries while Wi-Fi and the
    // default route come up, and it must never delay the services below.
    tokio::spawn(clock::sync_until_set(std::env::var(NTP_HOST_ENV).ok()));

    let rtsp_port = security::port(RTSP_PORT_ENV, rtsp::DEFAULT_RTSP_PORT)?;
    let host_label = security::host_label(HOST_NAME_ENV, DEFAULT_HOST_LABEL)?;
    let bind_address = std::env::var(RTSP_BIND_ADDRESS_ENV)
        .unwrap_or_else(|_| format!("0.0.0.0:{rtsp_port}"))
        .parse::<SocketAddr>()?;
    let rtsps_port = security::port(RTSPS_PORT_ENV, 0)?;
    let api_tls = security::flag(API_TLS_ENV, true)?;
    let insecure_bringup = security::flag(INSECURE_BRINGUP_ENV, false)?;
    let cert_file = security::path(RTSP_CERT_FILE_ENV);
    let key_file = security::path(RTSP_KEY_FILE_ENV);

    if insecure_bringup {
        tracing::warn!(
            "explicit insecure bring-up mode enabled; plaintext/anonymous services are permitted"
        );
    } else {
        if rtsp_port != 0 {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "secure mode requires RTSP_PORT=0; use RTSPS instead",
            )));
        }
        if rtsps_port == 0 {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "secure mode requires a nonzero RTSPS_PORT",
            )));
        }
        if !api_tls {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "secure mode requires API_TLS=1",
            )));
        }
    }

    // Build one acceptor and share it. Secure mode requires a valid acceptor
    // for both media and control; only the explicit bring-up escape hatch may
    // fall back to plaintext control.
    let mut tls_acceptor = None;
    if rtsps_port != 0 || api_tls {
        match (cert_file.as_deref(), key_file.as_deref()) {
            (Some(cert_file), Some(key_file)) => {
                // First boot: the camera creates its own certificate rather than
                // requiring the owner to run a certificate authority. An installed
                // certificate is never overwritten, and a generation failure is
                // reported by the acceptor below, which is the authority on whether
                // the pair is usable.
                if !insecure_bringup {
                    match identity::ensure_self_signed(cert_file, key_file, &host_label) {
                        Ok(identity::Outcome::Generated(names)) => tracing::info!(
                            names = %names.join(", "),
                            "generated a self-signed certificate; clients trust it on first use"
                        ),
                        Ok(identity::Outcome::Existing) => {}
                        Err(error) => {
                            tracing::warn!(%error, "could not generate a self-signed certificate")
                        }
                    }
                }
                match tls::build_acceptor(cert_file, key_file) {
                    Ok(acceptor) => tls_acceptor = Some(acceptor),
                    Err(error) if rtsps_port == 0 => {
                        tracing::warn!(%error, "control API TLS unavailable; serving plaintext")
                    }
                    Err(error) => return Err(Box::new(error)),
                }
            }
            _ if rtsps_port != 0 => {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "RTSPS requires RTSP_CERT_FILE and RTSP_KEY_FILE",
                )));
            }
            _ => tracing::warn!("control API TLS not configured; serving plaintext"),
        }
    }

    let rtsps = if rtsps_port == 0 {
        None
    } else {
        Some(RtspsConfig {
            port: rtsps_port,
            acceptor: tls_acceptor
                .clone()
                .ok_or_else(|| std::io::Error::other("RTSPS TLS acceptor was not built"))?,
        })
    };

    let rtsp_auth = security::load_digest_auth(RTSP_USERNAME_ENV, RTSP_PASSWORD_FILE_ENV)?;
    let http_auth = security::load_digest_auth(HTTP_USERNAME_ENV, HTTP_PASSWORD_FILE_ENV)?;
    if !insecure_bringup && rtsp_auth.is_none() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "secure mode requires RTSP Digest credentials",
        )));
    }
    if !insecure_bringup && http_auth.is_none() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "secure mode requires HTTP Digest credentials",
        )));
    }
    if insecure_bringup && rtsp_auth.is_none() {
        tracing::warn!("RTSP Digest credentials are not configured; RTSP is anonymous");
    }
    if insecure_bringup && http_auth.is_none() {
        tracing::warn!("HTTP Digest credentials are not configured; control API is anonymous");
    }

    let lockout = Arc::new(Lockout::new());
    let audio_enabled = audio_enabled();
    let mut rtsp_config = RtspServerConfig::new(bind_address);
    rtsp_config.plaintext_enabled = rtsp_port != 0;
    rtsp_config.audio_enabled = audio_enabled;
    rtsp_config.auth = rtsp_auth;
    rtsp_config.lockout = Arc::clone(&lockout);
    rtsp_config.rtsps = rtsps;
    let rtsp = RtspServer::start(rtsp_config)?;
    if rtsp_port == 0 {
        tracing::info!("plaintext RTSP listener disabled");
    } else {
        tracing::info!(address = %rtsp.local_addr(), "RTSP service listening");
    }
    if rtsps_port != 0 {
        tracing::info!(port = rtsps_port, "RTSPS service listening");
    }

    // Bind before advertising: RTSP_BIND_ADDRESS may override RTSP_PORT,
    // including asking the kernel to choose a free port.
    let endpoint = stream_endpoint(&rtsp, rtsp_port, rtsps_port);
    if let Some((scheme, port)) = endpoint {
        advertise_stream(host_label, port, scheme == "rtsps");
    }

    let control_address = std::env::var(CONTROL_BIND_ADDRESS_ENV)
        .unwrap_or_else(|_| format!("0.0.0.0:{}", control::DEFAULT_CONTROL_PORT))
        .parse::<SocketAddr>()?;
    let media_slot = MediaEngineSlot::default();
    let ptz = match PtzController::open() {
        Ok(ptz) => Some(Arc::new(ptz)),
        Err(error) => {
            tracing::warn!(%error, "PTZ device unavailable; PTZ control disabled");
            None
        }
    };
    let control_tls_enabled = api_tls && tls_acceptor.is_some();
    let mut control_config = ControlServerConfig::new(control_address);
    control_config.auth = http_auth;
    control_config.lockout = lockout;
    control_config.tls_acceptor = if api_tls { tls_acceptor } else { None };
    control_config.stream_endpoint = endpoint;
    if control_tls_enabled && control_config.auth.is_some() && rtsps_port != 0 {
        let username = std::env::var(HTTP_USERNAME_ENV)?;
        let password = security::secret_file(HTTP_PASSWORD_FILE_ENV)?
            .ok_or_else(|| std::io::Error::other("ONVIF control password is missing"))?;
        control_config.onvif = Some(Arc::new(control::OnvifService::new(
            username.trim().to_string(),
            password,
            rtsps_port,
        )));
    }
    let control = ControlServer::start(control_config, media_slot, ptz.clone())?;
    if ptz.is_some() {
        tracing::info!("starting PTZ homing sweep");
        let _ = control::ptz_center(&control.inner()).await;
    }

    // MQTT shares the control plane above, so a command over the broker takes exactly
    // the same path as the same command over HTTPS. A configuration without a broker
    // host starts no client and makes no connection.
    match mqtt::MqttConfig::from_env() {
        Ok(Some(mqtt_config)) => {
            let task = mqtt::MqttTask::new(mqtt_config, control.inner());
            tokio::spawn(task.run());
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "MQTT configuration rejected; MQTT disabled"),
    }
    tracing::info!(
        address = %control.local_addr(),
        tls = control_tls_enabled,
        "HTTP control service listening"
    );

    let media_stop_handle = MediaEngineStopHandle::default();
    let media_stop = media_stop_handle.clone();
    let media_control = control.inner();
    let mut media_task = tokio::task::spawn_blocking(move || {
        let config = MediaEngineConfig {
            audio_enabled,
            ..MediaEngineConfig::default()
        };
        supervise_media(&rtsp, &config, &media_control, &media_stop)
    });

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let media_result = tokio::select! {
        result = &mut media_task => result,
        _ = terminate.recv() => {
            tracing::info!("received SIGTERM; stopping camera firmware");
            media_stop_handle.request_shutdown();
            media_task.await
        }
        _ = interrupt.recv() => {
            tracing::info!("received SIGINT; stopping camera firmware");
            media_stop_handle.request_shutdown();
            media_task.await
        }
    };

    // Stop a startup sweep before runtime teardown waits for blocking workers.
    if let Some(ptz) = ptz {
        match tokio::task::spawn_blocking(move || ptz.stop()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "PTZ shutdown failed"),
            Err(error) => tracing::warn!(%error, "PTZ shutdown worker failed"),
        }
    }

    match media_result {
        Ok(result) => result?,
        Err(error) => return Err(Box::new(error)),
    }
    Ok(())
}

fn audio_enabled() -> bool {
    if let Ok(value) = std::env::var(STANDALONE_AUDIO_ENV) {
        return matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    Path::new(STANDALONE_AUDIO_MARKER).is_file()
}

fn stream_endpoint(
    rtsp: &RtspServer,
    rtsp_port: u16,
    rtsps_port: u16,
) -> Option<(&'static str, u16)> {
    if rtsps_port != 0 {
        Some(("rtsps", rtsps_port))
    } else if rtsp_port != 0 {
        Some(("rtsp", rtsp.local_addr().port()))
    } else {
        None
    }
}

#[tokio::test]
async fn stream_endpoint_uses_the_bound_port_only_when_plaintext_is_enabled() {
    let server = RtspServer::start(RtspServerConfig::new("127.0.0.1:0".parse().unwrap())).unwrap();
    let bound = server.local_addr().port();
    assert_ne!(bound, 0);
    assert_eq!(stream_endpoint(&server, 554, 0), Some(("rtsp", bound)));
    assert_eq!(stream_endpoint(&server, 554, 322), Some(("rtsps", 322)));
    assert_eq!(stream_endpoint(&server, 0, 0), None);
}

fn advertise_stream(discovery_host: String, discovery_port: u16, discovery_tls: bool) {
    tokio::spawn(async move {
        let mut waited = Duration::ZERO;
        let mut addresses = addresses_now();
        while addresses.is_empty() && waited < DISCOVERY_ADDRESS_WAIT {
            tokio::time::sleep(DISCOVERY_ADDRESS_POLL).await;
            waited += DISCOVERY_ADDRESS_POLL;
            addresses = addresses_now();
        }
        if addresses.is_empty() {
            tracing::warn!("no address yet; advertising the name without one");
        }
        match discovery::advertise(&discovery_host, discovery_port, discovery_tls, &addresses) {
            Ok(advertisement) => {
                tracing::info!(
                    name = %format!("{discovery_host}.local"),
                    addresses = %addresses.join(", "),
                    "answering mDNS queries for this name"
                );
                // Held for the lifetime of the process: dropping it withdraws the
                // service, and this task has nothing else to do.
                let _advertisement = advertisement;
                std::future::pending::<()>().await
            }
            Err(error) => {
                tracing::warn!(%error, "mDNS advertisement unavailable; use the address instead")
            }
        }
    });
}

/// The camera's current addresses as strings, for the mDNS advertisement.
fn addresses_now() -> Vec<String> {
    identity::local_addresses()
        .into_iter()
        .map(|address| address.to_string())
        .collect()
}

#[cfg(test)]
mod supervisor_tests;

/// A media outage must not take down HTTPS, MQTT or repeat a homing sweep.
/// Reset backoff only after a minute of video, not merely a successful spawn.
fn supervise_media(
    rtsp: &RtspServer,
    config: &MediaEngineConfig,
    control: &control::ControlInner,
    stop: &MediaEngineStopHandle,
) -> std::io::Result<()> {
    let mut delay = Duration::from_secs(1);
    while !stop.stopped() {
        let mut first_frame = None;
        let result = run_media_loop(rtsp, config, control, stop, &mut first_frame);
        rtsp.reset_source()?;
        if stop.stopped() {
            // A failed reap also latches the stop flag: never start two owners.
            return result;
        }
        if first_frame.is_some_and(|t| t.elapsed() >= Duration::from_secs(60)) {
            delay = Duration::from_secs(1);
        }
        let error = result
            .err()
            .unwrap_or_else(|| std::io::ErrorKind::UnexpectedEof.into());
        tracing::warn!(%error, ?delay, "media unavailable; restarting companion");
        let until = Instant::now() + delay;
        while !stop.stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        if !stop.stopped() {
            control.media.note_restart();
        }
        delay = (delay * 2).min(Duration::from_secs(60));
    }
    Ok(())
}

fn run_media_loop(
    rtsp: &RtspServer,
    config: &MediaEngineConfig,
    control: &control::ControlInner,
    stop: &MediaEngineStopHandle,
    first_frame: &mut Option<Instant>,
) -> std::io::Result<()> {
    let mut engine = match MediaEngine::start(config.clone(), stop.clone()) {
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted && stop.stopped() => {
            return Ok(());
        }
        result => result?,
    };
    let command_handle = engine.command_handle();
    let media_slot = &control.media;
    let result = (|| -> std::io::Result<()> {
        media_slot.set(command_handle.clone())?;
        rtsp.set_talkback_sink(Arc::new(command_handle))?;
        while !stop.stopped() {
            match engine.read_record()? {
                Some(record) if record.kind.is_video() => {
                    match rtsp.push_video_record_checked(record) {
                        Ok(true) => {
                            engine.video_accepted();
                            if first_frame.is_none() {
                                *first_frame = Some(Instant::now());
                                media_slot.video_ready();
                            }
                        }
                        Ok(false) => {}
                        Err(error) => tracing::warn!(%error, "dropping a video record"),
                    }
                }
                Some(record) if record.kind == RecordKind::AudioCapture => {
                    // The native companion currently captures audio regardless
                    // of the RTSP advertisement; discard it when microphone
                    // streaming is not opted in instead of stopping the loop.
                    if config.audio_enabled
                        && let Err(error) = rtsp.push_audio_record(record)
                    {
                        tracing::warn!(%error, "dropping an audio record");
                    }
                }
                Some(record) if record.kind == RecordKind::NightMode => {
                    // The companion reports the IR hardware state whenever it
                    // changes and once per connection. It is the only honest
                    // source for it: in automatic mode the commanded mode stays
                    // `auto` through the whole night.
                    if let Some(night) = record.payload.first() {
                        media_slot.set_night_vision(*night != 0);
                    }
                }
                Some(_) => {}
                None => break,
            }
        }
        Ok(())
    })();
    control.reset_media()?;
    rtsp.clear_talkback_sink()?;
    engine.shutdown()?;
    if stop.stopped() { Ok(()) } else { result }
}
