//! Read leases (AR-10): the hub-side handle to one open file on a mediahost.
//!
//! A lease is created by the session manager, announced to the host via
//! OpenRead, and fulfilled when the host's ByteChannel arrives with the
//! matching token. Dropping the lease closes the channel, which is how the
//! host learns the lease ended — no explicit close message.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use kahawai_proto::v1::{ByteChunk, ReadRequest};
use rand_core::{OsRng, RngCore};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

pub type LocalAdmission = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Box<dyn Send + Sync>>> + Send>,
        > + Send
        + Sync,
>;

/// What is asked for at a time. An abandoned HTTP request wastes at most the
/// blocks on their way.
const BLOCK: u64 = 2 * 1024 * 1024;

/// Blocks on their way at once. With one, the link stands idle for a round
/// trip after each. Measured over a simulated 400 Mbit/s link with a 4 ms
/// round trip, as a share of its rate: 62 % for 2 MiB one by one, 67 % for
/// 4 MiB one by one, 75 % for two of 2 MiB, and no more for two of 4 MiB.
const AHEAD: usize = 2;

/// What a mediahost sends at a time (`CHUNK` in its `serve.rs`).
const CHUNK: u64 = 256 * 1024;

/// Chunks held for a reader that has not taken them.
const HELD: usize = AHEAD * (BLOCK / CHUNK) as usize;

/// What the ByteChannel service pumps: the request stream to return to the
/// host, and the sender for its inbound chunks.
pub type LeaseWires = (
    ReceiverStream<Result<ReadRequest, tonic::Status>>,
    mpsc::Sender<ByteChunk>,
);

pub fn new_lease_token() -> String {
    let mut buf = [0u8; 16];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

struct LeaseInner {
    req_tx: mpsc::Sender<Result<ReadRequest, tonic::Status>>,
    chunk_rx: tokio::sync::Mutex<mpsc::Receiver<ByteChunk>>,
}

/// A block that was asked for, and the room kept for it.
struct Coming<'a> {
    room: mpsc::PermitIterator<'a, Result<bytes::Bytes, std::io::Error>>,
    len: u64,
    served: u64,
    /// Short chunks may outnumber the room for them. The last place is kept
    /// for all that is left, never waited for.
    rest: Vec<u8>,
}

impl Coming<'_> {
    fn take(&mut self, data: Vec<u8>) {
        self.served += data.len() as u64;
        if self.room.len() > 1 {
            if let Some(permit) = self.room.next() {
                permit.send(Ok(bytes::Bytes::from(data)));
            }
        } else {
            self.rest.extend_from_slice(&data);
        }
    }

    /// Whether it fell short of what was asked.
    fn finish(&mut self) -> bool {
        if !self.rest.is_empty()
            && let Some(permit) = self.room.next()
        {
            permit.send(Ok(bytes::Bytes::from(std::mem::take(&mut self.rest))));
        }
        self.served < self.len
    }

    fn fail(&mut self, why: String) {
        if let Some(permit) = self.room.next() {
            permit.send(Err(std::io::Error::other(why)));
        }
    }
}

/// Cloneable handle; all clones share one sequential byte channel.
#[derive(Clone)]
pub struct Lease(Arc<LeaseInner>);

impl Lease {
    /// Stream `len` bytes starting at `offset`. Reads are serialized per
    /// lease; an abandoned consumer stops the transfer once the blocks
    /// already asked for are in.
    ///
    /// A block is only requested once there is room to hold all of it, so
    /// what a mediahost sends is always taken off the wire at once. Every
    /// lease of a mediahost shares one HTTP/2 connection, and that has a
    /// receive window of its own (1 MiB by default) next to each stream's:
    /// bytes left unread in one lease count against all of them. A player
    /// that pauses its download with a full buffer, as every player does,
    /// would use up the window, and no other lease could so much as open.
    pub fn read_range(
        &self,
        offset: u64,
        len: u64,
    ) -> ReceiverStream<Result<bytes::Bytes, std::io::Error>> {
        let (out_tx, out_rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(HELD);
        let inner = self.0.clone();
        tokio::spawn(async move {
            let mut chunk_rx = inner.chunk_rx.lock().await;
            let mut next = offset;
            let mut end = offset + len;
            // Answered in the order they were asked.
            let mut coming = VecDeque::with_capacity(AHEAD);
            while next < end || !coming.is_empty() {
                let len = BLOCK.min(end - next);
                tokio::select! {
                    room = out_tx.reserve_many(len.div_ceil(CHUNK) as usize),
                        if next < end && coming.len() < AHEAD =>
                    {
                        let Ok(mut room) = room else {
                            // Consumer went away (seek/abort): ask no more,
                            // and drain what is coming for the next read.
                            end = next;
                            continue;
                        };
                        let request = ReadRequest { offset: next, len };
                        if inner.req_tx.send(Ok(request)).await.is_err() {
                            if let Some(permit) = room.next() {
                                permit.send(Err(std::io::Error::other("byte channel closed")));
                            }
                            return;
                        }
                        next += len;
                        coming.push_back(Coming { room, len, served: 0, rest: Vec::new() });
                    }
                    chunk = chunk_rx.recv(), if !coming.is_empty() => {
                        let Some(block) = coming.front_mut() else { continue };
                        match chunk {
                            Some(c) if !c.error.is_empty() => {
                                block.fail(c.error);
                                return;
                            }
                            Some(c) if c.eof => {
                                let short = block.finish();
                                coming.pop_front();
                                if short {
                                    // File ended short of the request, so
                                    // there is nothing in the blocks after.
                                    end = next;
                                }
                            }
                            Some(c) => block.take(c.data),
                            None => {
                                block.fail("mediahost closed byte channel".into());
                                return;
                            }
                        }
                    }
                }
            }
        });
        ReceiverStream::new(out_rx)
    }
}

impl Lease {
    /// AR-5/AR-11 short-circuit: a lease served by direct file reads —
    /// the all-in-one byte plane is a function call, not a channel. The
    /// serving task speaks the same ReadRequest/ByteChunk protocol so
    /// every consumer of Lease works unchanged.
    pub fn local(path: std::path::PathBuf) -> Lease {
        Self::local_guarded(path, None, None)
    }

    pub fn local_guarded(
        path: std::path::PathBuf,
        admission: Option<LocalAdmission>,
        activity: Option<Box<dyn Send + Sync>>,
    ) -> Lease {
        let (req_tx, mut req_rx) = mpsc::channel::<Result<ReadRequest, tonic::Status>>(4);
        let (chunk_tx, chunk_rx) = mpsc::channel::<ByteChunk>(8);
        tokio::spawn(async move {
            // CPU protection lasts through network waits and idle reads;
            // storage admission below lasts only for filesystem operations.
            let _activity = activity;
            const CHUNK: usize = 256 * 1024;
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            let open_permit = match &admission {
                Some(admit) => match admit().await {
                    Ok(permit) => Some(permit),
                    Err(error) => {
                        let _ = chunk_tx
                            .send(ByteChunk {
                                lease_token: String::new(),
                                offset: 0,
                                data: Vec::new(),
                                eof: false,
                                error: format!("local read admission failed: {error:#}"),
                            })
                            .await;
                        return;
                    }
                },
                None => None,
            };
            let opened = tokio::fs::File::open(&path).await;
            drop(open_permit);
            let mut file = match opened {
                Ok(f) => f,
                Err(e) => {
                    let _ = chunk_tx
                        .send(ByteChunk {
                            lease_token: String::new(),
                            offset: 0,
                            data: Vec::new(),
                            eof: false,
                            error: format!("opening {}: {e}", path.display()),
                        })
                        .await;
                    return;
                }
            };
            let metadata_permit = match &admission {
                Some(admit) => match admit().await {
                    Ok(permit) => Some(permit),
                    Err(error) => {
                        let _ = chunk_tx
                            .send(ByteChunk {
                                lease_token: String::new(),
                                offset: 0,
                                data: Vec::new(),
                                eof: false,
                                error: format!("local metadata admission failed: {error:#}"),
                            })
                            .await;
                        return;
                    }
                },
                None => None,
            };
            let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
            drop(metadata_permit);
            while let Some(Ok(req)) = req_rx.recv().await {
                let end = req.offset.saturating_add(req.len).min(size);
                let mut cur = req.offset.min(size);
                let seek_permit = match &admission {
                    Some(admit) => match admit().await {
                        Ok(permit) => Some(permit),
                        Err(error) => {
                            let _ = chunk_tx
                                .send(ByteChunk {
                                    lease_token: String::new(),
                                    offset: cur,
                                    data: Vec::new(),
                                    eof: false,
                                    error: format!("local seek admission failed: {error:#}"),
                                })
                                .await;
                            return;
                        }
                    },
                    None => None,
                };
                let seek = file.seek(std::io::SeekFrom::Start(cur)).await;
                drop(seek_permit);
                if seek.is_err() {
                    break;
                }
                let mut buf = vec![0u8; CHUNK];
                while cur < end {
                    let read_permit = match &admission {
                        Some(admit) => match admit().await {
                            Ok(permit) => Some(permit),
                            Err(error) => {
                                let _ = chunk_tx
                                    .send(ByteChunk {
                                        lease_token: String::new(),
                                        offset: cur,
                                        data: Vec::new(),
                                        eof: false,
                                        error: format!("local read admission failed: {error:#}"),
                                    })
                                    .await;
                                return;
                            }
                        },
                        None => None,
                    };
                    let want = ((end - cur) as usize).min(CHUNK);
                    let n = match file.read(&mut buf[..want]).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) => {
                            let _ = chunk_tx
                                .send(ByteChunk {
                                    lease_token: String::new(),
                                    offset: cur,
                                    data: Vec::new(),
                                    eof: false,
                                    error: e.to_string(),
                                })
                                .await;
                            return;
                        }
                    };
                    drop(read_permit);
                    if chunk_tx
                        .send(ByteChunk {
                            lease_token: String::new(),
                            offset: cur,
                            data: buf[..n].to_vec(),
                            eof: false,
                            error: String::new(),
                        })
                        .await
                        .is_err()
                    {
                        return; // lease dropped
                    }
                    cur += n as u64;
                }
                if chunk_tx
                    .send(ByteChunk {
                        lease_token: String::new(),
                        offset: cur,
                        data: Vec::new(),
                        eof: true,
                        error: String::new(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Lease(Arc::new(LeaseInner {
            req_tx,
            chunk_rx: tokio::sync::Mutex::new(chunk_rx),
        }))
    }
}

/// Pending leases waiting for their ByteChannel to arrive.
#[derive(Default)]
pub struct Leases {
    pending: Mutex<HashMap<String, oneshot::Sender<Lease>>>,
}

impl Leases {
    /// Register a token, then wait (bounded) for the host's channel.
    pub async fn establish(
        &self,
        token: &str,
        announce: impl std::future::Future<Output = Result<()>>,
    ) -> Result<Lease> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(token.to_string(), tx);
        struct Pending<'a>(&'a Leases, &'a str);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                self.0.pending.lock().unwrap().remove(self.1);
            }
        }
        // Also release the token when the caller cancels during announcement
        // or while waiting for the byte channel.
        let _pending = Pending(self, token);
        if let Err(e) = announce.await {
            return Err(e).context("announcing OpenRead");
        }
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(lease)) => Ok(lease),
            // The file may be fine and the machine busy, so this is about the
            // moment and not the item: a player told otherwise gives up on it.
            Ok(Err(_)) | Err(_) => {
                tracing::warn!("mediahost did not open the byte channel in time");
                Err(anyhow::Error::new(crate::bytes::SourceOffline)
                    .context("mediahost did not open the byte channel in time"))
            }
        }
    }

    /// Called by the ByteChannel service when a host connects with a token.
    /// Returns the wires the service should pump, or None for unknown tokens.
    pub fn fulfill(&self, token: &str) -> Option<LeaseWires> {
        let waiter = self.pending.lock().unwrap().remove(token)?;
        let (req_tx, req_rx) = mpsc::channel(4);
        let (chunk_tx, chunk_rx) = mpsc::channel::<ByteChunk>(8);
        let lease = Lease(Arc::new(LeaseInner {
            req_tx,
            chunk_rx: tokio::sync::Mutex::new(chunk_rx),
        }));
        waiter.send(lease).ok()?;
        Some((ReceiverStream::new(req_rx), chunk_tx))
    }

    /// Serve one ByteChannel: its first chunk names the lease it is for.
    pub async fn accept(
        &self,
        mut inbound: tonic::Streaming<ByteChunk>,
    ) -> Result<ReceiverStream<Result<ReadRequest, tonic::Status>>, tonic::Status> {
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| tonic::Status::invalid_argument("empty byte channel"))?;
        let (req_stream, chunk_tx) = self
            .fulfill(&first.lease_token)
            .ok_or_else(|| tonic::Status::not_found("unknown or expired lease token"))?;
        tokio::spawn(async move {
            while let Ok(Some(chunk)) = inbound.message().await {
                if chunk_tx.send(chunk).await.is_err() {
                    break; // lease dropped
                }
            }
        });
        Ok(req_stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_stream::StreamExt;

    struct CountedOperation(Arc<AtomicUsize>);

    impl Drop for CountedOperation {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The hub's end of the link, as far as bytes go.
    struct Bytes(Arc<Leases>);

    #[tonic::async_trait]
    impl kahawai_proto::v1::mediahost_link_server::MediahostLink for Bytes {
        type LinkStream = ReceiverStream<Result<kahawai_proto::v1::HubToHost, tonic::Status>>;
        type ByteChannelStream = ReceiverStream<Result<ReadRequest, tonic::Status>>;

        async fn link(
            &self,
            _: tonic::Request<tonic::Streaming<kahawai_proto::v1::HostToHub>>,
        ) -> Result<tonic::Response<Self::LinkStream>, tonic::Status> {
            Err(tonic::Status::unimplemented("bytes only"))
        }

        async fn byte_channel(
            &self,
            request: tonic::Request<tonic::Streaming<ByteChunk>>,
        ) -> Result<tonic::Response<Self::ByteChannelStream>, tonic::Status> {
            let requests = self.0.accept(request.into_inner()).await?;
            Ok(tonic::Response::new(requests))
        }
    }

    /// A music player on an album holds two streams it is not reading: the
    /// track that is playing, buffered far enough, and the start of the next.
    #[tokio::test]
    async fn paused_readers_leave_the_link_to_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.flac");
        const LEN: u64 = 32 * 1024 * 1024;
        std::fs::File::create(&path).unwrap().set_len(LEN).unwrap();

        let leases = Arc::new(Leases::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        let service = kahawai_proto::v1::mediahost_link_server::MediahostLinkServer::new(Bytes(
            leases.clone(),
        ));
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let link = tonic::transport::Endpoint::from_shared(hub)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let open = async |token: &'static str| {
            leases
                .establish(token, async {
                    tokio::spawn(kahawai_mediahost::serve::serve_lease(
                        link.clone(),
                        token.into(),
                        Ok(path.clone()),
                    ));
                    Ok(())
                })
                .await
                .unwrap()
        };

        let mut paused = Vec::new();
        for token in ["playing", "next", "a film"] {
            let mut stream = open(token).await.read_range(0, LEN);
            // Into the second block, where a player stops as well as anywhere.
            for _ in 0..9 {
                stream.next().await.unwrap().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            paused.push(stream);
        }

        let read = async {
            let mut stream = open("somebody else").await.read_range(0, LEN);
            let mut got = 0;
            while let Some(chunk) = stream.next().await {
                got += chunk.unwrap().len() as u64;
            }
            got
        };
        let got = tokio::time::timeout(Duration::from_secs(8), read)
            .await
            .expect("paused readers kept another from its bytes");
        assert_eq!(got, LEN);

        // And they go on where they were.
        for mut stream in paused {
            let mut got = 9 * CHUNK;
            while let Some(chunk) = stream.next().await {
                got += chunk.unwrap().len() as u64;
            }
            assert_eq!(got, LEN);
        }
    }

    /// A host may send a block in more pieces than there are places for.
    #[tokio::test]
    async fn short_chunks_arrive_whole_and_in_order() {
        let leases = Leases::default();
        let (lease, wires) = tokio::join!(leases.establish("t", async { Ok(()) }), async {
            leases.fulfill("t").unwrap()
        });
        let (mut requests, chunks) = wires;
        let file: Vec<u8> = (0..BLOCK + 1000).map(|n| (n % 251) as u8).collect();
        let sent = file.clone();
        tokio::spawn(async move {
            while let Some(Ok(request)) = requests.next().await {
                let start = request.offset as usize;
                let asked = &sent[start..start + request.len as usize];
                for (data, eof) in asked
                    .chunks(50_000)
                    .map(|d| (d, false))
                    .chain([(&[][..], true)])
                {
                    let chunk = ByteChunk {
                        data: data.to_vec(),
                        eof,
                        ..Default::default()
                    };
                    chunks.send(chunk).await.unwrap();
                }
            }
        });
        let mut got = Vec::new();
        let mut stream = lease.unwrap().read_range(0, file.len() as u64);
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert!(got == file);
    }

    /// The link must not stand idle for a round trip between blocks, an
    /// abandoned read must leave the lease clean for the next one, and a file
    /// that ends early ends the read.
    #[tokio::test]
    async fn blocks_overlap_and_leave_nothing_behind() {
        let leases = Leases::default();
        let (lease, wires) = tokio::join!(leases.establish("t", async { Ok(()) }), async {
            leases.fulfill("t").unwrap()
        });
        let lease = lease.unwrap();
        let (mut requests, chunks) = wires;
        let answer = async |request: ReadRequest, size: u64| {
            let mut at = request.offset;
            let end = (request.offset + request.len).min(size);
            while at < end {
                let data = vec![(at / CHUNK) as u8; CHUNK.min(end - at) as usize];
                at += data.len() as u64;
                let chunk = ByteChunk {
                    data,
                    ..Default::default()
                };
                chunks.send(chunk).await.unwrap();
            }
            let eof = ByteChunk {
                eof: true,
                ..Default::default()
            };
            chunks.send(eof).await.unwrap();
        };
        let soon = Duration::from_secs(5);

        // Two are asked for before the first is answered, and no third, for
        // which there is no room.
        let abandoned = lease.read_range(0, 10 * BLOCK);
        let first = tokio::time::timeout(soon, requests.next()).await;
        let first = first.unwrap().unwrap().unwrap();
        let second = tokio::time::timeout(soon, requests.next()).await;
        let second = second.expect("one block at a time").unwrap().unwrap();
        assert_eq!((first.offset, second.offset), (0, BLOCK));
        answer(first, u64::MAX).await;
        let third = tokio::time::timeout(Duration::from_millis(100), requests.next()).await;
        assert!(third.is_err(), "asked for more than there is room for");
        drop(abandoned);

        // The next read of the lease gets its own bytes, and stops where the
        // file does: half a block in, with another block already asked for.
        let size = 21 * BLOCK + BLOCK / 2;
        let next = lease.read_range(20 * BLOCK, 10 * BLOCK);
        let serve = async {
            answer(second, u64::MAX).await;
            while let Some(Ok(request)) = requests.next().await {
                assert!(request.offset >= 20 * BLOCK, "asked on after the abort");
                answer(request, size).await;
            }
        };
        let read = async {
            let mut next = next;
            let mut at = 20 * BLOCK;
            while let Some(chunk) = next.next().await {
                let chunk = chunk.unwrap();
                assert_eq!(chunk[0], (at / CHUNK) as u8);
                at += chunk.len() as u64;
            }
            at
        };
        let read = tokio::time::timeout(soon, read);
        tokio::select! {
            at = read => assert_eq!(at.expect("the read never ended"), size),
            () = serve => panic!("the lease closed"),
        }
    }

    #[tokio::test]
    async fn a_stalled_consumer_does_not_hold_local_storage_admission() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.mkv");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(16 * 1024 * 1024).unwrap();

        let active = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicUsize::new(0));
        let admission: LocalAdmission = {
            let active = active.clone();
            let entered = entered.clone();
            Arc::new(move || {
                active.fetch_add(1, Ordering::SeqCst);
                entered.fetch_add(1, Ordering::SeqCst);
                let guard = CountedOperation(active.clone());
                Box::pin(async move { Ok(Box::new(guard) as Box<dyn Send + Sync>) })
            })
        };

        let lease = Lease::local_guarded(path, Some(admission), None);
        // Keep the stream alive without consuming it. Both bounded channels
        // fill, leaving the producer blocked on delivery rather than I/O.
        let _stream = lease.read_range(0, 16 * 1024 * 1024);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if entered.load(Ordering::SeqCst) >= 12 && active.load(Ordering::SeqCst) == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("local producer did not reach downstream backpressure");

        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(entered.load(Ordering::SeqCst) >= 12);
        drop(lease);
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    #[tokio::test]
    async fn a_host_that_does_not_open_is_a_matter_of_the_moment() {
        let leases = Leases::default();
        let given_up = async {
            leases.pending.lock().unwrap().clear();
            Ok(())
        };
        let refused = match leases.establish("late", given_up).await {
            Ok(_) => panic!("opened without a byte channel"),
            Err(error) => error,
        };
        assert!(refused.is::<crate::bytes::SourceOffline>(), "{refused:#}");
    }

    #[tokio::test]
    async fn cancelled_open_releases_token_during_announce_and_channel_wait() {
        for during_announce in [true, false] {
            let leases = Leases::default();
            let (entered, started) = oneshot::channel();
            let mut open = Box::pin(leases.establish("cancelled", async {
                entered.send(()).unwrap();
                if during_announce {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }));
            tokio::select! {
                biased;
                _ = &mut open => panic!("open completed without a byte channel"),
                _ = started => {}
            }
            assert!(leases.pending.lock().unwrap().contains_key("cancelled"));
            drop(open);
            assert!(leases.pending.lock().unwrap().is_empty());
            assert!(leases.fulfill("cancelled").is_none());
        }
    }
}
