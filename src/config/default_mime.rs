use std::collections::HashMap;
use std::sync::LazyLock;

pub(crate) const DEFAULT_MIME_TYPES_SOURCE: &str = include_str!("../../conf/mime.types");

static DEFAULT_MIME_TYPES: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| parse_default_mime_types(DEFAULT_MIME_TYPES_SOURCE));

pub(crate) fn lookup_default_mime_type(extension: &str) -> Option<&'static str> {
    let mime_types = &*DEFAULT_MIME_TYPES;
    if let Some(mime) = mime_types.get(extension) {
        return Some(mime.as_str());
    }
    if extension.bytes().any(|byte| byte.is_ascii_uppercase()) {
        let lowercase = extension.to_ascii_lowercase();
        if let Some(mime) = mime_types.get(&lowercase) {
            return Some(mime.as_str());
        }
    }
    None
}

fn parse_default_mime_types(source: &str) -> HashMap<String, String> {
    let mut mime_types = HashMap::new();
    for line in source.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() || line == "types {" || line == "}" {
            continue;
        }
        let line = line.strip_suffix(';').unwrap_or(line).trim();
        let mut parts = line.split_whitespace();
        let Some(mime) = parts.next() else {
            continue;
        };
        for extension in parts {
            mime_types.insert(extension.to_ascii_lowercase(), mime.to_string());
        }
    }
    mime_types
}
