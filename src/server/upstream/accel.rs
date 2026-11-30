use super::*;

pub(in crate::server) fn capture_upstream_control(response: &mut Response, ignore: &[String]) {
    capture_upstream_control_with_options(response, ignore, true);
}

pub(in crate::server) fn capture_upstream_control_with_options(
    response: &mut Response,
    ignore: &[String],
    capture_headers: bool,
) {
    let ignored = |name: &str| upstream_header_ignored(ignore, name);
    let ignore_redirect = ignored("X-Accel-Redirect");
    let ignore_limit_rate = ignored("X-Accel-Limit-Rate");
    let ignore_buffering = ignored("X-Accel-Buffering");
    let ignore_charset = ignored("X-Accel-Charset");

    let mut redirect = None;
    let mut limit_rate = None;
    let mut buffering = None;
    let mut charset = None;
    let mut has_redirect_header = false;

    for header in &response.headers {
        let name = header.name.as_str();
        if !name.as_bytes().starts_with(b"X-Accel-")
            && !name.as_bytes().starts_with(b"x-accel-")
            && !name
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x-accel-"))
        {
            continue;
        }
        if !ignore_redirect && name.eq_ignore_ascii_case("X-Accel-Redirect") {
            has_redirect_header = true;
            if redirect.is_none() && !header.value.is_empty() {
                redirect = Some(header.value.clone());
            }
        } else if !ignore_limit_rate && name.eq_ignore_ascii_case("X-Accel-Limit-Rate") {
            if limit_rate.is_none() {
                limit_rate = parse_accel_limit_rate(&header.value);
            }
        } else if !ignore_buffering && name.eq_ignore_ascii_case("X-Accel-Buffering") {
            if header.value.eq_ignore_ascii_case("no") {
                buffering = Some(AccelBuffering::No);
            } else if header.value.eq_ignore_ascii_case("yes") {
                buffering = Some(AccelBuffering::Yes);
            }
        } else if !ignore_charset
            && name.eq_ignore_ascii_case("X-Accel-Charset")
            && !header.value.is_empty()
        {
            charset = Some(header.value.clone());
        }
    }

    let headers = (capture_headers && !response.headers.is_empty())
        .then(|| Arc::new(response.headers.clone()));
    let trailers = (capture_headers && !response.trailers.is_empty())
        .then(|| Arc::new(response.trailers.clone()));

    if has_redirect_header {
        response.remove_header("X-Accel-Redirect");
    }

    if redirect.is_none()
        && limit_rate.is_none()
        && buffering.is_none()
        && charset.is_none()
        && headers.is_none()
        && trailers.is_none()
    {
        return;
    }

    let control = response.upstream_control_mut();
    control.redirect = redirect;
    control.limit_rate = limit_rate;
    control.buffering = buffering;
    control.charset = charset;
    control.headers = headers;
    control.trailers = trailers;
}

pub(in crate::server) fn should_capture_upstream_headers(context: &EffectiveConfig) -> bool {
    (!context.access_log.off && !context.access_log.logs.is_empty())
        || context.post_action.is_some()
        || !context.add_headers.is_empty()
        || !context.add_trailers.is_empty()
        || !context.error_pages.is_empty()
        || !matches!(context.proxy_cache, crate::config::ProxyCacheConfig::Off)
        || context.limit_rate.is_some()
        || context.limit_rate_after.is_some()
        || !context.sub_filters.is_empty()
        || context.charset.charset.is_some()
        || context.expires.is_some()
        || context.ssi.enabled
}

pub(in crate::server) fn ignores_accel_buffering(ignore: &[String]) -> bool {
    upstream_header_ignored(ignore, "X-Accel-Buffering")
}

pub(in crate::server) fn upstream_header_ignored(ignore: &[String], name: &str) -> bool {
    ignore
        .iter()
        .any(|ignored| ignored.eq_ignore_ascii_case(name))
}

fn parse_accel_limit_rate(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(in crate::server) fn response_rate_with_upstream(
    mut rate: ResponseRate,
    response: &Response,
) -> ResponseRate {
    if let Some(upstream) = response
        .upstream_control()
        .and_then(|control| control.limit_rate)
    {
        rate.rate = upstream;
    }
    rate
}

#[cfg(test)]
pub(in crate::server) fn apply_upstream_charset(response: &mut Response) {
    let Some(charset) = response
        .upstream_control()
        .and_then(|control| control.charset.clone())
    else {
        return;
    };
    let Some(content_type) = response.header("Content-Type").map(str::to_string) else {
        return;
    };
    let mime_type = content_type.split(';').next().unwrap_or_default().trim();
    response.set_header("Content-Type", format!("{mime_type}; charset={charset}"));
}
