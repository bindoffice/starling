use super::*;
use crate::http::RequestHead;

use super::super::body_stream::Http1BodyTask;

pub(super) fn spawn_http1_body<R>(
    reader: &mut Option<BufReader<R>>,
    head: &RequestHead,
    invalid_host: bool,
    body_timeout: Duration,
    client_abort: &ClientAbortState,
) -> Option<Http1BodyTask<R>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    if invalid_host || !(head.chunked || head.content_length.is_some_and(|length| length > 0)) {
        return None;
    }
    let reader = reader
        .take()
        .expect("HTTP/1 reader available for request body");
    // Location selection supplies the real client_max_body_size.
    Http1BodyTask::spawn(reader, head, body_timeout, 0, Some(client_abort.clone()))
}

pub(super) async fn close_http1_body<R>(task: &mut Option<Http1BodyTask<R>>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    if let Some(task) = task.take() {
        task.close().await;
        task.abort();
    }
}
