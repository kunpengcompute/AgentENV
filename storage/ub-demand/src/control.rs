use crate::config::{check_dir, open_owned, Config, TlsClient, TlsIdentity, TlsServer};
use crate::sdk::PoolDescriptor;
use anyhow::{bail, ensure, Context, Result};
use nix::sys::socket::{self, ControlMessage, ControlMessageOwned, MsgFlags};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, IoSlice, IoSliceMut, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MAX_FRAME: usize = 128 * 1024;
const MAX_FDS: usize = 32;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Unit {
    pub index: u64,
    pub pool: PoolDescriptor,
    pub slot_offset: u64,
    /// Byte length of the final load unit, which is short when the image does
    /// not end on a 256 KiB boundary.
    #[serde(default)]
    pub length: u64,
    pub sha256: String,
    pub origin: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase", deny_unknown_fields)]
pub enum CoordRequest {
    SharedAcquire {
        read: overlaybd::backend::shared_lower::BlockRead,
    },
    Ready,
    Status,
    Stats {
        #[serde(default)]
        indices: Vec<u64>,
    },
    Quiescent,
    Drained {
        pools: Vec<PoolDescriptor>,
        importer_finalized: bool,
    },
    Close,
    Halt,
    Finish,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase", deny_unknown_fields)]
pub enum CoordReply {
    Ready { both_ready: bool, closed: bool },
    Unit { unit: Unit },
    Ack,
    Stats { stats: serde_json::Value },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope<T> {
    pub run: String,
    pub manifest: String,
    pub request: T,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase", deny_unknown_fields)]
pub enum SdkRequest {
    Initialize,
    Attach { pool: PoolDescriptor },
    ReleaseImports,
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdkReply {
    pub pools: Vec<PoolDescriptor>,
    pub finalized: bool,
    #[serde(default)]
    pub lengths: Vec<u64>,
    #[serde(default)]
    pub coverage_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase", deny_unknown_fields)]
pub enum RootRequest {
    Stats,
    Attach {
        pool: PoolDescriptor,
    },
    Fill {
        #[serde(default)]
        read: Option<overlaybd::backend::shared_lower::BlockRead>,
        pool: PoolDescriptor,
        slot_offset: u64,
        index: u64,
    },
    Drain,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<serde_json::Value>,
    pub origin: Option<String>,
    /// Digest of the bytes the owner wrote for a `Fill`. Absent for every other
    /// request. The coordinator trusts this value because the owner is the only
    /// role permitted to read the immutable image.
    #[serde(default)]
    pub sha256: Option<String>,
    /// Byte length actually written for a `Fill`; short only for the final unit.
    #[serde(default)]
    pub length: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "result", content = "body", rename_all = "camelCase")]
enum Response<T> {
    Ok(T),
    Error(String),
}

pub fn send_frame(stream: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_FRAME, "oversized control frame");
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(&data)?;
    stream.flush()?;
    Ok(())
}

pub fn recv_frame<T: DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&length),
        "invalid control frame length"
    );
    let mut data = vec![0; length];
    stream.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

pub fn send_reply<T: Serialize>(stream: &mut impl Write, result: Result<T>) -> Result<()> {
    send_frame(
        stream,
        &match result {
            Ok(value) => Response::Ok(value),
            Err(error) => Response::Error(format!("{error:#}")),
        },
    )
}

pub fn recv_reply<T: DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    match recv_frame(stream)? {
        Response::Ok(value) => Ok(value),
        Response::Error(message) => bail!("peer refused operation: {message}"),
    }
}

pub fn local_listener(path: &Path, gid: u32) -> Result<UnixListener> {
    check_dir(
        path.parent().context("socket needs protected parent")?,
        unsafe { libc::geteuid() },
    )?;
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    if unsafe { libc::geteuid() } == 0 {
        std::os::unix::fs::chown(path, Some(0), Some(gid))?;
    }
    Ok(listener)
}

pub fn local_uid(stream: &UnixStream) -> Result<u32> {
    stream.set_read_timeout(Some(CONTROL_TIMEOUT))?;
    stream.set_write_timeout(Some(CONTROL_TIMEOUT))?;
    Ok(socket::getsockopt(stream, socket::sockopt::PeerCredentials)?.uid())
}

pub fn local_connect(path: &Path, uid: u32) -> Result<UnixStream> {
    check_dir(path.parent().context("socket needs protected parent")?, uid)?;
    let stream = UnixStream::connect(path)?;
    ensure!(local_uid(&stream)? == uid, "unexpected Unix service UID");
    Ok(stream)
}

pub fn find_root(config: &Config, request: RootRequest) -> Result<RootReply> {
    let mut stream = local_connect(&config.root_socket, 0)?;
    send_frame(
        &mut stream,
        &Envelope {
            run: config.run.clone(),
            manifest: config.image_tag().to_owned(),
            request,
        },
    )?;
    recv_reply(&mut stream)
}

pub fn send_fds(stream: &UnixStream, fds: &[RawFd]) -> Result<()> {
    ensure!(
        (1..=MAX_FDS).contains(&fds.len()),
        "invalid UB segment FD count"
    );
    let sent = socket::sendmsg::<()>(
        stream.as_raw_fd(),
        &[IoSlice::new(&[b'F'])],
        &[ControlMessage::ScmRights(fds)],
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    ensure!(sent == 1, "short UB segment FD response");
    Ok(())
}

pub fn recv_fds(stream: &UnixStream, count: usize) -> Result<Vec<OwnedFd>> {
    ensure!(
        (1..=MAX_FDS).contains(&count),
        "invalid UB segment FD count"
    );
    let mut mark = [0];
    let mut iov = [IoSliceMut::new(&mut mark)];
    // Reserve room for all descriptors Linux can install in one SCM_RIGHTS
    // message. Own them before rejecting a malformed count so none leak.
    let mut space = nix::cmsg_space!([RawFd; 253]);
    let msg = socket::recvmsg::<()>(
        stream.as_raw_fd(),
        &mut iov,
        Some(&mut space),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )?;
    let mut fds = Vec::new();
    let mut unexpected = false;
    for ancillary in msg.cmsgs()? {
        if let ControlMessageOwned::ScmRights(raw) = ancillary {
            fds.extend(
                raw.into_iter()
                    .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            );
        } else {
            unexpected = true;
        }
    }
    let valid = msg.bytes == 1
        && !msg
            .flags
            .intersects(MsgFlags::MSG_CTRUNC | MsgFlags::MSG_TRUNC)
        && !unexpected;
    ensure!(
        valid && mark == [b'F'] && fds.len() == count,
        "invalid UB segment FD response"
    );
    Ok(fds)
}

fn chain(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let chain = rustls_pemfile::certs(&mut BufReader::new(open_owned(path, false)?))
        .collect::<std::io::Result<Vec<_>>>()?;
    ensure!(!chain.is_empty(), "missing TLS certificates");
    Ok(chain)
}

fn key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    rustls_pemfile::private_key(&mut BufReader::new(open_owned(path, true)?))?
        .context("missing private TLS key")
}

fn roots(files: &TlsIdentity) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for ca in chain(&files.ca)? {
        roots.add(ca)?;
    }
    Ok(roots)
}

pub struct CoordinatorClient {
    config: Arc<ClientConfig>,
    endpoint: SocketAddr,
    name: ServerName<'static>,
    run: String,
    manifest: String,
}

impl CoordinatorClient {
    pub fn new(client: &TlsClient, run: String, manifest: String) -> Result<Self> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots(&client.files)?)
            .with_client_auth_cert(chain(&client.files.cert)?, key(&client.files.key)?)?;
        Ok(Self {
            config: Arc::new(config),
            endpoint: client.endpoint,
            name: ServerName::try_from(client.server_name.clone())
                .context("invalid coordinator TLS server name")?,
            run,
            manifest,
        })
    }

    pub fn call(&self, request: CoordRequest) -> Result<CoordReply> {
        let socket = TcpStream::connect_timeout(&self.endpoint, CONTROL_TIMEOUT)?;
        socket.set_read_timeout(Some(CONTROL_TIMEOUT))?;
        socket.set_write_timeout(Some(CONTROL_TIMEOUT))?;
        let mut stream = StreamOwned::new(
            ClientConnection::new(self.config.clone(), self.name.clone())?,
            socket,
        );
        send_frame(
            &mut stream,
            &Envelope {
                run: self.run.clone(),
                manifest: self.manifest.clone(),
                request,
            },
        )?;
        recv_reply(&mut stream)
    }
}

pub fn serve_coordinator(
    server: &TlsServer,
    handle: Arc<dyn Fn(&str, Envelope<CoordRequest>) -> Result<CoordReply> + Send + Sync>,
) -> Result<()> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots(&server.files)?),
        provider.clone(),
    )
    .build()?;
    let config = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain(&server.files.cert)?, key(&server.files.key)?)?,
    );
    let fingerprint = Arc::new(
        server
            .peer_cert_sha256
            .iter()
            .map(|(node, sha)| (sha.clone(), node.clone()))
            .collect::<BTreeMap<_, _>>(),
    );
    let listener = TcpListener::bind(server.listen)?;
    let active = Arc::new(PermitPool::new(32));
    for socket in listener.incoming() {
        let socket = socket?;
        {
            let permit = active.acquire()?;
            let (config, fingerprint, handle) =
                (config.clone(), fingerprint.clone(), handle.clone());
            std::thread::spawn(move || {
                let _permit = permit;
                let result = (|| -> Result<()> {
                    socket.set_read_timeout(Some(CONTROL_TIMEOUT))?;
                    socket.set_write_timeout(Some(CONTROL_TIMEOUT))?;
                    let mut stream = StreamOwned::new(ServerConnection::new(config)?, socket);
                    while stream.conn.is_handshaking() {
                        stream.conn.complete_io(&mut stream.sock)?;
                    }
                    let cert = stream
                        .conn
                        .peer_certificates()
                        .and_then(|certs| certs.first())
                        .context("coordinator peer has no certificate")?;
                    let fingerprint_sha = format!("{:x}", Sha256::digest(cert.as_ref()));
                    let node = fingerprint
                        .get(&fingerprint_sha)
                        .context("unrecognized coordinator peer certificate")?;
                    let request = recv_frame(&mut stream)?;
                    send_reply(&mut stream, handle(node, request))
                })();
                if let Err(error) = result {
                    eprintln!("UB coordinator connection ended: {error:#}");
                }
            });
        }
    }
    Ok(())
}

/// Bounded admission with backpressure. Valid connections wait instead of being
/// silently closed when all workers are occupied; the listener/kernel backlog
/// bounds queued connections and worker permits are released on every exit.
pub struct PermitPool {
    limit: usize,
    active: Mutex<usize>,
    available: Condvar,
}

impl PermitPool {
    pub fn new(limit: usize) -> Self {
        assert!(limit > 0);
        Self {
            limit,
            active: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    pub fn acquire(self: &Arc<Self>) -> Result<Permit> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("connection admission lock poisoned"))?;
        while *active >= self.limit {
            active = self
                .available
                .wait(active)
                .map_err(|_| anyhow::anyhow!("connection admission wait poisoned"))?;
        }
        *active += 1;
        Ok(Permit(self.clone()))
    }
}

pub struct Permit(Arc<PermitPool>);

impl Drop for Permit {
    fn drop(&mut self) {
        let mut active = self
            .0
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *active -= 1;
        drop(active);
        self.0.available.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_admission_serves_all_55_waiters_without_exceeding_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Barrier};
        use std::time::{Duration, Instant};
        let pool = Arc::new(PermitPool::new(4));
        let start = Arc::new(Barrier::new(56));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let mut workers = Vec::new();
        for _ in 0..55 {
            let (pool, start, active, peak, tx) = (
                pool.clone(),
                start.clone(),
                active.clone(),
                peak.clone(),
                tx.clone(),
            );
            workers.push(std::thread::spawn(move || {
                start.wait();
                let permit = pool.acquire().unwrap();
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
                active.fetch_sub(1, Ordering::SeqCst);
                drop(permit);
                tx.send(()).unwrap();
            }));
        }
        start.wait();
        let deadline = Instant::now() + Duration::from_secs(10);
        for _ in 0..55 {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!((1..=4).contains(&peak.load(Ordering::SeqCst)));
    }

    #[test]
    fn receives_only_the_declared_number_of_cloexec_descriptors() {
        let (a, b) = UnixStream::pair().unwrap();
        let file = tempfile::tempfile().unwrap();
        send_fds(&a, &[file.as_raw_fd(), file.as_raw_fd()]).unwrap();
        assert!(recv_fds(&b, 1).is_err());
        send_fds(&a, &[file.as_raw_fd()]).unwrap();
        let fds = recv_fds(&b, 1).unwrap();
        let flags = unsafe { libc::fcntl(fds[0].as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }
}
