#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpHeadError {
    InvalidRequestLine,
    InvalidContentLength,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedHttpHead<'a> {
    pub method: &'a str,
    pub raw_target: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub content_length: usize,
    pub wants_close: bool,
    pub headers_end: usize,
}

/// Finds the byte index immediately following the `\r\n\r\n` HTTP header terminator.
pub fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

/// Splits a raw request target (`/fn/config?tag=v11`) into `(path, query)`.
pub fn split_target(raw_path: &str) -> (&str, &str) {
    raw_path.split_once('?').unwrap_or((raw_path, ""))
}

/// Parses an HTTP/1.x request line from `raw` header bytes, returning `(method, target)`.
pub fn parse_request_line(raw: &[u8]) -> Option<(&str, &str)> {
    let text = core::str::from_utf8(raw).ok()?;
    let line = text.lines().next()?.trim_end_matches('\r');
    let mut parts = line.split_ascii_whitespace();
    let method = parts.next()?;
    let path = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() || method.is_empty() || path.is_empty() || !version.starts_with("HTTP/1.") {
        return None;
    }
    Some((method, path))
}

/// Returns `true` if `headers` requests connection closure (`Connection: close` or `HTTP/1.0` without `keep-alive`).
pub fn request_wants_close(headers: &[u8]) -> bool {
    let Ok(text) = core::str::from_utf8(headers) else {
        return true;
    };
    let mut lines = text.lines();
    let is_http_10 = lines
        .next()
        .is_some_and(|line| line.trim_end_matches('\r').ends_with("HTTP/1.0"));

    let mut saw_keep_alive = false;
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("connection") {
                for tok in value.split(',') {
                    let val = tok.trim();
                    if val.eq_ignore_ascii_case("close") {
                        return true;
                    }
                    if val.eq_ignore_ascii_case("keep-alive") {
                        saw_keep_alive = true;
                    }
                }
            }
        }
    }
    is_http_10 && !saw_keep_alive
}

/// Parses `Content-Length` strictly from header lines, rejecting non-digits, overflow, and conflicting duplicates.
pub fn parse_content_length(headers: &[u8]) -> Result<usize, ()> {
    let text = core::str::from_utf8(headers).map_err(|_| ())?;
    let mut seen: Option<usize> = None;

    for line in text.lines().skip(1) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let raw_val = value.trim();
                if raw_val.is_empty() || !raw_val.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(());
                }
                let parsed = raw_val.parse::<usize>().map_err(|_| ())?;
                if let Some(prev) = seen {
                    if prev != parsed {
                        return Err(());
                    }
                } else {
                    seen = Some(parsed);
                }
            }
        }
    }
    Ok(seen.unwrap_or(0))
}

/// Looks up an HTTP header value case-insensitively inside `headers`.
pub fn parse_header_value<'a>(headers: &'a [u8], target_name: &str) -> Option<&'a str> {
    let text = core::str::from_utf8(headers).ok()?;
    for line in text.lines().skip(1) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case(target_name) {
                return Some(value.trim());
            }
        }
    }
    None
}

/// Parses query parameters `a=` and `b=` used by `hello-wasm`, falling back to `(19, 23)`.
pub fn parse_wasm_args(raw_path: &str) -> (i32, i32) {
    let mut a = 19i32;
    let mut b = 23i32;
    let (_, query) = split_target(raw_path);
    if !query.is_empty() {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "a" => {
                        if let Ok(parsed) = v.parse::<i32>() {
                            a = parsed;
                        }
                    }
                    "b" => {
                        if let Ok(parsed) = v.parse::<i32>() {
                            b = parsed;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (a, b)
}

/// Incrementally parses complete HTTP/1.x headers from `buf`.
pub fn parse_http_head(buf: &[u8]) -> Result<Option<ParsedHttpHead<'_>>, HttpHeadError> {
    let Some(headers_end) = find_headers_end(buf) else {
        return Ok(None);
    };
    let header_slice = &buf[..headers_end];
    let (method, raw_target) =
        parse_request_line(header_slice).ok_or(HttpHeadError::InvalidRequestLine)?;
    let (path, query) = split_target(raw_target);
    let content_length =
        parse_content_length(header_slice).map_err(|()| HttpHeadError::InvalidContentLength)?;
    let wants_close = request_wants_close(header_slice);
    Ok(Some(ParsedHttpHead {
        method,
        raw_target,
        path,
        query,
        content_length,
        wants_close,
        headers_end,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_keepalive_requests() {
        let req = b"POST /fn/hash?tag=v1 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 17\r\n\r\nhello ember cloud";
        let head = parse_http_head(req).unwrap().unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/fn/hash");
        assert_eq!(head.query, "tag=v1");
        assert_eq!(head.content_length, 17);
        assert!(!head.wants_close);
        assert_eq!(&req[head.headers_end..], b"hello ember cloud");
        assert_eq!(parse_header_value(&req[..head.headers_end], "host"), Some("127.0.0.1"));
    }

    #[test]
    fn handles_partial_and_http10_headers() {
        assert_eq!(parse_http_head(b"GET / HTTP/1.1\r\nHost: a\r\n"), Ok(None));

        let http10_close = b"GET /health HTTP/1.0\r\nHost: x\r\n\r\n";
        let head10 = parse_http_head(http10_close).unwrap().unwrap();
        assert!(head10.wants_close);

        let http10_keep = b"GET /health HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n";
        let head10k = parse_http_head(http10_keep).unwrap().unwrap();
        assert!(!head10k.wants_close);
    }

    #[test]
    fn rejects_malformed_requests_and_smuggling_headers() {
        assert_eq!(
            parse_http_head(b"GET / HTTP/1.1 extra\r\n\r\n"),
            Err(HttpHeadError::InvalidRequestLine)
        );
        assert_eq!(
            parse_http_head(b"GET / HTTP/2.0\r\n\r\n"),
            Err(HttpHeadError::InvalidRequestLine)
        );
        assert_eq!(
            parse_http_head(b"POST / HTTP/1.1\r\nContent-Length: +5\r\n\r\n"),
            Err(HttpHeadError::InvalidContentLength)
        );
        assert_eq!(
            parse_http_head(b"POST / HTTP/1.1\r\nContent-Length: 99999999999999999999999999\r\n\r\n"),
            Err(HttpHeadError::InvalidContentLength)
        );
        assert_eq!(
            parse_http_head(b"POST / HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 7\r\n\r\n"),
            Err(HttpHeadError::InvalidContentLength)
        );
        assert!(request_wants_close(b"\xff\xfe\r\n\r\n"));
        assert!(parse_request_line(b"\xff\xfe\r\n\r\n").is_none());
    }

    #[test]
    fn parses_wasm_query_args_safely() {
        assert_eq!(parse_wasm_args("/wasm"), (19, 23));
        assert_eq!(parse_wasm_args("/wasm?a=-5&b=100"), (-5, 100));
        assert_eq!(parse_wasm_args("/wasm?a=999999999999999&b=abc"), (19, 23));
    }
}
