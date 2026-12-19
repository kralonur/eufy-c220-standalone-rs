//! Decoding the client's RTP/PCMA backchannel into the speaker's PCM.

use super::*;

/// Decode one RTP/PCMA packet to the 16 kHz PCM16 format expected by AO.
pub(super) fn decode_pcma_rtp(packet: &[u8]) -> io::Result<Vec<u8>> {
    if packet.len() < RTP_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP talkback RTP packet is shorter than its header",
        ));
    }
    if packet.len() > MAX_TALKBACK_RTP_PACKET_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP talkback RTP packet exceeds the configured limit",
        ));
    }
    if packet[0] >> 6 != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP talkback RTP version is not 2",
        ));
    }
    if packet[1] & 0x7f != RTP_AUDIO_PAYLOAD_TYPE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP talkback RTP payload is not PCMA",
        ));
    }

    let csrc_len = usize::from(packet[0] & 0x0f)
        .checked_mul(4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid RTP CSRC count"))?;
    let mut payload_start = RTP_HEADER_LEN
        .checked_add(csrc_len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid RTP header length"))?;
    if payload_start > packet.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP talkback RTP CSRC list is truncated",
        ));
    }

    if packet[0] & 0x10 != 0 {
        if payload_start + 4 > packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RTSP talkback RTP extension header is truncated",
            ));
        }
        let extension_words = usize::from(u16::from_be_bytes([
            packet[payload_start + 2],
            packet[payload_start + 3],
        ]));
        let extension_len = 4_usize
            .checked_add(extension_words.checked_mul(4).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid RTP extension length")
            })?)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid RTP extension length")
            })?;
        payload_start = payload_start.checked_add(extension_len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid RTP header length")
        })?;
        if payload_start > packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RTSP talkback RTP extension is truncated",
            ));
        }
    }

    let mut payload_end = packet.len();
    if packet[0] & 0x20 != 0 {
        let padding_len = usize::from(*packet.last().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "RTSP talkback RTP padding is empty",
            )
        })?);
        if padding_len == 0 || padding_len > payload_end.saturating_sub(payload_start) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RTSP talkback RTP padding is invalid",
            ));
        }
        payload_end -= padding_len;
    }

    let pcma = &packet[payload_start..payload_end];
    if pcma.is_empty() || pcma.len() > MAX_TALKBACK_PCMA_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP talkback PCMA payload has an invalid length",
        ));
    }

    let mut pcm = Vec::with_capacity(pcma.len().saturating_mul(4));
    for &sample in pcma {
        let sample = alaw_to_pcm(sample).to_le_bytes();
        // The native AO path is configured for 16 kHz input. Duplicate each
        // decoded 8 kHz sample rather than silently playing back at half speed.
        pcm.extend_from_slice(&sample);
        pcm.extend_from_slice(&sample);
    }
    Ok(pcm)
}

/// Decode one ITU-T G.711 A-law byte to signed linear PCM16.
pub fn alaw_to_pcm(sample: u8) -> i16 {
    let sample = sample ^ 0x55;
    let sign = sample & 0x80 != 0;
    let exponent = (sample >> 4) & 0x07;
    let mantissa = sample & 0x0f;
    let magnitude = if exponent == 0 {
        (i32::from(mantissa) << 4) + 8
    } else {
        ((i32::from(mantissa) << 4) + 0x108) << (exponent - 1)
    };
    if sign {
        magnitude as i16
    } else {
        -(magnitude as i16)
    }
}
