use super::*;

pub(super) fn normalize_location_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

pub fn normalize_uri(path: &str) -> Option<String> {
    normalize_uri_with_merge(path, true)
}

pub fn normalize_uri_with_merge(path: &str, merge_slashes: bool) -> Option<String> {
    if is_plain_normalized_uri(path, merge_slashes) {
        return Some(path.to_string());
    }
    if path.bytes().any(|byte| byte.is_ascii_control()) || !valid_percent_escapes(path) {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    if decoded.contains('\0') {
        return None;
    }
    let trailing_segment = decoded.rsplit('/').next()?;
    let mut normalized = String::with_capacity(decoded.len() + 1);
    normalized.push('/');
    let mut segment_count = 0_usize;
    for (index, part) in decoded.split('/').enumerate() {
        match part {
            "" if merge_slashes || index == 0 => {}
            "." => {}
            ".." => {
                if segment_count == 0 {
                    return None;
                }
                if normalized.len() > 1 {
                    let last_slash = normalized.rfind('/')?;
                    normalized.truncate(if last_slash <= 1 { 1 } else { last_slash });
                }
                segment_count -= 1;
            }
            other => {
                if segment_count > 0 {
                    normalized.push('/');
                }
                normalized.push_str(other);
                segment_count += 1;
            }
        }
    }
    let trailing_slash = decoded.ends_with('/') || matches!(trailing_segment, "." | "..");
    if trailing_slash && normalized != "/" && !normalized.ends_with('/') {
        normalized.push('/');
    }
    Some(normalized)
}

fn is_plain_normalized_uri(path: &str, merge_slashes: bool) -> bool {
    let bytes = path.as_bytes();
    if bytes.first() != Some(&b'/') {
        return false;
    }
    let mut segment_start = 1;
    let mut previous = b'/';
    for (index, &byte) in bytes.iter().enumerate().skip(1) {
        if byte.is_ascii_control()
            || byte == b'%'
            || (merge_slashes && byte == b'/' && previous == b'/')
        {
            return false;
        }
        if byte == b'/' {
            if matches!(&path[segment_start..index], "." | "..") {
                return false;
            }
            segment_start = index + 1;
        }
        previous = byte;
    }
    !matches!(&path[segment_start..], "." | "..")
}

fn valid_percent_escapes(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

pub fn split_uri(target: &str) -> (&str, Option<&str>) {
    match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    }
}

pub fn match_location<'a>(
    locations: &'a [LocationConfig],
    uri: &str,
) -> Option<&'a LocationConfig> {
    match_location_with(locations, uri, |_| false)
}

pub fn match_location_with<'a, F>(
    locations: &'a [LocationConfig],
    uri: &str,
    mut predicate_matches: F,
) -> Option<&'a LocationConfig>
where
    F: FnMut(&str) -> bool,
{
    match_location_recursive(locations, uri, &mut predicate_matches)
}

fn match_location_recursive<'a, F>(
    locations: &'a [LocationConfig],
    uri: &str,
    predicate_matches: &mut F,
) -> Option<&'a LocationConfig>
where
    F: FnMut(&str) -> bool,
{
    for location in locations {
        if let LocationMatcher::Exact(path) = &location.matcher
            && path == uri
        {
            return Some(location);
        }
    }

    let mut best_prefix = None;
    for location in locations {
        match &location.matcher {
            LocationMatcher::Prefix(path) | LocationMatcher::PrefixNoRegex(path)
                if uri.starts_with(path)
                    && best_prefix
                        .as_ref()
                        .is_none_or(|(_, length)| path.len() > *length) =>
            {
                best_prefix = Some((location, path.len()));
            }
            _ => {}
        }
    }

    if let Some((location, _)) = best_prefix {
        if let Some(found) = match_location_recursive(&location.nested, uri, predicate_matches) {
            return Some(found);
        }
        if matches!(location.matcher, LocationMatcher::PrefixNoRegex(_)) {
            return Some(location);
        }
    }

    for location in locations {
        if let LocationMatcher::Regex(regex) = &location.matcher
            && regex.is_match(uri)
        {
            return match_location_recursive(&location.nested, uri, predicate_matches)
                .or(Some(location));
        }
    }

    for location in locations {
        if let LocationMatcher::Predicate(predicate) = &location.matcher
            && predicate_matches(predicate)
        {
            return match_location_recursive(&location.nested, uri, predicate_matches)
                .or(Some(location));
        }
    }

    best_prefix.map(|(location, _)| location)
}
