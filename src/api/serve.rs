//! Serves the API over TCP and gives up on clients that stopped reading.

use std::future::{Future, IntoFuture};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request};
use axum::serve::{IncomingStream, Listener};
use axum::Router;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

use crate::shutdown::Shutdown;

/// How long a client may take no byte of what is waiting for it.
///
/// A stream to a client that has stopped reading is not polled any more, so its
/// own limits (the token's expiry, a revoked key, the maximum age) no longer end
/// it, and it kept its socket and its Redis connection for ever. A slow client
/// that goes on reading is not affected.
pub const STALL_LIMIT: Duration = Duration::from_secs(60);

/// The same once the server is stopping. It waits for its open connections, and
/// such a client would hold it until the stop is forced.
const STALL_LIMIT_WHILE_STOPPING: Duration = Duration::from_secs(2);

/// Serve `app` until `shutdown` begins and the open requests are answered.
/// Handlers find the peer's address in `ConnectInfo<SocketAddr>`.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    stall_limit: Duration,
    shutdown: &Shutdown,
) -> io::Result<()> {
    let listener = StallLimited {
        listener,
        limit: stall_limit,
        shutdown: shutdown.clone(),
    };
    let app = app.layer(axum::middleware::map_request(peer_address));
    axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
        .with_graceful_shutdown(shutdown.begun())
        .into_future()
        .await
}

/// axum hands the address over as a type of ours for a listener of ours.
#[derive(Clone, Copy)]
struct Peer(SocketAddr);

impl Connected<IncomingStream<'_, StallLimited>> for Peer {
    fn connect_info(stream: IncomingStream<'_, StallLimited>) -> Self {
        Self(*stream.remote_addr())
    }
}

async fn peer_address(
    ConnectInfo(Peer(address)): ConnectInfo<Peer>,
    mut request: Request,
) -> Request {
    request.extensions_mut().insert(ConnectInfo(address));
    request
}

struct StallLimited {
    listener: TcpListener,
    limit: Duration,
    shutdown: Shutdown,
}

impl Listener for StallLimited {
    type Io = StallLimitedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, address) = Listener::accept(&mut self.listener).await;
        let stream = StallLimitedStream {
            stream,
            limit: self.limit,
            shutdown: self.shutdown.clone(),
            stalled: None,
        };
        (stream, address)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// A connection whose writes fail once the client has taken nothing for `limit`.
struct StallLimitedStream {
    stream: TcpStream,
    limit: Duration,
    shutdown: Shutdown,
    /// Runs while a write is waiting.
    stalled: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl StallLimitedStream {
    fn limited<T>(
        &mut self,
        cx: &mut Context<'_>,
        written: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if written.is_ready() {
            self.stalled = None;
            return written;
        }
        let (limit, shutdown) = (self.limit, &self.shutdown);
        let stalled = self.stalled.get_or_insert_with(|| {
            let stopping = shutdown.begun();
            Box::pin(async move {
                tokio::select! {
                    _ = tokio::time::sleep(limit) => {}
                    _ = async {
                        stopping.await;
                        tokio::time::sleep(STALL_LIMIT_WHILE_STOPPING).await;
                    } => {}
                }
            })
        });
        ready!(stalled.as_mut().poll(cx));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client stopped reading",
        )))
    }
}

impl AsyncRead for StallLimitedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for StallLimitedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.limited(cx, written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.limited(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
