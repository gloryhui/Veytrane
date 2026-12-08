use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use veytrane_transport::error::Result;

pub type TraceSink<'a> = &'a (dyn Fn(NegotiationTrace) + Sync);

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum NegotiationTrace {
    StreamOpen {
        operation: &'static str,
        outcome: &'static str,
        stream_id: Option<u64>,
    },
    FrameIo {
        stream_id: u64,
        operation: &'static str,
        outcome: &'static str,
        offset: usize,
        bytes: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        io_kind: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stream_error_code: Option<u64>,
    },
    SendFin {
        stream_id: u64,
        outcome: &'static str,
    },
    StreamDropped {
        stream_id: u64,
        fin_accepted: bool,
    },
    Timeout {
        stream_id: Option<u64>,
        timeout_ms: u128,
    },
    ConnectionCloseRequested {
        trigger: &'static str,
        code: u32,
    },
    ConnectionSnapshot {
        phase: &'static str,
        close_kind: Option<&'static str>,
        close_code: Option<u64>,
        rtt_us: u128,
        mtu: u16,
        congestion_window: u64,
        sent_packets: u64,
        lost_packets: u64,
        sent_mtu_probes: u64,
        lost_mtu_probes: u64,
        mtu_black_holes: u64,
        sent_datagrams: u64,
        received_datagrams: u64,
        tx: FrameCounts,
        rx: FrameCounts,
    },
}

#[derive(Serialize)]
pub struct FrameCounts {
    acks: u64,
    stream: u64,
    reset_stream: u64,
    stop_sending: u64,
    connection_close: u64,
}

impl From<quinn::FrameStats> for FrameCounts {
    fn from(stats: quinn::FrameStats) -> Self {
        Self {
            acks: stats.acks,
            stream: stats.stream,
            reset_stream: stats.reset_stream,
            stop_sending: stats.stop_sending,
            connection_close: stats.connection_close,
        }
    }
}

impl NegotiationTrace {
    pub(crate) fn snapshot(connection: &quinn::Connection, phase: &'static str) -> Self {
        use quinn::ConnectionError::*;

        // Report categories and codes only. A peer can supply arbitrary reason bytes.
        let (close_kind, close_code) = match connection.close_reason() {
            None => (None, None),
            Some(ApplicationClosed(error)) => (
                Some("peer_application_close"),
                Some(error.error_code.into()),
            ),
            Some(ConnectionClosed(error)) => {
                (Some("peer_transport_close"), Some(error.error_code.into()))
            }
            Some(TransportError(error)) => (Some("transport_error"), Some(error.code.into())),
            Some(VersionMismatch) => (Some("version_mismatch"), None),
            Some(Reset) => (Some("stateless_reset"), None),
            Some(TimedOut) => (Some("idle_timeout"), None),
            Some(LocallyClosed) => (Some("local_close"), None),
            Some(CidsExhausted) => (Some("connection_ids_exhausted"), None),
        };
        let stats = connection.stats();
        Self::ConnectionSnapshot {
            phase,
            close_kind,
            close_code,
            rtt_us: stats.path.rtt.as_micros(),
            mtu: stats.path.current_mtu,
            congestion_window: stats.path.cwnd,
            sent_packets: stats.path.sent_packets,
            lost_packets: stats.path.lost_packets,
            sent_mtu_probes: stats.path.sent_plpmtud_probes,
            lost_mtu_probes: stats.path.lost_plpmtud_probes,
            mtu_black_holes: stats.path.black_holes_detected,
            sent_datagrams: stats.udp_tx.datagrams,
            received_datagrams: stats.udp_rx.datagrams,
            tx: stats.frame_tx.into(),
            rx: stats.frame_rx.into(),
        }
    }

    pub fn close(
        connection: &quinn::Connection,
        sink: Option<TraceSink<'_>>,
        trigger: &'static str,
        reason: &'static [u8],
    ) {
        const CODE: u32 = 3;
        if let Some(sink) = sink {
            sink(Self::snapshot(connection, "before_close"));
            sink(Self::ConnectionCloseRequested {
                trigger,
                code: CODE,
            });
        }
        connection.close(CODE.into(), reason);
        if let Some(sink) = sink {
            sink(Self::snapshot(connection, "after_close"));
        }
    }
}

pub(super) async fn observe_while_pending<F: Future>(
    negotiation: F,
    connection: &quinn::Connection,
    sink: Option<TraceSink<'_>>,
) -> F::Output {
    let Some(sink) = sink else {
        return negotiation.await;
    };
    tokio::pin!(negotiation);
    let started = tokio::time::Instant::now();
    for elapsed_ms in [250, 1_000, 5_000] {
        tokio::select! {
            biased;
            result = &mut negotiation => return result,
            _ = tokio::time::sleep_until(started + Duration::from_millis(elapsed_ms)) => {
                sink(NegotiationTrace::snapshot(connection, "pending"));
            }
        }
    }
    negotiation.await
}

pub(super) fn frame_result<T>(result: &Result<T>) -> &'static str {
    if result.is_ok() { "complete" } else { "error" }
}

pub(super) struct StreamRelease<'a> {
    connection: &'a quinn::Connection,
    sink: TraceSink<'a>,
    stream_id: u64,
    pub(super) fin_accepted: bool,
}

impl<'a> StreamRelease<'a> {
    pub(super) fn new(
        connection: &'a quinn::Connection,
        sink: TraceSink<'a>,
        stream_id: u64,
    ) -> Self {
        Self {
            connection,
            sink,
            stream_id,
            fin_accepted: false,
        }
    }
}

impl Drop for StreamRelease<'_> {
    fn drop(&mut self) {
        // Quinn may queue FIN, STOP_SENDING or RESET_STREAM at handle drop.
        // The snapshot reports frames observed by the connection as of now.
        (self.sink)(NegotiationTrace::StreamDropped {
            stream_id: self.stream_id,
            fin_accepted: self.fin_accepted,
        });
        (self.sink)(NegotiationTrace::snapshot(self.connection, "after_stream"));
    }
}

/// Observe byte counts around the existing frame codec. Offsets start at zero
/// per frame, with the first four bytes belonging to the length prefix.
pub(super) struct TracedStream<'a, T> {
    inner: &'a mut T,
    sink: TraceSink<'a>,
    stream_id: u64,
    operation: &'static str,
    offset: usize,
}

impl<'a, T> TracedStream<'a, T> {
    pub(super) fn new(
        inner: &'a mut T,
        sink: TraceSink<'a>,
        stream_id: u64,
        operation: &'static str,
    ) -> Self {
        let value = Self {
            inner,
            sink,
            stream_id,
            operation,
            offset: 0,
        };
        value.record("start", 0, None);
        value
    }

    pub(super) fn record(&self, outcome: &'static str, bytes: usize, error: Option<&io::Error>) {
        let mut stream_error_code = None;
        let io_kind = error.map(|error| {
            if let Some(quinn::ReadError::Reset(code)) = error
                .get_ref()
                .and_then(|err| err.downcast_ref::<quinn::ReadError>())
            {
                stream_error_code = Some((*code).into());
                return "reset_stream".to_owned();
            }
            if let Some(quinn::WriteError::Stopped(code)) = error
                .get_ref()
                .and_then(|err| err.downcast_ref::<quinn::WriteError>())
            {
                stream_error_code = Some((*code).into());
                return "stop_sending".to_owned();
            }
            format!("{:?}", error.kind())
        });
        (self.sink)(NegotiationTrace::FrameIo {
            stream_id: self.stream_id,
            operation: self.operation,
            outcome,
            offset: self.offset,
            bytes,
            io_kind,
            stream_error_code,
        });
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for TracedStream<'_, T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut *self.inner).poll_read(cx, buf);
        match &result {
            Poll::Ready(Ok(())) => {
                let bytes = buf.filled().len() - before;
                self.record(if bytes == 0 { "eof" } else { "bytes" }, bytes, None);
                self.offset += bytes;
            }
            Poll::Ready(Err(error)) => self.record("io_error", 0, Some(error)),
            Poll::Pending => {}
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TracedStream<'_, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut *self.inner).poll_write(cx, buf);
        match &result {
            Poll::Ready(Ok(bytes)) => {
                self.record("bytes", *bytes, None);
                self.offset += bytes;
            }
            Poll::Ready(Err(error)) => self.record("io_error", 0, Some(error)),
            Poll::Pending => {}
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut *self.inner).poll_flush(cx);
        if let Poll::Ready(Err(error)) = &result {
            self.record("flush_error", 0, Some(error));
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}
