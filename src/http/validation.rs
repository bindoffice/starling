use super::*;
use std::io::Read as _;
use std::net::Ipv6Addr;

pub fn file_response(path: &Path, content_type: String) -> io::Result<Response> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    file_response_with_metadata(file, &metadata, content_type)
}

pub(crate) fn file_response_with_metadata(
    file: std::fs::File,
    metadata: &std::fs::Metadata,
    content_type: String,
) -> io::Result<Response> {
    const SMALL_FILE_MEMORY_LIMIT: u64 = 64 * 1024;

    let body = if metadata.len() <= SMALL_FILE_MEMORY_LIMIT {
        ResponseBody::Bytes(read_file_body(file, metadata.len())?)
    } else {
        ResponseBody::File {
            file: File::from_std(file),
            offset: 0,
            length: metadata.len(),
        }
    };
    Ok(response_with_body(body, metadata, content_type))
}

pub(crate) fn file_response_from_memory(
    body: Vec<u8>,
    metadata: &std::fs::Metadata,
    content_type: String,
) -> Response {
    response_with_body(ResponseBody::Bytes(body), metadata, content_type)
}

fn response_with_body(
    body: ResponseBody,
    metadata: &std::fs::Metadata,
    content_type: String,
) -> Response {
    let body_len = body.len();
    let modified = metadata.modified().ok();
    let mut response = Response::new(200);
    response.body = body;
    response.add_header_static("Content-Type", content_type);
    response.add_header_static("Content-Length", body_len.to_string());
    response.enable_ranges(false);
    if let Some(modified) = modified {
        response.add_header_static("Last-Modified", cached_http_date(modified));
    }
    response
}

fn cached_http_date(time: std::time::SystemTime) -> String {
    use std::cell::RefCell;
    use std::time::UNIX_EPOCH;

    thread_local! {
        static LAST_MODIFIED: RefCell<(u64, String)> = const { RefCell::new((u64::MAX, String::new())) };
    }

    let Ok(secs) = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()) else {
        return httpdate::fmt_http_date(time);
    };
    LAST_MODIFIED.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.0 != secs {
            guard.0 = secs;
            guard.1 = httpdate::fmt_http_date(time);
        }
        guard.1.clone()
    })
}

pub(crate) fn read_file_body(mut file: std::fs::File, length: u64) -> io::Result<Vec<u8>> {
    let target = length as usize;
    let mut body = vec![0_u8; target];
    let mut filled = 0;
    while filled < target {
        match file.read(&mut body[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    body.truncate(filled);
    Ok(body)
}

pub(in crate::http) fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

pub(crate) fn valid_host(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if let Some(value) = value.strip_prefix('[') {
        let Some((literal, rest)) = value.split_once(']') else {
            return false;
        };
        if !valid_ip_literal(literal) {
            return false;
        }
        return rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|port| port.is_empty() || valid_port(port));
    }

    let (host, port) = match value.as_bytes().iter().position(|byte| *byte == b':') {
        Some(index) => (&value[..index], Some(&value[index + 1..])),
        None => (value, None),
    };
    if host.is_empty() || host.as_bytes().first() == Some(&b'.') {
        return false;
    }
    let mut previous = 0_u8;
    for byte in host.bytes() {
        if !valid_host_byte(byte) || (byte == b'.' && previous == b'.') {
            return false;
        }
        previous = byte;
    }
    match port {
        Some(port) => port.is_empty() || valid_port(port),
        None => true,
    }
}

fn valid_ip_literal(literal: &str) -> bool {
    if literal.is_empty() {
        return false;
    }
    if literal
        .as_bytes()
        .first()
        .is_some_and(|byte| matches!(byte, b'v' | b'V'))
    {
        return valid_ipvfuture(literal);
    }
    literal.parse::<Ipv6Addr>().is_ok()
}

fn valid_ipvfuture(literal: &str) -> bool {
    let Some((version, address)) = literal[1..].split_once('.') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !address.is_empty()
        && address.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'-' | b'.'
                        | b'_'
                        | b'~'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                        | b':'
                )
        })
}

pub(in crate::http) fn valid_host_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b'%'
        )
}

pub(in crate::http) fn valid_port(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut port = 0_u32;
    for byte in value.bytes() {
        if !byte.is_ascii_digit() {
            return false;
        }
        port = port * 10 + u32::from(byte - b'0');
        if port > u16::MAX as u32 {
            return false;
        }
    }
    true
}

pub(in crate::http) fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(in crate::http) fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}
