//! TLS contexts + stream adapters. OpenSSL with verify-none on both roles, exactly like
//! transports.py (`ssl_server_ctx` / `ssl_client_ctx`, CERT_NONE, our cert on both sides).

use openssl::ssl::{Ssl, SslContext, SslContextBuilder, SslFiletype, SslMethod, SslVerifyMode, SslVersion};
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_openssl::SslStream;

pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> IoStream for T {}

pub type BoxIo = Box<dyn IoStream>;
pub type TlsStream = SslStream<PrefixedStream<BoxIo>>;

/// Replays bytes that were read past the plaintext identity line (a TLS ClientHello that
/// arrived in the same segment) before reading from the socket: start_tls_keeping_buffer.
pub struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub fn new(prefix: Vec<u8>, inner: S) -> Self {
        PrefixedStream { prefix, pos: 0, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.remaining());
            let start = self.pos;
            buf.put_slice(&self.prefix[start..start + n]);
            self.pos += n;
            if self.pos >= self.prefix.len() {
                self.prefix = Vec::new();
                self.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone)]
pub struct TlsContexts {
    pub server: SslContext,
    pub client: SslContext,
}

fn base(method: SslMethod, cert: &Path, key: &Path) -> anyhow::Result<SslContextBuilder> {
    let mut b = SslContextBuilder::new(method)?;
    b.set_certificate_chain_file(cert)?;
    b.set_private_key_file(key, SslFiletype::PEM)?;
    b.check_private_key()?;
    b.set_verify(SslVerifyMode::NONE);
    b.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    Ok(b)
}

impl TlsContexts {
    pub fn load(cert: &Path, key: &Path) -> anyhow::Result<Self> {
        Ok(TlsContexts {
            server: base(SslMethod::tls_server(), cert, key)?.build(),
            client: base(SslMethod::tls_client(), cert, key)?.build(),
        })
    }

    /// TLS server role over `io` (leftover bytes replayed first).
    pub async fn accept<S: IoStream>(&self, io: S, leftover: Vec<u8>, timeout: Duration)
        -> io::Result<SslStream<PrefixedStream<S>>> {
        let ssl = Ssl::new(&self.server).map_err(io::Error::other)?;
        let mut s = SslStream::new(ssl, PrefixedStream::new(leftover, io)).map_err(io::Error::other)?;
        tokio::time::timeout(timeout, Pin::new(&mut s).accept())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))?
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(s)
    }

    /// TLS client role over `io`.
    pub async fn connect<S: IoStream>(&self, io: S, leftover: Vec<u8>, timeout: Duration)
        -> io::Result<SslStream<PrefixedStream<S>>> {
        let ssl = Ssl::new(&self.client).map_err(io::Error::other)?;
        let mut s = SslStream::new(ssl, PrefixedStream::new(leftover, io)).map_err(io::Error::other)?;
        tokio::time::timeout(timeout, Pin::new(&mut s).connect())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))?
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(s)
    }
}

pub fn peer_der<S>(s: &SslStream<S>) -> Option<Vec<u8>> {
    s.ssl().peer_certificate().and_then(|c| c.to_der().ok())
}

/// Newline-delimited reader that keeps unread bytes (cancel-safe across select!).
pub struct LineReader<R> {
    pub inner: R,
    buf: Vec<u8>,
    scanned: usize,
    eof: bool,
    chunk: Vec<u8>,
}

pub const MAX_LINE: usize = 64 * 1024 * 1024;

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R) -> Self {
        LineReader { inner, buf: Vec::new(), scanned: 0, eof: false, chunk: vec![0u8; 65536] }
    }

    /// Bytes read but not yet returned.
    pub fn take_leftover(&mut self) -> Vec<u8> {
        self.scanned = 0;
        std::mem::take(&mut self.buf)
    }

    pub fn into_parts(mut self) -> (R, Vec<u8>) {
        let left = self.take_leftover();
        (self.inner, left)
    }

    /// One line including '\n'; at EOF the partial remainder; None on EOF/idle timeout/oversize.
    pub async fn read_line(&mut self, idle_timeout: Duration) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some(i) = self.buf[self.scanned..].iter().position(|&b| b == b'\n') {
                let end = self.scanned + i + 1;
                let line: Vec<u8> = self.buf.drain(..end).collect();
                self.scanned = 0;
                return Some(line);
            }
            self.scanned = self.buf.len();
            if self.eof {
                if self.buf.is_empty() {
                    return None;
                }
                self.scanned = 0;
                return Some(std::mem::take(&mut self.buf));
            }
            if self.buf.len() > MAX_LINE {
                return None;
            }
            match tokio::time::timeout(idle_timeout, self.inner.read(&mut self.chunk)).await {
                Err(_) => return None,
                Ok(Ok(0)) | Ok(Err(_)) => self.eof = true,
                Ok(Ok(n)) => self.buf.extend_from_slice(&self.chunk[..n]),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn line_reader_keeps_leftover() {
        let data = b"{\"type\":\"a\"}\n\x16\x03\x01rest".to_vec();
        let mut lr = LineReader::new(std::io::Cursor::new(data));
        let l = lr.read_line(Duration::from_secs(1)).await.unwrap();
        assert_eq!(l, b"{\"type\":\"a\"}\n");
        let (_, left) = lr.into_parts();
        assert_eq!(left, b"\x16\x03\x01rest");
    }

    #[tokio::test]
    async fn line_reader_eof_partial() {
        let mut lr = LineReader::new(std::io::Cursor::new(b"a\nb".to_vec()));
        assert_eq!(lr.read_line(Duration::from_secs(1)).await.unwrap(), b"a\n");
        assert_eq!(lr.read_line(Duration::from_secs(1)).await.unwrap(), b"b");
        assert!(lr.read_line(Duration::from_secs(1)).await.is_none());
    }

    #[tokio::test]
    async fn prefixed_replays_first() {
        use tokio::io::AsyncReadExt;
        let mut p = PrefixedStream::new(b"ab".to_vec(), std::io::Cursor::new(b"cd".to_vec()));
        let mut s = String::new();
        p.read_to_string(&mut s).await.unwrap();
        assert_eq!(s, "abcd");
    }
}
