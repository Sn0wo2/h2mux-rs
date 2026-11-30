use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use http::Response;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub struct H2Stream {
    receive: h2::RecvStream,
    send: h2::SendStream<Bytes>,
    read_buffer: Bytes,
    write_closed: bool,
}

impl std::fmt::Debug for H2Stream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("H2Stream").finish_non_exhaustive()
    }
}

impl AsyncRead for H2Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        while this.read_buffer.is_empty() {
            let Some(data) = ready!(this.receive.poll_data(cx)) else {
                return Poll::Ready(Ok(()));
            };
            this.read_buffer = data.map_err(io::Error::other)?;
        }
        let length = this.read_buffer.len().min(buf.remaining());
        buf.put_slice(&this.read_buffer.split_to(length));
        this.receive
            .flow_control()
            .release_capacity(length)
            .map_err(io::Error::other)?;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for H2Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        this.send.reserve_capacity(buf.len());
        let Some(capacity) = ready!(this.send.poll_capacity(cx)) else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "h2mux response stream closed",
            )));
        };
        let (data, _) = buf.split_at(capacity.map_err(io::Error::other)?.min(buf.len()));
        this.send
            .send_data(Bytes::copy_from_slice(data), false)
            .map_err(io::Error::other)?;
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.write_closed {
            this.send
                .send_data(Bytes::new(), true)
                .map_err(io::Error::other)?;
            this.write_closed = true;
        }
        Poll::Ready(Ok(()))
    }
}

pub async fn serve<I, C, F>(io: I, max_streams: usize, mut handler: C) -> io::Result<()>
where
    I: AsyncRead + AsyncWrite + Unpin,
    C: FnMut(H2Stream) -> F,
    F: Future<Output = io::Result<()>>,
{
    let mut connection = h2::server::Builder::new()
        .initial_window_size(1 << 20)
        .initial_connection_window_size(1 << 20)
        .max_header_list_size(16 << 10)
        .max_concurrent_streams(max_streams.try_into().unwrap_or(u32::MAX))
        .handshake(io)
        .await
        .map_err(io::Error::other)?;
    let mut stream_tasks = FuturesUnordered::new();
    loop {
        let Some((request, mut respond)) = poll_fn(|cx| {
            while let Poll::Ready(Some(result)) = stream_tasks.poll_next_unpin(cx) {
                if let Err(error) = result {
                    tracing::warn!("h2mux: stream failed: {error:?}");
                }
            }
            connection.poll_accept(cx)
        })
        .await
        .transpose()
        .map_err(io::Error::other)?
        else {
            return Ok(());
        };
        if stream_tasks.len() >= max_streams {
            respond.send_reset(h2::Reason::REFUSED_STREAM);
            continue;
        }
        match respond.send_response(Response::new(()), false) {
            Ok(send) => stream_tasks.push(handler(H2Stream {
                receive: request.into_body(),
                send,
                read_buffer: Bytes::new(),
                write_closed: false,
            })),
            Err(error) => tracing::debug!("h2mux: stream response failed: {error:?}"),
        }
    }
}

pub fn error_response(message: &str) -> Vec<u8> {
    [
        &[0x01],
        unsigned_varint::encode::usize(message.len(), &mut unsigned_varint::encode::usize_buffer()),
        message.as_bytes(),
    ]
    .concat()
}
