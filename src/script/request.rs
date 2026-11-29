use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value};

#[derive(Debug, Clone)]
pub struct ScriptRequest {
    pub method: String,
    pub target: String,
    pub uri: String,
    pub args: String,
    pub version: String,
    pub scheme: String,
    pub host: String,
    pub remote_addr: String,
    pub local_addr: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub(super) fn request_to_json(request: &ScriptRequest) -> Value {
    let body_text = std::str::from_utf8(&request.body).ok();
    let headers = request
        .headers
        .iter()
        .map(|(name, value)| {
            Value::Object(Map::from_iter([
                ("name".into(), Value::String(name.clone())),
                ("value".into(), Value::String(value.clone())),
            ]))
        })
        .collect();
    Value::Object(Map::from_iter([
        ("method".into(), Value::String(request.method.clone())),
        ("target".into(), Value::String(request.target.clone())),
        ("uri".into(), Value::String(request.uri.clone())),
        ("args".into(), Value::String(request.args.clone())),
        ("version".into(), Value::String(request.version.clone())),
        ("scheme".into(), Value::String(request.scheme.clone())),
        ("host".into(), Value::String(request.host.clone())),
        (
            "remote_addr".into(),
            Value::String(request.remote_addr.clone()),
        ),
        (
            "local_addr".into(),
            Value::String(request.local_addr.clone()),
        ),
        ("headers".into(), Value::Array(headers)),
        (
            "body".into(),
            body_text
                .map(|body| Value::String(body.to_owned()))
                .unwrap_or(Value::Null),
        ),
        (
            "body_base64".into(),
            Value::String(BASE64.encode(&request.body)),
        ),
    ]))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn request_json_preserves_binary_body_and_header_order() {
        let value = request_to_json(&ScriptRequest {
            method: "POST".into(),
            target: "/hello?x=1".into(),
            uri: "/hello".into(),
            args: "x=1".into(),
            version: "HTTP/1.1".into(),
            scheme: "https".into(),
            host: "example.test".into(),
            remote_addr: "127.0.0.1:1234".into(),
            local_addr: "127.0.0.1:8443".into(),
            headers: vec![
                ("Cookie".into(), "a=1".into()),
                ("Cookie".into(), "b=2".into()),
            ],
            body: vec![0xff, 0x00],
        });
        assert_eq!(value["body"], Value::Null);
        assert_eq!(value["body_base64"], "/wA=");
        assert_eq!(value["headers"][1]["value"], "b=2");
    }
}
