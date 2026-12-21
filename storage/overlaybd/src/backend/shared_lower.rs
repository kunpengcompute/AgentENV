use super::demand_layout::LOAD_BYTES;
use crate::io::virtual_file::VirtualFile;
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

// Match the broker's short-read capacity. Admission happens before spawning a
// blocking worker, so overload waits asynchronously rather than timing out in
// the broker's socket backlog or exhausting Tokio's blocking worker pool.
fn read_admission() -> Arc<tokio::sync::Semaphore> {
    static READS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    READS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(64)))
        .clone()
}

struct CancelRead(Arc<AtomicBool>);
impl Drop for CancelRead {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn check_read(deadline: Instant, cancelled: &AtomicBool) -> std::io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "shared lower read cancelled",
        ));
    }
    if Instant::now() >= deadline {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "shared lower read deadline",
        ));
    }
    Ok(())
}

// Keep the cursor across socket polling timeouts. Retrying read_exact from its
// original buffer would overwrite a partially received frame with later bytes.
fn read_payload(
    socket: &mut UnixStream,
    mut bytes: &mut [u8],
    deadline: Instant,
    cancelled: &AtomicBool,
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        check_read(deadline, cancelled)?;
        match socket.read(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short shared lower frame",
                ))
            }
            Ok(n) => {
                bytes = &mut bytes[n..];
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_request(
    socket: &mut UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
    cancelled: &AtomicBool,
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        check_read(deadline, cancelled)?;
        match socket.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "short shared lower request",
                ))
            }
            Ok(n) => bytes = &bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockRead {
    pub digest: String,
    pub file_bytes: u64,
    pub offset: u64,
    pub bytes: u32,
}

impl BlockRead {
    pub fn validate(&self) -> Result<()> {
        let hex = self
            .digest
            .strip_prefix("sha256:")
            .context("expected SHA-256")?;
        ensure!(
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "invalid layer digest"
        );
        let end = self
            .offset
            .checked_add(u64::from(self.bytes))
            .context("read overflow")?;
        ensure!(
            self.bytes > 0
                && end <= self.file_bytes
                && self.offset / LOAD_BYTES == (end - 1) / LOAD_BYTES,
            "invalid shared lower range"
        );
        Ok(())
    }

    pub fn block(&self) -> u64 {
        self.offset / LOAD_BYTES
    }
}

pub struct SharedLowerFile {
    digest: String,
    size: u64,
    broker: PathBuf,
    lease: Arc<UnixStream>,
}

// One live consumer lease per broker and daemon process, shared across templates.
// Weak entries keep no sandbox/device alive after its final lower is dropped.
fn shared_lease(
    broker: &Path,
    connect: impl FnOnce(&Path) -> Result<UnixStream>,
) -> Result<Arc<UnixStream>> {
    static LEASES: OnceLock<Mutex<BTreeMap<PathBuf, Weak<UnixStream>>>> = OnceLock::new();
    let mut leases = LEASES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .map_err(|_| anyhow::anyhow!("shared lower lease registry poisoned"))?;
    leases.retain(|_, lease| lease.strong_count() != 0);
    if let Some(lease) = leases.get(broker).and_then(Weak::upgrade) {
        ensure_lease_alive(&lease)?;
        return Ok(lease);
    }
    let lease = Arc::new(connect(broker)?);
    leases.insert(broker.to_path_buf(), Arc::downgrade(&lease));
    Ok(lease)
}

fn connect_lease(broker: &Path) -> Result<UnixStream> {
    let mut lease = UnixStream::connect(broker)?;
    let cred = nix::sys::socket::getsockopt(&lease, nix::sys::socket::sockopt::PeerCredentials)?;
    ensure!(cred.uid() == 0, "shared lower broker must be root");
    lease.set_read_timeout(Some(Duration::from_secs(30)))?;
    lease.set_write_timeout(Some(Duration::from_secs(30)))?;
    lease.write_all(&[0; 4])?;
    let mut status = [0u8; 1];
    lease
        .read_exact(&mut status)
        .context("read shared lower lease acknowledgement")?;
    ensure!(status == [1], "shared lower lease rejected");
    Ok(lease)
}

fn ensure_lease_alive(lease: &UnixStream) -> Result<()> {
    let mut byte = [0u8; 1];
    let alive = unsafe {
        libc::recv(
            lease.as_raw_fd(),
            byte.as_mut_ptr().cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    ensure!(
        alive < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock,
        "shared lower lease ended; reopen sandbox devices for the current service generation"
    );
    Ok(())
}

impl SharedLowerFile {
    pub fn open(digest: String, size: u64, broker: PathBuf) -> Result<Self> {
        BlockRead {
            digest: digest.clone(),
            file_bytes: size,
            offset: 0,
            bytes: 1,
        }
        .validate()?;
        let lease = shared_lease(&broker, connect_lease)?;
        Ok(Self {
            digest,
            size,
            broker,
            lease,
        })
    }
}

#[async_trait]
impl VirtualFile for SharedLowerFile {
    async fn read_at(&self, offset: u64, len: usize) -> Result<Bytes> {
        let len = self.size.saturating_sub(offset).min(len as u64) as usize;
        if len == 0 {
            return Ok(Bytes::new());
        }
        let digest = self.digest.clone();
        let path = self.broker.clone();
        let file_bytes = self.size;
        let lease = self.lease.clone();
        let permit = read_admission().acquire_owned().await?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelRead(cancelled.clone());
        tokio::task::spawn_blocking(move || -> Result<Bytes> {
            let _permit = permit;
            ensure_lease_alive(&lease)?;
            let mut data = vec![0; len];
            let mut done = 0;
            while done < len {
                let at = offset + done as u64;
                let count = (len - done).min((LOAD_BYTES - at % LOAD_BYTES) as usize);
                let req = BlockRead {
                    digest: digest.clone(),
                    file_bytes,
                    offset: at,
                    bytes: count as u32,
                };
                req.validate()?;
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    check_read(deadline, &cancelled)?;
                    ensure_lease_alive(&lease)?;
                    let mut socket = UnixStream::connect(&path)?;
                    let cred = nix::sys::socket::getsockopt(
                        &socket,
                        nix::sys::socket::sockopt::PeerCredentials,
                    )?;
                    ensure!(cred.uid() == 0, "shared lower broker must be root");
                    let timeout = Some(Duration::from_millis(100));
                    socket.set_read_timeout(timeout)?;
                    socket.set_write_timeout(timeout)?;
                    let frame = serde_json::to_vec(&req)?;
                    write_request(
                        &mut socket,
                        &(frame.len() as u32).to_be_bytes(),
                        deadline,
                        &cancelled,
                    )?;
                    write_request(&mut socket, &frame, deadline, &cancelled)?;
                    let mut status = [0u8; 1];
                    read_payload(&mut socket, &mut status, deadline, &cancelled).with_context(
                        || {
                            format!(
                                "read shared lower status digest={} offset={} bytes={}",
                                req.digest, at, count
                            )
                        },
                    )?;
                    if status == [2] {
                        // Only this immutable range may be retried. The original
                        // deadline survives retries; SDK allocation is never retried here.
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    ensure!(status == [1], "shared lower read rejected");
                    read_payload(
                        &mut socket,
                        &mut data[done..done + count],
                        deadline,
                        &cancelled,
                    )
                    .with_context(|| {
                        format!(
                            "read shared lower payload digest={} offset={} bytes={}",
                            req.digest, at, count
                        )
                    })?;
                    break;
                }
                done += count;
            }
            Ok(Bytes::from(data))
        })
        .await?
    }

    #[cfg(feature = "io-uring")]
    fn read_at_with_ctx<'a>(
        &'a self,
        ctx: crate::io::virtual_file::IoCtx<'a>,
        offset: u64,
        len: usize,
    ) -> crate::io::virtual_file::LocalBoxFuture<'a, Result<Bytes>> {
        let _ = ctx;
        Box::pin(self.read_at(offset, len))
    }

    async fn size(&self) -> Result<u64> {
        Ok(self.size)
    }
    async fn write_at(&self, _: u64, _: &[u8]) -> Result<usize> {
        bail!("immutable lower")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_partial_payload_survives_socket_poll_timeouts() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let writer = std::thread::spawn(move || {
            peer.write_all(b"abc").unwrap();
            std::thread::sleep(Duration::from_millis(80));
            peer.write_all(b"def").unwrap();
        });
        let mut data = [0; 6];
        read_payload(
            &mut client,
            &mut data,
            Instant::now() + Duration::from_secs(2),
            &AtomicBool::new(false),
        )
        .unwrap();
        writer.join().unwrap();
        assert_eq!(&data, b"abcdef");
    }

    #[test]
    fn shared_payload_deadline_cancel_and_eof_fail_without_eagain() {
        let (mut client, peer) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let mut data = [0; 1];
        let error = read_payload(
            &mut client,
            &mut data,
            Instant::now() + Duration::from_millis(30),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(
            read_payload(
                &mut client,
                &mut data,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(true)
            )
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::Interrupted
        );
        drop(peer);
        assert_eq!(
            read_payload(
                &mut client,
                &mut data,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(false)
            )
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn shared_read_admission_bounds_workers_and_returns_cancelled_permit() {
        let gate = read_admission();
        let mut held = Vec::new();
        for _ in 0..64 {
            held.push(gate.clone().acquire_owned().await.unwrap());
        }
        let waiting = gate.clone().acquire_owned();
        assert!(tokio::time::timeout(Duration::from_millis(20), waiting)
            .await
            .is_err());
        drop(held.pop());
        let replacement = gate.clone().acquire_owned().await.unwrap();
        assert_eq!(gate.available_permits(), 0);
        drop((held, replacement));
        assert_eq!(gate.available_permits(), 64);
        let cancelled = Arc::new(AtomicBool::new(false));
        drop(CancelRead(cancelled.clone()));
        assert!(cancelled.load(Ordering::Acquire));
    }

    fn request(offset: u64, bytes: u32) -> BlockRead {
        BlockRead {
            digest: format!("sha256:{}", "a".repeat(64)),
            file_bytes: 2 * LOAD_BYTES + 17,
            offset,
            bytes,
        }
    }

    #[test]
    fn shared_55_concurrent_lowers_reuse_and_release_one_consumer_lease() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broker.sock");
        let calls = Arc::new(AtomicUsize::new(0));
        let peers = Arc::new(Mutex::new(Vec::new()));
        let start = Arc::new(Barrier::new(56));
        let mut workers = Vec::new();
        for _ in 0..55 {
            let (path, calls, peers, start) =
                (path.clone(), calls.clone(), peers.clone(), start.clone());
            workers.push(std::thread::spawn(move || {
                start.wait();
                shared_lease(&path, |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let (client, peer) = UnixStream::pair()?;
                    peers.lock().unwrap().push(peer);
                    Ok(client)
                })
                .unwrap()
            }));
        }
        start.wait();
        let leases = workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(leases.iter().all(|lease| Arc::ptr_eq(lease, &leases[0])));
        drop(leases);
        let mut peer = peers.lock().unwrap().pop().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
        // A registry weak reference must not retain a dead generation's lease.
        let (_new, _peer) = {
            let (client, peer) = UnixStream::pair().unwrap();
            let lease = shared_lease(&path, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(client)
            })
            .unwrap();
            (lease, peer)
        };
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn shared_closed_consumer_lease_requires_a_new_generation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broker.sock");
        let (client, peer) = UnixStream::pair().unwrap();
        let lease = shared_lease(&path, |_| Ok(client)).unwrap();
        drop(peer);
        assert!(ensure_lease_alive(&lease).is_err());
        assert!(shared_lease(&path, |_| panic!(
            "must not reconnect a live old-generation lower"
        ))
        .is_err());
    }

    #[test]
    fn shared_ranges_preserve_layer_boundaries() {
        assert!(request(LOAD_BYTES - 1, 1).validate().is_ok());
        assert!(request(LOAD_BYTES - 1, 2).validate().is_err());
        assert!(request(2 * LOAD_BYTES, 17).validate().is_ok());
        assert!(request(2 * LOAD_BYTES, 18).validate().is_err());
        assert!(request(0, 0).validate().is_err());
        assert!(request(u64::MAX, 1).validate().is_err());
        assert_eq!(request(LOAD_BYTES, 1).block(), 1);
        let mut bad = request(0, 1);
        bad.digest = "sha256:../../escape".to_owned();
        assert!(bad.validate().is_err());
    }
}
