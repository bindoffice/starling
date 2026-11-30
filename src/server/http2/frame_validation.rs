use super::frame_timeout::FrameTimeoutTracker;
use super::hpack_validation::{HeaderBlockError, HeaderBlockValidator};
use super::*;
use bytes::{Buf, BufMut, BytesMut};
use std::io::IoSlice;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(test)]
mod tests;

const HTTP2_PREFACE_LEN: usize = 24;
const FRAME_HEADER_LEN: usize = 9;
const READ_CHUNK_SIZE: usize = 8192;
#[cfg(test)]
const DEFAULT_MAX_FRAME_SIZE: usize = 16 * 1024;

const FRAME_PRIORITY: u8 = 0x2;
const FRAME_RST_STREAM: u8 = 0x3;
const FRAME_SETTINGS: u8 = 0x4;
const FRAME_PUSH_PROMISE: u8 = 0x5;
const FRAME_PING: u8 = 0x6;
const FRAME_GOAWAY: u8 = 0x7;
const FRAME_WINDOW_UPDATE: u8 = 0x8;
const FRAME_CONTINUATION: u8 = 0x9;
const FRAME_PRIORITY_UPDATE: u8 = 0x10;
const FRAME_DATA: u8 = 0x0;
const FRAME_HEADERS: u8 = 0x1;

const FLAG_END_HEADERS: u8 = 0x4;
const FLAG_SETTINGS_ACK: u8 = 0x1;
const FLAG_PADDED: u8 = 0x8;
const FLAG_PRIORITY: u8 = 0x20;

struct HeaderFrame {
    remaining: usize,
    prefix_remaining: usize,
    padded: bool,
    pad_length: Option<usize>,
    header_remaining: Option<usize>,
    end_headers: bool,
}

impl HeaderFrame {
    fn new(kind: u8, flags: u8, length: usize) -> Self {
        let headers = kind == FRAME_HEADERS;
        let padded = headers && flags & FLAG_PADDED != 0;
        let priority = headers && flags & FLAG_PRIORITY != 0;
        let prefix_remaining = usize::from(padded) + usize::from(priority) * 5;
        Self {
            remaining: length,
            prefix_remaining,
            padded,
            pad_length: (!padded).then_some(0),
            header_remaining: (prefix_remaining == 0).then_some(length),
            end_headers: kind == FRAME_HEADERS && flags & FLAG_END_HEADERS != 0
                || kind == FRAME_CONTINUATION && flags & FLAG_END_HEADERS != 0,
        }
    }
}

pub(super) struct FrameValidatedStream<S> {
    inner: S,
    preface_seen: usize,
    buffer: BytesMut,
    read_position: usize,
    validated_end: usize,
    frame_end: usize,
    payload_remaining: usize,
    last_stream_id: u32,
    fatal: Option<h2::Reason>,
    goaway: Option<Vec<u8>>,
    goaway_position: usize,
    goaway_flushed: bool,
    eof: bool,
    hpack: HeaderBlockValidator,
    header_frame: Option<HeaderFrame>,
    header_stream_id: Option<u32>,
    payload_kind: u8,
    payload_stream_id: u32,
    timeouts: FrameTimeoutTracker,
    max_frame_size: usize,
    settings_acked: Arc<AtomicBool>,
}

impl<S: Unpin> FrameValidatedStream<S> {
    pub(super) fn new(
        inner: S,
        max_header_field_size: usize,
        max_frame_size: usize,
        timeouts: FrameTimeoutTracker,
        settings_acked: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            preface_seen: 0,
            buffer: BytesMut::with_capacity(READ_CHUNK_SIZE),
            read_position: 0,
            validated_end: 0,
            frame_end: 0,
            payload_remaining: 0,
            last_stream_id: 0,
            fatal: None,
            goaway: None,
            goaway_position: 0,
            goaway_flushed: false,
            eof: false,
            hpack: HeaderBlockValidator::new(max_header_field_size),
            header_frame: None,
            header_stream_id: None,
            payload_kind: 0,
            payload_stream_id: 0,
            timeouts,
            max_frame_size,
            settings_acked,
        }
    }

    fn process(&mut self) {
        if self.preface_seen < HTTP2_PREFACE_LEN {
            let length = (HTTP2_PREFACE_LEN - self.preface_seen)
                .min(self.buffer.len().saturating_sub(self.validated_end));
            self.preface_seen += length;
            self.validated_end += length;
        }

        while self.validated_end < self.buffer.len() && self.fatal.is_none() {
            let discard = self.timeouts.discard_remaining();
            if discard != 0 {
                self.discard_timed_out_bytes(discard);
                continue;
            }

            if self.payload_remaining != 0 {
                let start = self.frame_end - self.payload_remaining;
                let end = self.buffer.len().min(self.frame_end);
                if start < end
                    && let Err(reason) = self.inspect_payload_range(start, end)
                {
                    self.begin_goaway(reason);
                    break;
                }
                self.payload_remaining -= end.saturating_sub(start);
                if self.payload_remaining != 0 {
                    break;
                }
                self.validated_end = self.frame_end;
                self.frame_end = 0;
                self.timeouts.frame_complete();
                continue;
            }

            let frame_start = self.validated_end;
            if self.buffer.len() - frame_start < FRAME_HEADER_LEN {
                break;
            }

            let header: &[u8; FRAME_HEADER_LEN] = self.buffer
                [frame_start..frame_start + FRAME_HEADER_LEN]
                .try_into()
                .expect("slice length checked above");
            let frame_length = frame_length(header);
            let kind = header[3];
            let flags = header[4];
            let stream_id = frame_stream_id(header);
            if let Some(reason) =
                invalid_frame_shape(kind, flags, frame_length, self.max_frame_size)
            {
                self.begin_goaway(reason);
                break;
            }
            if kind == FRAME_PUSH_PROMISE {
                self.begin_goaway(h2::Reason::PROTOCOL_ERROR);
                break;
            }
            if kind == FRAME_SETTINGS && flags & FLAG_SETTINGS_ACK != 0 {
                self.settings_acked.store(true, Ordering::Relaxed);
            }
            self.last_stream_id = self.last_stream_id.max(stream_id);
            self.frame_end = frame_start + FRAME_HEADER_LEN + frame_length;
            self.payload_remaining = frame_length;
            self.payload_kind = kind;
            self.payload_stream_id = stream_id;
            self.start_frame_payload(kind, flags, stream_id, frame_length);
            if self.fatal.is_some() {
                break;
            }

            let payload_start = frame_start + FRAME_HEADER_LEN;
            let available_end = self.buffer.len().min(self.frame_end);
            if payload_start < available_end
                && let Err(reason) = self.inspect_payload_range(payload_start, available_end)
            {
                self.begin_goaway(reason);
                break;
            }
            self.payload_remaining -= available_end.saturating_sub(payload_start);
            if self.payload_remaining != 0 {
                break;
            }
            self.validated_end = self.frame_end;
            self.frame_end = 0;
            self.timeouts.frame_complete();
        }
        if self.fatal.is_none() {
            self.record_frame_timeout();
        }
    }

    fn reset_partial_frame(&mut self) {
        self.frame_end = 0;
        self.payload_remaining = 0;
        self.header_frame = None;
        self.header_stream_id = None;
        self.hpack.reset();
        self.timeouts.frame_complete();
    }

    fn record_frame_timeout(&self) {
        if self.payload_remaining != 0 {
            self.timeouts.frame_incomplete(
                self.payload_stream_id,
                self.payload_kind,
                self.payload_remaining,
                std::time::Instant::now(),
            );
        } else if self.preface_seen == HTTP2_PREFACE_LEN
            && self.buffer.len() - self.validated_end < FRAME_HEADER_LEN
            && self.buffer.len() != self.validated_end
        {
            self.timeouts
                .frame_header_incomplete(std::time::Instant::now());
        }
    }

    fn discard_timed_out_bytes(&mut self, discard: usize) {
        let tail_start = self.validated_end;
        let tail_len = self.buffer.len().saturating_sub(tail_start);
        if tail_len == 0 {
            return;
        }
        let frame_tail_len = if self.payload_remaining != 0 {
            self.frame_end.saturating_sub(tail_start).min(tail_len)
        } else {
            0
        };
        let after_frame = tail_start + frame_tail_len;
        let available = self.buffer.len().saturating_sub(after_frame);
        let discarded = discard.min(available);
        let keep_start = after_frame + discarded;
        let keep_len = self.buffer.len().saturating_sub(keep_start);
        if keep_len != 0 {
            self.buffer.copy_within(keep_start.., tail_start);
        }
        self.buffer.truncate(tail_start + keep_len);
        self.timeouts.consume_discard(discarded);
        self.reset_partial_frame();
    }

    fn start_frame_payload(&mut self, kind: u8, flags: u8, stream_id: u32, length: usize) {
        self.header_frame = None;
        match kind {
            FRAME_HEADERS => {
                self.hpack.reset();
                self.header_stream_id = Some(stream_id);
                self.header_frame = Some(HeaderFrame::new(kind, flags, length));
            }
            FRAME_CONTINUATION if self.header_stream_id == Some(stream_id) => {
                self.header_frame = Some(HeaderFrame::new(kind, flags, length));
            }
            _ => {}
        }
        if length == 0
            && let Some(reason) = self.finish_header_frame()
        {
            self.begin_goaway(reason);
        }
    }

    fn inspect_payload_range(&mut self, start: usize, end: usize) -> Result<(), h2::Reason> {
        let mut frame = self.header_frame.take();
        let result = inspect_payload_slice(
            &mut frame,
            &mut self.hpack,
            &mut self.header_stream_id,
            &self.buffer[start..end],
        );
        self.header_frame = frame;
        result
    }

    fn finish_header_frame(&mut self) -> Option<h2::Reason> {
        if self
            .header_frame
            .as_ref()
            .is_some_and(|frame| frame.remaining == 0)
        {
            let end_headers = self
                .header_frame
                .as_ref()
                .is_some_and(|frame| frame.end_headers);
            self.header_frame = None;
            if end_headers {
                if let Err(error) = self.hpack.finish() {
                    return Some(header_block_error_reason(error));
                }
                self.hpack.reset();
                self.header_stream_id = None;
            }
        }
        None
    }

    fn begin_goaway(&mut self, reason: h2::Reason) {
        self.timeouts.frame_complete();
        self.buffer.truncate(self.validated_end);
        self.frame_end = 0;
        self.payload_remaining = 0;
        self.header_frame = None;
        self.header_stream_id = None;
        self.hpack.reset();
        self.fatal = Some(reason);
        let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + 8);
        frame.extend_from_slice(&[0, 0, 8, FRAME_GOAWAY, 0, 0, 0, 0, 0]);
        frame.extend_from_slice(&(self.last_stream_id & 0x7fff_ffff).to_be_bytes());
        frame.extend_from_slice(&u32::from(reason).to_be_bytes());
        self.goaway = Some(frame);
    }

    fn read_ready(&mut self, buffer: &mut ReadBuf<'_>) {
        let length = (self.validated_end - self.read_position).min(buffer.remaining());
        buffer.put_slice(&self.buffer[self.read_position..self.read_position + length]);
        self.read_position += length;
        if self.read_position == self.validated_end {
            self.buffer.advance(self.read_position);
            self.validated_end -= self.read_position;
            self.frame_end = self.frame_end.saturating_sub(self.read_position);
            self.read_position = 0;
        }
    }
}

fn inspect_payload_slice(
    header_frame: &mut Option<HeaderFrame>,
    hpack: &mut HeaderBlockValidator,
    header_stream_id: &mut Option<u32>,
    mut bytes: &[u8],
) -> Result<(), h2::Reason> {
    let Some(mut frame) = header_frame.take() else {
        return Ok(());
    };
    while !bytes.is_empty() && frame.remaining != 0 {
        if frame.prefix_remaining != 0 {
            let length = frame.prefix_remaining.min(bytes.len());
            if frame.padded && frame.pad_length.is_none() {
                frame.pad_length = Some(usize::from(bytes[0]));
            }
            frame.prefix_remaining -= length;
            frame.remaining -= length;
            bytes = &bytes[length..];
            if frame.prefix_remaining == 0 {
                frame.header_remaining = frame.remaining.checked_sub(frame.pad_length.unwrap_or(0));
            }
            continue;
        }

        let Some(header_remaining) = frame.header_remaining else {
            frame.remaining = 0;
            break;
        };
        if header_remaining != 0 {
            let length = header_remaining.min(bytes.len());
            hpack
                .validate(&bytes[..length])
                .map_err(header_block_error_reason)?;
            frame.header_remaining = Some(header_remaining - length);
            frame.remaining -= length;
            bytes = &bytes[length..];
            continue;
        }

        let length = frame.remaining.min(bytes.len());
        frame.remaining -= length;
        bytes = &bytes[length..];
    }

    if frame.remaining == 0 {
        if frame.end_headers {
            hpack.finish().map_err(header_block_error_reason)?;
            hpack.reset();
            *header_stream_id = None;
        }
    } else {
        *header_frame = Some(frame);
    }
    Ok(())
}

impl<S: AsyncWrite + Unpin> FrameValidatedStream<S> {
    fn poll_goaway(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.goaway_flushed {
            return Poll::Ready(Ok(()));
        }
        let Some(goaway) = self.goaway.as_ref() else {
            self.goaway_flushed = true;
            return Poll::Ready(Ok(()));
        };
        while self.goaway_position < goaway.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &goaway[self.goaway_position..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write HTTP/2 GOAWAY",
                    )));
                }
                Poll::Ready(Ok(written)) => self.goaway_position += written,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.goaway_flushed = true;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for FrameValidatedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.read_position < this.validated_end {
                this.read_ready(buffer);
                return Poll::Ready(Ok(()));
            }
            if this.fatal.is_some() {
                match this.poll_goaway(cx) {
                    Poll::Ready(Ok(())) => return Poll::Ready(Ok(())),
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }

            if this.buffer.capacity() - this.buffer.len() < READ_CHUNK_SIZE {
                this.buffer.reserve(READ_CHUNK_SIZE);
            }
            let spare = this.buffer.spare_capacity_mut();
            let spare_len = spare.len().min(READ_CHUNK_SIZE);
            let mut read = ReadBuf::uninit(&mut spare[..spare_len]);
            match Pin::new(&mut this.inner).poll_read(cx, &mut read) {
                Poll::Ready(Ok(())) if read.filled().is_empty() => this.eof = true,
                Poll::Ready(Ok(())) => {
                    let length = read.filled().len();
                    // SAFETY: `poll_read` initialized exactly `length` bytes in
                    // the spare capacity that was passed to it.
                    unsafe { this.buffer.advance_mut(length) };
                    this.process();
                }
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for FrameValidatedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.fatal.is_some() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "HTTP/2 connection rejected before write",
            )));
        }
        Pin::new(&mut this.inner).poll_write(cx, buffer)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.fatal.is_some() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "HTTP/2 connection rejected before write",
            )));
        }
        Pin::new(&mut this.inner).poll_write_vectored(cx, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

fn header_block_error_reason(error: HeaderBlockError) -> h2::Reason {
    match error {
        HeaderBlockError::FrameSize => h2::Reason::FRAME_SIZE_ERROR,
        HeaderBlockError::Compression => h2::Reason::COMPRESSION_ERROR,
        HeaderBlockError::FieldLimit => h2::Reason::ENHANCE_YOUR_CALM,
    }
}

fn frame_length(header: &[u8; FRAME_HEADER_LEN]) -> usize {
    ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | header[2] as usize
}

fn frame_stream_id(header: &[u8; FRAME_HEADER_LEN]) -> u32 {
    u32::from_be_bytes(header[5..9].try_into().expect("frame stream id")) & 0x7fff_ffff
}

fn invalid_frame_shape(
    kind: u8,
    flags: u8,
    length: usize,
    max_frame_size: usize,
) -> Option<h2::Reason> {
    if length > max_frame_size {
        return Some(h2::Reason::FRAME_SIZE_ERROR);
    }
    let fixed_length = match kind {
        FRAME_DATA => flags & FLAG_PADDED != 0 && length == 0,
        FRAME_HEADERS => {
            let overhead =
                usize::from(flags & FLAG_PADDED != 0) + usize::from(flags & FLAG_PRIORITY != 0) * 5;
            length <= overhead
        }
        FRAME_PRIORITY => length != 5,
        FRAME_RST_STREAM => length != 4,
        FRAME_SETTINGS => {
            !length.is_multiple_of(6) || (flags & FLAG_SETTINGS_ACK != 0 && length != 0)
        }
        FRAME_PING => length != 8,
        FRAME_GOAWAY => length < 8,
        FRAME_WINDOW_UPDATE => length != 4,
        FRAME_PRIORITY_UPDATE => length < 4,
        _ => false,
    };
    fixed_length.then_some(h2::Reason::FRAME_SIZE_ERROR)
}
