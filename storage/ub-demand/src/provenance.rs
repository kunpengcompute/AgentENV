//! Fingerprint OBMM ranges against the reviewed UBSE metadata schema.
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

const ENGINE_SHA256: &str = "22ce7d2f4309765d18e4df41a8a2941aacd023cac46d8f135aee0cd4a2e19d45";
const ENGINE_BYTES: u64 = 9_704_056;

pub struct Engine {
    proc_path: PathBuf,
    start: String,
    device: u64,
    inode: u64,
}

impl Engine {
    pub fn attest(pid: u32) -> Result<Self> {
        ensure!(pid > 0, "no UBSE engine PID");
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        let start = start_ticks(&proc_path)?;
        let mut executable = File::open(proc_path.join("exe"))?;
        let meta = executable.metadata()?;
        ensure!(
            meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.len() == ENGINE_BYTES,
            "unexpected UBSE executable"
        );
        let mut sha256 = Sha256::new();
        let mut bytes = vec![0; 64 * 1024];
        let mut executable = executable.by_ref().take(ENGINE_BYTES + 1);
        loop {
            let n = executable.read(&mut bytes)?;
            if n == 0 {
                break;
            }
            sha256.update(&bytes[..n]);
        }
        ensure!(
            format!("{:x}", sha256.finalize()) == ENGINE_SHA256,
            "UBSE engine differs from reviewed OBMM origin schema"
        );
        let engine = Self {
            proc_path,
            start,
            device: meta.dev(),
            inode: meta.ino(),
        };
        engine.check()?;
        Ok(engine)
    }

    fn check(&self) -> Result<()> {
        let meta = fs::metadata(self.proc_path.join("exe"))?;
        ensure!(
            start_ticks(&self.proc_path)? == self.start
                && (meta.dev(), meta.ino()) == (self.device, self.inode),
            "UBSE engine identity changed"
        );
        Ok(())
    }

    pub fn origin(&self, segments: &[(OwnedFd, u64)], object: &str, total: u64) -> Result<String> {
        self.check()?;
        let mut logical_offset = 0u64;
        let mut devices = BTreeSet::new();
        let mut topology = Vec::new();
        for (fd, bytes) in segments {
            let fd_path = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
            let path = fd_path.read_link()?;
            let meta = fd_path.metadata()?;
            ensure!(
                meta.file_type().is_char_device() && devices.insert(meta.rdev()),
                "invalid or duplicate OBMM character device"
            );
            let path = path.to_str().context("non-UTF8 OBMM device path")?;
            let name = path
                .strip_prefix("/dev/obmm_shmdev")
                .context("unexpected OBMM region device")?;
            ensure!(
                !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()),
                "invalid OBMM region identifier"
            );
            let number: u64 = name.parse()?;
            let root = PathBuf::from(format!("/sys/devices/obmm/obmm_shmdev{number}"));
            let kind = fs::read_to_string(root.join("type"))?;
            let count: usize = fs::read_to_string(root.join("priv_len"))?.trim().parse()?;
            ensure!(
                (204..=512).contains(&count),
                "unsupported OBMM origin schema size"
            );
            let mut data = Vec::new();
            File::open(root.join("priv"))?
                .take(513)
                .read_to_end(&mut data)?;
            ensure!(
                origin_schema_matches(&data, count),
                "unsupported OBMM origin schema"
            );
            ensure!(
                text(&data[152..204])? == object,
                "OBMM region belongs to a different SDK object"
            );
            let export_node = text(&data[108..124])?.to_string();
            let export_id = match kind.trim() {
                "export" => number,
                "import" => u64::from_le_bytes(data[140..148].try_into().unwrap()),
                _ => anyhow::bail!("OBMM region is neither export nor import"),
            };
            topology.push(Origin {
                export_node,
                export_id,
                logical_offset,
                bytes: *bytes,
            });
            logical_offset = logical_offset
                .checked_add(*bytes)
                .context("UB origin length overflow")?;
        }
        ensure!(
            logical_offset == total && !topology.is_empty(),
            "OBMM origin does not cover the shared pool"
        );
        self.check()?;
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&topology)?)
        ))
    }
}

#[derive(Serialize)]
struct Origin {
    export_node: String,
    export_id: u64,
    logical_offset: u64,
    bytes: u64,
}

fn text(bytes: &[u8]) -> Result<&str> {
    let text = bytes
        .split(|b| *b == 0)
        .next()
        .context("missing origin identity")?;
    ensure!(
        !text.is_empty() && text.is_ascii(),
        "empty or invalid OBMM origin identity"
    );
    Ok(std::str::from_utf8(text)?)
}

fn start_ticks(path: &Path) -> Result<String> {
    Ok(fs::read_to_string(path.join("stat"))?
        .rsplit_once(')')
        .context("invalid UBSE process stat")?
        .1
        .split_whitespace()
        .nth(19)
        .context("missing UBSE process start time")?
        .to_string())
}

// OBMM sysfs exposes either the declared private payload or its fixed 512-byte
// backing buffer. Only the declared prefix is protocol data.
fn origin_schema_matches(data: &[u8], declared: usize) -> bool {
    (204..=512).contains(&declared)
        && (data.len() == declared || data.len() == 512)
        && data.get(2) == Some(&1)
        && data.get(3) == Some(&2)
}

#[cfg(test)]
mod origin_schema_tests {
    use super::origin_schema_matches;

    #[test]
    fn declared_payload_and_fixed_sysfs_buffer() {
        let mut data = vec![0_u8; 512];
        data[2] = 1;
        data[3] = 2;
        assert!(origin_schema_matches(&data, 362));
        assert!(origin_schema_matches(&data[..362], 362));
        assert!(!origin_schema_matches(&data[..361], 362));
        assert!(!origin_schema_matches(&data[..400], 362));
        assert!(!origin_schema_matches(&data, 203));
        assert!(!origin_schema_matches(&data, 513));
        data[3] = 3;
        assert!(!origin_schema_matches(&data, 362));
    }
}
