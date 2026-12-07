use super::*;
use crate::SERVER_SOFTWARE_BUILD;

const MSIE_PADDING: &[u8] =
    b"<!-- a padding to disable MSIE and Chrome friendly error page -->\r\n\
      <!-- a padding to disable MSIE and Chrome friendly error page -->\r\n\
      <!-- a padding to disable MSIE and Chrome friendly error page -->\r\n\
      <!-- a padding to disable MSIE and Chrome friendly error page -->\r\n\
      <!-- a padding to disable MSIE and Chrome friendly error page -->\r\n\
      <!-- a padding to disable MSIE and Chrome friendly error page -->\r\n";

pub(crate) fn prepare_response_headers(response: &mut Response, tokens: ServerTokens) {
    if response.builtin_error
        && let ResponseBody::Bytes(body) = &mut response.body
    {
        *body = error_page_body(response.status, tokens).into_bytes();
        if response.msie_padding && response.status >= 400 {
            body.extend_from_slice(MSIE_PADDING);
        }
        response.set_content_length();
    }
    let mut has_date = false;
    let mut has_server = false;
    let mut has_content_length = false;
    for header in &response.headers {
        has_date |= header.name.is_canonical("Date");
        has_server |= header.name.is_canonical("Server");
        has_content_length |= header.name.is_canonical("Content-Length");
    }
    if !has_date {
        response.add_header_static("Date", cached_current_http_date());
    }
    if !has_server {
        response.add_header_static("Server", server_software(tokens));
    }
    if !has_content_length && !matches!(response.body, ResponseBody::Empty) {
        if let Some(length) = response.body.content_length() {
            response.add_header_static("Content-Length", length.to_string());
        } else {
            response.remove_header("Content-Length");
        }
    }
}

pub(crate) fn error_page_body(status: u16, tokens: ServerTokens) -> String {
    let reason = if status == 302 {
        "Found"
    } else {
        reason_phrase(status)
    };
    format!(
        "<html>\r\n<head><title>{status} {reason}</title></head>\r\n\
         <body>\r\n<center><h1>{status} {reason}</h1></center>\r\n\
         <hr><center>{}</center>\r\n</body>\r\n</html>\r\n",
        server_software(tokens)
    )
}

fn server_software(tokens: ServerTokens) -> &'static str {
    match tokens {
        ServerTokens::Off => "nginx",
        ServerTokens::On => SERVER_SOFTWARE,
        ServerTokens::Build => SERVER_SOFTWARE_BUILD,
    }
}

fn cached_current_http_date() -> String {
    use std::cell::RefCell;
    use std::time::{SystemTime, UNIX_EPOCH};

    thread_local! {
        static LAST_DATE: RefCell<(u64, String)> = const { RefCell::new((u64::MAX, String::new())) };
    }

    let now = SystemTime::now();
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    LAST_DATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.0 != secs {
            guard.0 = secs;
            guard.1 = httpdate::fmt_http_date(now);
        }
        guard.1.clone()
    })
}
