use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::{
    encode_datagram_checked, wire, MeshDatagram, MeshError, MeshStream, MeshStreamFrame, RuntimeId,
    StreamRecvHalf, StreamSendHalf, ALPN,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerCounters {
    pub streams_opened: u64,
    pub streams_accepted: u64,
    pub datagrams_sent: u64,
    pub datagrams_received: u64,
}

#[derive(Debug, Default)]
struct PeerCountersInner {
    streams_opened: AtomicU64,
    streams_accepted: AtomicU64,
    datagrams_sent: AtomicU64,
    datagrams_received: AtomicU64,
}

impl PeerCountersInner {
    fn snapshot(&self) -> PeerCounters {
        PeerCounters {
            streams_opened: self.streams_opened.load(Ordering::Relaxed),
            streams_accepted: self.streams_accepted.load(Ordering::Relaxed),
            datagrams_sent: self.datagrams_sent.load(Ordering::Relaxed),
            datagrams_received: self.datagrams_received.load(Ordering::Relaxed),
        }
    }
}

/// Authenticated iroh connection to one peer runtime.
#[derive(Debug, Clone)]
pub struct MeshPeer {
    _endpoint: iroh::Endpoint,
    conn: iroh::endpoint::Connection,
    runtime_id: RuntimeId,
    counters: Arc<PeerCountersInner>,
}

impl MeshPeer {
    pub(crate) fn from_connection(
        endpoint: iroh::Endpoint,
        conn: iroh::endpoint::Connection,
    ) -> Result<Self, MeshError> {
        if conn.alpn() != ALPN {
            return Err(MeshError::Transport(format!(
                "unexpected mesh ALPN {}",
                String::from_utf8_lossy(conn.alpn())
            )));
        }

        Ok(Self {
            _endpoint: endpoint,
            runtime_id: crate::endpoint::runtime_id_from_public_key(conn.remote_id()),
            conn,
            counters: Arc::default(),
        })
    }

    pub fn runtime_id(&self) -> RuntimeId {
        self.runtime_id
    }

    pub fn max_datagram_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
    }

    pub fn counters(&self) -> PeerCounters {
        self.counters.snapshot()
    }

    pub async fn open_bi(&self) -> Result<MeshStream, MeshError> {
        let (send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|err| MeshError::Transport(err.to_string()))?;
        self.counters.streams_opened.fetch_add(1, Ordering::Relaxed);
        Ok(MeshStream::new(
            Box::new(IrohSendHalf(send)),
            Box::new(IrohRecvHalf::new(recv)),
        ))
    }

    pub async fn accept_bi(&self) -> Result<MeshStream, MeshError> {
        let (send, recv) = self
            .conn
            .accept_bi()
            .await
            .map_err(|err| MeshError::Transport(err.to_string()))?;
        self.counters
            .streams_accepted
            .fetch_add(1, Ordering::Relaxed);
        Ok(MeshStream::new(
            Box::new(IrohSendHalf(send)),
            Box::new(IrohRecvHalf::new(recv)),
        ))
    }

    /// Send one datagram. `peer_reads_community` must be false unless the peer
    /// advertises [`wire::COMMUNITY_DATAGRAM_CAPABILITY`].
    pub fn send_datagram(
        &self,
        dgram: &MeshDatagram,
        peer_reads_community: bool,
    ) -> Result<(), MeshError> {
        let max = self
            .conn
            .max_datagram_size()
            .ok_or_else(|| MeshError::Transport("peer does not support QUIC datagrams".into()))?;
        let bytes = encode_datagram_checked(dgram, peer_reads_community, max)?;
        self.conn
            .send_datagram(bytes)
            .map_err(|err| MeshError::Transport(err.to_string()))?;
        self.counters.datagrams_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub async fn recv_datagram(&self) -> Result<MeshDatagram, MeshError> {
        let bytes = self
            .conn
            .read_datagram()
            .await
            .map_err(|err| MeshError::Transport(err.to_string()))?;
        let dgram = wire::decode_datagram(&bytes)?;
        self.counters
            .datagrams_received
            .fetch_add(1, Ordering::Relaxed);
        Ok(dgram)
    }
}

/// Bytes of the length in front of each stream frame.
const FRAME_PREFIX: usize = size_of::<u32>();

struct IrohSendHalf(iroh::endpoint::SendStream);

/// Reads whole frames. [`StreamRecvHalf::recv_frame`] is cancel-safe: callers
/// race it in `select!`, so a frame that has arrived in part stays in `partial`
/// for the next call.
struct IrohRecvHalf {
    recv: iroh::endpoint::RecvStream,
    partial: Vec<u8>,
}

impl IrohRecvHalf {
    fn new(recv: iroh::endpoint::RecvStream) -> Self {
        Self {
            recv,
            partial: Vec::new(),
        }
    }

    /// How many bytes the current frame, with its length prefix, still needs.
    fn missing(&self) -> Result<usize, MeshError> {
        let Some(prefix) = self.partial.first_chunk() else {
            return Ok(FRAME_PREFIX - self.partial.len());
        };
        let len = u32::from_le_bytes(*prefix);
        if len > wire::MAX_STREAM_FRAME {
            return Err(MeshError::FrameTooLarge {
                size: len as usize,
                max: wire::MAX_STREAM_FRAME as usize,
            });
        }
        Ok(FRAME_PREFIX + len as usize - self.partial.len())
    }
}

impl StreamSendHalf for IrohSendHalf {
    fn send_frame(
        &mut self,
        frame: MeshStreamFrame,
    ) -> crate::BoxFuture<'_, Result<(), MeshError>> {
        Box::pin(async move {
            let bytes = wire::encode(&frame)?;
            if bytes.len() > wire::MAX_STREAM_FRAME as usize {
                return Err(MeshError::FrameTooLarge {
                    size: bytes.len(),
                    max: wire::MAX_STREAM_FRAME as usize,
                });
            }
            self.0
                .write_all(&(bytes.len() as u32).to_le_bytes())
                .await
                .map_err(|err| MeshError::Transport(err.to_string()))?;
            self.0
                .write_all(&bytes)
                .await
                .map_err(|err| MeshError::Transport(err.to_string()))?;
            Ok(())
        })
    }

    fn finish(&mut self) -> Result<(), MeshError> {
        self.0
            .finish()
            .map_err(|err| MeshError::Transport(err.to_string()))
    }
}

impl StreamRecvHalf for IrohRecvHalf {
    fn recv_frame(&mut self) -> crate::BoxFuture<'_, Result<Option<MeshStreamFrame>, MeshError>> {
        Box::pin(async move {
            loop {
                let missing = self.missing()?;
                if missing == 0 {
                    let frame = wire::decode(&self.partial[FRAME_PREFIX..]);
                    self.partial.clear();
                    return frame.map(Some);
                }
                match self.recv.read_chunk(missing).await {
                    Ok(Some(bytes)) => self.partial.extend_from_slice(&bytes),
                    Ok(None) if self.partial.is_empty() => return Ok(None),
                    Ok(None) => {
                        return Err(MeshError::Transport("stream ended inside a frame".into()))
                    }
                    Err(err) => return Err(MeshError::Transport(err.to_string())),
                }
            }
        })
    }
}

impl MeshStream {
    /// Assemble a stream from framing halves. Public so consumer crates can
    /// build in-memory streams over stub halves in tests; production streams
    /// only come from the transport (`MeshPeer::open_bi` / accept loop).
    pub fn new(send: Box<dyn StreamSendHalf>, recv: Box<dyn StreamRecvHalf>) -> Self {
        Self { send, recv }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use iroh::SecretKey;
    use tokio::time::timeout;
    use uuid::Uuid;

    use super::*;
    use crate::endpoint::MeshEndpoint;
    use crate::{FencedHeader, GoodbyeReason};

    async fn bind(key: u8) -> MeshEndpoint {
        let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        MeshEndpoint::bind_with_secret_key(SecretKey::from_bytes(&[key; 32]), any)
            .await
            .unwrap()
    }

    /// The relay reads each stream in a `select!` with other events, so a read is
    /// often dropped before its frame is complete.
    #[tokio::test]
    async fn dropped_read_keeps_the_part_of_a_frame_that_has_arrived() {
        let (a, b) = (bind(1).await, bind(2).await);
        let (to_b, accepted) = tokio::join!(a.connect(b.addr()), b.accept());
        let (to_b, to_a) = (to_b.unwrap(), accepted.unwrap().unwrap());
        let frame = MeshStreamFrame::Goodbye {
            fenced: FencedHeader {
                session_id: Uuid::from_u128(7),
                generation: 1,
                owner_runtime_id: b.runtime_id(),
            },
            reason: GoodbyeReason::SessionEnded,
        };
        let body = wire::encode(&frame).unwrap();
        let bytes = [&(body.len() as u32).to_le_bytes()[..], &body].concat();

        let (mut raw, _recv) = to_b.conn.open_bi().await.unwrap();
        raw.write_all(&bytes).await.unwrap();
        let mut stream = to_a.accept_bi().await.unwrap();
        assert_eq!(stream.recv_frame().await.unwrap(), Some(frame.clone()));

        for part in [2, FRAME_PREFIX, FRAME_PREFIX + 3] {
            raw.write_all(&bytes[..part]).await.unwrap();
            let read = timeout(Duration::from_millis(200), stream.recv_frame()).await;
            assert!(read.is_err(), "part={part}: got {read:?}");
            raw.write_all(&bytes[part..]).await.unwrap();
            let read = timeout(Duration::from_secs(5), stream.recv_frame()).await;
            assert_eq!(read.unwrap().unwrap(), Some(frame.clone()), "part={part}");
        }

        raw.write_all(&bytes[..FRAME_PREFIX + 3]).await.unwrap();
        raw.finish().unwrap();
        let read = timeout(Duration::from_secs(5), stream.recv_frame()).await;
        assert!(read.unwrap().is_err(), "the stream ends inside a frame");
    }
}
