//! Reading one HTTP request off a control connection and deciding whether it may
//! proceed.

use super::*;

pub(super) struct HttpRequest {
    pub(super) method: String,
    /// Request path without the query string, used for routing.
    pub(super) path: String,
    /// Exact request target, used for Digest URI binding.
    pub(super) uri: String,
    pub(super) authorization: Option<String>,
    /// `Origin` and `Host`, which tell a browser's cross-site request apart.
    pub(super) origin: Option<String>,
    pub(super) host: Option<String>,
    pub(super) body: Vec<u8>,
}

pub(super) async fn read_request(stream: &mut ControlStream) -> io::Result<HttpRequest> {
    let mut data = Vec::new();
    let header_end = loop {
        if let Some(index) = find_bytes(&data, b"\r\n\r\n") {
            break index;
        }
        if data.len() >= MAX_HEADER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP headers exceed the configured limit",
            ));
        }
        let mut chunk = [0_u8; 4 * 1024];
        let count = stream.read(&mut chunk).await?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "HTTP request ended before its headers",
            ));
        }
        data.extend_from_slice(&chunk[..count]);
    };

    let header_len = header_end + 4;
    let header = std::str::from_utf8(&data[..header_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HTTP headers are not UTF-8"))?;
    let mut lines = header.split("\r\n");
    let request_line = lines.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "HTTP request line is missing")
    })?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "HTTP method is missing"))?;
    let target = request_parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "HTTP target is missing"))?;
    let version = request_parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "HTTP version is missing"))?;
    if version != "HTTP/1.1" || request_parts.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "only HTTP/1.1 request syntax is supported",
        ));
    }
    if !target.starts_with('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control request target must be an absolute path",
        ));
    }

    let mut content_length = None;
    let mut authorization = None;
    let mut origin = None;
    let mut host = None;
    let mut expect_continue = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header is missing its colon",
            ));
        };
        if name.eq_ignore_ascii_case("content-length") {
            let length = value.trim().parse::<usize>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP Content-Length")
            })?;
            if content_length
                .replace(length)
                .is_some_and(|old| old != length)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting HTTP Content-Length headers",
                ));
            }
        } else if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim().to_string());
        } else if name.eq_ignore_ascii_case("origin") {
            origin = Some(value.trim().to_string());
        } else if name.eq_ignore_ascii_case("host") {
            host = Some(value.trim().to_string());
        } else if name.eq_ignore_ascii_case("expect") {
            expect_continue = value.trim().eq_ignore_ascii_case("100-continue");
        } else if name.eq_ignore_ascii_case("transfer-encoding") && !value.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "chunked HTTP requests are not supported",
            ));
        }
    }

    let content_length = content_length.unwrap_or(0);
    if content_length > MAX_BODY_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP request body exceeds the configured limit",
        ));
    }
    let mut body = data[header_len..].to_vec();
    if body.len() > content_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP pipelining is not supported",
        ));
    }
    let body_len = body.len();
    // A client holding its body back for the interim answer would otherwise wait
    // out its own timeout on every request (curl's default is a second), or give
    // up. This changes nothing about what is accepted: the body was always read
    // before authorization, within the limit above, and still is.
    if expect_continue && body_len < content_length {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
    }
    body.resize(content_length, 0);
    stream.read_exact(&mut body[body_len..]).await?;

    Ok(HttpRequest {
        method: method.to_string(),
        path: target.split('?').next().unwrap_or(target).to_string(),
        uri: target.to_string(),
        authorization,
        origin,
        host,
        body,
    })
}

fn find_bytes(data: &[u8], needle: &[u8]) -> Option<usize> {
    data.windows(needle.len())
        .position(|window| window == needle)
}

pub(super) async fn authorize_request(
    inner: &ControlInner,
    request: &HttpRequest,
    peer: SocketAddr,
) -> Result<(), Vec<u8>> {
    // SOAP authenticates its WS-Security UsernameToken, not HTTP Digest.
    if request.method == "POST" && onvif_path(&request.path) && inner.onvif.is_some() {
        return Ok(());
    }
    let Some(auth) = inner.auth.as_ref() else {
        return Ok(());
    };
    if request.method == "GET" && request.path == "/healthz" {
        return Ok(());
    }
    if inner.lockout.is_locked(peer.ip()).await {
        return Err(error_response(403, "authentication temporarily locked"));
    }
    if is_cross_site(request) {
        return Err(error_response(403, "cross-site requests are refused"));
    }

    let authorization = request.authorization.as_deref().unwrap_or("");
    let outcome = auth.authorize(
        &request.method,
        &request.uri,
        authorization,
        SystemTime::now(),
    );
    if outcome == Outcome::Authorized {
        inner.lockout.record_success(peer.ip()).await;
        Ok(())
    } else {
        if outcome == Outcome::Denied && !authorization.is_empty() {
            inner.lockout.record_failure(peer.ip()).await;
        }
        Err(unauthorized_response(auth, outcome == Outcome::Stale))
    }
}

/// Whether this is a browser request made by another site's page.
///
/// A browser that has once authenticated to the camera re-sends its Digest
/// credentials on any later request to it, including a form another page submits,
/// so authentication alone does not show that the owner meant to `POST /reboot`.
/// Browsers name the page's origin on every cross-site POST; API clients such as
/// curl and Home Assistant send no `Origin` at all, so they are unaffected. A same
/// origin request names this host and is allowed.
fn is_cross_site(request: &HttpRequest) -> bool {
    let Some(origin) = request.origin.as_deref() else {
        return false;
    };
    if request.method == "GET" {
        return false;
    }
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    match (authority, request.host.as_deref()) {
        (Some(authority), Some(host)) => !authority.eq_ignore_ascii_case(host),
        _ => true,
    }
}

fn unauthorized_response(auth: &DigestAuth, stale: bool) -> Vec<u8> {
    let challenges = auth.challenges(SystemTime::now());
    let stale = if stale { ", stale=true" } else { "" };
    let body = b"authentication required";
    format!(
        "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {}{}\r\nWWW-Authenticate: {}{}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        challenges[0],
        stale,
        challenges[1],
        stale,
        body.len()
    )
    .into_bytes()
    .into_iter()
    .chain(body.iter().copied())
    .collect()
}
