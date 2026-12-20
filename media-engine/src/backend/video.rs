//! The video path: V4L2 capture, the vendor encoder, and the records it produces.
//!
//! Ported from the reference engine's `open_video`, `video_thread` and
//! `close_video`, minus the detection sub-stream that was dropped. The shape is
//! fixed by the hardware: one caller-supplied buffer is queued to the capture
//! node, each frame that arrives is handed to the encoder in place, and the
//! encoded access unit the encoder returns is what becomes a record.
//!
//! Three details are worth knowing before reading this:
//!
//! * **The frame rate is the rate the sensor really delivers** (about 15.17 fps,
//!   measured), not what the capture node is asked for. The encoder's constant
//!   bitrate mode divides its budget by the declared frame rate, so declaring a
//!   rate the hardware never reaches silently starves every frame of bits.
//! * **Cache maintenance is not optional.** The capture buffer is written by the
//!   ISP and the encoded packs are written by the encoder, both by DMA past the
//!   CPU cache, so the buffer is written back before handing it to the encoder
//!   and the encoder's packs are invalidated before being read.
//! * **The encoder reports no keyframe flag.** The reference engine decides one
//!   frame at a time in software, by scanning the access unit for an IRAP NAL
//!   type, which is what [`crate::keyframe::detect`] ports.
//!
//! The image path starts AIQ between preparation and queueing the buffers.

use crate::client::RecordSink;
use crate::platform::signal::Shutdown;
use crate::platform::thread::{self, Thread};
use crate::platform::v4l2::{self, CaptureDevice};
use crate::platform::{Error, media_log, sleep_us};
use crate::pts::Counter;
use crate::vendor::mpi::{
    CbrAttributes, ChannelAttributes, EncodedStreamBuffer, EncoderAttributes, EncoderChannel,
    GopAttributes, MmzBuffer, RateControlAttributes, VideoFrame, VideoFrameInfo,
};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use c220_media_protocol::RecordKind;

/// Capture width the sensor's 2K mode provides.
pub const WIDTH: u32 = 2304;

/// Capture height the sensor's 2K mode provides.
pub const HEIGHT: u32 = 1296;

/// Bytes in one NV12 frame.
const FRAME_SIZE: usize = (WIDTH as usize) * (HEIGHT as usize) * 3 / 2;

/// The reference engine queues one buffer, which is all the encoder needs.
const INPUT_BUFFERS: u32 = 1;

/// Largest access unit assembled from the encoder's packs (reference value).
const MAX_ACCESS_UNIT: usize = 1024 * 1024;

/// The encoder channel the reference engine uses for the main stream.
const VENC_CHANNEL: i32 = 1;

/// Pack slots the stream description is built with (reference value).
const MAX_PACKS: usize = 8;

/// `RK_FMT_YUV420SP`: NV12, the format the ISP produces.
const PIXEL_FORMAT_YUV420SP: i32 = 0;

/// `RK_TRUE`: the encoder is handed whole frames rather than fields.
const BY_FRAME: i32 = 1;

/// Encoder field value the reference engine passes.
///
/// The vendor's field enum is not V4L2's: this is its "frame" value, which the
/// reference engine uses for a progressive 2K capture.
const ENCODER_FIELD: i32 = 4;

/// Codec byte for video records in the record ABI.
const CODEC_H265: u8 = 2;

/// Encoder buffer pool size (reference value).
const ENCODER_BUFFER_SIZE: u32 = 1024 * 1024;

/// Stream buffer count the channel keeps (reference value).
const ENCODER_STREAM_BUFFERS: u32 = 2;

/// Timeout for handing a frame to the encoder, in milliseconds (reference value).
const SEND_TIMEOUT_MS: i32 = 2000;

/// Timeout for collecting the encoded output, in milliseconds (reference value).
const STREAM_TIMEOUT_MS: i32 = 3000;

/// How long to wait for a frame before counting the wait as empty, in
/// milliseconds (reference value).
const POLL_TIMEOUT_MS: i32 = 3000;

/// Pause after a failed hand-off, in microseconds (reference value).
const SEND_RETRY_PAUSE_US: u32 = 2000;

/// SI conversion used to derive unstamped-frame cadence from the configured
/// sensor rate, rather than assuming the reference engine's fixed 50 ms.
const MICROSECONDS_PER_SECOND: u64 = 1_000_000;

/// Frames between statistics lines (reference value).
const STATS_INTERVAL: u64 = 75;

/// Attempts without a complete encoded frame before restarting the engine.
/// A successful dequeue alone says nothing about encoder progress.
const MAX_CONSECUTIVE_CAPTURE_FAILURES: u32 = 20;

/// Pause after a failed dequeue, so a device stuck in an error state is retried
/// at a bounded rate rather than in a busy loop.
const DEQUEUE_RETRY_PAUSE_US: u32 = 50_000;

/// Name the capture thread carries in `/proc`.
const VIDEO_THREAD: &str = "c220-video";

/// Where the video path captures and how its encoder is configured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoConfig {
    /// Capture node, as the daemon named it.
    pub device: String,
    /// Frames per second the capture path delivers.
    pub fps: u32,
    /// Constant-bitrate budget in kilobits per second.
    pub bitrate_kbps: u32,
}

impl VideoConfig {
    /// The engine's defaults, matching the reference engine's.
    pub fn new(device: &str, fps: u32, bitrate_kbps: u32) -> Self {
        Self {
            device: String::from(device),
            fps,
            bitrate_kbps,
        }
    }
}

/// The encoder attributes the reference engine creates its channel with.
fn encoder_attributes(fps: u32, bitrate_kbps: u32) -> ChannelAttributes {
    ChannelAttributes {
        encoder: EncoderAttributes {
            codec: crate::vendor::mpi::VIDEO_ID_HEVC,
            max_picture_width: WIDTH,
            max_picture_height: HEIGHT,
            pixel_format: PIXEL_FORMAT_YUV420SP,
            mirror: 0,
            buffer_size: ENCODER_BUFFER_SIZE,
            profile: crate::vendor::mpi::H265_PROFILE_MAIN,
            by_frame: BY_FRAME,
            picture_width: WIDTH,
            picture_height: HEIGHT,
            virtual_width: WIDTH,
            virtual_height: HEIGHT,
            stream_buffer_count: ENCODER_STREAM_BUFFERS,
            reserved: [0; 7],
        },
        rate_control: RateControlAttributes {
            mode: crate::vendor::mpi::RC_MODE_H265_CBR,
            h265_cbr: CbrAttributes {
                // Two seconds of pictures per group, as in the reference engine.
                gop: fps * 2,
                source_frame_rate_num: fps,
                source_frame_rate_den: 1,
                destination_frame_rate_num: fps,
                destination_frame_rate_den: 1,
                bitrate_kbps,
                statistics_seconds: 1,
                reserved: [0; 2],
            },
        },
        gop: GopAttributes {
            mode: crate::vendor::mpi::GOP_MODE_NORMAL_P,
            reserved: [0; 3],
        },
    }
}

/// Everything the capture path takes from the media heap before the ISP starts.
///
/// The reference engine does all of this in `main` and before `start_aiq`: open
/// the capture node, allocate the input frame, create the encoder channel and tell
/// it to receive.
///
/// The order is not cosmetic. Once AIQ is running and holding its own buffers, the
/// heap has nothing left for a full frame, so the allocation fails; creating the
/// encoder channel at that point takes the process down with it, which is what the
/// camera showed: silence in the log, no signal, the vendor library exiting.
/// Preparing first is what makes the difference.
pub struct VideoPrepared {
    // Fields drop in declaration order. Stop capture, then destroy the encoder
    // before freeing the input it can still reference after a stream timeout.
    device: CaptureDevice,
    channel: EncoderChannel,
    input: MmzBuffer,
}

impl VideoPrepared {
    // Only called before streaming or after DQBUF returned our sole buffer.
    fn queue_input(&mut self) -> Result<(), Error> {
        let input = self.input.as_mut_slice();
        // SAFETY: the MMZ mapping is stable across moves of VideoPrepared and
        // sized for the validated NV12 format. Capture owns it exclusively until
        // index zero is dequeued. On any exit (including failed startup), field
        // drop order releases the device before freeing the mapping.
        unsafe { self.device.queue(0, input.as_mut_ptr(), input.len()) }.inspect_err(|error| {
            media_log!("media_video_qbuf_error={error}");
        })
    }
}

/// Open the capture node, take the input frame and create the encoder channel.
pub fn prepare(config: &VideoConfig) -> Result<VideoPrepared, Error> {
    let device = CaptureDevice::open(&config.device).inspect_err(|error| {
        media_log!("media_video_open_error={error}");
    })?;

    let capability = device.capabilities().inspect_err(|error| {
        media_log!("media_video_querycap_error={error}");
    })?;
    let caps = capability.effective_capabilities();
    if caps & v4l2::CAP_VIDEO_CAPTURE_MPLANE == 0 || caps & v4l2::CAP_STREAMING == 0 {
        media_log!("media_video_caps=0x{caps:08x}");
        return Err(Error::from_errno(libc::EINVAL));
    }

    let format = device.format().inspect_err(|error| {
        media_log!("media_video_g_fmt_error={error}");
    })?;
    // SAFETY: the capture queue's format member is the multi-planar one.
    let pix_mp = unsafe { format.pix_mp() };
    if pix_mp.width != WIDTH
        || pix_mp.height != HEIGHT
        || pix_mp.pixel_format != v4l2::PIX_FMT_NV12
        || pix_mp.num_planes != 1
        || pix_mp.plane_fmt[0].size_image as usize > FRAME_SIZE
        || pix_mp.plane_fmt[0].bytes_per_line > WIDTH
    {
        media_log!("media_video_format_unsupported=1");
        return Err(Error::from_errno(libc::EINVAL));
    }

    let input = MmzBuffer::allocate(FRAME_SIZE).inspect_err(|error| {
        media_log!("media_video_mmz_error={error}");
    })?;

    let channel = EncoderChannel::create(
        VENC_CHANNEL,
        &encoder_attributes(config.fps, config.bitrate_kbps),
    )
    .inspect_err(|error| {
        media_log!("media_venc_error={error}");
    })?;

    Ok(VideoPrepared {
        device,
        input,
        channel,
    })
}

/// The camera's video path: the capture thread and everything it owns.
pub struct VideoPipeline {
    thread: Thread,
}

impl VideoPipeline {
    /// Open the capture node and the encoder, then start capturing.
    ///
    /// The devices are opened here rather than inside the thread so a camera
    /// whose sensor or encoder is missing says so at startup, and they are moved
    /// into the thread so that they are released by the thread that used them -
    /// the order the reference engine releases them in.
    pub fn open(
        config: &VideoConfig,
        mut prepared: VideoPrepared,
        sink: Arc<RecordSink>,
        shutdown: Arc<Shutdown>,
    ) -> Result<Self, Error> {
        open_pipeline(&mut prepared, config.fps)?;

        media_log!(
            "media_video_ready=h265 {}x{} fps={} bitrate={}",
            WIDTH,
            HEIGHT,
            config.fps,
            config.bitrate_kbps
        );

        // The thread body is `'static`, so what it needs is taken by value.
        let fps = config.fps;

        // Capture the whole owner: closure fields have no guaranteed drop
        // order, including when thread creation fails.
        let thread = thread::spawn(VIDEO_THREAD, move || {
            capture_loop(&mut prepared, fps, &sink, &shutdown)
        })?;
        Ok(Self { thread })
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        // The thread stops because shutdown was requested; joining is what makes
        // the capture node and the encoder certainly released before the engine
        // returns.
        self.thread.join();
    }
}

/// Queue the capture buffer, start streaming and hand the devices to the thread.
///
/// This runs after the ISP is up: the reference engine starts AIQ between
/// preparing and queueing, because the buffers it queues are the ones the ISP
/// fills.
fn open_pipeline(prepared: &mut VideoPrepared, fps: u32) -> Result<(), Error> {
    let count = prepared
        .device
        .request_user_buffers(INPUT_BUFFERS)
        .inspect_err(|error| {
            media_log!("media_video_reqbufs_error={error}");
        })?;
    if count < INPUT_BUFFERS {
        media_log!("media_video_reqbufs_error={count} buffers");
        return Err(Error::from_errno(libc::ENOMEM));
    }
    prepared.queue_input()?;
    let device = &mut prepared.device;
    device.start_streaming().inspect_err(|error| {
        media_log!("media_video_streamon_error={error}");
    })?;

    // Report the interval the sensor mode really provides, then ask for the
    // configured rate: a mismatch is what starves frames of bits.
    if let Ok(interval) = device.frame_interval() {
        let capability = device.frame_interval_capability().unwrap_or(0);
        media_log!(
            "media_capture_interval={}/{} caps=0x{:08x}",
            interval.numerator,
            interval.denominator,
            capability
        );
    }
    match device.set_frame_interval(fps) {
        Ok(interval) => media_log!(
            "media_capture_requested={} result={}/{}",
            fps,
            interval.numerator,
            interval.denominator
        ),
        Err(error) => media_log!("media_capture_request_failed={error}"),
    }

    Ok(())
}

/// Capture, encode and send frames until asked to stop.
fn capture_loop(prepared: &mut VideoPrepared, fps: u32, sink: &RecordSink, shutdown: &Shutdown) {
    let mut access_unit = vec![0_u8; MAX_ACCESS_UNIT];
    let mut stream = EncodedStreamBuffer::<MAX_PACKS>::new();
    let mut fallback = Counter::new(MICROSECONDS_PER_SECOND / u64::from(fps.max(1)));
    let mut stats = Stats::default();
    let mut consecutive_failures = 0_u32;

    while !shutdown.requested() {
        // Counted on every pass, not only after a frame, so the statistics line
        // keeps coming when the sensor stops: that is when its counters matter.
        stats.iterations += 1;
        if stats.iterations.is_multiple_of(STATS_INTERVAL) {
            stats.log(fps);
        }
        if consecutive_failures >= MAX_CONSECUTIVE_CAPTURE_FAILURES {
            // Ending the engine is the recovery: the firmware sees the session
            // close and the supervisor restarts the whole media path.
            media_log!("media_capture_wedged failures={consecutive_failures}; stopping the engine");
            stats.log(fps);
            shutdown.request();
            break;
        }

        // Every early continue below is a failed attempt, including short
        // frames, failed encoder calls and incomplete output.
        consecutive_failures += 1;
        let device = &mut prepared.device;
        if !matches!(device.wait_readable(POLL_TIMEOUT_MS), Ok(true)) {
            stats.empty += 1;
            continue;
        }

        let frame = match device.dequeue() {
            Ok(frame) => frame,
            Err(_) => {
                // A frame that could not be taken is not worth a log line per
                // frame; the statistics line and the wedge check cover it.
                stats.empty += 1;
                sleep_us(DEQUEUE_RETRY_PAUSE_US);
                continue;
            }
        };
        if frame.index != 0 {
            media_log!("media_video_unexpected_index={}", frame.index);
            shutdown.request();
            break;
        }
        if (frame.bytes_used as usize) < FRAME_SIZE {
            stats.short += 1;
            let _ = prepared.queue_input();
            continue;
        }

        // The ISP wrote the frame past the CPU cache, so write it back before the
        // encoder reads it.
        let input = &mut prepared.input;
        input.flush();

        let pts_us = fallback.capture_or_advance(frame.timestamp_us());
        stats.last_pts_us = pts_us;
        let base = input.as_mut_slice().as_mut_ptr();
        let info = VideoFrameInfo {
            frame: VideoFrame {
                block: input.block(),
                width: WIDTH,
                height: HEIGHT,
                virtual_width: WIDTH,
                virtual_height: HEIGHT,
                field: ENCODER_FIELD,
                pixel_format: PIXEL_FORMAT_YUV420SP,
                video_format: 0,
                compress_mode: 0,
                dynamic_range: 0,
                color_gamut: 0,
                virtual_addresses: [
                    base as *mut core::ffi::c_void,
                    // SAFETY: `input` is an MMZ mapping of `FRAME_SIZE` = W*H*3/2
                    // bytes, so offset W*H (the start of the NV12 UV plane) stays
                    // inside that one allocation and cannot overflow `isize`.
                    unsafe { base.add((WIDTH as usize) * (HEIGHT as usize)) }
                        as *mut core::ffi::c_void,
                    core::ptr::null_mut(),
                ],
                pts: pts_us,
                time_ref: 0,
                reserved: 0,
            },
            pool_id: 0,
            reserved: 0,
        };

        let channel = &mut prepared.channel;
        if sink.take_keyframe_request() && channel.request_keyframe().is_err() {
            stats.stream_errors += 1;
        }

        // SAFETY: `info` names `input`'s live block, its plane addresses are the
        // two NV12 planes inside that `FRAME_SIZE` mapping, and `input` is only
        // requeued to the capture device after the call returns.
        if unsafe { channel.send_frame(&info, SEND_TIMEOUT_MS) }.is_err() {
            stats.send_errors += 1;
            let _ = prepared.queue_input();
            sleep_us(SEND_RETRY_PAUSE_US);
            continue;
        }

        let collected = channel.get_stream(&mut stream, STREAM_TIMEOUT_MS);
        // The buffer goes back as soon as the encoder has taken its copy, whether
        // or not the output was ready: the reference engine requeues here too, so
        // a failing encoder cannot stall capture.
        let _ = prepared.queue_input();
        let channel = &mut prepared.channel;
        if collected.is_err() {
            stats.stream_errors += 1;
            continue;
        }

        let mut total = 0;
        let mut truncated = false;
        for pack in stream.packs() {
            let length = pack.len();
            if length == 0 {
                continue;
            }
            if length > MAX_ACCESS_UNIT - total {
                stats.oversized += 1;
                truncated = true;
                break;
            }
            // A nonempty pack that cannot be mapped leaves a hole in the frame.
            let Some(data) = pack.data() else {
                stats.stream_errors += 1;
                truncated = true;
                break;
            };
            access_unit[total..total + data.len()].copy_from_slice(data);
            total += data.len();
        }
        if channel.release_stream(&mut stream).is_err() {
            stats.stream_errors += 1;
        }
        // Never publish a partial frame. Request an IDR so later pictures
        // don't have to refer to the lost one.
        if truncated {
            if channel.request_keyframe().is_err() {
                stats.stream_errors += 1;
            }
            continue;
        }

        if total > 0 {
            consecutive_failures = 0;
            stats.captured += 1;
            stats.bytes += total as u64;
            if stats.first_pts_us == 0 {
                stats.first_pts_us = pts_us;
            }
            let keyframe = crate::keyframe::detect(&access_unit[..total]);
            // A failed send means the daemon went away; the session thread
            // notices that too and detaches the sink, so this is not worth a log
            // line per frame, exactly as in the reference engine.
            let _ = sink.send(
                RecordKind::VIDEO,
                CODEC_H265,
                keyframe,
                pts_us,
                &access_unit[..total],
            );
        }
    }
}

/// Counters for the periodic statistics line.
#[derive(Default)]
struct Stats {
    captured: u64,
    empty: u64,
    short: u64,
    send_errors: u64,
    stream_errors: u64,
    oversized: u64,
    bytes: u64,
    first_pts_us: u64,
    last_pts_us: u64,
    iterations: u64,
}

impl Stats {
    fn log(&self, fps: u32) {
        media_log!(
            "media_capture_stats captured={} empty={} short={} send_err={} stream_err={} oversized={} bytes={} fps={} pts_first_us={} pts_last_us={}",
            self.captured,
            self.empty,
            self.short,
            self.send_errors,
            self.stream_errors,
            self.oversized,
            self.bytes,
            fps,
            self.first_pts_us,
            self.last_pts_us
        );
    }
}
