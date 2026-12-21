//! Camera-local HTTP control and talkback service.
//!
//! This service is deliberately small and accepts bounded HTTP/1.1 requests.
//! It forwards only validated speaker/night-mode commands through the shared
//! `C220` media socket. Digest authentication is applied before endpoint
//! dispatch, and production startup requires the listener to use TLS.

use crate::digest::{DigestAuth, Lockout, Outcome};
use crate::media_engine::MediaEngineHandle;
use crate::ptz::{PAN_MAX_DEGREES, PtzController, PtzDirection};
use crate::security;
use crate::shutdown::Shutdown;
use std::io;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
mod http;
mod json;
mod onvif;
mod status;
use http::{HttpRequest, authorize_request, read_request};
use json::{parse_json_string_field, parse_json_u32_field, parse_optional_json_u32_field};
pub use onvif::Service as OnvifService;
pub(crate) use status::{health_response, status_response, talkback_status_response};

use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_rustls::TlsAcceptor;

/// A boxed plaintext or TLS control connection.
pub trait ControlTransport: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> ControlTransport for T {}
type ControlStream = Box<dyn ControlTransport>;

/// Default camera-local HTTP control port.
pub const DEFAULT_CONTROL_PORT: u16 = 8_080;

/// Maximum header bytes accepted from one control client.
const MAX_HEADER_LEN: usize = 8 * 1024;

/// Fifteen seconds is the policy budget for a complete LAN request or response.
#[cfg(not(test))]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(test)]
const REQUEST_TIMEOUT: Duration = Duration::from_millis(300);

/// Maximum request body accepted by the control service.
const MAX_BODY_LEN: usize = 64 * 1024;

/// Existing factory telnetd invocation used for a deliberate one-boot shell.
const TELNETD_PATH: &str = "/usr/sbin/telnetd";

/// Port the one-boot maintenance shell listens on.
///
/// One number, because it is both the argument `telnetd` is given and the address
/// the engine probes to prove that shell exists.
const MAINTENANCE_PORT: u16 = 23;
const MAINTENANCE_SHELL_PATH: &str = "/bin/sh";

/// How long a freshly spawned `telnetd` is given to bind its port before the
/// window is called a failure.
///
/// It daemonises, so the spawn only proves the launcher exited cleanly. Measured
/// on the camera the listener appears in well under a second, and the margin is
/// there for a loaded one-core board, not for the usual case.
const MAINTENANCE_LISTEN_TIMEOUT: Duration = Duration::from_secs(3);

/// Reboot command, and the argument it is given.
///
/// The bare name is deliberate: it is what the factory-reset script uses on this
/// camera, resolved through the PATH the boot script exports. `-f` reboots without
/// asking init to unwind, which is the form this board is known to complete - the
/// graceful path has been seen to leave a camera that answers ping and runs
/// nothing.
const REBOOT_PROGRAM: &str = "reboot";
const REBOOT_ARGUMENT: &str = "-f";

/// Delay between accepting a reboot request and pulling the board down.
///
/// The client that asked for the reboot should get its answer first, and one round
/// trip on a LAN is well inside this.
const REBOOT_DELAY: Duration = Duration::from_millis(500);

/// One connection attempt while waiting for that listener, and the pause between
/// attempts. Both are short: a local connect either succeeds at once or fails at
/// once, and the loop around them carries the deadline.
const LISTEN_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const LISTEN_PROBE_INTERVAL: Duration = Duration::from_millis(200);

/// AAC talkback access units use the validated 64 ms native cadence.
const AAC_FRAME_DURATION_US: u64 = 64_000;

/// PCM talkback is supplied as mono 16 kHz signed PCM16.
const PCM_SAMPLE_RATE: u64 = 16_000;

/// One piece of audio waiting for the camera speaker.
///
/// Audio is queued rather than written inline: the handler must answer the client as
/// soon as the audio is accepted, otherwise the engine's playback pacing becomes the
/// client's pacing, and one slow write stretches the following chunk into silence.
/// The reference bridge queued it the same way.
enum SpeakerFrame {
    Pcm { data: Vec<u8>, timestamp_us: u64 },
    Aac { data: Vec<u8>, timestamp_us: u64 },
}

/// Frames that may wait before the writer task drains them. A frame is a client-side
/// chunk, typically 20-200 ms of audio, so this is a couple of seconds of slack:
/// enough to absorb jitter, small enough that a client which stops sending cannot
/// accumulate audio in the camera's scarce memory.
const AUDIO_QUEUE_FRAMES: usize = 32;

/// Native AO volume starts at its validated full-scale default.
const DEFAULT_VOLUME: u32 = 100;

/// A slot that is populated once the media companion has connected.
#[derive(Clone, Default)]
pub struct MediaEngineSlot {
    handle: Arc<Mutex<Option<MediaEngineHandle>>>,
    video_ready: Arc<AtomicBool>,
    restarts: Arc<AtomicU32>,
    /// What the companion last reported the IR hardware to be doing: 0 until it
    /// has reported at all, 1 for day (IR off), 2 for night (IR on). The
    /// commanded mode cannot answer this, because in automatic mode the command
    /// stays `auto` all night while the LED is on.
    night_vision: Arc<AtomicU8>,
}

impl MediaEngineSlot {
    pub(crate) fn video_ready(&self) {
        self.video_ready.store(true, Ordering::Release);
    }

    pub(crate) fn note_restart(&self) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
    }

    /// Record the companion's own day/night report.
    pub fn set_night_vision(&self, night: bool) {
        self.night_vision
            .store(if night { 2 } else { 1 }, Ordering::Release);
    }

    /// The reported IR state, or `None` until the companion has reported one.
    fn night_vision(&self) -> Option<bool> {
        match self.night_vision.load(Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    /// Publish the current media-engine command handle.
    pub fn set(&self, handle: MediaEngineHandle) -> io::Result<()> {
        let mut current = self
            .handle
            .lock()
            .map_err(|_| io::Error::other("media engine slot lock poisoned"))?;
        *current = Some(handle);
        Ok(())
    }

    /// Remove the handle when the media companion is shutting down.
    pub fn clear(&self) -> io::Result<()> {
        let mut current = self
            .handle
            .lock()
            .map_err(|_| io::Error::other("media engine slot lock poisoned"))?;
        self.video_ready.store(false, Ordering::Release);
        self.night_vision.store(0, Ordering::Release);
        *current = None;
        Ok(())
    }

    fn current(&self) -> io::Result<Option<MediaEngineHandle>> {
        self.handle
            .lock()
            .map_err(|_| io::Error::other("media engine slot lock poisoned"))
            .map(|current| current.clone())
    }
}

/// HTTP listener configuration.
#[derive(Clone)]
pub struct ControlServerConfig {
    /// Local address on which the control API listens.
    pub bind_address: SocketAddr,
    /// Digest credentials. `/healthz` remains public; production startup
    /// requires this field to be configured.
    pub auth: Option<Arc<DigestAuth>>,
    /// Shared per-client failed-login lockout.
    pub lockout: Arc<Lockout>,
    /// TLS acceptor for the control listener in production.
    pub tls_acceptor: Option<TlsAcceptor>,
    /// Optional ONVIF WS-Security adapter, exposed only on authenticated TLS.
    pub onvif: Option<Arc<OnvifService>>,
    /// The stream URL `/status` reports, without the host: scheme, port and
    /// path. `None` when no stream is served.
    pub stream_endpoint: Option<(&'static str, u16)>,
}

impl std::fmt::Debug for ControlServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlServerConfig")
            .field("bind_address", &self.bind_address)
            .field("auth", &self.auth.as_ref().map(|_| "[CONFIGURED]"))
            .field("lockout", &"[CONFIGURED]")
            .field("tls", &self.tls_acceptor.as_ref().map(|_| "[CONFIGURED]"))
            .finish()
    }
}

impl ControlServerConfig {
    pub fn new(bind_address: SocketAddr) -> Self {
        Self {
            bind_address,
            auth: None,
            lockout: Arc::new(Lockout::new()),
            tls_acceptor: None,
            onvif: None,
            stream_endpoint: None,
        }
    }
}

/// Camera-local HTTP control server.
pub struct ControlServer {
    inner: Arc<ControlInner>,
    _lifetime: watch::Sender<()>,
    local_addr: SocketAddr,
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlServer")
            .field("bind_address", &self.local_addr)
            .finish()
    }
}

impl ControlServer {
    /// Start the HTTP control listener on the current Tokio runtime.
    pub fn start(
        config: ControlServerConfig,
        media: MediaEngineSlot,
        ptz: Option<Arc<PtzController>>,
    ) -> io::Result<Self> {
        if config.onvif.is_some() && (config.tls_acceptor.is_none() || config.auth.is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ONVIF requires TLS and control credentials",
            ));
        }
        let listener = StdTcpListener::bind(config.bind_address)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let listener = TcpListener::from_std(listener)?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            io::Error::other(format!("control server requires a Tokio runtime: {error}"))
        })?;
        let maintenance_available = config.tls_acceptor.is_some() && config.auth.is_some();
        let api_tls = config.tls_acceptor.is_some();
        let tls_acceptor = config.tls_acceptor;
        // The writer task owns the speaker's pacing; the handlers only enqueue.
        let (audio_tx, mut audio_rx) = mpsc::channel::<SpeakerFrame>(AUDIO_QUEUE_FRAMES);
        let (lifetime, shutdown) = Shutdown::channel();
        let inner = Arc::new(ControlInner {
            media,
            ptz,
            auth: config.auth,
            onvif: config.onvif,
            lockout: config.lockout,
            maintenance_available,
            api_tls,
            api_port: local_addr.port(),
            stream_endpoint: config.stream_endpoint,
            maintenance_lock: tokio::sync::Mutex::new(()),
            centering: AtomicBool::new(false),
            active: AtomicBool::new(false),
            next_timestamp_us: AtomicU64::new(0),
            volume: AtomicU32::new(DEFAULT_VOLUME),
            audio: audio_tx,
            night_mode: AtomicU8::new(0),
            command_lock: Mutex::new(()),
            ptz_lock: Mutex::new(()),
            shutdown,
        });
        let accept_inner = Arc::clone(&inner);
        runtime.spawn(async move { accept_loop(listener, accept_inner, tls_acceptor).await });

        let writer_inner = Arc::clone(&inner);
        runtime.spawn(async move {
            let mut shutdown = writer_inner.shutdown.clone();
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = shutdown.wait() => break,
                    received = audio_rx.recv() => match received {
                        Some(frame) => frame,
                        None => break,
                    },
                };
                let result = match frame {
                    SpeakerFrame::Pcm { data, timestamp_us } => {
                        send_command(&writer_inner, true, move |handle, _| {
                            handle.send_speaker_pcm(&data, timestamp_us)
                        })
                        .await
                    }
                    SpeakerFrame::Aac { data, timestamp_us } => {
                        send_command(&writer_inner, true, move |handle, _| {
                            handle.send_speaker_aac(&data, timestamp_us)
                        })
                        .await
                    }
                };
                if let Err(error) = result {
                    tracing::warn!(?error, "camera speaker write failed");
                }
            }
            if let Some(ptz) = writer_inner.ptz.clone() {
                let _ = tokio::task::spawn_blocking(move || ptz.stop()).await;
            }
        });

        Ok(Self {
            inner,
            _lifetime: lifetime,
            local_addr,
        })
    }

    /// The shared control plane, so another transport can issue the same commands
    /// the HTTP routes do rather than duplicating their logic.
    pub(crate) fn inner(&self) -> Arc<ControlInner> {
        Arc::clone(&self.inner)
    }

    /// Address selected by the operating system, useful when binding port 0.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

pub(crate) struct ControlInner {
    pub(crate) media: MediaEngineSlot,
    ptz: Option<Arc<PtzController>>,
    auth: Option<Arc<DigestAuth>>,
    onvif: Option<Arc<OnvifService>>,
    lockout: Arc<Lockout>,
    /// The shell route is exposed only on the authenticated TLS listener.
    maintenance_available: bool,
    /// What `/status` reports about the endpoints, from the real configuration.
    api_tls: bool,
    api_port: u16,
    stream_endpoint: Option<(&'static str, u16)>,
    maintenance_lock: tokio::sync::Mutex<()>,
    /// Whether a centring sweep is running. It takes about thirty seconds, so it is
    /// accepted and run outside the request that asked for it.
    centering: AtomicBool,
    active: AtomicBool,
    next_timestamp_us: AtomicU64,
    volume: AtomicU32,
    /// Audio waiting for the speaker writer task, bounded so that a client sending
    /// faster than real time is refused instead of growing the camera's memory use.
    audio: mpsc::Sender<SpeakerFrame>,
    /// Last commanded night mode: 0 automatic, 1 night, 2 day. The engine owns the
    /// real state; this is what the camera was last told to do, which is what a
    /// status reader can act on.
    night_mode: AtomicU8,
    command_lock: Mutex<()>,
    ptz_lock: Mutex<()>,
    shutdown: Shutdown,
}

impl ControlInner {
    /// A replacement companion starts with its own speaker and IR defaults.
    pub(crate) fn reset_media(&self) -> io::Result<()> {
        let _lock = self
            .command_lock
            .lock()
            .map_err(|_| io::Error::other("control command lock poisoned"))?;
        self.media.clear()?;
        self.active.store(false, Ordering::Release);
        self.night_mode.store(0, Ordering::Release);
        self.volume.store(DEFAULT_VOLUME, Ordering::Release);
        Ok(())
    }

    pub(crate) fn shutdown(&self) -> Shutdown {
        self.shutdown.clone()
    }
}

/// Connections currently open per client address, bounded by
/// [`security::MAX_CONTROL_CONNECTIONS_PER_ADDRESS`].
#[derive(Default)]
struct PerAddress(Mutex<std::collections::HashMap<std::net::IpAddr, usize>>);

/// One admitted connection's share of [`PerAddress`]; released on drop.
struct AddressPermit {
    table: Arc<PerAddress>,
    address: std::net::IpAddr,
}

impl PerAddress {
    fn admit(table: &Arc<Self>, address: std::net::IpAddr) -> Option<AddressPermit> {
        let address = address.to_canonical();
        let mut counts = table.0.lock().unwrap_or_else(|error| error.into_inner());
        let count = counts.entry(address).or_default();
        if *count >= security::MAX_CONTROL_CONNECTIONS_PER_ADDRESS {
            return None;
        }
        *count += 1;
        Some(AddressPermit {
            table: Arc::clone(table),
            address,
        })
    }
}

impl Drop for AddressPermit {
    fn drop(&mut self) {
        let mut counts = self
            .table
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(count) = counts.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.address);
            }
        }
    }
}

async fn accept_loop(listener: TcpListener, inner: Arc<ControlInner>, tls: Option<TlsAcceptor>) {
    let connections = Arc::new(Semaphore::new(security::MAX_CONTROL_CONNECTIONS));
    let per_address = Arc::new(PerAddress::default());
    let mut shutdown = inner.shutdown.clone();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        tracing::warn!(%error, "control accept failed; retrying");
                        tokio::select! {
                            _ = shutdown.wait() => break,
                            _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                        }
                    }
                };
                let Ok(local) = stream.local_addr() else { continue; };
                let Some(address_permit) = PerAddress::admit(&per_address, peer.ip()) else {
                    continue;
                };
                let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                    continue;
                };
                let client_inner = Arc::clone(&inner);
                let acceptor = tls.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _address_permit = address_permit;
                    let mut shutdown = client_inner.shutdown.clone();
                    let session = async {
                        match acceptor {
                        Some(acceptor) => match crate::tls::accept(acceptor, stream).await {
                            Ok(stream) => handle_connection(Box::new(stream), peer, local, client_inner).await,
                            Err(error) => Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("TLS handshake failed: {error}"),
                            )),
                        },
                        None => handle_connection(Box::new(stream), peer, local, client_inner).await,
                        }
                    };
                    // Dropping HTTP input/output closes this connection. Device
                    // operations already running on blocking workers finish normally.
                    let result = tokio::select! {
                        biased;
                        _ = shutdown.wait() => Ok(()),
                        result = session => result,
                    };
                    if let Err(error) = result {
                        tracing::debug!(%peer, %error, "control client connection ended");
                    }
                });
            }
        }
    }
}

async fn handle_connection(
    mut stream: ControlStream,
    peer: SocketAddr,
    local: SocketAddr,
    inner: Arc<ControlInner>,
) -> io::Result<()> {
    let response = match tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(request)) => match authorize_request(&inner, &request, peer).await {
            Ok(()) => dispatch(&inner, request, peer, local).await,
            Err(response) => response,
        },
        Ok(Err(error)) => error_response(400, &error.to_string()),
        Err(_) => error_response(408, "the request was not completed in time"),
    };
    tokio::time::timeout(REQUEST_TIMEOUT, stream.write_all(&response))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "control response timed out"))?
}

fn onvif_path(path: &str) -> bool {
    matches!(
        path,
        "/onvif/device_service" | "/onvif/media_service" | "/onvif/ptz_service"
    )
}

async fn dispatch(
    inner: &Arc<ControlInner>,
    request: HttpRequest,
    peer: SocketAddr,
    local: SocketAddr,
) -> Vec<u8> {
    if request.method == "POST"
        && onvif_path(&request.path)
        && let Some(service) = &inner.onvif
    {
        return service.dispatch(inner, &request.body, peer, local).await;
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/healthz") => health_response(inner),
        ("GET", "/status") => status_response(inner).await,
        ("GET", "/talkback/status") => talkback_status_response(inner),
        ("POST", "/talkback/start") => talkback_start(inner).await,
        ("POST", "/talkback/stop") => talkback_stop(inner).await,
        ("POST", "/talkback/clear") => talkback_clear(inner).await,
        ("POST", "/talkback/pcm") => talkback_pcm(inner, request.body).await,
        ("POST", "/talkback/audio") => talkback_audio(inner, request.body).await,
        ("POST", "/talkback/volume") => talkback_volume(inner, &request.body).await,
        ("POST", "/night_mode") => night_mode(inner, &request.body).await,
        ("POST", "/maintenance/enable") => maintenance_enable(inner).await,
        ("POST", "/reboot") if inner.maintenance_available => reboot().await,
        ("GET", "/ptz/position") | ("GET", "/ptz/status") => ptz_position(inner).await,
        ("POST", "/ptz/move") => ptz_move(inner, &request.body).await,
        ("POST", "/ptz/rotate") => ptz_rotate(inner, &request.body).await,
        ("POST", "/ptz/stop") => ptz_stop(inner).await,
        ("POST", "/ptz/center") => ptz_center(inner).await,
        _ => error_response(404, "control endpoint not found"),
    }
}

async fn maintenance_enable(inner: &Arc<ControlInner>) -> Vec<u8> {
    if !inner.maintenance_available {
        return error_response(
            404,
            "maintenance endpoint requires TLS and Digest authentication",
        );
    }
    // Serialize startup, but never cache success: the updater closes the
    // listener when it finishes, often without rebooting the camera.
    let _guard = inner.maintenance_lock.lock().await;
    if maintenance_probe(MAINTENANCE_PORT).await {
        return json_response(
            200,
            "OK",
            &format!(
                r#"{{"status":"ok","maintenance":"telnet","enabled":true,"port":{MAINTENANCE_PORT}}}"#
            ),
        );
    }

    let port = MAINTENANCE_PORT.to_string();
    let result = Command::new(TELNETD_PATH)
        .args(["-p", port.as_str(), "-l", MAINTENANCE_SHELL_PATH])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match result {
        Ok(mut child) => {
            let pid = child.id();
            // telnetd daemonises: the process spawned here exits almost
            // immediately, so without this wait it stays a zombie for the rest
            // of the boot. Nothing depends on the result.
            tokio::task::spawn_blocking(move || {
                let _ = child.wait();
            });
            if !maintenance_listener_is_up(MAINTENANCE_PORT).await {
                tracing::error!(pid, "maintenance Telnet was spawned but never listened");
                return error_response(503, "maintenance Telnet did not start listening");
            }
            tracing::warn!(
                pid,
                "TLS/Digest-authorized maintenance Telnet enabled for the current boot"
            );
            json_response(
                202,
                "Accepted",
                &format!(
                    r#"{{"status":"ok","maintenance":"telnet","enabled":true,"port":{MAINTENANCE_PORT}}}"#
                ),
            )
        }
        Err(error) => {
            tracing::error!(%error, "could not start maintenance Telnet");
            error_response(503, "maintenance Telnet could not be started")
        }
    }
}

/// Whether something is listening on the maintenance port.
///
/// The probe is what separates "telnetd was spawned" from "a shell can actually be
/// reached", which is the difference between a window that works and one the
/// operator only discovers is missing when they need it.
async fn maintenance_probe(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    matches!(
        tokio::time::timeout(
            LISTEN_PROBE_TIMEOUT,
            tokio::net::TcpStream::connect(address)
        )
        .await,
        Ok(Ok(_))
    )
}

async fn maintenance_listener_is_up(port: u16) -> bool {
    let deadline = Instant::now() + MAINTENANCE_LISTEN_TIMEOUT;
    loop {
        if maintenance_probe(port).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(LISTEN_PROBE_INTERVAL).await;
    }
}

/// Reboot the board, after the answer to this request has been sent.
///
/// This is the second privileged route, beside the maintenance shell, and it exists
/// because everything the deployment needs a reboot for - a new certificate, a new
/// network, refreshing the one-boot shell - otherwise costs physical access. Like
/// the shell it is reachable only over TLS with Digest credentials.
async fn reboot() -> Vec<u8> {
    tokio::spawn(async {
        tokio::time::sleep(REBOOT_DELAY).await;
        // NVRAM is journalled and the clock's stored time is deliberately cheap to
        // lose, but syncing first costs nothing and an abrupt reset is still worse.
        // SAFETY: `sync` takes no arguments, cannot fail and touches no Rust
        // memory; it only blocks this task's worker while caches are flushed.
        unsafe { libc::sync() };
        match Command::new(REBOOT_PROGRAM).arg(REBOOT_ARGUMENT).spawn() {
            Ok(_) => tracing::warn!("rebooting on request through the control API"),
            Err(error) => tracing::error!(%error, "could not reboot"),
        }
    });
    json_response(202, "Accepted", r#"{"status":"ok","rebooting":true}"#)
}

pub(crate) async fn talkback_start(inner: &Arc<ControlInner>) -> Vec<u8> {
    match send_command(inner, false, |handle, inner| {
        handle.clear_speaker()?;
        inner.next_timestamp_us.store(0, Ordering::Release);
        inner.active.store(true, Ordering::Release);
        Ok(())
    })
    .await
    {
        Ok(()) => json_response(200, "OK", r#"{"status":"ok","talking":true}"#),
        Err(error) => command_error_response(error),
    }
}

pub(crate) async fn talkback_stop(inner: &Arc<ControlInner>) -> Vec<u8> {
    match send_command(inner, false, |handle, inner| {
        inner.active.store(false, Ordering::Release);
        handle.clear_speaker()
    })
    .await
    {
        Ok(()) => json_response(200, "OK", r#"{"status":"ok","talking":false}"#),
        Err(error) => command_error_response(error),
    }
}

async fn talkback_clear(inner: &Arc<ControlInner>) -> Vec<u8> {
    match send_command(inner, false, |handle, _| handle.clear_speaker()).await {
        Ok(()) => json_response(200, "OK", r#"{"status":"ok"}"#),
        Err(error) => command_error_response(error),
    }
}

async fn talkback_pcm(inner: &Arc<ControlInner>, body: Vec<u8>) -> Vec<u8> {
    if body.is_empty() {
        return json_response(200, "OK", r#"{"status":"ok","bytes_sent":0}"#);
    }
    let duration_us = (body.len() as u64 / 2)
        .saturating_mul(1_000_000)
        .checked_div(PCM_SAMPLE_RATE)
        .unwrap_or(0)
        .max(1);
    let timestamp_us = reserve_timestamp(inner, duration_us);
    let byte_count = body.len();
    match inner.audio.try_send(SpeakerFrame::Pcm {
        data: body,
        timestamp_us,
    }) {
        Ok(()) => queued_response(byte_count),
        Err(error) => queue_error_response(error),
    }
}

async fn talkback_audio(inner: &Arc<ControlInner>, body: Vec<u8>) -> Vec<u8> {
    if body.is_empty() {
        return json_response(200, "OK", r#"{"status":"ok","bytes_sent":0}"#);
    }
    let timestamp_us = reserve_timestamp(inner, AAC_FRAME_DURATION_US);
    let byte_count = body.len();
    match inner.audio.try_send(SpeakerFrame::Aac {
        data: body,
        timestamp_us,
    }) {
        Ok(()) => queued_response(byte_count),
        Err(error) => queue_error_response(error),
    }
}

async fn talkback_volume(inner: &Arc<ControlInner>, body: &[u8]) -> Vec<u8> {
    let volume = match parse_json_u32_field(body, "volume") {
        Ok(volume) => volume,
        Err(error) => return error_response(400, &error),
    };
    match send_command(inner, false, move |handle, inner| {
        handle.set_speaker_volume(volume)?;
        inner.volume.store(volume, Ordering::Release);
        Ok(())
    })
    .await
    {
        Ok(()) => json_response(
            200,
            "OK",
            &format!(r#"{{"status":"ok","volume":{volume},"max_volume":100}}"#),
        ),
        Err(error) => command_error_response(error),
    }
}

pub(crate) async fn night_mode(inner: &Arc<ControlInner>, body: &[u8]) -> Vec<u8> {
    let mode = match parse_json_u32_field(body, "mode").and_then(|mode| {
        u8::try_from(mode).map_err(|_| "night mode must be 0, 1, or 2".to_string())
    }) {
        Ok(mode @ 0..=2) => mode,
        Ok(_) => return error_response(400, "night mode must be 0, 1, or 2"),
        Err(error) => return error_response(400, &error),
    };
    match send_command(inner, false, move |handle, inner| {
        handle.set_night_mode(mode)?;
        inner.night_mode.store(mode, Ordering::Release);
        Ok(())
    })
    .await
    {
        Ok(()) => json_response(200, "OK", &format!(r#"{{"status":"ok","mode":{mode}}}"#)),
        Err(error) => command_error_response(error),
    }
}

pub(crate) async fn ptz_position(inner: &Arc<ControlInner>) -> Vec<u8> {
    let centering = inner.centering.load(Ordering::Acquire);
    match send_ptz(inner, |ptz| ptz.position()).await {
        Ok((pan, tilt)) => json_response(
            200,
            "OK",
            &format!(r#"{{"status":"ok","pan":{pan},"tilt":{tilt},"centering":{centering}}}"#),
        ),
        Err(error) => ptz_error_response(error),
    }
}

pub(crate) async fn ptz_move(inner: &Arc<ControlInner>, body: &[u8]) -> Vec<u8> {
    let direction = match parse_json_string_field(body, "direction")
        .ok()
        .and_then(|value| PtzDirection::parse(&value))
    {
        Some(direction) => direction,
        None => return error_response(400, "PTZ direction must be left, right, up, or down"),
    };
    let degrees = match parse_optional_json_u32_field(body, "degrees", 1) {
        Ok(degrees) if (1..=PAN_MAX_DEGREES as u32).contains(&degrees) => degrees as i32,
        Ok(_) => return error_response(400, "PTZ degrees must be between 1 and 355"),
        Err(error) => return error_response(400, &error),
    };
    let speed = match parse_optional_json_u32_field(body, "speed", 5) {
        Ok(speed) if speed <= 10 => speed as u8,
        Ok(_) => return error_response(400, "PTZ speed must be between 0 and 10"),
        Err(error) => return error_response(400, &error),
    };

    let operation = move |ptz: &Arc<PtzController>| {
        if direction == PtzDirection::Stop {
            ptz.stop()
        } else {
            ptz.move_step(direction, degrees, speed)
        }
    };
    match send_ptz(inner, operation).await {
        Ok(()) => json_response(
            200,
            "OK",
            &format!(
                r#"{{"status":"ok","direction":"{direction}","degrees":{degrees},"speed":{speed}}}"#
            ),
        ),
        Err(error) => ptz_error_response(error),
    }
}

const MOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Rotate until stopped or the lost-release watchdog expires.
///
/// A held button wants this, not steps: every step carries its own acceleration and
/// settling, so stepping a held direction starts and stops the motor several times a
/// second and reads as a stutter rather than a pan.
pub(crate) async fn ptz_rotate(inner: &Arc<ControlInner>, body: &[u8]) -> Vec<u8> {
    ptz_rotate_owned(inner, body, inner.shutdown()).await
}

pub(crate) async fn ptz_rotate_owned(
    inner: &Arc<ControlInner>,
    body: &[u8],
    lifetime: Shutdown,
) -> Vec<u8> {
    let direction = match parse_json_string_field(body, "direction")
        .ok()
        .and_then(|value| PtzDirection::parse(&value))
    {
        Some(direction) => direction,
        None => return error_response(400, "PTZ direction must be left, right, up, or down"),
    };
    let speed = match parse_optional_json_u32_field(body, "speed", 5) {
        Ok(speed) if speed <= 10 => speed as u8,
        Ok(_) => return error_response(400, "PTZ speed must be between 0 and 10"),
        Err(error) => return error_response(400, &error),
    };
    match ptz_continuous(inner, direction, speed, MOVE_TIMEOUT, lifetime).await {
        Ok(()) => json_response(
            200,
            "OK",
            &format!(r#"{{"status":"ok","direction":"{direction}","speed":{speed}}}"#),
        ),
        Err(error) => ptz_error_response(error),
    }
}

async fn ptz_continuous(
    inner: &Arc<ControlInner>,
    direction: PtzDirection,
    speed: u8,
    timeout: Duration,
    lifetime: Shutdown,
) -> Result<(), PtzFailure> {
    send_ptz(inner, move |ptz| {
        if direction == PtzDirection::Stop {
            return ptz.stop();
        }
        // Arm inside the blocking worker: dropping the request while the
        // driver runs must not strand a successful move without a timer.
        let motion = ptz.start_owned(direction, speed)?;
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::spawn(async move {
            if let Err(error) = motion.watch(deadline, lifetime).await
                && error.kind() != io::ErrorKind::Interrupted
            {
                tracing::warn!(%error, "PTZ watchdog stop failed");
            }
        });
        Ok(())
    })
    .await
}

pub(crate) async fn ptz_stop(inner: &Arc<ControlInner>) -> Vec<u8> {
    match send_ptz(inner, |ptz| ptz.stop()).await {
        Ok(()) => json_response(200, "OK", r#"{"status":"ok"}"#),
        Err(error) => ptz_error_response(error),
    }
}

/// Sweep both axes onto their travel ends and park the head at the centre.
///
/// Accepted rather than performed inline: the sequence takes about thirty seconds,
/// which is longer than a client's request timeout and longer than this camera's
/// control plane should hold a connection open for. The response says the work has
/// started, `/ptz/position` reports whether it is still running, and a second
/// request while one is in flight is refused with 409 rather than starting a second
/// sweep on the same motors.
pub(crate) async fn ptz_center(inner: &Arc<ControlInner>) -> Vec<u8> {
    let Some(ptz) = inner.ptz.clone() else {
        return ptz_error_response(PtzFailure::Unavailable(
            "PTZ controller is not available".to_string(),
        ));
    };
    if inner.centering.swap(true, Ordering::AcqRel) {
        return error_response(409, "PTZ centring is already running");
    }
    let task_inner = Arc::clone(inner);
    tokio::task::spawn_blocking(move || {
        // Deliberately not holding the PTZ lock for the whole sweep: it takes half
        // a minute, and holding it would make `/ptz/position` - the one way to watch
        // progress, and the reason the flag above exists - block until the sweep
        // finished, with clients timing out against it in the meantime. Each ioctl
        // locks the device on its own; newer moves/stops invalidate the sweep's
        // token, so a cancelled calibration never resumes or parks afterwards.
        match ptz.center_until(|| task_inner.shutdown.is_stopped()) {
            Ok(()) => match ptz.position() {
                Ok((pan, tilt)) => tracing::info!(pan, tilt, "PTZ centred"),
                Err(error) => {
                    tracing::warn!(%error, "PTZ centred but its position could not be read")
                }
            },
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                tracing::debug!("PTZ centring cancelled");
            }
            Err(error) => tracing::warn!(%error, "PTZ centring did not finish"),
        }
        task_inner.centering.store(false, Ordering::Release);
    });
    json_response(202, "Accepted", r#"{"status":"ok","centering":true}"#)
}

fn reserve_timestamp(inner: &ControlInner, duration_us: u64) -> u64 {
    loop {
        let current = inner.next_timestamp_us.load(Ordering::Acquire);
        let next = current.saturating_add(duration_us);
        if inner
            .next_timestamp_us
            .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return current;
        }
    }
}

async fn send_command<F>(
    inner: &Arc<ControlInner>,
    require_active: bool,
    operation: F,
) -> Result<(), CommandFailure>
where
    F: FnOnce(&MediaEngineHandle, &ControlInner) -> io::Result<()> + Send + 'static,
{
    let handle = inner
        .media
        .current()
        .map_err(|error| CommandFailure::Unavailable(error.to_string()))?
        .ok_or_else(|| CommandFailure::Unavailable("media engine is not connected".to_string()))?;
    let command_inner = Arc::clone(inner);
    tokio::task::spawn_blocking(move || {
        let _lock = command_inner.command_lock.lock().map_err(|_| {
            CommandFailure::Unavailable("control command lock poisoned".to_string())
        })?;
        if command_inner.shutdown.is_stopped() {
            return Err(CommandFailure::Unavailable(
                "control service stopped".to_string(),
            ));
        }
        // Keep the command and its reported state change on the same side
        // of reset_media, even when a blocking worker was queued at restart.
        if !command_inner
            .media
            .current()
            .ok()
            .flatten()
            .is_some_and(|h| h.same_connection(&handle))
        {
            return Err(CommandFailure::Unavailable(
                "media engine disconnected".to_string(),
            ));
        }
        if require_active && !command_inner.active.load(Ordering::Acquire) {
            return Err(CommandFailure::Inactive);
        }
        operation(&handle, &command_inner).map_err(|error| match error.kind() {
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
                CommandFailure::Rejected(error.to_string())
            }
            _ => CommandFailure::Unavailable(error.to_string()),
        })
    })
    .await
    .map_err(|error| CommandFailure::Unavailable(format!("command worker failed: {error}")))?
}

async fn send_ptz<F, T>(inner: &Arc<ControlInner>, operation: F) -> Result<T, PtzFailure>
where
    F: FnOnce(&Arc<PtzController>) -> io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let ptz = inner
        .ptz
        .clone()
        .ok_or_else(|| PtzFailure::Unavailable("PTZ controller is not available".to_string()))?;
    let ptz_inner = Arc::clone(inner);
    tokio::task::spawn_blocking(move || {
        let _lock = ptz_inner
            .ptz_lock
            .lock()
            .map_err(|_| PtzFailure::Unavailable("PTZ lock poisoned".to_string()))?;
        if ptz_inner.shutdown.is_stopped() {
            return Err(PtzFailure::Unavailable(
                "control service stopped".to_string(),
            ));
        }
        operation(&ptz).map_err(|error| match error.kind() {
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
                PtzFailure::Rejected(error.to_string())
            }
            _ => PtzFailure::Unavailable(error.to_string()),
        })
    })
    .await
    .map_err(|error| PtzFailure::Unavailable(format!("PTZ worker failed: {error}")))?
}

#[derive(Debug)]
enum PtzFailure {
    Rejected(String),
    Unavailable(String),
}

fn ptz_error_response(error: PtzFailure) -> Vec<u8> {
    match error {
        PtzFailure::Rejected(message) => error_response(400, &message),
        PtzFailure::Unavailable(message) => error_response(503, &message),
    }
}

#[derive(Debug)]
enum CommandFailure {
    Inactive,
    Rejected(String),
    Unavailable(String),
}

fn command_error_response(error: CommandFailure) -> Vec<u8> {
    match error {
        CommandFailure::Inactive => error_response(409, "talkback is not active"),
        CommandFailure::Rejected(message) => error_response(400, &message),
        CommandFailure::Unavailable(message) => error_response(503, &message),
    }
}

/// The client's audio is accepted and will be written at the speaker's own pace.
fn queued_response(byte_count: usize) -> Vec<u8> {
    json_response(
        200,
        "OK",
        &format!(r#"{{"status":"ok","bytes_sent":{byte_count},"queued":true}}"#),
    )
}

/// A full queue means the client is ahead of real time. Saying so lets it pace itself;
/// silently blocking would turn its audio into stutter instead.
fn queue_error_response(error: mpsc::error::TrySendError<SpeakerFrame>) -> Vec<u8> {
    match error {
        mpsc::error::TrySendError::Full(_) => error_response(
            503,
            "speaker queue is full; send audio at or below real time",
        ),
        mpsc::error::TrySendError::Closed(_) => {
            error_response(503, "speaker writer is not running")
        }
    }
}

fn json_response(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn error_response(status: u16, message: &str) -> Vec<u8> {
    let body = format!(
        r#"{{"status":"error","message":"{}"}}"#,
        escape_json(message)
    );
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Error",
    };
    json_response(status, reason, &body)
}

fn escape_json(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod hardening_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{RecordKind, read_record};
    use std::os::unix::net::UnixStream;
    use tokio::net::TcpStream;

    async fn post(server: SocketAddr, path: &str, body: &[u8]) -> String {
        let mut socket = TcpStream::connect(server)
            .await
            .expect("control client should connect");
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: camera\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        socket
            .write_all(request.as_bytes())
            .await
            .expect("control request headers should write");
        socket
            .write_all(body)
            .await
            .expect("control request body should write");
        let mut response = Vec::new();
        socket
            .read_to_end(&mut response)
            .await
            .expect("control response should read");
        String::from_utf8(response).expect("control response should be UTF-8")
    }

    #[tokio::test]
    async fn privileged_routes_are_hidden_without_tls() {
        let server = ControlServer::start(
            ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0))),
            MediaEngineSlot::default(),
            None,
        )
        .expect("control server should start");
        for path in ["/maintenance/enable", "/reboot"] {
            let response = post(server.local_addr(), path, &[]).await;
            assert!(response.starts_with("HTTP/1.1 404 Not Found"));
        }
    }

    #[tokio::test]
    async fn the_maintenance_probe_tells_a_listener_from_a_free_port() {
        // The one-shot window is kept only when a shell is really reachable, so a
        // probe that answered "up" for anything would defeat the fix.
        let listener = StdTcpListener::bind(("127.0.0.1", 0)).expect("test listener");
        let bound_port = listener.local_addr().expect("bound address").port();
        assert!(maintenance_listener_is_up(bound_port).await);
        drop(listener);

        // A released port can be handed to another test of a concurrent run before
        // it is probed. A probe that wrongly answers "up" does so on every port, so
        // one fresh port reported free is enough to show it tells them apart.
        let mut told_apart = false;
        for _ in 0..5 {
            let free = StdTcpListener::bind(("127.0.0.1", 0)).expect("test listener");
            let free_port = free.local_addr().expect("bound address").port();
            drop(free);
            if !maintenance_listener_is_up(free_port).await {
                told_apart = true;
                break;
            }
        }
        assert!(told_apart, "the probe reported a free port as listening");
    }

    #[tokio::test]
    async fn the_reboot_route_is_not_public() {
        // Only the unauthorized path is exercised on purpose: a test that got past
        // the digest check here would ask the machine running the tests to reboot.
        let mut config = ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        config.auth = Some(Arc::new(
            DigestAuth::new("admin", "test-password").expect("test entropy should be available"),
        ));
        let server = ControlServer::start(config, MediaEngineSlot::default(), None)
            .expect("control server should start");
        let response = post(server.local_addr(), "/reboot", &[]).await;
        assert!(response.starts_with("HTTP/1.1 401 Unauthorized"));
    }

    /// `/status` reports the endpoints that are configured, not fixed ones.
    #[tokio::test]
    async fn status_reports_the_configured_endpoints() {
        let read = |config: ControlServerConfig| async move {
            let server = ControlServer::start(config, MediaEngineSlot::default(), None)
                .expect("control server should start");
            let mut socket = TcpStream::connect(server.local_addr()).await.unwrap();
            socket
                .write_all(b"GET /status HTTP/1.1\r\nHost: camera\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).await.unwrap();
            (
                server.local_addr().port(),
                String::from_utf8(response).unwrap(),
            )
        };
        let mut config = ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        config.stream_endpoint = Some(("rtsps", 8322));
        let (port, body) = read(config).await;
        assert!(
            body.contains(r#""rtsp":"rtsps://c220.local:8322/live""#),
            "{body}"
        );
        assert!(
            body.contains(&format!(r#""api":"http://c220.local:{port}""#)),
            "{body}"
        );
        assert!(body.contains(r#""api_tls":{"enabled":false}"#), "{body}");

        let (_, body) = read(ControlServerConfig::new(SocketAddr::from((
            [127, 0, 0, 1],
            0,
        ))))
        .await;
        assert!(
            !body.contains(r#""rtsp":"#),
            "no stream is configured: {body}"
        );
    }

    /// A browser's cross-site POST must be refused before its credentials are even
    /// looked at; an API client (no `Origin`) and the same origin are unaffected.
    #[tokio::test]
    async fn cross_site_posts_are_refused() {
        let mut config = ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        config.auth = Some(Arc::new(
            DigestAuth::new("admin", "test-password").expect("test entropy should be available"),
        ));
        let server = ControlServer::start(config, MediaEngineSlot::default(), None)
            .expect("control server should start");
        let address = server.local_addr();
        let send = |headers: &'static str| async move {
            let mut socket = TcpStream::connect(address)
                .await
                .expect("control client should connect");
            socket
                .write_all(
                    format!("POST /reboot HTTP/1.1\r\nHost: camera:8080\r\n{headers}Content-Length: 0\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .expect("request should write");
            let mut response = Vec::new();
            socket
                .read_to_end(&mut response)
                .await
                .expect("response should read");
            String::from_utf8(response).expect("response should be UTF-8")
        };
        assert!(
            send("Origin: https://evil.example\r\n")
                .await
                .starts_with("HTTP/1.1 403")
        );
        assert!(send("Origin: null\r\n").await.starts_with("HTTP/1.1 403"));
        // Not refused as cross-site: these reach authentication and are challenged.
        assert!(send("").await.starts_with("HTTP/1.1 401"));
        assert!(
            send("Origin: https://camera:8080\r\n")
                .await
                .starts_with("HTTP/1.1 401")
        );
    }

    #[tokio::test]
    async fn authenticated_control_leaves_only_health_public() {
        let mut config = ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        config.auth = Some(Arc::new(
            DigestAuth::new("admin", "test-password").expect("test entropy should be available"),
        ));
        let server = ControlServer::start(config, MediaEngineSlot::default(), None)
            .expect("control server should start");

        let response = post(server.local_addr(), "/maintenance/enable", &[]).await;
        assert!(response.starts_with("HTTP/1.1 401 Unauthorized"));

        let mut socket = TcpStream::connect(server.local_addr())
            .await
            .expect("control client should connect");
        socket
            .write_all(
                b"GET /talkback/status HTTP/1.1\r\nHost: camera\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("protected request should write");
        let mut response = Vec::new();
        socket
            .read_to_end(&mut response)
            .await
            .expect("protected response should read");
        let response = String::from_utf8(response).expect("response should be UTF-8");
        assert!(response.starts_with("HTTP/1.1 401 Unauthorized"));
        assert_eq!(response.matches("WWW-Authenticate:").count(), 2);

        let mut socket = TcpStream::connect(server.local_addr())
            .await
            .expect("health client should connect");
        socket
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: camera\r\n\r\n")
            .await
            .expect("health request should write");
        let mut response = Vec::new();
        socket
            .read_to_end(&mut response)
            .await
            .expect("health response should read");
        let response = String::from_utf8(response).expect("health response should be UTF-8");
        assert!(response.starts_with("HTTP/1.1 503 Service Unavailable"));
    }

    #[tokio::test]
    async fn health_requires_a_picture_from_the_current_companion() {
        let (_peer, daemon) = UnixStream::pair().unwrap();
        let slot = MediaEngineSlot::default();
        let server = ControlServer::start(
            ControlServerConfig::new("127.0.0.1:0".parse().unwrap()),
            slot.clone(),
            None,
        )
        .unwrap();
        let inner = server.inner();
        slot.set(MediaEngineHandle::from_socket_for_test(daemon))
            .unwrap();
        assert!(health_response(&inner).starts_with(b"HTTP/1.1 503"));
        slot.video_ready();
        assert!(health_response(&inner).starts_with(b"HTTP/1.1 200"));
        slot.set_night_vision(true);
        inner.reset_media().unwrap();
        slot.note_restart();
        assert_eq!(slot.night_vision(), None);
        assert!(health_response(&inner).starts_with(b"HTTP/1.1 503"));
        let status = String::from_utf8(status_response(&inner).await).unwrap();
        assert!(status.contains(r#""restarts":1"#));
        assert!(status.contains(r#""speaker":{"active":false,"ready":false"#));
        assert!(status.contains(r#""ptz":{"available":false"#));
    }

    #[tokio::test]
    async fn pcm_endpoint_forwards_framed_command() {
        let (mut companion, daemon) = UnixStream::pair().expect("Unix pair should create");
        let slot = MediaEngineSlot::default();
        slot.set(MediaEngineHandle::from_socket_for_test(daemon))
            .expect("media handle should publish");
        let server = ControlServer::start(
            ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0))),
            slot,
            None,
        )
        .expect("control server should start");

        let response = post(server.local_addr(), "/talkback/start", &[]).await;
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let start_record = read_record(&mut companion)
            .expect("start command should read")
            .expect("start command should be present");
        assert_eq!(start_record.kind, RecordKind::SPEAKER_CLEAR);

        let response = post(server.local_addr(), "/talkback/pcm", &[1, 2]).await;
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let pcm_record = read_record(&mut companion)
            .expect("PCM command should read")
            .expect("PCM command should be present");
        assert_eq!(pcm_record.kind, RecordKind::SPEAKER_PCM);
        assert!(pcm_record.keyframe);
        assert_eq!(pcm_record.payload, vec![1, 2]);
    }

    #[tokio::test]
    async fn a_client_waiting_for_continue_is_told_to_send_its_body() {
        // A client that holds its body back behind `Expect: 100-continue` must be
        // answered before it sends it, or each talkback chunk stalls on its timeout.
        let (mut companion, daemon) = UnixStream::pair().expect("Unix pair should create");
        let slot = MediaEngineSlot::default();
        slot.set(MediaEngineHandle::from_socket_for_test(daemon))
            .expect("media handle should publish");
        let server = ControlServer::start(
            ControlServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0))),
            slot,
            None,
        )
        .expect("control server should start");
        let response = post(server.local_addr(), "/talkback/start", &[]).await;
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        companion
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let start = read_record(&mut companion).unwrap().unwrap();
        assert_eq!(start.kind, RecordKind::SPEAKER_CLEAR);
        let mut socket = TcpStream::connect(server.local_addr()).await.unwrap();
        socket
            .write_all(
                b"POST /talkback/pcm HTTP/1.1\r\nHost: camera\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n",
            )
            .await
            .unwrap();
        let interim = b"HTTP/1.1 100 Continue\r\n\r\n";
        let mut received = vec![0_u8; interim.len()];
        tokio::time::timeout(Duration::from_millis(500), socket.read_exact(&mut received))
            .await
            .expect("the interim answer should come before the body is sent")
            .unwrap();
        assert_eq!(received, interim);
        socket.write_all(&[3, 4]).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), socket.read_to_end(&mut response))
            .await
            .expect("the response should follow the body")
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
        let record = read_record(&mut companion).unwrap().unwrap();
        assert_eq!(record.payload, vec![3, 4]);
    }
}
