//! The session description clients receive for DESCRIBE.

use super::*;

pub(super) fn content_base(uri: &rtsp_types::Url) -> String {
    if uri.as_str().ends_with('/') {
        uri.as_str().to_string()
    } else {
        format!("{}/", uri.as_str())
    }
}

pub(super) fn build_sdp_from_inner(inner: &RtspServerInner) -> Option<String> {
    let codec = inner.codec.read().ok()?.clone();
    build_sdp(
        &codec,
        inner.video_width,
        inner.video_height,
        inner.audio_enabled,
        inner.talkback.current().ok().flatten().is_some(),
    )
}

pub(super) fn build_sdp(
    codec: &CodecState,
    width: u32,
    height: u32,
    audio_enabled: bool,
    talkback_enabled: bool,
) -> Option<String> {
    if !codec.has_parameters() {
        return None;
    }

    let mut sdp = format!(
        concat!(
            "v=0\r\n",
            "o=- 0 0 IN IP4 0.0.0.0\r\n",
            "s=C220 Camera\r\n",
            "t=0 0\r\n",
            "a=control:*\r\n",
            "m=video 0 RTP/AVP {}\r\n",
            "a=rtpmap:{} {}/90000\r\n",
            "a=framesize:{} {}-{}\r\n",
        ),
        RTP_VIDEO_PAYLOAD_TYPE,
        RTP_VIDEO_PAYLOAD_TYPE,
        codec.codec.sdp_name(),
        RTP_VIDEO_PAYLOAD_TYPE,
        width,
        height,
    );

    match codec.codec {
        VideoCodec::H264 => {
            let sps = codec.sps.as_ref()?;
            let pps = codec.pps.as_ref()?;
            let profile_level_id = sps
                .get(1..4)
                .map(hex_lower)
                .unwrap_or_else(|| DEFAULT_H264_PROFILE_LEVEL_ID.to_string());
            sdp.push_str(&format!(
                "a=fmtp:{RTP_VIDEO_PAYLOAD_TYPE} packetization-mode=1;profile-level-id={profile_level_id};sprop-parameter-sets={},{}\r\n",
                BASE64.encode(sps),
                BASE64.encode(pps),
            ));
        }
        VideoCodec::H265 => {
            let vps = codec.vps.as_ref()?;
            let sps = codec.sps.as_ref()?;
            let pps = codec.pps.as_ref()?;
            sdp.push_str(&format!(
                "a=fmtp:{RTP_VIDEO_PAYLOAD_TYPE} sprop-vps={};sprop-sps={};sprop-pps={}\r\n",
                BASE64.encode(vps),
                BASE64.encode(sps),
                BASE64.encode(pps),
            ));
        }
    }
    // No direction attribute on the tracks the camera sends. RFC 4566 would accept
    // `a=sendonly` here, but the RTSP clients in practice read `sendonly` as "this
    // media is a backchannel I send on" and skip it: gortsplib decides with
    // `isBackChannel()` by looking for exactly that attribute, and go2rtc's client
    // behaves the same way. Marking forward tracks sendonly therefore made MediaMTX
    // pull only the backchannel, and go2rtc negotiate audio with no video at all.
    // Omitting the attribute means sendrecv, which every client treats as readable.
    sdp.push_str("a=control:trackID=0\r\n");
    if audio_enabled {
        sdp.push_str(&format!(
            "m=audio 0 RTP/AVP {RTP_AUDIO_PAYLOAD_TYPE}\r\n\
             a=rtpmap:{RTP_AUDIO_PAYLOAD_TYPE} PCMA/{RTP_AUDIO_CLOCK_RATE}/1\r\n\
             a=ptime:20\r\n\
             a=control:trackID=1\r\n"
        ));
    }
    if talkback_enabled {
        // The talkback track is the one media that is marked `sendonly`, which is the
        // convention clients use to recognise a backchannel and leave it alone. This
        // is inverted from RFC 4566's server perspective, and it is what the field
        // expects: ONVIF cameras advertise their backchannel the same way.
        sdp.push_str(&format!(
            "m=audio 0 RTP/AVP {RTP_AUDIO_PAYLOAD_TYPE}\r\n\
             a=rtpmap:{RTP_AUDIO_PAYLOAD_TYPE} PCMA/{RTP_AUDIO_CLOCK_RATE}/1\r\n\
             a=ptime:20\r\n\
             a=control:backchannel\r\n\
             a=sendonly\r\n"
        ));
    }
    Some(sdp)
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
