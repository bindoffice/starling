use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value};

use super::{ScriptError, ScriptErrorKind};

const MAX_SCRIPT_HEADERS: usize = 256;
const MAX_SCRIPT_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ScriptResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub(super) fn response_from_json(
    value: Value,
    body_limit: u64,
) -> Result<ScriptResponse, ScriptError> {
    let mut root = match value {
        Value::Object(root) => root,
        _ => {
            return Err(response_error(
                "script handler must return an object with a status field",
            ));
        }
    };
    let status = root
        .remove("status")
        .as_ref()
        .and_then(status_from_json)
        .ok_or_else(|| response_error("script handler returned an invalid status"))?;

    let headers = parse_headers(root.remove("headers"))?;
    let body_value = root.remove("body");
    let body_base64 = root.remove("body_base64");
    if body_value.is_some() && body_base64.is_some() {
        return Err(response_error(
            "script handler must return either body or body_base64, not both",
        ));
    }
    let body = if let Some(body) = body_value {
        let Value::String(body) = body else {
            return Err(response_error("script handler body must be a string"));
        };
        body.into_bytes()
    } else if let Some(body) = body_base64 {
        let Value::String(body) = body else {
            return Err(response_error(
                "script handler body_base64 must be a string",
            ));
        };
        if body.len() as u64 > base64_encoded_upper_bound(body_limit) {
            return Err(response_body_limit_error(body_limit));
        }
        BASE64
            .decode(body)
            .map_err(|_| response_error("script handler returned invalid base64 body data"))?
    } else {
        Vec::new()
    };
    if body.len() as u64 > body_limit {
        return Err(response_body_limit_error(body_limit));
    }
    if matches!(status, 204 | 205 | 304) && !body.is_empty() {
        return Err(response_error(format!(
            "script handler returned a body for status {status}"
        )));
    }
    Ok(ScriptResponse {
        status,
        headers,
        body,
    })
}

fn base64_encoded_upper_bound(decoded_limit: u64) -> u64 {
    decoded_limit
        .saturating_add(2)
        .saturating_div(3)
        .saturating_mul(4)
}

fn status_from_json(value: &Value) -> Option<u16> {
    let Value::Number(number) = value else {
        return None;
    };
    if let Some(status) = number.as_u64() {
        return u16::try_from(status)
            .ok()
            .filter(|status| (200..=599).contains(status));
    }
    let status = number.as_f64()?;
    (status.is_finite() && status.fract() == 0.0 && (200.0..=599.0).contains(&status))
        .then_some(status as u16)
}

fn response_body_limit_error(limit: u64) -> ScriptError {
    response_error(format!(
        "script response body exceeds the {limit}-byte limit"
    ))
}

fn parse_headers(value: Option<Value>) -> Result<Vec<(String, String)>, ScriptError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let mut headers = Vec::new();
    match value {
        Value::Array(entries) => {
            for entry in entries {
                let Value::Object(mut entry) = entry else {
                    return Err(response_error(
                        "script response headers array entries must be objects",
                    ));
                };
                let name = string_field(&mut entry, "name")?;
                let value = string_field(&mut entry, "value")?;
                push_response_header(&mut headers, name, value)?;
            }
        }
        Value::Object(entries) => {
            for (name, value) in entries {
                match value {
                    Value::String(value) => push_response_header(&mut headers, name, value)?,
                    Value::Array(values) => {
                        for value in values {
                            let Value::String(value) = value else {
                                return Err(response_error(
                                    "script response header array values must be strings",
                                ));
                            };
                            push_response_header(&mut headers, name.clone(), value)?;
                        }
                    }
                    _ => {
                        return Err(response_error(
                            "script response header values must be strings or string arrays",
                        ));
                    }
                }
            }
        }
        _ => {
            return Err(response_error(
                "script response headers must be an array or object",
            ));
        }
    }
    Ok(headers)
}

fn string_field(entry: &mut Map<String, Value>, name: &str) -> Result<String, ScriptError> {
    match entry.remove(name) {
        Some(Value::String(value)) => Ok(value),
        _ => Err(response_error(format!(
            "script response header entry is missing string field {name}"
        ))),
    }
}

fn push_response_header(
    headers: &mut Vec<(String, String)>,
    name: String,
    value: String,
) -> Result<(), ScriptError> {
    if headers.len() >= MAX_SCRIPT_HEADERS {
        return Err(response_error(format!(
            "script response returned more than {MAX_SCRIPT_HEADERS} headers"
        )));
    }
    let bytes = headers
        .iter()
        .map(|(name, value)| name.len() + value.len())
        .sum::<usize>()
        .saturating_add(name.len())
        .saturating_add(value.len());
    if bytes > MAX_SCRIPT_HEADER_BYTES {
        return Err(response_error(format!(
            "script response headers exceed the {MAX_SCRIPT_HEADER_BYTES}-byte limit"
        )));
    }
    validate_response_header(&name, &value)?;
    headers.push((name, value));
    Ok(())
}

fn validate_response_header(name: &str, value: &str) -> Result<(), ScriptError> {
    if name.is_empty() || !name.bytes().all(is_token_byte) {
        return Err(response_error(
            "script handler returned an invalid response header name",
        ));
    }
    if value.bytes().any(|byte| {
        byte == b'\r'
            || byte == b'\n'
            || byte == 0
            || byte == 0x7f
            || (byte < b' ' && byte != b'\t')
    }) {
        return Err(response_error(format!(
            "script handler returned an invalid value for response header {name}"
        )));
    }
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "content-length"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) {
        return Err(response_error(format!(
            "script handler cannot set framing or hop-by-hop header {name}"
        )));
    }
    Ok(())
}

fn is_token_byte(byte: u8) -> bool {
    matches!(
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
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

fn response_error(message: impl Into<String>) -> ScriptError {
    ScriptError::new(ScriptErrorKind::Response, message)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn response_parser_accepts_header_forms_and_base64_body() {
        let response = response_from_json(
            json!({
                "status": 201,
                "headers": {
                    "X-One": "1",
                    "Set-Cookie": ["a=1", "b=2"]
                },
                "body_base64": "aGVsbG8="
            }),
            1024,
        )
        .unwrap();
        assert_eq!(response.status, 201);
        assert_eq!(response.body, b"hello");
        assert_eq!(response.headers.len(), 3);
    }

    #[test]
    fn response_parser_rejects_framing_and_bodyless_status_bodies() {
        let framing = response_from_json(
            json!({"status": 200, "headers": [{"name": "Content-Length", "value": "1"}]}),
            1024,
        )
        .unwrap_err();
        assert!(framing.message().contains("Content-Length"));
        let bodyless =
            response_from_json(json!({"status": 204, "body": "not allowed"}), 1024).unwrap_err();
        assert!(bodyless.message().contains("status 204"));
    }

    #[test]
    fn response_parser_rejects_oversized_base64_before_decoding() {
        let error =
            response_from_json(json!({"status": 200, "body_base64": "aGVsbG8="}), 4).unwrap_err();
        assert!(error.message().contains("exceeds the 4-byte limit"));
    }

    #[test]
    fn response_parser_accepts_integral_floating_point_statuses() {
        let response = response_from_json(json!({"status": 204.0}), 1024).unwrap();
        assert_eq!(response.status, 204);
    }
}
