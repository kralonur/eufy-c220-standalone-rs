//! The status, health and talkback-state reports.

use super::*;

/// Telemetry for the Home Assistant integration, which polls this instead of asking
/// several endpoints. Field names follow the payload the integration already parses,
/// so the page that was written against the older firmware keeps working: it reads
/// `stream.active`, `speaker`, `night_vision`, `ptz.pan`/`ptz.tilt`, `memory` and
/// `temperature_c` from here.
pub(crate) async fn status_response(inner: &Arc<ControlInner>) -> Vec<u8> {
    let ready = inner.media.video_ready.load(Ordering::Acquire);
    let restarts = inner.media.restarts.load(Ordering::Relaxed);
    let speaker_ready = inner.media.current().ok().flatten().is_some();
    let position = body_of(&ptz_position(inner).await);
    let ptz_available = position.contains(r#""status":"ok""#);
    let talking = speaker_ready && inner.active.load(Ordering::Acquire);
    let volume = inner.volume.load(Ordering::Acquire);
    let mode = inner.night_mode.load(Ordering::Acquire);
    let mode_name = ["auto", "night", "day"]
        .get(mode as usize)
        .unwrap_or(&"auto");
    // `active` is what the hardware is doing. A forced mode answers it on the
    // spot, because the companion applies it in the same call that accepts the
    // command; in automatic mode only the companion knows, so its report is used
    // and the last resort is "off". Deriving it from the commanded mode alone
    // reports the infrared as off for the whole of every automatic night.
    let night_vision = match mode {
        1 => true,
        2 => false,
        _ => inner.media.night_vision().unwrap_or(false),
    };
    // Reported from what is actually configured, so an integration reading this
    // after a port change or in plaintext bring-up is not sent somewhere wrong.
    let host = security::host_label("HOST_NAME", "c220")
        .map(|label| format!("{label}.local"))
        .unwrap_or_else(|_| "c220.local".to_string());
    let rtsp = inner
        .stream_endpoint
        .map(|(scheme, port)| format!(r#""rtsp":"{scheme}://{host}:{port}/live","#))
        .unwrap_or_default();
    let (total_kb, free_kb, available_kb, cached_kb) = memory_kb();
    let uptime = uptime_seconds();
    let temperature = temperature_celsius();

    // The stream fields the integration shows, assembled from the encoder's fixed
    // geometry and the engine's readiness rather than from a stats counter this
    // firmware does not have.
    let mut payload = format!(
        r#"{{"status":"{}","ready":{},"stream":{{"active":{},"restarts":{restarts},"resolution":"2304x1296","codec":"H265","uptime_sec":{uptime}}},"endpoints":{{{rtsp}"api":"{api_scheme}://{host}:{api_port}"}},"ptz":{{"available":{ptz_available},"pan":{},"tilt":{}}},"speaker":{{"active":{talking},"ready":{speaker_ready},"volume":{volume}}},"night_vision":{{"active":{},"mode":"{mode_name}"}},"memory":{{"total_kb":{total_kb},"free_kb":{free_kb},"available_kb":{available_kb},"cached_kb":{cached_kb}}},"api_tls":{{"enabled":{api_tls}}}"#,
        if ready { "streaming" } else { "starting" },
        ready,
        ready,
        pan_of(&position),
        tilt_of(&position),
        night_vision,
        host = host,
        rtsp = rtsp,
        api_scheme = if inner.api_tls { "https" } else { "http" },
        api_port = inner.api_port,
        api_tls = inner.api_tls,
    );
    if let Some(temperature) = temperature {
        payload.push_str(&format!(r#","temperature_c":{temperature}"#));
    }
    payload.push('}');
    json_response(200, "OK", &payload)
}

/// The JSON body of a response produced by one of the shared handlers.
fn body_of(response: &[u8]) -> String {
    let text = String::from_utf8_lossy(response).to_string();
    match text.find("\r\n\r\n") {
        Some(index) => text[index + 4..].trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Pull one integer field out of a small JSON body without a JSON library: the
/// bodies read here are built by this file and have a fixed shape.
fn integer_field(body: &str, field: &str) -> i64 {
    let needle = format!("\"{field}\":");
    body.find(&needle)
        .and_then(|start| {
            let rest = &body[start + needle.len()..];
            let end = rest.find([',', '}']).unwrap_or(rest.len());
            rest[..end].trim().parse::<i64>().ok()
        })
        .unwrap_or(0)
}

fn pan_of(body: &str) -> i64 {
    integer_field(body, "pan")
}

fn tilt_of(body: &str) -> i64 {
    integer_field(body, "tilt")
}

/// Memory in kilobytes, in the units `/proc/meminfo` reports them.
fn memory_kb() -> (u64, u64, u64, u64) {
    let mut total = 0;
    let mut free = 0;
    let mut available = 0;
    let mut cached = 0;
    if let Ok(contents) = std::fs::read_to_string("/proc/meminfo") {
        for line in contents.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let Ok(kb) = value.trim().trim_end_matches(" kB").trim().parse::<u64>() else {
                continue;
            };
            match name {
                "MemTotal" => total = kb,
                "MemFree" => free = kb,
                "MemAvailable" => available = kb,
                "Cached" => cached = kb,
                _ => {}
            }
        }
    }
    (total, free, available, cached)
}

fn uptime_seconds() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| {
            text.split_whitespace()
                .next()
                .and_then(|value| value.parse::<f64>().ok())
        })
        .map(|seconds| seconds as u64)
        .unwrap_or(0)
}

/// SoC temperature, when the board exposes one.
fn temperature_celsius() -> Option<f32> {
    let text = std::fs::read_to_string("/sys/class/thermal/thermal_zone0/temp").ok()?;
    let milli = text.trim().parse::<f32>().ok()?;
    Some((milli / 1000.0 * 10.0).round() / 10.0)
}

pub(crate) fn health_response(inner: &ControlInner) -> Vec<u8> {
    let ready = inner.media.video_ready.load(Ordering::Acquire);
    let (status, code, reason) = if ready {
        ("ok", 200, "OK")
    } else {
        ("not_ready", 503, "Service Unavailable")
    };
    json_response(
        code,
        reason,
        &format!(r#"{{"status":"{status}","ready":{ready}}}"#),
    )
}

pub(crate) fn talkback_status_response(inner: &ControlInner) -> Vec<u8> {
    let ready = inner.media.current().ok().flatten().is_some();
    let talking = ready && inner.active.load(Ordering::Acquire);
    let volume = inner.volume.load(Ordering::Acquire);
    json_response(
        200,
        "OK",
        &format!(r#"{{"status":"ok","talking":{talking},"ready":{ready},"volume":{volume}}}"#),
    )
}
