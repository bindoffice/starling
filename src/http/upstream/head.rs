use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamBodyKind {
    None,
    ContentLength(u64),
    Chunked,
    UntilEof,
}

#[derive(Debug)]
pub struct UpstreamResponseHead {
    pub status: u16,
    pub version: String,
    pub headers: Vec<Header>,
    pub early_hints: Vec<Vec<Header>>,
    pub body_kind: UpstreamBodyKind,
    pub header_time: Duration,
}

pub async fn read_upstream_response_head<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
    max_header_bytes: usize,
) -> io::Result<UpstreamResponseHead> {
    let mut line = String::new();
    read_upstream_response_head_with_scratch(reader, max_header_bytes, &mut line).await
}

pub async fn read_upstream_response_head_with_scratch<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
    max_header_bytes: usize,
    line: &mut String,
) -> io::Result<UpstreamResponseHead> {
    let started = Instant::now();
    // Fast path: parse the complete CRLF-framed upstream response head directly
    // from the BufReader slice in one fill_buf + one consume.
    let fast_parsed = {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream closed connection without a response",
            ));
        }
        try_parse_upstream_head_slice(available, max_header_bytes, started)
    };
    if let Some((consumed, result)) = fast_parsed {
        reader.consume(consumed);
        return result;
    }

    let mut early_hints = Vec::new();
    loop {
        line.clear();
        if reader.read_line(line).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream closed connection without a response",
            ));
        }
        let mut header_bytes = line.len();
        if header_bytes > max_header_bytes {
            return Err(invalid_data("upstream response header too large"));
        }
        let mut parts = line.trim_end_matches(['\r', '\n']).splitn(3, ' ');
        let version = parts
            .next()
            .filter(|value| value.starts_with("HTTP/1."))
            .ok_or_else(|| invalid_data("invalid upstream status line"))?
            .to_string();
        let status = parts
            .next()
            .and_then(|value| value.parse::<u16>().ok())
            .ok_or_else(|| invalid_data("invalid upstream status line"))?;
        let mut headers = Vec::with_capacity(12);
        loop {
            line.clear();
            if reader.read_line(line).await? == 0 {
                return Err(invalid_data("upstream closed response headers"));
            }
            header_bytes = header_bytes.saturating_add(line.len());
            if header_bytes > max_header_bytes {
                return Err(invalid_data("upstream response header too large"));
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            let Some((name, value)) = trimmed.split_once(':') else {
                return Err(invalid_data("invalid upstream header"));
            };
            headers.push(Header {
                name: name.into(),
                value: value.trim().to_string(),
            });
        }
        if (100..200).contains(&status) && status != 101 {
            if status == 103 {
                early_hints.push(headers);
            }
            continue;
        }
        let body_kind = upstream_body_kind(status, &headers);
        return Ok(UpstreamResponseHead {
            status,
            version,
            headers,
            early_hints,
            body_kind,
            header_time: started.elapsed(),
        });
    }
}

fn find_crlf_crlf(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 4 {
        return None;
    }
    let mut i = 0;
    let end = bytes.len() - 3;
    while i < end {
        if bytes[i] == b'\r'
            && bytes[i + 1] == b'\n'
            && bytes[i + 2] == b'\r'
            && bytes[i + 3] == b'\n'
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn try_parse_upstream_head_slice(
    available: &[u8],
    max_header_bytes: usize,
    started: Instant,
) -> Option<(usize, io::Result<UpstreamResponseHead>)> {
    let end = find_crlf_crlf(available)?;
    let head_len = end + 4;
    if head_len > max_header_bytes {
        return None;
    }
    let text = std::str::from_utf8(&available[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    if status_line.as_bytes().contains(&b'\n') {
        return None;
    }
    let mut parts = status_line.splitn(3, ' ');
    let version_str = parts.next().filter(|value| value.starts_with("HTTP/1."))?;
    let status = parts.next().and_then(|value| value.parse::<u16>().ok())?;
    if (100..200).contains(&status) && status != 101 {
        return None;
    }
    let mut headers = Vec::with_capacity(12);
    for line in lines {
        if line.as_bytes().contains(&b'\n') {
            return None;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Some((head_len, Err(invalid_data("invalid upstream header"))));
        };
        headers.push(Header {
            name: name.into(),
            value: value.trim().to_string(),
        });
    }
    let body_kind = upstream_body_kind(status, &headers);
    Some((
        head_len,
        Ok(UpstreamResponseHead {
            status,
            version: version_str.to_string(),
            headers,
            early_hints: Vec::new(),
            body_kind,
            header_time: started.elapsed(),
        }),
    ))
}

pub fn upstream_body_kind(status: u16, headers: &[Header]) -> UpstreamBodyKind {
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return UpstreamBodyKind::None;
    }
    let chunked = headers.iter().any(|header| {
        header.name.eq_ignore_ascii_case("transfer-encoding")
            && header
                .value
                .split(',')
                .next_back()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("chunked"))
    });
    if chunked {
        return UpstreamBodyKind::Chunked;
    }
    headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("content-length"))
        .and_then(|header| header.value.parse::<u64>().ok())
        .map(UpstreamBodyKind::ContentLength)
        .unwrap_or(UpstreamBodyKind::UntilEof)
}
