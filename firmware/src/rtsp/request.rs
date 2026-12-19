//! Reading, routing and answering RTSP requests: everything that inspects a request
//! or builds a response without touching the media path.

use super::*;

#[derive(Debug)]
pub(super) enum InboundMessage {
    Request(InboundRequest),
    Interleaved(InterleavedFrame),
}

#[derive(Debug)]
pub(super) struct InboundRequest {
    pub(super) raw: Bytes,
    pub(super) parsed: Request<Vec<u8>>,
}

/// Recover the raw Authorization header before rtsp-types discards headers.
pub(super) fn authorization_header(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("authorization")
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Return the exact RTSP method token used in the Digest calculation.
pub(super) fn method_name(method: &Method) -> String {
    match method {
        Method::Describe => "DESCRIBE".to_string(),
        Method::GetParameter => "GET_PARAMETER".to_string(),
        Method::Options => "OPTIONS".to_string(),
        Method::Pause => "PAUSE".to_string(),
        Method::Play => "PLAY".to_string(),
        Method::PlayNotify => "PLAY_NOTIFY".to_string(),
        Method::Redirect => "REDIRECT".to_string(),
        Method::Setup => "SETUP".to_string(),
        Method::SetParameter => "SET_PARAMETER".to_string(),
        Method::Announce => "ANNOUNCE".to_string(),
        Method::Record => "RECORD".to_string(),
        Method::Teardown => "TEARDOWN".to_string(),
        Method::Extension(name) => name.clone(),
    }
}

pub(super) async fn read_session_request(
    reader: &mut ReadHalf<Session>,
    buffer: &mut BytesMut,
    playing: bool,
) -> io::Result<Option<InboundMessage>> {
    if playing {
        return read_request(reader, buffer).await;
    }
    tokio::time::timeout(SETUP_DEADLINE, read_request(reader, buffer))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RTSP setup request timed out"))?
}

pub(super) async fn read_request(
    reader: &mut ReadHalf<Session>,
    buffer: &mut BytesMut,
) -> io::Result<Option<InboundMessage>> {
    loop {
        if buffer.first() == Some(&b'$') {
            match InterleavedFrame::parse(buffer) {
                Ok(Some((frame, consumed))) => {
                    buffer.advance(consumed);
                    return Ok(Some(InboundMessage::Interleaved(frame)));
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        error.to_string(),
                    ));
                }
            }
        } else if !buffer.is_empty() {
            match Message::<Vec<u8>>::parse(buffer) {
                Ok((Message::Request(parsed), consumed)) => {
                    let raw = buffer.split_to(consumed).freeze();
                    return Ok(Some(InboundMessage::Request(InboundRequest {
                        raw,
                        parsed,
                    })));
                }
                Ok((_, _)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RTSP control stream contained a non-request message",
                    ));
                }
                Err(rtsp_types::ParseError::Incomplete(_)) => {}
                Err(rtsp_types::ParseError::Error) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed RTSP request",
                    ));
                }
            }
        }

        if buffer.len() >= MAX_REQUEST_BUFFER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RTSP request exceeds configured limit",
            ));
        }
        let mut chunk = [0_u8; 4 * 1024];
        let capacity = chunk.len().min(MAX_REQUEST_BUFFER - buffer.len());
        let count = reader.read(&mut chunk[..capacity]).await?;
        if count == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "RTSP request truncated",
            ));
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
}

pub(super) fn normalize_path(path: &str) -> io::Result<String> {
    let path = path.trim_end_matches('/');
    if path.is_empty() || !path.starts_with('/') || path.contains(' ') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RTSP path must be an absolute resource path",
        ));
    }
    Ok(path.to_string())
}

pub(super) fn uri_path(uri: &str) -> &str {
    let path = if let Some(authority) = uri.split_once("://").map(|(_, rest)| rest) {
        authority
            .find('/')
            .map(|position| &authority[position..])
            .unwrap_or("/")
    } else {
        uri
    };
    path.split('?').next().unwrap_or(path)
}

pub(super) fn request_path(request: &Request<Vec<u8>>) -> Option<&str> {
    request.request_uri().map(|uri| uri_path(uri.as_str()))
}

pub(super) fn setup_track(
    request: &Request<Vec<u8>>,
    path: &str,
    audio_enabled: bool,
    talkback_enabled: bool,
) -> Option<MediaTrack> {
    let value = request_path(request)?;
    if value == format!("{path}/trackID=0") {
        Some(MediaTrack::Video)
    } else if audio_enabled && value == format!("{path}/trackID=1") {
        Some(MediaTrack::Audio)
    } else if talkback_enabled && value == format!("{path}/backchannel") {
        Some(MediaTrack::Backchannel)
    } else {
        None
    }
}

pub(super) fn request_path_allowed(
    request: &Request<Vec<u8>>,
    method: &Method,
    path: &str,
    audio_enabled: bool,
    talkback_enabled: bool,
) -> bool {
    match method {
        Method::Describe => request_path(request) == Some(path),
        Method::Setup => setup_track(request, path, audio_enabled, talkback_enabled).is_some(),
        _ => true,
    }
}

pub(super) fn method_supported(method: &Method) -> bool {
    matches!(
        method,
        Method::Options
            | Method::Describe
            | Method::Setup
            | Method::Play
            | Method::Pause
            | Method::GetParameter
            | Method::SetParameter
            | Method::Teardown
    )
}

pub(super) fn session_matches(session: &ServerSession, request: &Request<Vec<u8>>) -> bool {
    let Some(expected) = session.session_id() else {
        return false;
    };
    request
        .header(&headers::SESSION)
        .map(|value| value.as_str().split(';').next().unwrap_or_default().trim())
        == Some(expected)
}

pub(super) fn session_required(method: &Method, session: &ServerSession) -> bool {
    match method {
        Method::Play | Method::Pause => true,
        Method::Setup | Method::GetParameter | Method::SetParameter | Method::Teardown => {
            session.session_id().is_some()
        }
        _ => false,
    }
}

pub(super) fn parse_setup_transport(request: &Request<Vec<u8>>) -> Result<(u8, String), ()> {
    let value = request.header(&headers::TRANSPORT).ok_or(())?.as_str();
    let transport = Transport::parse(value).map_err(|_| ())?;
    let spec = transport.first().ok_or(())?;
    if spec.lower_transport != Some(LowerTransport::Tcp) {
        return Err(());
    }
    let (rtp_channel, rtcp_channel) = spec.interleaved.ok_or(())?;
    if rtp_channel.checked_add(1) != Some(rtcp_channel) {
        return Err(());
    }

    Ok((
        rtp_channel,
        format!("RTP/AVP/TCP;unicast;interleaved={rtp_channel}-{rtcp_channel}"),
    ))
}

pub(super) fn runtime_io_error(error: rtsp_runtime::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

pub(super) fn serialize_message(message: &Message<Vec<u8>>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    message
        .write(&mut bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    Ok(bytes)
}

pub(super) fn customize_response(
    bytes: Vec<u8>,
    method: &Method,
    request: &Request<Vec<u8>>,
    sdp: Option<&str>,
    setup_transport: Option<&str>,
) -> io::Result<Vec<u8>> {
    let (message, consumed) = Message::<Vec<u8>>::parse(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("RTSP session returned an invalid response: {error}"),
        )
    })?;
    if consumed != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP session returned trailing response bytes",
        ));
    }
    let Message::Response(mut response) = message else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTSP session did not return a response",
        ));
    };

    response.insert_header(headers::SERVER, RTSP_SERVER_NAME);
    if response.status() == StatusCode::Ok {
        response.set_reason_phrase("OK");
    }
    match method {
        Method::Options => {
            response.insert_header(headers::PUBLIC, SUPPORTED_METHODS);
        }
        Method::Describe => {
            let sdp = sdp.ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "DESCRIBE response has no SDP")
            })?;
            let uri = request.request_uri().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "DESCRIBE request has no URI")
            })?;
            response.insert_header(headers::CONTENT_BASE, content_base(uri));
            response.insert_header(headers::CONTENT_TYPE, "application/sdp");
            response = response.replace_body(sdp.as_bytes().to_vec());
        }
        Method::Setup => {
            let transport = setup_transport.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SETUP response has no transport",
                )
            })?;
            response.insert_header(headers::TRANSPORT, transport);
        }
        _ => {}
    }

    serialize_message(&Message::from(response))
}

pub(super) async fn send_error(
    writer: &Arc<Mutex<WriteHalf<Session>>>,
    request: &Request<Vec<u8>>,
    status: StatusCode,
) -> io::Result<()> {
    let cseq = request
        .header(&headers::CSEQ)
        .map(|value| value.as_str())
        .unwrap_or("0");
    let response = Response::builder(Version::V1_0, status)
        .header(headers::CSEQ, cseq)
        .header(headers::SERVER, RTSP_SERVER_NAME)
        .build(Vec::<u8>::new());
    let bytes = serialize_message(&Message::from(response))?;
    write_to_client(writer, &bytes).await
}

pub(super) async fn send_unauthorized(
    writer: &Arc<Mutex<WriteHalf<Session>>>,
    request: &Request<Vec<u8>>,
    auth: &DigestAuth,
    stale: bool,
) -> io::Result<()> {
    let cseq = request
        .header(&headers::CSEQ)
        .map(|value| value.as_str())
        .unwrap_or("0");
    let challenge = auth.challenge(SystemTime::now(), Algorithm::Md5);
    let challenge = if stale {
        format!("{challenge}, stale=true")
    } else {
        challenge
    };
    let response = Response::builder(Version::V1_0, StatusCode::Unauthorized)
        .header(headers::CSEQ, cseq)
        .header(headers::SERVER, RTSP_SERVER_NAME)
        .header(headers::WWW_AUTHENTICATE, challenge)
        .build(Vec::<u8>::new());
    let bytes = serialize_message(&Message::from(response))?;
    write_to_client(writer, &bytes).await
}
