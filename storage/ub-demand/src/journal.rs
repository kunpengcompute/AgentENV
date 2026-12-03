//! Durable, bounded incremental records. Existing generations are inspected,
//! never automatically resumed or replayed into SDK/OBMM side effects.
use crate::config::{create_state, replace_json};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;

const MAGIC: &[u8; 8] = b"AEWAL001";
const HEADER_BYTES: u64 = 40;
const MAX_RECORD: usize = 4 * 1024 * 1024;
const CHECKPOINT_RECORDS: u64 = 4096;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Op {
    Put { path: Vec<String>, value: Value },
    SetInsert { field: String, value: u64 },
}
pub fn put(path: &[&str], value: impl Serialize) -> Result<Op> {
    Ok(Op::Put {
        path: path.iter().map(|s| s.to_string()).collect(),
        value: serde_json::to_value(value)?,
    })
}
pub fn insert(field: &str, value: u64) -> Op {
    Op::SetInsert {
        field: field.to_owned(),
        value,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    sequence: u64,
    previous: [u8; 32],
    operations: Vec<Op>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    format: u32,
    base: [u8; 32],
    sequence: u64,
    end: u64,
    chain: [u8; 32],
    state_hash: [u8; 32],
    checksum: [u8; 32],
    state: Value,
}

impl Checkpoint {
    fn seal(&self) -> Result<[u8; 32]> {
        Ok(digest(&serde_json::to_vec(&(
            self.format,
            self.base,
            self.sequence,
            self.end,
            self.chain,
            self.state_hash,
        ))?))
    }
    fn new(base: [u8; 32], sequence: u64, end: u64, chain: [u8; 32], state: Value) -> Result<Self> {
        let state_hash = digest(&serde_json::to_vec(&state)?);
        let mut value = Self {
            format: 1,
            base,
            sequence,
            end,
            chain,
            state_hash,
            checksum: [0; 32],
            state,
        };
        value.checksum = value.seal()?;
        Ok(value)
    }
}

fn digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}
fn wal_path(path: &Path) -> PathBuf {
    path.with_extension("wal")
}
fn checkpoint_path(path: &Path) -> PathBuf {
    path.with_extension("checkpoint.json")
}
fn open_read(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "journal is not a regular file");
    Ok(f)
}
struct FileLock<'a>(&'a File);
impl<'a> FileLock<'a> {
    fn new(file: &'a File, exclusive: bool) -> Result<Self> {
        let mode = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), mode) } == 0 {
                return Ok(Self(file));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
}
impl Drop for FileLock<'_> {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub struct Journal {
    path: PathBuf,
    file: File,
    base: [u8; 32],
    sequence: u64,
    end: u64,
    chain: [u8; 32],
    failed: bool,
    encode_micros: u64,
    append_io_micros: u64,
    checkpoint_running: Arc<AtomicBool>,
}
impl Journal {
    pub fn create(path: &Path, initial: &impl Serialize) -> Result<Self> {
        create_state(path, initial)?;
        let base = digest(&std::fs::read(path)?);
        let mut file = OpenOptions::new()
            .write(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(wal_path(path))
            .context("new generation requires a fresh WAL")?;
        file.write_all(MAGIC)?;
        file.write_all(&base)?;
        file.sync_all()?;
        File::open(path.parent().context("journal parent missing")?)?.sync_all()?;
        Ok(Self {
            path: path.to_owned(),
            file,
            base,
            sequence: 0,
            end: HEADER_BYTES,
            chain: base,
            failed: false,
            encode_micros: 0,
            append_io_micros: 0,
            checkpoint_running: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn append(&mut self, operations: Vec<Op>) -> Result<()> {
        ensure!(
            !self.failed,
            "journal outcome uncertain; reconciliation required"
        );
        let result = (|| -> Result<()> {
            let encode_started = Instant::now();
            let sequence = self
                .sequence
                .checked_add(1)
                .context("journal sequence overflow")?;
            let bytes = serde_json::to_vec(&Record {
                sequence,
                previous: self.chain,
                operations,
            })?;
            ensure!(bytes.len() <= MAX_RECORD, "journal record too large");
            let chain = digest(&bytes);
            // Coalesce the frame too; no JSON-token writes reach the file.
            let mut frame = Vec::with_capacity(bytes.len() + 36);
            frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            frame.extend_from_slice(&bytes);
            frame.extend_from_slice(&chain);
            self.encode_micros = self
                .encode_micros
                .saturating_add(encode_started.elapsed().as_micros().min(u64::MAX as u128) as u64);
            let io_started = Instant::now();
            let _lock = FileLock::new(&self.file, true)?;
            let mut output = &self.file;
            output.write_all(&frame)?;
            self.file.sync_all()?;
            self.append_io_micros = self
                .append_io_micros
                .saturating_add(io_started.elapsed().as_micros().min(u64::MAX as u128) as u64);
            self.end += frame.len() as u64;
            self.sequence = sequence;
            self.chain = chain;
            Ok(())
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    pub fn stats(&self) -> Value {
        serde_json::json!({"records":self.sequence,"walBytes":self.end,"encodeMicros":self.encode_micros,
            "appendIOMicros":self.append_io_micros,"failed":self.failed,
            "checkpointRunning":self.checkpoint_running.load(Ordering::Acquire)})
    }

    /// Clone a consistent state at the same sequence while its caller holds
    /// the state lock. Encoding, checkpoint hashing and disk I/O run outside it.
    /// The WAL is retained; an older checkpoint can never roll state back.
    pub fn checkpoint_if_due<T: Serialize + Clone + Send + 'static>(&self, state: &T) {
        if self.sequence == 0
            || self.sequence % CHECKPOINT_RECORDS != 0
            || self
                .checkpoint_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        let state = state.clone();
        let (path, base, sequence, end, chain, running) = (
            checkpoint_path(&self.path),
            self.base,
            self.sequence,
            self.end,
            self.chain,
            self.checkpoint_running.clone(),
        );
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let state = serde_json::to_value(state)?;
                replace_json(
                    &path,
                    &Checkpoint::new(base, sequence, end, chain, state)?,
                    0o600,
                )
            })();
            if let Err(error) = result {
                eprintln!("journal checkpoint failed; durable WAL retained: {error:#}");
            }
            running.store(false, Ordering::Release);
        });
    }
}

fn apply(state: &mut Value, op: Op) -> Result<()> {
    match op {
        Op::Put { path, value } => {
            ensure!(
                !path.is_empty(),
                "journal cannot replace its immutable identity"
            );
            ensure!(
                !matches!(
                    path[0].as_str(),
                    "run"
                        | "manifest"
                        | "node"
                        | "volume"
                        | "logical_budget_bytes"
                        | "window_bytes"
                ),
                "immutable journal identity update"
            );
            let mut parent = state;
            for key in &path[..path.len() - 1] {
                parent = if parent.is_array() {
                    parent
                        .get_mut(key.parse::<usize>()?)
                        .context("journal array path missing")?
                } else {
                    parent.get_mut(key).context("journal object path missing")?
                };
            }
            let key = path.last().unwrap();
            if let Some(object) = parent.as_object_mut() {
                object.insert(key.clone(), value);
            } else {
                let array = parent
                    .as_array_mut()
                    .context("journal path is not a collection")?;
                let index = key.parse::<usize>()?;
                ensure!(index <= array.len(), "journal array gap");
                if index == array.len() {
                    array.push(value);
                } else {
                    array[index] = value;
                }
            }
        }
        Op::SetInsert { field, value } => {
            ensure!(
                matches!(field.as_str(), "written" | "bindings"),
                "invalid journal set"
            );
            let array = state
                .get_mut(&field)
                .and_then(Value::as_array_mut)
                .context("journal set missing")?;
            // These records are emitted only for successful BTreeSet inserts.
            array.push(Value::from(value));
        }
    }
    Ok(())
}

/// Materialize recorded state without executing any side effects. A partial tail is an
/// error, not permission to replay side effects or discard an uncertain intent.
pub fn inspect(path: &Path) -> Result<Value> {
    let mut initial = Vec::new();
    open_read(path)?.read_to_end(&mut initial)?;
    let mut state: Value = serde_json::from_slice(&initial)?;
    // Legacy generations retain their original full JSON format.
    if !wal_path(path).exists() {
        return Ok(state);
    }
    let mut file = open_read(&wal_path(path))?;
    let lock_file = file.try_clone()?;
    let _lock = FileLock::new(&lock_file, false)?;
    let mut header = [0u8; HEADER_BYTES as usize];
    file.read_exact(&mut header)?;
    let base = digest(&initial);
    ensure!(
        &header[..8] == MAGIC && header[8..] == base,
        "journal base identity differs"
    );
    let (mut sequence, mut chain) = (0, base);
    if checkpoint_path(path).exists() {
        let candidate = (|| -> Result<Checkpoint> {
            let c: Checkpoint = serde_json::from_reader(open_read(&checkpoint_path(path))?)?;
            ensure!(
                c.format == 1
                    && c.base == base
                    && c.sequence > 0
                    && c.end >= HEADER_BYTES + 36
                    && c.end <= file.metadata()?.len(),
                "checkpoint boundary differs"
            );
            ensure!(
                digest(&serde_json::to_vec(&c.state)?) == c.state_hash,
                "checkpoint hash differs"
            );
            ensure!(
                c.seal()? == c.checksum,
                "checkpoint metadata checksum differs"
            );
            for key in [
                "run",
                "manifest",
                "node",
                "volume",
                "logical_budget_bytes",
                "window_bytes",
            ] {
                ensure!(
                    c.state.get(key) == state.get(key),
                    "checkpoint generation differs"
                );
            }
            file.seek(SeekFrom::Start(c.end - 32))?;
            let mut anchor = [0u8; 32];
            file.read_exact(&mut anchor)?;
            ensure!(anchor == c.chain, "checkpoint WAL anchor differs");
            Ok(c)
        })();
        match candidate {
            Ok(c) => {
                state = c.state;
                sequence = c.sequence;
                chain = c.chain;
                file.seek(SeekFrom::Start(c.end))?;
            }
            // The intact full WAL is authoritative if a checkpoint is invalid.
            Err(_) => {
                file.seek(SeekFrom::Start(HEADER_BYTES))?;
            }
        }
    }
    loop {
        let mut length = [0u8; 4];
        if file.read(&mut length[..1])? == 0 {
            break;
        }
        file.read_exact(&mut length[1..])
            .context("incomplete journal frame")?;
        let length = u32::from_be_bytes(length) as usize;
        ensure!(
            length > 0 && length <= MAX_RECORD,
            "invalid journal frame length"
        );
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes)
            .context("incomplete journal payload")?;
        let mut checksum = [0; 32];
        file.read_exact(&mut checksum)
            .context("incomplete journal checksum")?;
        ensure!(digest(&bytes) == checksum, "journal checksum differs");
        let record: Record = serde_json::from_slice(&bytes)?;
        ensure!(
            record.sequence
                == sequence
                    .checked_add(1)
                    .context("journal sequence overflow")?
                && record.previous == chain,
            "journal ordering differs"
        );
        for op in record.operations {
            apply(&mut state, op)?;
        }
        sequence = record.sequence;
        chain = checksum;
    }
    for name in ["bindings", "written"] {
        if let Some(array) = state.get_mut(name).and_then(Value::as_array_mut) {
            array.sort_by_key(|v| v.as_u64());
            array.dedup();
        }
    }
    state
        .as_object_mut()
        .context("journal state must be an object")?
        .insert(
            "_journal".to_owned(),
            serde_json::json!({"format":1,"sequence":sequence,"chain":hex::encode(chain)}),
        );
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_journal_failed_append_cannot_be_retried_as_success() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("state.json");
        let initial = serde_json::json!({"run":"r","units":{}});
        let mut log = Journal::create(&path, &initial).unwrap();
        assert!(log
            .append(vec![
                put(&["units", "1"], "x".repeat(MAX_RECORD + 1)).unwrap()
            ])
            .is_err());
        assert!(log
            .append(vec![put(&["units", "2"], "ready").unwrap()])
            .is_err());
        assert_eq!(inspect(&path).unwrap()["_journal"]["sequence"], 0);
    }
    #[test]
    fn incremental_journal_replays_and_rejects_partial_or_corrupt_tail() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("state.json");
        let initial =
            serde_json::json!({"run":"r","manifest":"m","units":{},"pools":[],"bindings":[]});
        let mut log = Journal::create(&path, &initial).unwrap();
        for i in 0..2000u64 {
            log.append(vec![
                put(&["units", &i.to_string()], i).unwrap(),
                insert("bindings", i),
            ])
            .unwrap();
        }
        let state = inspect(&path).unwrap();
        assert_eq!(state["units"].as_object().unwrap().len(), 2000);
        assert_eq!(state["bindings"].as_array().unwrap().len(), 2000);
        assert_eq!(state["_journal"]["sequence"], 2000);
        assert!(std::fs::metadata(wal_path(&path)).unwrap().len() < 1024 * 1024);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            serde_json::to_vec(&initial).unwrap()
        );
        drop(log);
        let mut f = OpenOptions::new()
            .append(true)
            .open(wal_path(&path))
            .unwrap();
        f.write_all(&[0]).unwrap();
        f.sync_all().unwrap();
        assert!(inspect(&path).is_err());
        f.set_len(f.metadata().unwrap().len() - 1).unwrap();
        drop(f);
        let mut bytes = std::fs::read(wal_path(&path)).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(wal_path(&path), bytes).unwrap();
        assert!(inspect(&path).is_err());
        assert!(Journal::create(&path, &initial).is_err());
    }

    #[test]
    fn incremental_journal_checkpoint_replays_suffix_and_recovers_from_bad_checkpoint() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("state.json");
        let initial = serde_json::json!({"run":"r","units":{}});
        let mut log = Journal::create(&path, &initial).unwrap();
        log.append(vec![put(&["units", "1"], "ready").unwrap()])
            .unwrap();
        let state = serde_json::json!({"run":"r","units":{"1":"ready"}});
        replace_json(
            &checkpoint_path(&path),
            &Checkpoint::new(log.base, log.sequence, log.end, log.chain, state).unwrap(),
            0o600,
        )
        .unwrap();
        log.append(vec![put(&["units", "2"], "intent").unwrap()])
            .unwrap();
        assert_eq!(inspect(&path).unwrap()["units"]["2"], "intent");
        std::fs::write(checkpoint_path(&path), b"corrupt checkpoint").unwrap();
        assert_eq!(inspect(&path).unwrap()["units"]["1"], "ready");
        assert_eq!(inspect(&path).unwrap()["units"]["2"], "intent");
    }
}
