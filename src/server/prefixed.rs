use super::*;
use std::io::IoSlice;

pub(in crate::server) struct PrefixedStream<S> {
    prefix: Vec<u8>,
    position: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub(in crate::server) fn new(inner: S, prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            position: 0,
            inner,
        }
    }

    pub(in crate::server) fn into_parts(self) -> (S, Vec<u8>, usize) {
        (self.inner, self.prefix, self.position)
    }

    pub(in crate::server) fn from_parts(inner: S, prefix: Vec<u8>, position: usize) -> Self {
        Self {
            prefix,
            position,
            inner,
        }
    }
}

pub(in crate::server) trait SplitIo:
    AsyncRead + AsyncWrite + Send + Unpin + 'static
{
    type Read: AsyncRead + Send + Unpin + 'static;
    type Write: SplitIoWrite;

    fn split_io(self) -> (Self::Read, Self::Write);
}

pub(in crate::server) trait SplitIoWrite:
    AsyncWrite + Send + Unpin + 'static
{
    /// Drop the write half without issuing a graceful TCP FIN.
    ///
    /// Timeout resets configure `SO_LINGER(0)` first, so closing the remaining
    /// socket descriptors must produce an RST instead of an empty FIN segment.
    fn suppress_shutdown(self);
}

impl SplitIoWrite for tokio::net::tcp::OwnedWriteHalf {
    fn suppress_shutdown(self) {
        self.forget();
    }
}

#[cfg(unix)]
impl SplitIoWrite for tokio::net::unix::OwnedWriteHalf {
    fn suppress_shutdown(self) {
        self.forget();
    }
}

impl<T> SplitIoWrite for tokio::io::WriteHalf<T>
where
    T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    fn suppress_shutdown(self) {
        drop(self);
    }
}

impl SplitIo for TcpStream {
    type Read = tokio::net::tcp::OwnedReadHalf;
    type Write = tokio::net::tcp::OwnedWriteHalf;

    fn split_io(self) -> (Self::Read, Self::Write) {
        self.into_split()
    }
}

#[cfg(unix)]
impl SplitIo for tokio::net::UnixStream {
    type Read = tokio::net::unix::OwnedReadHalf;
    type Write = tokio::net::unix::OwnedWriteHalf;

    fn split_io(self) -> (Self::Read, Self::Write) {
        self.into_split()
    }
}

impl<S: SplitIo> SplitIo for PrefixedStream<S> {
    type Read = PrefixedStream<S::Read>;
    type Write = S::Write;

    fn split_io(self) -> (Self::Read, Self::Write) {
        let (inner, prefix, position) = self.into_parts();
        let (read, write) = inner.split_io();
        (PrefixedStream::from_parts(read, prefix, position), write)
    }
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> SplitIo
    for tokio_rustls::server::TlsStream<S>
{
    type Read = tokio::io::ReadHalf<Self>;
    type Write = tokio::io::WriteHalf<Self>;

    fn split_io(self) -> (Self::Read, Self::Write) {
        tokio::io::split(self)
    }
}

impl SplitIo for tokio::io::DuplexStream {
    type Read = tokio::io::ReadHalf<Self>;
    type Write = tokio::io::WriteHalf<Self>;

    fn split_io(self) -> (Self::Read, Self::Write) {
        tokio::io::split(self)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.position < this.prefix.len() {
            let available = &this.prefix[this.position..];
            let length = available.len().min(buffer.remaining());
            buffer.put_slice(&available[..length]);
            this.position += length;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buffer)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, buffers)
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
