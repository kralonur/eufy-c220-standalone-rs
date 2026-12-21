//! Camera-local RTSP media service.
//!
//! The server accepts RTSP 1.0 control requests and sends the encoded Annex-B
//! video access units and optional PCMA microphone frames received from the
//! camera media engine as RTP interleaved over TCP. The RTP packetization
//! follows RFC 3551 (PCMA), RFC 6184 (H.264), and RFC 7798 (H.265).
//!
//! This module is part of the custom camera firmware. It has no Eufy/P2P
//! protocol handling. The 2K dimensions and the H.265 default are based on the
//! reverse-engineered and measured camera media path documented in
//! `docs/hardware-video.md` from the reference project.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::{Buf, Bytes, BytesMut};
use rand::{
    Rng, SeedableRng,
    rngs::{StdRng, SysRng},
};
use rtsp_runtime::{InterleavedFrame, LowerTransport, ServerEvent, ServerSession, Transport};
use rtsp_types::{Message, Method, Request, Response, StatusCode, Version, headers};
use std::io;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, Semaphore, broadcast, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::digest::{Algorithm, DigestAuth, Lockout, Outcome};
use crate::media::{MediaRecord, RecordKind};
use crate::shutdown::Shutdown;

mod budget;
#[cfg(test)]
mod lifecycle_tests;
mod packetizer;
mod request;
mod sdp;
mod talkback;
use budget::MediaBudget;
use c220_media_protocol::annex_b::nalus as annex_b_nalus;
use packetizer::{AudioPacketizer, CodecState, INTERLEAVED_HEADER_LEN, VideoPacketizer};
#[cfg(test)]
use packetizer::{rtp_packet, rtp_packets};
use request::*;
use sdp::*;
pub use talkback::alaw_to_pcm;
use talkback::*;

/// A boxed TCP or TLS stream used by one RTSP session.
pub trait SessionTransport: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> SessionTransport for T {}
type Session = Box<dyn SessionTransport>;

/// Default RTSP listener port for the camera-local endpoint.
pub const DEFAULT_RTSP_PORT: u16 = 554;

/// Default RTSP resource path.
pub const DEFAULT_RTSP_PATH: &str = "/live";

/// Validated sensor frame width from the camera's 2K self-path.
pub const DEFAULT_VIDEO_WIDTH: u32 = 2_304;

/// Validated sensor frame height from the camera's 2K self-path.
pub const DEFAULT_VIDEO_HEIGHT: u32 = 1_296;

/// RTP clock rate for H.264 and H.265 video.
pub const RTP_VIDEO_CLOCK_RATE: u32 = 90_000;

/// Fallback RTP timestamp increment for sources without capture timestamps.
/// 15 FPS is the measured camera mode and the declared encoder rate in the
/// reverse-engineered media engine.
pub const RTP_VIDEO_TIMESTAMP_INCREMENT: u32 = RTP_VIDEO_CLOCK_RATE / 15;

/// Dynamic RTP payload type used for the single video track.
pub const RTP_VIDEO_PAYLOAD_TYPE: u8 = 96;

/// Static RTP payload type for G.711 A-law audio (RFC 3551).
pub const RTP_AUDIO_PAYLOAD_TYPE: u8 = 8;

/// RTP clock rate for the validated microphone path.
pub const RTP_AUDIO_CLOCK_RATE: u32 = 8_000;

/// RTP timestamp increment for one 20 ms microphone frame.
const RTP_AUDIO_TIMESTAMP_INCREMENT: u32 = 160;

/// One native microphone record contains 20 ms of 8 kHz mono PCMA.
const AUDIO_FRAME_LEN: usize = 160;

/// Duration of one native microphone frame, in microseconds.
const AUDIO_FRAME_DURATION_US: u64 = 20_000;

/// Maximum audio payload accepted from the native companion.
const MAX_AUDIO_RECORD_LEN: usize = 4 * 1024;

/// Maximum RTP payload before the codec payloader fragments a NAL unit.
/// 1,200 bytes keeps interleaved RTP packets below the common Ethernet MTU.
const RTP_PAYLOAD_MTU: usize = 1_200;

/// Number of records retained for clients that are briefly slower than the
/// camera. A lagging client is resynchronized at the next keyframe.
const MEDIA_BUS_CAPACITY: usize = 64;

/// Preserve up to 256 small 20 ms PCMA records; all allocations also share the
/// byte budget, so this cannot turn into unbounded audio retention.
const AUDIO_BUS_CAPACITY: usize = 256;

/// Six MiB of shared encoded allocations, including slices held by active clients.
/// This deployment policy complements count bounds; it is not a RAM measurement.
const MEDIA_BUDGET_BYTES: u32 = 6 * 1024 * 1024;

/// An idle pre-play session must complete a request within thirty seconds.
#[cfg(not(test))]
const SETUP_DEADLINE: Duration = Duration::from_secs(30);
#[cfg(test)]
const SETUP_DEADLINE: Duration = Duration::from_millis(300);

/// A connection must send its first authorized request within this long of being
/// accepted. The setup deadline restarts with each request, so without a fixed
/// one a client answering every 401 could keep the only stream slot from its real
/// consumer indefinitely.
const AUTHENTICATION_DEADLINE: Duration = SETUP_DEADLINE;

/// A fifteen-second write budget includes waiting for this client's writer lock.
#[cfg(not(test))]
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(test)]
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(300);

/// Maximum RTSP request/control buffer accepted from one client.
const MAX_REQUEST_BUFFER: usize = 64 * 1024;

/// Maximum PCMA payload accepted in one incoming RTP backchannel packet.
const MAX_TALKBACK_PCMA_PAYLOAD: usize = 4 * 1024;

/// Maximum complete RTP packet accepted from one RTSP client.
const MAX_TALKBACK_RTP_PACKET_LEN: usize = 8 * 1024;

/// Fixed RTP header size before CSRC, extension, and padding fields.
const RTP_HEADER_LEN: usize = 12;

/// Maximum time DESCRIBE waits for the encoder's parameter sets.
const CODEC_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll interval while waiting for parameter sets or an idle media source.
const CODEC_READY_POLL: Duration = Duration::from_millis(100);

/// H.264 profile-level-id used only if an unusually short SPS lacks the three
/// profile bytes. Normal camera SPS records always provide these bytes.
const DEFAULT_H264_PROFILE_LEVEL_ID: &str = "42e01f";

/// Initial deterministic RTP SSRC. Each client receives a distinct value.
const FIRST_RTP_SSRC: u32 = 0xc220_0001;

/// Methods implemented by the camera-local RTSP endpoint, as `Public:` lists them.
/// It must name exactly what `request::method_supported` accepts; a test holds
/// the two together, so a client choosing its keepalive from this list is never
/// told about a method that is refused or left unaware of one that is served.
const SUPPORTED_METHODS: &str =
    "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER, TEARDOWN";

/// Server name included in responses generated outside the session engine.
const RTSP_SERVER_NAME: &str = "c220-firmware";

/// Codec reported by a camera-local video record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
}

impl VideoCodec {
    /// Decode the video codec byte from the local `C220` record ABI.
    pub const fn from_record_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::H264),
            2 => Some(Self::H265),
            _ => None,
        }
    }

    /// Return the codec name used by SDP.
    pub const fn sdp_name(self) -> &'static str {
        match self {
            Self::H264 => "H264",
            Self::H265 => "H265",
        }
    }
}

/// Sink for incoming RTSP backchannel audio.
///
/// The server decodes RTP PCMA and expands it to mono 16 kHz signed PCM16
/// before calling this sink. Implementations must keep each method bounded;
/// RTSP session tasks call them from blocking workers.
pub trait TalkbackSink: Send + Sync {
    fn start_talkback(&self) -> io::Result<()>;
    fn send_pcm(&self, pcm_bytes: &[u8]) -> io::Result<()>;
    fn stop_talkback(&self) -> io::Result<()>;
}

#[derive(Clone, Default)]
struct TalkbackSinkSlot {
    sink: Arc<StdMutex<Option<Arc<dyn TalkbackSink>>>>,
}

impl TalkbackSinkSlot {
    fn set(&self, sink: Arc<dyn TalkbackSink>) -> io::Result<()> {
        let mut current = self
            .sink
            .lock()
            .map_err(|_| io::Error::other("RTSP talkback sink lock poisoned"))?;
        *current = Some(sink);
        Ok(())
    }

    fn clear(&self) -> io::Result<()> {
        let mut current = self
            .sink
            .lock()
            .map_err(|_| io::Error::other("RTSP talkback sink lock poisoned"))?;
        *current = None;
        Ok(())
    }

    fn current(&self) -> io::Result<Option<Arc<dyn TalkbackSink>>> {
        self.sink
            .lock()
            .map_err(|_| io::Error::other("RTSP talkback sink lock poisoned"))
            .map(|current| current.clone())
    }
}

/// RTSPS listener configuration. It uses the same RTSP session protocol over
/// a TLS stream and therefore also encrypts interleaved RTP media.
#[derive(Clone)]
pub struct RtspsConfig {
    pub port: u16,
    pub acceptor: TlsAcceptor,
}

impl std::fmt::Debug for RtspsConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RtspsConfig")
            .field("port", &self.port)
            .field("acceptor", &"[CONFIGURED]")
            .finish()
    }
}

/// RTSP listener configuration.
#[derive(Clone)]
pub struct RtspServerConfig {
    /// Local address on which the camera serves plaintext RTSP.
    pub bind_address: SocketAddr,
    /// Whether to bind the plaintext listener. A disabled listener keeps the
    /// address for diagnostics while allowing port 0 to remain an ephemeral
    /// port for library callers and tests.
    pub plaintext_enabled: bool,
    /// Resource path advertised by DESCRIBE.
    pub path: String,
    /// Encoded video width advertised in SDP.
    pub video_width: u32,
    /// Encoded video height advertised in SDP.
    pub video_height: u32,
    /// Whether the validated PCMA microphone track is advertised and served.
    pub audio_enabled: bool,
    /// Optional Digest credentials for the RTSP control channel.
    pub auth: Option<Arc<DigestAuth>>,
    /// Shared per-client failed-login lockout.
    pub lockout: Arc<Lockout>,
    /// Optional encrypted listener, normally on port 322.
    pub rtsps: Option<RtspsConfig>,
}

impl std::fmt::Debug for RtspServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RtspServerConfig")
            .field("bind_address", &self.bind_address)
            .field("plaintext_enabled", &self.plaintext_enabled)
            .field("path", &self.path)
            .field("video_width", &self.video_width)
            .field("video_height", &self.video_height)
            .field("audio_enabled", &self.audio_enabled)
            .field("auth", &self.auth.as_ref().map(|_| "[CONFIGURED]"))
            .field("lockout", &"[CONFIGURED]")
            .field("rtsps", &self.rtsps)
            .finish()
    }
}

impl RtspServerConfig {
    pub fn new(bind_address: SocketAddr) -> Self {
        Self {
            bind_address,
            plaintext_enabled: true,
            path: DEFAULT_RTSP_PATH.to_string(),
            video_width: DEFAULT_VIDEO_WIDTH,
            video_height: DEFAULT_VIDEO_HEIGHT,
            audio_enabled: false,
            auth: None,
            lockout: Arc::new(Lockout::new()),
            rtsps: None,
        }
    }
}

/// Counters for the camera-local RTSP service.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RtspStats {
    pub video_access_units_published: u64,
    pub video_access_units_sent: u64,
    pub audio_frames_published: u64,
    pub audio_frames_sent: u64,
}

enum VideoPayload<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

#[derive(Clone, Debug)]
struct VideoFrame {
    sequence: u64,
    data: Bytes,
    // Some only for random access; never consult a newer live cache during recovery.
    keyframe_parameters: Option<CodecState>,
    codec: VideoCodec,
    timestamp_us: Option<u64>,
}

#[derive(Clone, Debug)]
struct AudioFrame {
    data: Bytes,
    timestamp_us: Option<u64>,
}

struct RtspServerInner {
    path: String,
    video_width: u32,
    video_height: u32,
    audio_enabled: bool,
    auth: Option<Arc<DigestAuth>>,
    lockout: Arc<Lockout>,
    media_tx: broadcast::Sender<VideoFrame>,
    audio_tx: broadcast::Sender<AudioFrame>,
    talkback: TalkbackSinkSlot,
    codec: RwLock<CodecState>,
    codec_ready: Notify,
    shutdown: Shutdown,
    connections: Arc<Semaphore>,
    media_budget: MediaBudget,
    next_video_sequence: AtomicU64,
    next_ssrc: AtomicU32,
    video_access_units_published: AtomicU64,
    video_access_units_sent: AtomicU64,
    audio_frames_published: AtomicU64,
    audio_frames_sent: AtomicU64,
}

/// Single-consumer camera-local RTSP server.
///
/// The server never reads the sensor itself. The media engine owns capture and
/// encoding; callers publish complete Annex-B access units with
/// [`RtspServer::push_video_frame`] and validated PCMA frames with
/// [`RtspServer::push_audio_frame`]. The sole consumer receives its own RTP
/// sequence spaces and packetizers; MediaMTX provides downstream viewer fan-out.
#[derive(Clone)]
pub struct RtspServer {
    inner: Arc<RtspServerInner>,
    _lifetime: watch::Sender<()>,
    local_addr: SocketAddr,
}

impl std::fmt::Debug for RtspServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RtspServer")
            .field("bind_address", &self.local_addr)
            .field("path", &self.inner.path)
            .finish()
    }
}

impl RtspServer {
    /// Start the camera-local RTSP listener.
    ///
    /// This function must be called from a Tokio runtime because client
    /// sessions and the accept loop are asynchronous.
    pub fn start(config: RtspServerConfig) -> io::Result<Self> {
        let path = normalize_path(&config.path)?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            io::Error::other(format!("RTSP server requires a Tokio runtime: {error}"))
        })?;
        let (listener, local_addr) = if config.plaintext_enabled {
            let listener = StdTcpListener::bind(config.bind_address)?;
            listener.set_nonblocking(true)?;
            let local_addr = listener.local_addr()?;
            (Some(TcpListener::from_std(listener)?), local_addr)
        } else {
            (None, config.bind_address)
        };
        // Bind every listener before spawning tasks. If the TLS port cannot
        // bind, dropping the local listeners rolls startup back completely.
        let tls_listener = config
            .rtsps
            .map(|rtsps| -> io::Result<_> {
                if rtsps.port == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "RTSPS port must be non-zero",
                    ));
                }
                // The same interface as plaintext RTSP: restricting the bind address
                // must restrict the encrypted listener too.
                let listener = StdTcpListener::bind((config.bind_address.ip(), rtsps.port))?;
                listener.set_nonblocking(true)?;
                Ok((TcpListener::from_std(listener)?, rtsps.acceptor))
            })
            .transpose()?;

        let (media_tx, _) = broadcast::channel(MEDIA_BUS_CAPACITY);
        let (audio_tx, _) = broadcast::channel(AUDIO_BUS_CAPACITY);
        let (lifetime, shutdown) = Shutdown::channel();
        let inner = Arc::new(RtspServerInner {
            path,
            video_width: config.video_width,
            video_height: config.video_height,
            audio_enabled: config.audio_enabled,
            auth: config.auth,
            lockout: config.lockout,
            media_tx,
            audio_tx,
            talkback: TalkbackSinkSlot::default(),
            codec: RwLock::new(CodecState::default()),
            codec_ready: Notify::new(),
            shutdown,
            connections: Arc::new(Semaphore::new(crate::security::MAX_RTSP_CONNECTIONS)),
            media_budget: MediaBudget::new(MEDIA_BUDGET_BYTES),
            next_video_sequence: AtomicU64::new(0),
            next_ssrc: AtomicU32::new(FIRST_RTP_SSRC),
            video_access_units_published: AtomicU64::new(0),
            video_access_units_sent: AtomicU64::new(0),
            audio_frames_published: AtomicU64::new(0),
            audio_frames_sent: AtomicU64::new(0),
        });
        if let Some(listener) = listener {
            let accept_inner = Arc::clone(&inner);
            runtime.spawn(async move { accept_loop(listener, accept_inner, None).await });
        }
        if let Some((listener, acceptor)) = tls_listener {
            let tls_inner = Arc::clone(&inner);
            runtime.spawn(async move { accept_loop(listener, tls_inner, Some(acceptor)).await });
        }

        Ok(Self {
            inner,
            _lifetime: lifetime,
            local_addr,
        })
    }

    /// Address selected by the operating system, useful when binding port 0.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn path(&self) -> &str {
        &self.inner.path
    }

    /// Attach the camera speaker used by RTSP backchannel sessions.
    pub fn set_talkback_sink(&self, sink: Arc<dyn TalkbackSink>) -> io::Result<()> {
        self.inner.talkback.set(sink)
    }

    /// Forget the old encoder's SDP and force active readers to wait for a
    /// recovery keyframe on the next source, without closing their sessions.
    pub fn reset_source(&self) -> io::Result<()> {
        *self
            .inner
            .codec
            .write()
            .map_err(|_| io::Error::other("RTSP codec state lock poisoned"))? =
            CodecState::default();
        self.inner
            .next_video_sequence
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Detach the speaker before the media engine is shut down.
    pub fn clear_talkback_sink(&self) -> io::Result<()> {
        self.inner.talkback.clear()
    }

    /// Publish one encoded Annex-B access unit.
    pub fn push_video_frame(
        &self,
        annex_b: &[u8],
        keyframe: bool,
        codec: VideoCodec,
        timestamp_us: Option<u64>,
    ) -> io::Result<()> {
        self.publish_video(
            VideoPayload::Borrowed(annex_b),
            keyframe,
            codec,
            timestamp_us,
        )
        .map(drop)
    }

    fn publish_video(
        &self,
        payload: VideoPayload<'_>,
        keyframe: bool,
        codec: VideoCodec,
        timestamp_us: Option<u64>,
    ) -> io::Result<bool> {
        let bytes = match &payload {
            VideoPayload::Borrowed(data) => *data,
            VideoPayload::Owned(data) => data.as_slice(),
        };
        if bytes.is_empty() || bytes.len() > c220_media_protocol::MAX_PAYLOAD_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "video access unit must be nonempty and fit the media protocol limit",
            ));
        }
        let mut state = self
            .inner
            .codec
            .write()
            .map_err(|_| io::Error::other("RTSP codec state lock poisoned"))?;
        let inspection = state.inspect(codec, bytes)?;
        let keyframe_parameters =
            (inspection.vcl && (keyframe || inspection.keyframe)).then(|| state.rtp_snapshot());
        drop(state);
        if inspection.changed {
            self.inner.codec_ready.notify_waiters();
        }
        if !inspection.vcl {
            return Ok(false);
        }
        // Advance even when a byte-bound drop never enters broadcast's ring.
        // Receivers detect holes and wait for a decodable keyframe.
        let sequence = self
            .inner
            .next_video_sequence
            .fetch_add(1, Ordering::Relaxed);
        let data = match payload {
            VideoPayload::Owned(data) => self.inner.media_budget.take(data),
            VideoPayload::Borrowed(data) => self.inner.media_budget.copy(data),
        };
        let Some(data) = data else {
            tracing::debug!("dropping video frame: shared payload budget exhausted");
            return Ok(false);
        };
        let frame = VideoFrame {
            sequence,
            keyframe_parameters,
            data,
            codec,
            timestamp_us,
        };
        self.inner
            .video_access_units_published
            .fetch_add(1, Ordering::Relaxed);
        let _ = self.inner.media_tx.send(frame);
        Ok(true)
    }

    /// Publish a video record, transferring its payload into the media bus
    /// without copying the access unit.
    pub fn push_video_record(&self, record: MediaRecord) -> io::Result<()> {
        self.push_video_record_checked(record).map(drop)
    }

    /// True for an accepted picture, even without viewers. Metadata updates
    /// the codec cache but, like a budget drop, is not video progress.
    pub fn push_video_record_checked(&self, record: MediaRecord) -> io::Result<bool> {
        if record.kind != RecordKind::VIDEO {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "media record is not a video record",
            ));
        }
        let codec = VideoCodec::from_record_byte(record.codec).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported video codec byte {}", record.codec),
            )
        })?;
        self.publish_video(
            VideoPayload::Owned(record.payload),
            record.keyframe,
            codec,
            Some(record.timestamp_us),
        )
    }

    /// Publish one 20 ms block of G.711 A-law microphone samples.
    pub fn push_audio_frame(&self, pcma: &[u8], timestamp_us: Option<u64>) -> io::Result<()> {
        if !self.inner.audio_enabled {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RTSP audio track is disabled",
            ));
        }
        if pcma.len() != AUDIO_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "PCMA frame has {} samples; expected {AUDIO_FRAME_LEN}",
                    pcma.len()
                ),
            ));
        }

        if let Some(data) = self.inner.media_budget.copy(pcma) {
            self.publish_audio(data, timestamp_us);
        }
        Ok(())
    }

    fn publish_audio(&self, data: Bytes, timestamp_us: Option<u64>) {
        let frame = AudioFrame { data, timestamp_us };
        self.inner
            .audio_frames_published
            .fetch_add(1, Ordering::Relaxed);
        let _ = self.inner.audio_tx.send(frame);
    }

    /// Publish native PCMA frames as shared slices of the record's payload.
    pub fn push_audio_record(&self, record: MediaRecord) -> io::Result<()> {
        if record.kind != RecordKind::AUDIO_CAPTURE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "media record is not an audio-capture record",
            ));
        }
        if record.payload.is_empty()
            || record.payload.len() > MAX_AUDIO_RECORD_LEN
            || !record.payload.len().is_multiple_of(AUDIO_FRAME_LEN)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "audio record payload must contain 20 ms PCMA frames and be at most {MAX_AUDIO_RECORD_LEN} bytes"
                ),
            ));
        }

        if !self.inner.audio_enabled {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RTSP audio track is disabled",
            ));
        }
        let Some(payload) = self.inner.media_budget.take(record.payload) else {
            tracing::debug!("dropping audio record: shared payload budget exhausted");
            return Ok(());
        };
        for offset in (0..payload.len()).step_by(AUDIO_FRAME_LEN) {
            let timestamp_us = record.timestamp_us.saturating_add(
                ((offset / AUDIO_FRAME_LEN) as u64).saturating_mul(AUDIO_FRAME_DURATION_US),
            );
            self.publish_audio(
                payload.slice(offset..offset + AUDIO_FRAME_LEN),
                Some(timestamp_us),
            );
        }
        Ok(())
    }

    /// Return the current SDP once the encoder's parameter sets are known.
    pub fn sdp(&self) -> Option<String> {
        let codec = self.inner.codec.read().ok()?.clone();
        build_sdp(
            &codec,
            self.inner.video_width,
            self.inner.video_height,
            self.inner.audio_enabled,
            self.inner.talkback.current().ok().flatten().is_some(),
        )
    }

    pub fn stats(&self) -> RtspStats {
        RtspStats {
            video_access_units_published: self
                .inner
                .video_access_units_published
                .load(Ordering::Relaxed),
            video_access_units_sent: self.inner.video_access_units_sent.load(Ordering::Relaxed),
            audio_frames_published: self.inner.audio_frames_published.load(Ordering::Relaxed),
            audio_frames_sent: self.inner.audio_frames_sent.load(Ordering::Relaxed),
        }
    }
}

// A pending connection can abort, or descriptors can run out temporarily.
// Back off inside the shutdown select so even a persistent error is cancellable.
async fn accept_with_retry<T, F: Future<Output = io::Result<T>>>(
    mut accept: impl FnMut() -> F,
) -> T {
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => tracing::debug!(%error, "RTSP accept failed; retrying"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn accept_loop(listener: TcpListener, inner: Arc<RtspServerInner>, tls: Option<TlsAcceptor>) {
    let mut shutdown = inner.shutdown.clone();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait() => break,
            (stream, peer) = accept_with_retry(|| listener.accept()) => {
                let Ok(permit) = Arc::clone(&inner.connections).try_acquire_owned() else {
                    continue;
                };
                if stream.set_nodelay(true).is_err() {
                    continue;
                }
                let client_inner = Arc::clone(&inner);
                let acceptor = tls.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let mut shutdown = client_inner.shutdown.clone();
                    let result = async {
                        let stream: Session = match acceptor {
                            Some(acceptor) => tokio::select! {
                                biased;
                                _ = shutdown.wait() => return Ok(()),
                                result = crate::tls::accept(acceptor, stream) => Box::new(result.map_err(|error| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!("TLS handshake failed: {error}"),
                                    )
                                })?),
                            },
                            None => Box::new(stream),
                        };
                        handle_connection(stream, peer, client_inner).await
                    }.await;
                    if let Err(error) = result {
                        tracing::debug!(%peer, %error, "RTSP client connection ended");
                    }
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MediaTrack {
    Video,
    Audio,
    Backchannel,
}

struct ClientState {
    video_channel: Option<u8>,
    audio_channel: Option<u8>,
    backchannel_channel: Option<u8>,
    backchannel_sink: Option<Arc<dyn TalkbackSink>>,
    media_task: Option<JoinHandle<io::Result<()>>>,
    audio_task: Option<JoinHandle<io::Result<()>>>,
    media_lifetime: Option<watch::Sender<()>>,
    playing: bool,
    /// Whether any request on this connection has been authorized, or the server
    /// has no authentication. Until then the connection runs on a fixed deadline.
    authenticated: bool,
}

impl ClientState {
    async fn stop_media(&mut self) -> io::Result<()> {
        drop(self.media_lifetime.take());
        self.playing = false;
        let mut result = Ok(());
        for task in [self.media_task.take(), self.audio_task.take()]
            .into_iter()
            .flatten()
        {
            // Finish an in-progress interleaved batch, bounded by the write
            // deadline. Aborting partway would corrupt a following PAUSE reply.
            let stopped = task
                .await
                .map_err(|error| io::Error::other(format!("RTSP worker failed: {error}")))
                .and_then(|result| result);
            result = result.and(stopped);
        }
        if let Some(sink) = self.backchannel_sink.take() {
            let stopped = tokio::task::spawn_blocking(move || sink.stop_talkback())
                .await
                .map_err(|error| io::Error::other(format!("RTSP speaker worker failed: {error}")))
                .and_then(|result| result);
            result = result.and(stopped);
        }
        result
    }
}

async fn handle_connection(
    stream: Session,
    peer: SocketAddr,
    inner: Arc<RtspServerInner>,
) -> io::Result<()> {
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(Mutex::new(writer));
    // RFC 2326 §3.4 requires unpredictable session IDs. Seed the CSPRNG
    // fallibly once so the runtime's infallible ID callback needs no OS I/O.
    let mut session_ids = StdRng::try_from_rng(&mut SysRng)
        .map_err(|error| io::Error::other(format!("RTSP session entropy unavailable: {error}")))?;
    let mut session = ServerSession::new(move || session_ids.next_u64());
    let mut state = ClientState {
        video_channel: None,
        audio_channel: None,
        backchannel_channel: None,
        backchannel_sink: None,
        media_task: None,
        audio_task: None,
        media_lifetime: None,
        playing: false,
        authenticated: inner.auth.is_none(),
    };
    let mut buffer = BytesMut::new();
    let mut shutdown = inner.shutdown.clone();
    let authentication_deadline = tokio::time::Instant::now() + AUTHENTICATION_DEADLINE;
    let result = async {
        loop {
            let message = tokio::select! {
                biased;
                _ = shutdown.wait() => break,
                result = worker_finished(&mut state.media_task) => {
                    state.media_task.take();
                    result?;
                    break;
                },
                result = worker_finished(&mut state.audio_task) => {
                    state.audio_task.take();
                    result?;
                    break;
                },
                _ = tokio::time::sleep_until(authentication_deadline), if !state.authenticated => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "RTSP client did not authenticate in time",
                    ));
                },
                result = read_session_request(&mut reader, &mut buffer, state.playing) => result?,
            };
            let Some(message) = message else { break };
            match message {
                InboundMessage::Request(request) => {
                    if handle_request(&inner, &writer, &mut session, &mut state, request, peer)
                        .await?
                    {
                        break;
                    }
                }
                InboundMessage::Interleaved(frame) => {
                    handle_interleaved(&mut state, frame).await?;
                }
            }
        }
        Ok(())
    }
    .await;

    // Error paths also finish media workers and release the speaker.
    let stopped = state.stop_media().await;
    result.and(stopped)
}

async fn handle_request(
    inner: &Arc<RtspServerInner>,
    writer: &Arc<Mutex<WriteHalf<Session>>>,
    session: &mut ServerSession,
    state: &mut ClientState,
    request: InboundRequest,
    peer: SocketAddr,
) -> io::Result<bool> {
    let method = request.parsed.method().clone();

    if let Some(auth) = inner.auth.as_ref() {
        if inner.lockout.is_locked(peer.ip()).await {
            send_error(writer, &request.parsed, StatusCode::Forbidden).await?;
            return Ok(false);
        }
        let uri = request
            .parsed
            .request_uri()
            .map(|value| value.as_str())
            .unwrap_or("");
        let authorization = authorization_header(&request.raw).unwrap_or_default();
        let outcome = auth.authorize(
            &method_name(&method),
            uri,
            &authorization,
            SystemTime::now(),
        );
        if outcome != Outcome::Authorized {
            if outcome == Outcome::Denied && !authorization.is_empty() {
                inner.lockout.record_failure(peer.ip()).await;
            }
            send_unauthorized(writer, &request.parsed, auth, outcome == Outcome::Stale).await?;
            return Ok(false);
        }
        inner.lockout.record_success(peer.ip()).await;
        state.authenticated = true;
    }

    if !method_supported(&method) {
        send_error(writer, &request.parsed, StatusCode::NotImplemented).await?;
        return Ok(false);
    }
    let talkback_enabled = inner.talkback.current().ok().flatten().is_some();
    if !request_path_allowed(
        &request.parsed,
        &method,
        &inner.path,
        inner.audio_enabled,
        talkback_enabled,
    ) {
        send_error(writer, &request.parsed, StatusCode::NotFound).await?;
        return Ok(false);
    }
    if session_required(&method, session) && !session_matches(session, &request.parsed) {
        send_error(writer, &request.parsed, StatusCode::SessionNotFound).await?;
        return Ok(false);
    }

    let setup = if method == Method::Setup {
        let Some(track) = setup_track(
            &request.parsed,
            &inner.path,
            inner.audio_enabled,
            talkback_enabled,
        ) else {
            send_error(writer, &request.parsed, StatusCode::NotFound).await?;
            return Ok(false);
        };
        match parse_setup_transport(&request.parsed) {
            Ok((channel, transport)) => Some((track, channel, transport)),
            Err(()) => {
                send_error(writer, &request.parsed, StatusCode::UnsupportedTransport).await?;
                return Ok(false);
            }
        }
    } else {
        None
    };

    let sdp = if method == Method::Describe {
        if !wait_for_codec(inner).await {
            send_error(writer, &request.parsed, StatusCode::ServiceUnavailable).await?;
            return Ok(false);
        }
        match build_sdp_from_inner(inner) {
            Some(sdp) => Some(sdp),
            None => {
                send_error(writer, &request.parsed, StatusCode::ServiceUnavailable).await?;
                return Ok(false);
            }
        }
    } else {
        None
    };

    let (response, events) = session
        .handle_request(&request.raw)
        .map_err(runtime_io_error)?;
    let accepted = events
        .iter()
        .any(|event| matches!(event, ServerEvent::RequestAccepted { .. }));

    if accepted && matches!(method, Method::Play | Method::Pause | Method::Teardown) {
        state.stop_media().await?;
    }
    if accepted && method == Method::Play && state.backchannel_channel.is_some() {
        let Some(sink) = inner.talkback.current().ok().flatten() else {
            send_error(writer, &request.parsed, StatusCode::ServiceUnavailable).await?;
            return Ok(false);
        };
        let start_sink = Arc::clone(&sink);
        let start_result = tokio::task::spawn_blocking(move || start_sink.start_talkback())
            .await
            .map_err(|error| io::Error::other(format!("RTSP talkback worker failed: {error}")))?;
        if let Err(error) = start_result {
            tracing::warn!(%error, "RTSP talkback start failed");
            send_error(writer, &request.parsed, StatusCode::ServiceUnavailable).await?;
            return Ok(false);
        }
        state.backchannel_sink = Some(sink);
    }

    let response = customize_response(
        response,
        &method,
        &request.parsed,
        sdp.as_deref(),
        setup.as_ref().map(|(_, _, transport)| transport.as_str()),
    )?;
    write_to_client(writer, &response).await?;

    if !accepted {
        return Ok(false);
    }

    match method {
        Method::Setup => {
            if let Some((track, channel, _)) = setup {
                match track {
                    MediaTrack::Video => state.video_channel = Some(channel),
                    MediaTrack::Audio => state.audio_channel = Some(channel),
                    MediaTrack::Backchannel => state.backchannel_channel = Some(channel),
                }
            }
        }
        Method::Play => {
            let (lifetime, shutdown) = Shutdown::channel();
            state.media_lifetime = Some(lifetime);
            state.playing = true;
            if let Some(channel) = state.video_channel {
                let shutdown = shutdown.clone();
                let receiver = inner.media_tx.subscribe();
                let media_inner = Arc::clone(inner);
                let media_writer = Arc::clone(writer);
                state.media_task = Some(tokio::spawn(async move {
                    media_loop(media_inner, media_writer, channel, receiver, shutdown).await
                }));
            }
            if let Some(channel) = state.audio_channel {
                let receiver = inner.audio_tx.subscribe();
                let media_inner = Arc::clone(inner);
                let media_writer = Arc::clone(writer);
                state.audio_task = Some(tokio::spawn(async move {
                    audio_media_loop(media_inner, media_writer, channel, receiver, shutdown).await
                }));
            }
        }
        Method::Teardown => {
            state.video_channel = None;
            state.audio_channel = None;
            state.backchannel_channel = None;
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}

async fn handle_interleaved(state: &mut ClientState, frame: InterleavedFrame) -> io::Result<()> {
    let Some(channel) = state.backchannel_channel else {
        return Ok(());
    };
    if frame.channel != channel {
        return Ok(());
    }
    let Some(sink) = state.backchannel_sink.clone() else {
        return Ok(());
    };
    // One malformed talkback packet is dropped rather than ending the session,
    // which would take the client's video down with it.
    let pcm = match decode_pcma_rtp(&frame.payload) {
        Ok(pcm) => pcm,
        Err(error) => {
            tracing::debug!(%error, "dropping a malformed RTSP talkback packet");
            return Ok(());
        }
    };
    tokio::task::spawn_blocking(move || sink.send_pcm(&pcm))
        .await
        .map_err(|error| io::Error::other(format!("RTSP talkback worker failed: {error}")))?
}

async fn wait_for_codec(inner: &RtspServerInner) -> bool {
    if inner
        .codec
        .read()
        .map(|state| state.has_parameters())
        .unwrap_or(false)
    {
        return true;
    }

    let mut shutdown = inner.shutdown.clone();
    tokio::time::timeout(CODEC_READY_TIMEOUT, async {
        loop {
            if inner
                .codec
                .read()
                .map(|state| state.has_parameters())
                .unwrap_or(false)
            {
                return true;
            }
            tokio::select! {
                biased;
                _ = shutdown.wait() => return false,
                _ = inner.codec_ready.notified() => {}
                _ = tokio::time::sleep(CODEC_READY_POLL) => {}
            }
        }
    })
    .await
    .unwrap_or(false)
}

async fn worker_finished(task: &mut Option<JoinHandle<io::Result<()>>>) -> io::Result<()> {
    match task {
        Some(task) => task
            .await
            .map_err(|error| io::Error::other(format!("RTSP worker failed: {error}")))?,
        None => std::future::pending().await,
    }
}

async fn media_loop(
    inner: Arc<RtspServerInner>,
    writer: Arc<Mutex<WriteHalf<Session>>>,
    channel: u8,
    mut receiver: broadcast::Receiver<VideoFrame>,
    mut stopped: Shutdown,
) -> io::Result<()> {
    let mut packetizer: Option<VideoPacketizer> = None;
    let mut previous_sequence: Option<u64> = None;
    let mut waiting_for_keyframe = true;
    let mut output = Vec::with_capacity(RTP_PAYLOAD_MTU + RTP_HEADER_LEN + INTERLEAVED_HEADER_LEN);
    let mut shutdown = inner.shutdown.clone();

    loop {
        let frame = tokio::select! {
            biased;
            _ = shutdown.wait() => break,
            _ = stopped.wait() => break,
            received = receiver.recv() => match received {
                Ok(frame) => frame,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    waiting_for_keyframe = true;
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };

        if previous_sequence.is_some_and(|sequence| sequence.wrapping_add(1) != frame.sequence) {
            waiting_for_keyframe = true;
        }
        previous_sequence = Some(frame.sequence);
        if waiting_for_keyframe && frame.keyframe_parameters.is_none() {
            continue;
        }

        if packetizer.as_ref().map(|value| value.codec()) != Some(frame.codec) {
            let ssrc = inner.next_ssrc.fetch_add(1, Ordering::Relaxed);
            packetizer = Some(VideoPacketizer::new(frame.codec, ssrc));
        }
        let Some(packetizer) = packetizer.as_mut() else {
            continue;
        };
        output.clear();
        packetizer.append_rtp_into(&frame, channel, &mut output)?;
        if output.is_empty() {
            waiting_for_keyframe = true;
            continue;
        }
        // One writer lock and TLS write per access unit, not per fragment.
        write_to_client(&writer, &output).await?;
        waiting_for_keyframe = false;
        inner
            .video_access_units_sent
            .fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

async fn audio_media_loop(
    inner: Arc<RtspServerInner>,
    writer: Arc<Mutex<WriteHalf<Session>>>,
    channel: u8,
    mut receiver: broadcast::Receiver<AudioFrame>,
    mut stopped: Shutdown,
) -> io::Result<()> {
    let ssrc = inner.next_ssrc.fetch_add(1, Ordering::Relaxed);
    let mut packetizer = AudioPacketizer::new(ssrc);
    let mut output = Vec::with_capacity(AUDIO_FRAME_LEN + RTP_HEADER_LEN + INTERLEAVED_HEADER_LEN);
    let mut shutdown = inner.shutdown.clone();

    loop {
        let frame = tokio::select! {
            biased;
            _ = shutdown.wait() => break,
            _ = stopped.wait() => break,
            received = receiver.recv() => match received {
                Ok(frame) => frame,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        output.clear();
        packetizer.append_rtp_into(&frame, channel, &mut output)?;
        write_to_client(&writer, &output).await?;
        inner.audio_frames_sent.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

async fn write_to_client(writer: &Arc<Mutex<WriteHalf<Session>>>, bytes: &[u8]) -> io::Result<()> {
    tokio::time::timeout(CLIENT_WRITE_TIMEOUT, async {
        let mut writer = writer.lock().await;
        writer.write_all(bytes).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RTSP client stopped reading"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::sync::Mutex as TestMutex;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    fn setup_request(transport: Option<&str>) -> Request<Vec<u8>> {
        let mut builder = Request::builder(Method::Setup, Version::V1_0).header(headers::CSEQ, "2");
        if let Some(transport) = transport {
            builder = builder.header(headers::TRANSPORT, transport);
        }
        builder.build(Vec::new())
    }

    #[test]
    fn setup_accepts_only_tcp_interleaved_channel_pairs() {
        assert_eq!(
            parse_setup_transport(&setup_request(Some("RTP/AVP/TCP;unicast;interleaved=0-1"))),
            Ok((0, "RTP/AVP/TCP;unicast;interleaved=0-1".to_string()))
        );
        // The reply is rebuilt rather than echoing client parameters.
        assert_eq!(
            parse_setup_transport(&setup_request(Some(
                "RTP/AVP/TCP;unicast;interleaved=4-5;mode=play;ssrc=1234ABCD"
            ))),
            Ok((4, "RTP/AVP/TCP;unicast;interleaved=4-5".to_string()))
        );
        for transport in [
            None,
            Some(""),
            Some("garbage"),
            Some("RTP/AVP;unicast;client_port=5000-5001"),
            Some("RTP/AVP/UDP;unicast;interleaved=0-1"),
            Some("RTP/AVP/TCP;unicast"),
            Some("RTP/AVP/TCP;unicast;interleaved=0-2"),
            Some("RTP/AVP/TCP;unicast;interleaved=1-0"),
            Some("RTP/AVP/TCP;unicast;interleaved=255-0"),
        ] {
            assert!(
                parse_setup_transport(&setup_request(transport)).is_err(),
                "accepted {transport:?}"
            );
        }
    }

    fn h264_parameter_frame() -> Vec<u8> {
        [
            vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f],
            vec![0, 0, 1, 0x68, 0xce, 0x06, 0xe2],
            vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00],
        ]
        .concat()
    }

    fn h265_parameter_frame() -> Vec<u8> {
        [
            vec![0, 0, 0, 1, 0x40, 0x01, 0xaa],
            vec![0, 0, 1, 0x42, 0x01, 0xbb],
            vec![0, 0, 0, 1, 0x44, 0x01, 0xcc],
            vec![0, 0, 0, 1, 0x26, 0x01, 0xdd],
        ]
        .concat()
    }

    struct TestTalkbackSink {
        starts: AtomicUsize,
        stops: AtomicUsize,
        pcm: TestMutex<Vec<u8>>,
        ready: Arc<tokio::sync::Notify>,
    }

    impl Default for TestTalkbackSink {
        fn default() -> Self {
            Self {
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
                pcm: TestMutex::new(Vec::new()),
                ready: Arc::new(tokio::sync::Notify::new()),
            }
        }
    }

    impl TalkbackSink for TestTalkbackSink {
        fn start_talkback(&self) -> io::Result<()> {
            self.starts.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(())
        }

        fn send_pcm(&self, pcm_bytes: &[u8]) -> io::Result<()> {
            self.pcm
                .lock()
                .expect("test sink lock")
                .extend_from_slice(pcm_bytes);
            self.ready.notify_one();
            Ok(())
        }

        fn stop_talkback(&self) -> io::Result<()> {
            self.stops.fetch_add(1, AtomicOrdering::Relaxed);
            self.ready.notify_one();
            Ok(())
        }
    }

    #[test]
    fn parses_mixed_annex_b_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 4];
        let nalus = annex_b_nalus(&data).collect::<Vec<_>>();
        assert_eq!(nalus, [vec![0x67, 1, 2].as_slice(), &[0x68, 3, 4]]);
    }

    #[tokio::test]
    async fn accept_retries_after_an_aborted_connection() {
        let mut attempts = [Err(io::ErrorKind::ConnectionAborted.into()), Ok(42)].into_iter();
        let accepted = accept_with_retry(|| std::future::ready(attempts.next().unwrap())).await;
        assert_eq!(accepted, 42);
    }

    #[tokio::test]
    async fn only_accepted_pictures_count_and_recovery_uses_their_own_parameters() {
        let mut config = RtspServerConfig::new((Ipv4Addr::LOCALHOST, 0).into());
        config.plaintext_enabled = false;
        let server = RtspServer::start(config).unwrap();
        let record = |payload| MediaRecord {
            kind: RecordKind::VIDEO,
            codec: 1,
            keyframe: false,
            timestamp_us: 0,
            payload,
        };
        let picture = vec![0, 0, 1, 0x65, 0x88];
        assert!(
            server
                .push_video_record_checked(record(picture.clone()))
                .unwrap()
        );
        let mut rx = server.inner.media_tx.subscribe();
        let mut metadata = record(vec![0, 0, 1, 0x67, 0xaa, 0, 0, 1, 0x68, 0xbb]);
        metadata.keyframe = true;
        assert!(!server.push_video_record_checked(metadata).unwrap());
        assert!(server.sdp().is_some());
        let mut oversized = Vec::with_capacity(MEDIA_BUDGET_BYTES as usize + 1);
        oversized.extend_from_slice(&picture);
        assert!(!server.push_video_record_checked(record(oversized)).unwrap());
        assert!(server.push_video_record_checked(record(picture)).unwrap());
        assert!(
            !server
                .push_video_record_checked(record(vec![0, 0, 1, 0x67, 0xcc]))
                .unwrap()
        );
        let frame = rx.try_recv().unwrap();
        assert_eq!(frame.sequence, 2);
        assert!(rx.is_empty());
        assert_eq!(server.stats().video_access_units_published, 2);
        let mut batch = Vec::new();
        VideoPacketizer::new(VideoCodec::H264, 1)
            .append_rtp_into(&frame, 0, &mut batch)
            .unwrap();
        let packets = rtp_packets(&batch);
        assert_eq!(
            &packets[0][RTP_HEADER_LEN..],
            &[0x78, 0, 2, 0x67, 0xaa, 0, 2, 0x68, 0xbb]
        );
        assert_eq!(&packets[1][RTP_HEADER_LEN..], &[0x65, 0x88]);
        server.reset_source().unwrap();
        assert!(server.sdp().is_none());
        server
            .push_video_record(record(vec![0, 0, 1, 0x65, 0x99]))
            .unwrap();
        let restart = rx.try_recv().unwrap();
        assert_eq!(restart.sequence, 4);
        assert!(!restart.keyframe_parameters.unwrap().has_parameters());
    }

    fn test_keyframe(codec: VideoCodec, data: Vec<u8>) -> VideoFrame {
        let mut state = CodecState::default();
        assert!(state.inspect(codec, &data).unwrap().keyframe);
        VideoFrame {
            sequence: 0,
            data: Bytes::from(data),
            codec,
            keyframe_parameters: Some(state.rtp_snapshot()),
            timestamp_us: None,
        }
    }

    #[test]
    fn h264_packetizer_emits_parameter_set_and_fragmented_rtp() {
        let mut packetizer = VideoPacketizer::new(VideoCodec::H264, 0x1234_5678);
        let mut frame = h264_parameter_frame();
        frame.extend_from_slice(&[0; 3_000]);
        let frame = test_keyframe(VideoCodec::H264, frame);
        let mut batch = Vec::new();
        packetizer.append_rtp_into(&frame, 0, &mut batch).unwrap();
        let packets = rtp_packets(&batch)
            .into_iter()
            .map(|packet| packet[RTP_HEADER_LEN..].to_vec())
            .collect::<Vec<_>>();

        assert!(packets.len() > 2);
        assert_eq!(packets[0][0] & 0x1f, 24);
        assert_eq!(packets[1][0] & 0x1f, 28);
    }

    #[test]
    fn h265_packetizer_keeps_vcl_after_parameter_aggregation() {
        let mut packetizer = VideoPacketizer::new(VideoCodec::H265, 0x1234_5678);
        let frame = test_keyframe(VideoCodec::H265, h265_parameter_frame());
        let mut batch = Vec::new();
        packetizer.append_rtp_into(&frame, 0, &mut batch).unwrap();
        let packets = rtp_packets(&batch)
            .into_iter()
            .map(|packet| packet[RTP_HEADER_LEN..].to_vec())
            .collect::<Vec<_>>();

        assert_eq!((packets[0][0] >> 1) & 0x3f, 48);
        assert!(packets.len() >= 2);
        assert_eq!((packets[1][0] >> 1) & 0x3f, 19);
    }

    #[test]
    fn pcma_decoder_expands_to_16khz_pcm16() {
        let packet = rtp_packet(RTP_AUDIO_PAYLOAD_TYPE, false, 1, 0, 0x1234_5678, &[0, 128]);
        let pcm = decode_pcma_rtp(&packet).expect("valid PCMA RTP should decode");

        assert_eq!(alaw_to_pcm(0), -5504);
        assert_eq!(alaw_to_pcm(128), 5504);
        let expected = [-5504_i16, -5504, 5504, 5504]
            .into_iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(pcm, expected);
    }

    #[test]
    fn pcma_packetizer_uses_8khz_rtp_timestamps() {
        let mut packetizer = AudioPacketizer::new(0x1234_5678);
        let first = AudioFrame {
            data: Bytes::from(vec![0xaa; AUDIO_FRAME_LEN]),
            timestamp_us: Some(1_000_000),
        };
        let second = AudioFrame {
            data: Bytes::from(vec![0xbb; AUDIO_FRAME_LEN]),
            timestamp_us: Some(1_020_000),
        };

        let mut batch = Vec::new();
        packetizer.append_rtp_into(&first, 0, &mut batch).unwrap();
        packetizer.append_rtp_into(&second, 0, &mut batch).unwrap();
        let packets = rtp_packets(&batch);
        let first_packet = &packets[0];
        let second_packet = &packets[1];

        assert_eq!(first_packet.len(), 12 + AUDIO_FRAME_LEN);
        assert_eq!(first_packet[1], RTP_AUDIO_PAYLOAD_TYPE);
        assert_eq!(u16::from_be_bytes([first_packet[2], first_packet[3]]), 0);
        assert_eq!(
            u32::from_be_bytes(first_packet[4..8].try_into().unwrap()),
            0
        );
        assert_eq!(
            u32::from_be_bytes(second_packet[4..8].try_into().unwrap()),
            160
        );
        assert_eq!(&first_packet[12..], &[0xaa; AUDIO_FRAME_LEN]);
    }

    #[test]
    fn sdp_includes_codec_parameter_sets() {
        let mut config = RtspServerConfig::new(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            DEFAULT_RTSP_PORT,
        )));
        config.audio_enabled = true;
        let state = CodecState {
            codec: VideoCodec::H264,
            sps: Some(Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f])),
            pps: Some(Bytes::from_static(&[0x68, 0xce, 0x06, 0xe2])),
            ..CodecState::default()
        };
        let sdp = build_sdp(
            &state,
            config.video_width,
            config.video_height,
            config.audio_enabled,
            true,
        )
        .expect("complete parameter sets should produce SDP");

        assert!(sdp.contains("m=video 0 RTP/AVP 96\r\n"));
        assert!(sdp.contains("a=rtpmap:96 H264/90000\r\n"));
        assert!(sdp.contains("sprop-parameter-sets="));
        assert!(sdp.contains("a=control:trackID=0\r\n"));
        assert!(sdp.contains("a=rtpmap:8 PCMA/8000/1\r\n"));
        assert!(sdp.contains("a=control:trackID=1\r\n"));
        assert!(sdp.contains("a=control:backchannel\r\n"));
        // Forward tracks must not carry a direction attribute: clients read
        // `sendonly` as "backchannel" and would skip the video entirely.
        assert!(!sdp.contains("a=sendonly\r\ntrackID") && sdp.contains("a=control:trackID=0\r\n"));
        assert_eq!(
            sdp.matches("a=sendonly\r\n").count(),
            1,
            "only the talkback track"
        );
        assert!(
            !sdp.contains("a=recvonly"),
            "no forward track may look like a backchannel"
        );
    }

    #[tokio::test]
    async fn rtsp_audio_setup_and_play_uses_negotiated_channel() {
        let mut config =
            RtspServerConfig::new(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
        config.audio_enabled = true;
        let server = RtspServer::start(config).expect("RTSP server should start");
        server
            .push_video_frame(
                &h264_parameter_frame(),
                true,
                VideoCodec::H264,
                Some(1_000_000),
            )
            .expect("video parameters should publish");

        let mut socket = tokio::net::TcpStream::connect(server.local_addr())
            .await
            .expect("client should connect");
        socket
            .write_all(b"DESCRIBE rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .expect("DESCRIBE should write");
        assert!(
            read_response(&mut socket)
                .await
                .starts_with("RTSP/1.0 200 OK")
        );

        socket
            .write_all(b"SETUP rtsp://127.0.0.1/live/trackID=1 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=6-7\r\n\r\n")
            .await
            .expect("audio SETUP should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 200 OK"));
        let session = response
            .lines()
            .find_map(|line| line.strip_prefix("Session: "))
            .expect("audio SETUP should return a session")
            .to_string();

        let play =
            format!("PLAY rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 3\r\nSession: {session}\r\n\r\n");
        socket
            .write_all(play.as_bytes())
            .await
            .expect("PLAY should write");
        assert!(
            read_response(&mut socket)
                .await
                .starts_with("RTSP/1.0 200 OK")
        );
        tokio::time::sleep(Duration::from_millis(10)).await;

        server
            .push_audio_frame(&[0x55; AUDIO_FRAME_LEN], Some(1_000_000))
            .expect("audio frame should publish after PLAY");
        let mut interleaved_header = [0_u8; 4];
        socket
            .read_exact(&mut interleaved_header)
            .await
            .expect("PLAY should receive audio RTP");
        assert_eq!(interleaved_header[0], b'$');
        assert_eq!(interleaved_header[1], 6);
        let payload_len =
            u16::from_be_bytes([interleaved_header[2], interleaved_header[3]]) as usize;
        assert_eq!(payload_len, 12 + AUDIO_FRAME_LEN);
        let mut packet = vec![0_u8; payload_len];
        socket
            .read_exact(&mut packet)
            .await
            .expect("audio RTP packet should be complete");
        assert_eq!(packet[1], RTP_AUDIO_PAYLOAD_TYPE);
        assert_eq!(&packet[12..], &[0x55; AUDIO_FRAME_LEN]);
    }

    #[tokio::test]
    async fn rtsp_backchannel_decodes_and_forwards_pcma() {
        let config =
            RtspServerConfig::new(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
        let server = RtspServer::start(config).expect("RTSP server should start");
        let sink = Arc::new(TestTalkbackSink::default());
        server
            .set_talkback_sink(sink.clone())
            .expect("talkback sink should attach");
        server
            .push_video_frame(
                &h264_parameter_frame(),
                true,
                VideoCodec::H264,
                Some(1_000_000),
            )
            .expect("video parameters should publish");

        let mut socket = tokio::net::TcpStream::connect(server.local_addr())
            .await
            .expect("client should connect");
        socket
            .write_all(b"DESCRIBE rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .expect("DESCRIBE should write");
        let description = read_response(&mut socket).await;
        assert!(description.contains("a=control:backchannel\r\n"));

        socket
            .write_all(b"SETUP rtsp://127.0.0.1/live/backchannel RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n")
            .await
            .expect("backchannel SETUP should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 200 OK"));
        let session = response
            .lines()
            .find_map(|line| line.strip_prefix("Session: "))
            .expect("backchannel SETUP should return a session")
            .to_string();

        let play =
            format!("PLAY rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 3\r\nSession: {session}\r\n\r\n");
        socket
            .write_all(play.as_bytes())
            .await
            .expect("PLAY should write");
        assert!(
            read_response(&mut socket)
                .await
                .starts_with("RTSP/1.0 200 OK")
        );
        assert_eq!(sink.starts.load(AtomicOrdering::Relaxed), 1);

        let packet = rtp_packet(RTP_AUDIO_PAYLOAD_TYPE, false, 1, 0, 0x1234_5678, &[0, 128]);
        let mut interleaved = vec![b'$', 2];
        interleaved.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        interleaved.extend_from_slice(&packet);
        socket
            .write_all(&interleaved)
            .await
            .expect("backchannel RTP should write");
        tokio::time::timeout(Duration::from_secs(1), sink.ready.notified())
            .await
            .expect("backchannel PCM should reach the sink");

        let pcm = sink.pcm.lock().expect("test sink lock").clone();
        let expected = [-5504_i16, -5504, 5504, 5504]
            .into_iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(pcm, expected);

        // A malformed request exits through an error, not TEARDOWN. The
        // speaker still must be released instead of skipping session cleanup.
        socket
            .write_all(b"not an RTSP request\r\n\r\n")
            .await
            .expect("malformed request");
        tokio::time::timeout(Duration::from_secs(1), sink.ready.notified())
            .await
            .expect("error path should stop talkback");
        assert_eq!(sink.stops.load(AtomicOrdering::Relaxed), 1);
    }

    #[tokio::test]
    async fn authenticated_rtsp_challenges_anonymous_clients() {
        let mut config =
            RtspServerConfig::new(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
        config.auth = Some(Arc::new(
            DigestAuth::new("camera", "test-password").expect("test entropy should be available"),
        ));
        let server = RtspServer::start(config).expect("RTSP server should start");
        let mut socket = tokio::net::TcpStream::connect(server.local_addr())
            .await
            .expect("client should connect");
        socket
            .write_all(b"OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .expect("OPTIONS should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 401 Unauthorized"));
        assert!(response.contains("WWW-Authenticate: Digest"));
        assert!(response.contains("algorithm=MD5"));
    }

    #[tokio::test]
    async fn rtsp_control_handshake_uses_interleaved_tcp() {
        let config =
            RtspServerConfig::new(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
        let server = RtspServer::start(config).expect("RTSP server should start");
        server
            .push_video_frame(
                &h264_parameter_frame(),
                true,
                VideoCodec::H264,
                Some(1_000_000),
            )
            .expect("video frame should publish");

        let mut socket = tokio::net::TcpStream::connect(server.local_addr())
            .await
            .expect("client should connect");
        socket
            .write_all(b"OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .expect("OPTIONS should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 200 OK"));
        assert!(response.contains("Public: OPTIONS"));

        socket
            .write_all(b"DESCRIBE rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 2\r\n\r\n")
            .await
            .expect("DESCRIBE should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 200 OK"));
        assert!(response.contains("a=control:trackID=0"));

        socket
            .write_all(b"SETUP rtsp://127.0.0.1/live/trackID=0 RTSP/1.0\r\nCSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=4-5\r\n\r\n")
            .await
            .expect("SETUP should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 200 OK"));
        assert!(response.contains("interleaved=4-5"));
        let session = response
            .lines()
            .find_map(|line| line.strip_prefix("Session: "))
            .expect("SETUP should return a session")
            .to_string();
        let id = session.split(';').next().unwrap();
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));

        // The 0.7 security boundary must survive our request adapter: neither
        // an absent nor a foreign session may start the media workers.
        for (cseq, header) in [(4, ""), (5, "Session: foreign-session\r\n")] {
            let request =
                format!("PLAY rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: {cseq}\r\n{header}\r\n");
            socket.write_all(request.as_bytes()).await.unwrap();
            assert!(read_response(&mut socket).await.starts_with("RTSP/1.0 454"));
        }

        let play =
            format!("PLAY rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 6\r\nSession: {session}\r\n\r\n");
        socket
            .write_all(play.as_bytes())
            .await
            .expect("PLAY should write");
        let response = read_response(&mut socket).await;
        assert!(response.starts_with("RTSP/1.0 200 OK"));
        server
            .push_video_frame(
                &h264_parameter_frame(),
                true,
                VideoCodec::H264,
                Some(1_066_000),
            )
            .expect("video frame should publish after PLAY");

        let mut interleaved_header = [0_u8; 4];
        socket
            .read_exact(&mut interleaved_header)
            .await
            .expect("PLAY should receive RTP");
        assert_eq!(interleaved_header[0], b'$');
        assert_eq!(interleaved_header[1], 4);
        let length = u16::from_be_bytes([interleaved_header[2], interleaved_header[3]]);
        let mut payload = vec![0_u8; usize::from(length)];
        socket.read_exact(&mut payload).await.expect("RTP payload");

        // Keepalives on the session: both parameter methods must be answered, as
        // `Public:` says they are. Media is flowing now, so each response may
        // follow interleaved frames, which are skipped.
        for (cseq, name) in [(7, "GET_PARAMETER"), (8, "SET_PARAMETER")] {
            let request = format!(
                "{name} rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {session}\r\n\r\n"
            );
            socket.write_all(request.as_bytes()).await.unwrap();
            let response = response_after_interleaved(&mut socket).await;
            assert!(
                response.starts_with("RTSP/1.0 200 OK"),
                "{name}: {response}"
            );
        }
    }

    #[test]
    fn public_lists_exactly_the_methods_served() {
        let advertised: Vec<&str> = SUPPORTED_METHODS.split(", ").collect();
        for method in [
            Method::Options,
            Method::Describe,
            Method::Setup,
            Method::Play,
            Method::Pause,
            Method::GetParameter,
            Method::SetParameter,
            Method::Teardown,
            Method::Announce,
            Method::Record,
            Method::Redirect,
            Method::PlayNotify,
        ] {
            let name = request::method_name(&method);
            assert_eq!(
                advertised.contains(&name.as_str()),
                request::method_supported(&method),
                "{name}: Public: and the dispatcher disagree"
            );
        }
    }

    /// The next RTSP response, skipping any `$`-framed interleaved packets
    /// before it (counting the `$` header already read).
    async fn response_after_interleaved(socket: &mut tokio::net::TcpStream) -> String {
        loop {
            let mut first = [0_u8; 1];
            socket.read_exact(&mut first).await.expect("byte");
            if first[0] != b'$' {
                return format!("{}{}", char::from(first[0]), read_response(socket).await);
            }
            let mut header = [0_u8; 3];
            socket.read_exact(&mut header).await.expect("frame header");
            let mut payload = vec![0_u8; usize::from(u16::from_be_bytes([header[1], header[2]]))];
            socket
                .read_exact(&mut payload)
                .await
                .expect("frame payload");
        }
    }

    async fn read_response(socket: &mut tokio::net::TcpStream) -> String {
        let mut data = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            socket.read_exact(&mut byte).await.expect("response byte");
            data.push(byte[0]);
            if data.ends_with(b"\r\n\r\n") {
                let header = String::from_utf8(data.clone()).expect("RTSP response headers");
                let length = header
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if length > 0 {
                    let mut body = vec![0_u8; length];
                    socket.read_exact(&mut body).await.expect("response body");
                    data.extend_from_slice(&body);
                }
                return String::from_utf8(data).expect("RTSP response");
            }
            assert!(data.len() < MAX_REQUEST_BUFFER);
        }
    }
}
