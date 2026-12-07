use super::*;

#[derive(Debug, Clone, Copy)]
pub struct RequestHeadLimits {
    pub max_line_bytes: usize,
    pub max_total_bytes: usize,
}

impl Default for RequestHeadLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_HEADER_BYTES,
            max_total_bytes: MAX_HEADER_BYTES,
        }
    }
}

impl RequestHeadLimits {
    pub fn from_buffers(
        client_header_buffer_size: usize,
        large_buffer_count: usize,
        large_buffer_size: usize,
    ) -> Self {
        Self {
            max_line_bytes: large_buffer_size,
            max_total_bytes: large_buffer_count
                .saturating_mul(large_buffer_size)
                .saturating_add(client_header_buffer_size),
        }
    }
}

#[derive(Default)]
pub(crate) struct RequestHeadParseBuffers {
    line: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) enum InvalidRequestHeader {
    Raw,
    Underscore(usize),
}

impl RequestHead {
    pub(crate) fn apply_header_policy(
        &mut self,
        ignore_invalid_headers: bool,
        underscores_in_headers: bool,
    ) -> io::Result<()> {
        for invalid in &self.invalid_headers {
            match invalid {
                InvalidRequestHeader::Raw if !ignore_invalid_headers => {
                    return Err(invalid_data("invalid header"));
                }
                _ => {}
            }
        }

        if ignore_invalid_headers && !underscores_in_headers && !self.invalid_headers.is_empty() {
            let invalid_indices: HashSet<usize> = self
                .invalid_headers
                .iter()
                .filter_map(|invalid| match invalid {
                    InvalidRequestHeader::Underscore(index) => Some(*index),
                    InvalidRequestHeader::Raw => None,
                })
                .collect();
            self.headers = std::mem::take(&mut self.headers)
                .into_iter()
                .enumerate()
                .filter_map(|(index, header)| (!invalid_indices.contains(&index)).then_some(header))
                .collect();
        }
        self.invalid_headers.clear();
        Ok(())
    }
}

pub async fn read_request_head<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> io::Result<Option<RequestHead>> {
    let Some(mut head) =
        read_request_head_with_limits(reader, RequestHeadLimits::default()).await?
    else {
        return Ok(None);
    };
    head.apply_header_policy(false, false)?;
    Ok(Some(head))
}

pub async fn read_request_head_with_limits<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    limits: RequestHeadLimits,
) -> io::Result<Option<RequestHead>> {
    let mut buffers = RequestHeadParseBuffers::default();
    read_request_head_with_limits_and_buffers(reader, limits, &mut buffers).await
}

pub(crate) fn try_parse_buffered_request_head<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    limits: RequestHeadLimits,
) -> Option<io::Result<RequestHead>> {
    let available = reader.buffer();
    let (consumed, result) = try_parse_request_head_slice(available, limits)?;
    reader.consume(consumed);
    Some(result)
}

pub(crate) async fn read_request_head_with_limits_and_buffers<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    limits: RequestHeadLimits,
    buffers: &mut RequestHeadParseBuffers,
) -> io::Result<Option<RequestHead>> {
    // Fast path: most HTTP/1.1 requests arrive in one buffer with CRLF framing.
    // Parse directly from the BufReader slice with one fill_buf + one consume.
    let fast_parsed = {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(None);
        }
        try_parse_request_head_slice(available, limits)
    };
    if let Some((consumed, result)) = fast_parsed {
        reader.consume(consumed);
        return result.map(Some);
    }

    let line = &mut buffers.line;
    let request_line = loop {
        if !read_line_limited_into(reader, limits.max_line_bytes, "request line too long", line)
            .await?
        {
            return Ok(None);
        }
        let request_line = request_line_text(line)?;
        if request_line == "\r\n" || request_line == "\n" {
            continue;
        }
        break request_line;
    };
    let request_line_length = line.len();
    let request_line = request_line.trim_end_matches(['\r', '\n']);
    let (method, target, version) = parse_request_line(request_line)?;

    let mut headers = Vec::with_capacity(8);
    let mut invalid_headers = Vec::new();
    let mut total = request_line_length;
    loop {
        if !read_line_limited_into(
            reader,
            limits.max_line_bytes,
            "request header line too long",
            line,
        )
        .await?
        {
            return Err(invalid_data("client closed connection prematurely"));
        }
        total += line.len();
        if total > limits.max_total_bytes {
            return Err(invalid_data("request headers too large"));
        }
        let current_line = request_line_text(line)?;
        if current_line == "\r\n" || current_line == "\n" {
            break;
        }
        let current_line = current_line.trim_end_matches(['\r', '\n']);
        parse_request_header_line(current_line, &mut headers, &mut invalid_headers);
    }

    finalize_request_head(method, target, version, headers, invalid_headers, total).map(Some)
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

fn try_parse_request_head_slice(
    available: &[u8],
    limits: RequestHeadLimits,
) -> Option<(usize, io::Result<RequestHead>)> {
    if available.is_empty() || matches!(available[0], b'\r' | b'\n') {
        return None;
    }
    let end = find_crlf_crlf(available)?;
    let head_len = end + 4;
    if head_len > limits.max_total_bytes {
        return None;
    }
    let text = std::str::from_utf8(&available[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let first_line = lines.next()?;
    if first_line.len() + 2 > limits.max_line_bytes || first_line.as_bytes().contains(&b'\n') {
        return None;
    }
    let (method, target, version) = match parse_request_line(first_line) {
        Ok(parts) => parts,
        Err(err) => return Some((head_len, Err(err))),
    };
    let mut headers = Vec::with_capacity(8);
    let mut invalid_headers = Vec::new();
    for line in lines {
        if line.len() + 2 > limits.max_line_bytes || line.as_bytes().contains(&b'\n') {
            return None;
        }
        parse_request_header_line(line, &mut headers, &mut invalid_headers);
    }
    Some((
        head_len,
        finalize_request_head(method, target, version, headers, invalid_headers, head_len),
    ))
}

fn parse_request_line(request_line: &str) -> io::Result<(String, String, String)> {
    if request_line.is_ascii() {
        let bytes = request_line.as_bytes();
        let mut fields = [""; 3];
        let mut index = 0;
        for field in &mut fields {
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            let start = index;
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if start == index {
                return Err(invalid_data("invalid request line"));
            }
            *field = &request_line[start..index];
        }
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index != bytes.len() {
            return Err(invalid_data("invalid request line"));
        }
        return validate_request_line(fields[0], fields[1], fields[2]);
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| invalid_data("invalid request line"))?;
    let target = parts
        .next()
        .ok_or_else(|| invalid_data("invalid request line"))?;
    let version = parts
        .next()
        .ok_or_else(|| invalid_data("invalid request line"))?;
    if parts.next().is_some() {
        return Err(invalid_data("invalid request line"));
    }
    validate_request_line(method, target, version)
}

fn validate_request_line(
    method: &str,
    target: &str,
    version: &str,
) -> io::Result<(String, String, String)> {
    if version != "HTTP/1.0" && version != "HTTP/1.1" {
        return Err(invalid_data("unsupported HTTP version"));
    }
    let valid_target = if method == "CONNECT" {
        parse_connect_authority(target).is_some()
    } else if let Some(authority) = absolute_target_authority(target) {
        valid_host(authority)
    } else {
        target.starts_with('/')
    };
    if !method.bytes().all(is_token_byte)
        || !valid_target
        || target.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(invalid_data("invalid request line"));
    }
    Ok((method.to_string(), target.to_string(), version.to_string()))
}

fn parse_request_header_line(
    current_line: &str,
    headers: &mut Vec<Header>,
    invalid_headers: &mut Vec<InvalidRequestHeader>,
) {
    if current_line.starts_with([' ', '\t']) {
        invalid_headers.push(InvalidRequestHeader::Raw);
        return;
    }
    let Some((name, value)) = current_line.split_once(':') else {
        invalid_headers.push(InvalidRequestHeader::Raw);
        return;
    };
    if name.is_empty() || !name.bytes().all(is_token_byte) {
        invalid_headers.push(InvalidRequestHeader::Raw);
        return;
    }
    let index = headers.len();
    headers.push(Header {
        name: name.into(),
        value: value.trim().to_string(),
    });
    if name.as_bytes().contains(&b'_') {
        invalid_headers.push(InvalidRequestHeader::Underscore(index));
    }
}

fn finalize_request_head(
    method: String,
    target: String,
    version: String,
    headers: Vec<Header>,
    invalid_headers: Vec<InvalidRequestHeader>,
    total: usize,
) -> io::Result<RequestHead> {
    let mut content_length = None;
    let mut content_length_seen = false;
    let mut chunked = false;
    let mut transfer_encoding_seen = false;
    let mut unsupported_transfer_encoding = false;
    let mut connection_close = false;
    let mut connection_keep_alive = false;
    let mut expect_continue = false;
    let mut expect_seen = false;
    let mut unique_headers = 0_u16;
    let mut host_headers = 0_u32;
    let mut invalid_host = false;
    for header in &headers {
        if let Some(bit) = required_unique_header(&header.name) {
            if unique_headers & bit != 0 {
                return Err(invalid_data("duplicate request header"));
            }
            unique_headers |= bit;
        }
        if header.name.is_canonical("Content-Length") {
            if content_length_seen {
                return Err(invalid_data("duplicate Content-Length header"));
            }
            content_length_seen = true;
            let parsed = header
                .value
                .parse::<u64>()
                .map_err(|_| invalid_data("invalid Content-Length"))?;
            content_length = Some(parsed);
        } else if header.name.is_canonical("Transfer-Encoding") {
            if transfer_encoding_seen {
                return Err(invalid_data("duplicate Transfer-Encoding header"));
            }
            transfer_encoding_seen = true;
            if version == "HTTP/1.0" {
                return Err(invalid_data("Transfer-Encoding is not allowed in HTTP/1.0"));
            }
            if header.value.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else {
                unsupported_transfer_encoding = true;
            }
        } else if header.name.is_canonical("Connection") {
            for token in header.value.split(',').map(str::trim) {
                connection_close |= token.eq_ignore_ascii_case("close");
                connection_keep_alive |= token.eq_ignore_ascii_case("keep-alive");
            }
        } else if header.name.is_canonical("Expect") {
            if expect_seen {
                return Err(invalid_data("duplicate Expect header"));
            }
            expect_seen = true;
            if header.value.eq_ignore_ascii_case("100-continue") {
                expect_continue = true;
            }
        } else if header.name.is_canonical("Host") {
            host_headers = host_headers.saturating_add(1);
            invalid_host = !valid_host(&header.value);
        }
    }
    if transfer_encoding_seen && content_length.is_some() {
        return Err(invalid_data(
            "both Content-Length and Transfer-Encoding are present",
        ));
    }
    if unsupported_transfer_encoding {
        return Err(unsupported("unsupported transfer encoding"));
    }

    let keep_alive = if version == "HTTP/1.1" {
        !connection_close
    } else {
        connection_keep_alive
    };
    if version == "HTTP/1.1" && host_headers == 0 {
        return Err(invalid_data("missing Host header"));
    }
    if host_headers > 1 {
        return Err(invalid_data("duplicate Host header"));
    }

    Ok(RequestHead {
        method,
        target,
        version,
        headers,
        request_length: total as u64,
        invalid_headers,
        keep_alive,
        content_length,
        chunked,
        expect_continue,
        invalid_host,
    })
}

fn required_unique_header(name: &str) -> Option<u16> {
    Some(match name {
        "Host" => 1 << 0,
        "Expect" => 1 << 1,
        "If-Match" => 1 << 2,
        "If-Range" => 1 << 3,
        "If-None-Match" => 1 << 4,
        "Authorization" => 1 << 5,
        "Content-Range" => 1 << 6,
        "Content-Length" => 1 << 7,
        "Transfer-Encoding" => 1 << 8,
        "If-Modified-Since" => 1 << 9,
        "If-Unmodified-Since" => 1 << 10,
        _ => return None,
    })
}

pub(crate) fn parse_connect_authority(value: &str) -> Option<(&str, u16)> {
    if let Some(rest) = value.strip_prefix('[') {
        let close = rest.find(']')?;
        let literal = &rest[..close];
        if literal.is_empty()
            || !literal
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'))
        {
            return None;
        }
        let port = rest[close + 1..].strip_prefix(':')?;
        if !valid_port(port) {
            return None;
        }
        return Some((&value[..close + 2], port.parse().ok()?));
    }

    let (host, port) = value.rsplit_once(':')?;
    if host.is_empty() || host.contains(':') || !valid_host(host) || !valid_port(port) {
        return None;
    }
    Some((host, port.parse().ok()?))
}

async fn read_line_limited_into<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    limit: usize,
    too_long: &'static str,
    line: &mut Vec<u8>,
) -> io::Result<bool> {
    line.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(false);
            }
            return Ok(true);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(available.len(), |position| position + 1);
        if line.len().saturating_add(consumed) > limit {
            return Err(invalid_data(too_long));
        }
        line.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

fn request_line_text(line: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(line).map_err(|_| invalid_data("request header is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn buffered_request_head_fast_path_parses_complete_and_defers_partial() {
        let mut reader = BufReader::new(
            &b"GET /one HTTP/1.1\r\nHost: example.com\r\n\r\nGET /two HTTP/1.1\r\nHost: example.com\r\n\r\n"[..],
        );
        assert!(
            try_parse_buffered_request_head(&mut reader, RequestHeadLimits::default()).is_none()
        );
        reader.fill_buf().await.unwrap();

        let first = try_parse_buffered_request_head(&mut reader, RequestHeadLimits::default())
            .expect("buffered first head should parse synchronously")
            .unwrap();
        assert_eq!(first.target, "/one");
        let second = try_parse_buffered_request_head(&mut reader, RequestHeadLimits::default())
            .expect("pipelined second head should parse synchronously")
            .unwrap();
        assert_eq!(second.target, "/two");
        assert!(reader.buffer().is_empty());

        let mut partial = BufReader::new(&b"GET /partial HTTP/1.1\r\nHost: ex"[..]);
        partial.fill_buf().await.unwrap();
        assert!(
            try_parse_buffered_request_head(&mut partial, RequestHeadLimits::default()).is_none()
        );
    }
}
