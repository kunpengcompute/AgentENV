use anyhow::{ensure, Context, Result};
use overlaybd::backend::demand_layout::{DEVICE_BYTES, LOAD_BYTES};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub run: String,
    pub node: String,
    pub owner_node: String,
    pub peer_node: String,
    /// Derived identity, never read from the config file.
    #[serde(skip)]
    pub image_tag: String,
    pub root_socket: PathBuf,
    pub sdk_socket: PathBuf,
    pub tls_client: TlsClient,
    pub tls_server: Option<TlsServer>,
    pub sdk: SdkConfig,
    pub device: DeviceConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsIdentity {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsClient {
    pub endpoint: SocketAddr,
    pub server_name: String,
    pub files: TlsIdentity,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsServer {
    pub listen: SocketAddr,
    pub files: TlsIdentity,
    /// Lowercase SHA-256 of each node's DER-encoded leaf certificate.
    pub peer_cert_sha256: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SdkConfig {
    pub uid: u32,
    pub gid: u32,
    pub region: String,
    pub adapter: PathBuf,
    pub adapter_sha256: String,
    pub state_dir: PathBuf,
    pub logical_budget_bytes: u64,
    pub coverage_limit_bytes: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceConfig {
    pub state_dir: PathBuf,
    pub broker_socket: PathBuf,
    pub reader_uid: u32,
    pub reader_gid: u32,
    pub kernel_release: String,
    pub module_srcversion: String,
    pub boot_id: String,
    pub engine_pid: u32,
    #[serde(default)]
    pub shared_blocks: bool,
    #[serde(default)]
    pub source_repository: Option<PathBuf>,
}

impl Config {
    pub fn owner(&self) -> bool {
        self.node == self.owner_node
    }

    pub fn nodes(&self) -> BTreeSet<String> {
        [self.node.clone(), self.peer_node.clone()].into()
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg: Self = read_config(path)?;
        ensure!(
            cfg.node != cfg.peer_node && cfg.nodes().contains(&cfg.owner_node),
            "exactly two distinct nodes and one owner required"
        );
        for node in cfg.nodes() {
            ensure!(
                !node.is_empty()
                    && node.len() <= 63
                    && node
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "invalid node identity"
            );
        }
        ensure!(
            cfg.run.len() == 32
                && cfg
                    .run
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "run ID must be 32 lowercase hexadecimal digits"
        );
        digest(&cfg.sdk.adapter_sha256)?;
        ensure!(
            cfg.owner() == cfg.tls_server.is_some(),
            "only the owner config may define a coordinator listener"
        );
        if let Some(tls) = &cfg.tls_server {
            ensure!(
                tls.files.key != cfg.tls_client.files.key
                    && tls.files.cert != cfg.tls_client.files.cert,
                "coordinator service and root client require different TLS credentials"
            );
            ensure!(
                tls.peer_cert_sha256
                    .keys()
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    == cfg.nodes(),
                "pin both node certificates"
            );
            for fp in tls.peer_cert_sha256.values() {
                digest(fp)?;
            }
            ensure!(
                tls.peer_cert_sha256.values().collect::<BTreeSet<_>>().len() == 2,
                "each node needs a distinct certificate"
            );
        }
        ensure!(
            cfg.device.shared_blocks,
            "only shared block mode is supported"
        );
        ensure!(
            cfg.owner() == cfg.device.source_repository.is_some(),
            "only owner supplies sourceRepository"
        );
        if let Some(path) = &cfg.device.source_repository {
            ensure!(path.is_absolute(), "invalid managed-layers directory");
        }
        ensure!(
            cfg.sdk.uid != 0 && cfg.sdk.gid != 0,
            "SDK identity must be an ordinary UID and GID"
        );
        for path in [&cfg.root_socket, &cfg.sdk_socket, &cfg.device.broker_socket] {
            ensure!(
                path.is_absolute() && path.as_os_str().as_encoded_bytes().len() < 108,
                "Unix socket path must be absolute and fit sockaddr_un"
            );
        }
        ensure!(
            cfg.root_socket != cfg.sdk_socket
                && cfg.root_socket != cfg.device.broker_socket
                && cfg.sdk_socket != cfg.device.broker_socket,
            "each role requires its own socket"
        );
        cfg.image_tag = derive_image_tag(&cfg)?;
        crate::sdk::validate_budget(cfg.sdk.logical_budget_bytes, cfg.sdk.coverage_limit_bytes)?;
        Ok(cfg)
    }

    /// Shared cache identity bound to the run, budget, and adapter.
    pub fn image_tag(&self) -> &str {
        &self.image_tag
    }
}

fn derive_image_tag(cfg: &Config) -> Result<String> {
    Ok(shared_cache_tag(
        &cfg.run,
        cfg.sdk.logical_budget_bytes,
        &cfg.sdk.adapter_sha256,
    ))
}

fn shared_cache_tag(run: &str, budget: u64, adapter: &str) -> String {
    hex::encode(Sha256::digest(
        format!(
            "shared-block-v2:{run}:{budget}:{DEVICE_BYTES}:{LOAD_BYTES}:{}:{adapter}",
            crate::sdk::POOL_BYTES
        )
        .as_bytes(),
    ))
}

pub fn digest(hash: &str) -> Result<[u8; 32]> {
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid lowercase SHA-256 digest"
    );
    let mut result = [0; 32];
    hex::decode_to_slice(hash, &mut result)?;
    Ok(result)
}

fn read_config<T: DeserializeOwned>(path: &Path) -> Result<T> {
    read_json(open_owned(path, false)?, 1024 * 1024)
}

pub fn read_json<T: DeserializeOwned>(reader: impl Read, limit: u64) -> Result<T> {
    let mut data = Vec::new();
    reader.take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "oversized JSON input");
    Ok(serde_json::from_slice(&data)?)
}

pub fn open_owned(path: &Path, private: bool) -> Result<File> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "unredirected absolute file required: {}",
        path.display()
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let info = file.metadata()?;
    let uid = unsafe { libc::geteuid() };
    let forbidden_mode = if private { 0o077 } else { 0o022 };
    ensure!(
        info.is_file()
            && (info.uid() == 0 || info.uid() == uid)
            && info.mode() & forbidden_mode == 0,
        "untrusted file owner or permissions: {}",
        path.display()
    );
    Ok(file)
}

pub fn check_dir(dir: &Path, uid: u32) -> Result<()> {
    ensure!(
        dir.is_absolute() && dir.canonicalize()? == dir,
        "canonical absolute directory required: {}",
        dir.display()
    );
    let meta = fs::metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0,
        "unprotected directory: {}",
        dir.display()
    );
    for path in dir.ancestors().skip(1) {
        let info = fs::metadata(path)?;
        ensure!(
            (info.uid() == 0 || info.uid() == uid) && info.mode() & 0o022 == 0,
            "unprotected ancestor: {}",
            path.display()
        );
    }
    Ok(())
}

pub fn create_state<T: Serialize>(path: &Path, initial: &T) -> Result<()> {
    check_dir(
        path.parent().context("state path requires a directory")?,
        unsafe { libc::geteuid() },
    )?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .context("new generation requires a fresh journal; existing state needs reconciliation")?;
    write_buffered_json(&mut file, initial)?;
    file.sync_all()?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

// serde_json emits many tiny writes. Buffer them before reaching a real file:
// the shared directory is saved while holding its mutation lock, so one syscall
// per JSON token otherwise stalls every miss behind millions of small writes.
fn write_buffered_json<T: Serialize>(writer: impl Write, value: &T) -> Result<()> {
    let mut buffered = BufWriter::with_capacity(64 * 1024, writer);
    serde_json::to_writer(&mut buffered, value)?;
    buffered.flush()?;
    Ok(())
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    #[test]
    fn shared_capacity_identity_includes_budget_and_adapter() {
        let tag = shared_cache_tag("run", 64u64 << 30, "adapter-a");
        assert_eq!(tag, shared_cache_tag("run", 64u64 << 30, "adapter-a"));
        assert_ne!(tag, shared_cache_tag("run", 128u64 << 30, "adapter-a"));
        assert_ne!(tag, shared_cache_tag("run", 64u64 << 30, "adapter-b"));
        assert_ne!(tag, shared_cache_tag("other", 64u64 << 30, "adapter-a"));
    }

    #[derive(Default)]
    struct CountWrites {
        bytes: Vec<u8>,
        calls: usize,
    }
    impl Write for CountWrites {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn buffered_journal_preserves_bytes_and_bounds_underlying_writes() {
        let value = (0..4000)
            .map(|i| (format!("sha256:{i:064x}:17"), (i, 262144u64)))
            .collect::<BTreeMap<_, _>>();
        let expected = serde_json::to_vec(&value).unwrap();
        assert!(expected.len() > 128 * 1024);
        let mut sink = CountWrites::default();
        write_buffered_json(&mut sink, &value).unwrap();
        assert_eq!(sink.bytes, expected);
        assert!(
            sink.calls <= expected.len() / (64 * 1024) + 2,
            "{} writes for {} bytes",
            sink.calls,
            expected.len()
        );
        struct Fails;
        impl Write for Fails {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(write_buffered_json(Fails, &value).is_err());
    }

    #[test]
    fn buffered_journal_replace_keeps_atomic_failure_and_private_mode() {
        struct FailsSerialization;
        impl Serialize for FailsSerialization {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                use serde::ser::{Error, SerializeSeq};
                let mut seq = serializer.serialize_seq(None)?;
                seq.serialize_element("partial")?;
                Err(S::Error::custom("injected serialization failure"))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.json");
        fs::write(&path, b"old durable state").unwrap();
        assert!(replace_json(&path, &FailsSerialization, 0o600).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old durable state");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let value = vec!["confirmed", "ready"];
        replace_json(&path, &value, 0o600).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            serde_json::to_vec(&value).unwrap()
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

pub fn replace_json<T: Serialize>(path: &Path, value: &T, mode: u32) -> Result<()> {
    let parent = path.parent().context("output path requires a directory")?;
    let temp = parent.join(format!(".agentenv-demand-{}.tmp", uuid::Uuid::now_v7()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)?;
        write_buffered_json(&mut file, value)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
