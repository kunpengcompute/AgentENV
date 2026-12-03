use crate::config::{check_dir, digest, Config};
use crate::control::{
    self, CoordReply, CoordRequest, CoordinatorClient, Envelope, PermitPool, RootReply,
    RootRequest, SdkReply, SdkRequest,
};
use crate::directory::{lock, Directory};
use crate::journal::{self, Journal};
use crate::obmm::{open_device_lower, Obmm, SlotState};
use crate::provenance::Engine;
use crate::sdk::{ArenaSdk, ArenaSdkConfig, PoolDescriptor};
use anyhow::{bail, ensure, Context, Result};
use overlaybd::backend::demand_layout::{DEVICE_BYTES, LOAD_BYTES};
use overlaybd::backend::shared_lower::BlockRead;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Page-aligned heap block for `O_DIRECT` reads.
struct DirectBuffer(*mut u8, usize);

impl DirectBuffer {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the block was allocated with exactly this length.
        unsafe { std::slice::from_raw_parts(self.0, self.1) }
    }

    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and the block is uniquely owned through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.0, self.1) }
    }

    /// Release the aligned block exactly once.
    fn free(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from posix_memalign and is freed once.
            unsafe { libc::free(self.0.cast()) };
            self.0 = std::ptr::null_mut();
        }
    }
}

impl Drop for DirectBuffer {
    fn drop(&mut self) {
        self.free();
    }
}

/// What the owner observed while publishing one load unit.
struct FillOutcome {
    sha256: String,
    bytes: u64,
}

/// Byte range of `index` inside an image of `image_bytes`. The final unit is
/// short whenever the image does not end on a load boundary.
fn shared_address(budget: u64, index: u64) -> Result<(u64, u64, u64)> {
    ensure!(
        budget > 0 && budget.is_multiple_of(LOAD_BYTES),
        "invalid shared cache budget"
    );
    let offset = index
        .checked_mul(LOAD_BYTES)
        .context("shared index overflow")?;
    ensure!(offset < budget, "shared index exceeds configured budget");
    let window = offset / DEVICE_BYTES;
    let start = window * DEVICE_BYTES;
    Ok((window, offset - start, DEVICE_BYTES.min(budget - start)))
}

#[cfg(test)]
mod shared_capacity_tests {
    use super::*;
    #[test]
    fn shared_capacity_crosses_four_and_eight_gib_without_aliasing() {
        let budget = 64u64 << 30;
        let units = DEVICE_BYTES / LOAD_BYTES;
        assert_eq!(
            shared_address(budget, units - 1).unwrap(),
            (0, DEVICE_BYTES - LOAD_BYTES, DEVICE_BYTES)
        );
        assert_eq!(shared_address(budget, units).unwrap(), (1, 0, DEVICE_BYTES));
        assert_eq!(
            shared_address(budget, units * 2).unwrap(),
            (2, 0, DEVICE_BYTES)
        );
        assert_eq!(
            shared_address(budget, budget / LOAD_BYTES - 1).unwrap(),
            (15, DEVICE_BYTES - LOAD_BYTES, DEVICE_BYTES)
        );
        assert!(shared_address(budget, budget / LOAD_BYTES).is_err());
        assert!(shared_address(budget, u64::MAX).is_err());
        assert!(shared_address(0, 0).is_err());
        assert_eq!(
            shared_address(DEVICE_BYTES + crate::sdk::POOL_BYTES, units).unwrap(),
            (1, 0, crate::sdk::POOL_BYTES)
        );
    }
}

fn load_unit(image_bytes: u64, index: u64) -> Result<(u64, u64)> {
    let offset = index
        .checked_mul(LOAD_BYTES)
        .context("load unit offset overflow")?;
    ensure!(offset < image_bytes, "load unit outside image");
    Ok((offset, LOAD_BYTES.min(image_bytes - offset)))
}

#[cfg(test)]
mod lazy_hash_tests {
    use super::*;

    #[test]
    fn load_units_cover_the_image_exactly() {
        let image = LOAD_BYTES * 3 + 4096;
        let units: Vec<(u64, u64)> = (0..4).map(|i| load_unit(image, i).unwrap()).collect();
        assert_eq!(
            units,
            vec![
                (0, LOAD_BYTES),
                (LOAD_BYTES, LOAD_BYTES),
                (LOAD_BYTES * 2, LOAD_BYTES),
                (LOAD_BYTES * 3, 4096),
            ]
        );
        // Every byte of the image belongs to exactly one unit.
        assert_eq!(units.iter().map(|(_, len)| *len).sum::<u64>(), image);
        let mut expected = 0;
        for (offset, length) in units {
            assert_eq!(offset, expected);
            expected += length;
        }
    }

    #[test]
    fn load_unit_rejects_offsets_past_the_image() {
        let image = LOAD_BYTES * 2;
        assert!(load_unit(image, 2).is_err());
        assert!(load_unit(image, u64::MAX).is_err());
        assert!(load_unit(0, 0).is_err());
    }

    #[test]
    fn persistent_sessions_do_not_share_the_short_read_count_limit() {
        let readers = Arc::new(Mutex::new(Readers {
            open: true,
            leases: 1024,
            ..Readers::default()
        }));
        let lease = PersistentLease::acquire(&readers).unwrap();
        assert_eq!(lock(&readers).unwrap().persistent_leases, 1);
        assert_eq!(lock(&readers).unwrap().leases, 1024);
        drop(lease);
        assert_eq!(lock(&readers).unwrap().persistent_leases, 0);
        lock(&readers).unwrap().persistent_leases = 1024;
        assert!(PersistentLease::acquire(&readers).is_err());
        assert_eq!(lock(&readers).unwrap().persistent_leases, 1024);
    }
}

fn wrap<T>(config: &Config, request: T) -> Envelope<T> {
    Envelope {
        run: config.run.clone(),
        manifest: config.image_tag().to_owned(),
        request,
    }
}

fn validate<T>(config: &Config, envelope: Envelope<T>) -> Result<T> {
    ensure!(
        envelope.run == config.run && envelope.manifest == config.image_tag(),
        "local run or image tag differs"
    );
    Ok(envelope.request)
}

fn wait_for<T>(mut action: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match action() {
            Ok(Some(result)) => return Ok(result),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Ok(None) if Instant::now() >= deadline => bail!("peer readiness timed out"),
            _ => thread::sleep(Duration::from_millis(200)),
        }
    }
}

pub fn serve_sdk(config: Arc<Config>) -> Result<()> {
    let listener = control::local_listener(&config.sdk_socket, config.sdk.gid)?;
    let sdk = Arc::new(Mutex::new(ArenaSdk::new(ArenaSdkConfig {
        adapter: config.sdk.adapter.clone(),
        adapter_sha256: config.sdk.adapter_sha256.clone(),
        region: config.sdk.region.clone(),
        state_dir: config.sdk.state_dir.clone(),
        run: config.run.clone(),
        node: config.node.clone(),
        owner_node: config.owner_node.clone(),
        uid: config.sdk.uid,
        gid: config.sdk.gid,
        logical_budget_bytes: config.sdk.logical_budget_bytes,
        coverage_limit_bytes: config.sdk.coverage_limit_bytes,
    })?));
    if let Some(tls_server) = &config.tls_server {
        let directory = Directory::new(config.clone(), sdk.clone())?;
        let config_for_local = config.clone();
        thread::spawn(move || {
            let error = sdk_listener(listener, sdk, config_for_local);
            eprintln!("UB SDK local socket ended: {error:?}");
            // Do not let the coordinator continue allocating after it loses the local SDK socket.
            std::process::exit(1);
        });
        control::serve_coordinator(
            tls_server,
            Arc::new(move |node, req| directory.handle(node, req)),
        )
    } else {
        sdk_listener(listener, sdk, config)
    }
}

fn sdk_listener(
    listener: UnixListener,
    sdk: Arc<Mutex<ArenaSdk>>,
    config: Arc<Config>,
) -> Result<()> {
    for stream in listener.incoming() {
        let mut stream = stream?;
        // Each command is local and bounded; the coordinator never holds the SDK mutex
        // while asking the root helper to attach an already-created pool.
        if let Err(error) = sdk_command(&mut stream, &sdk, &config) {
            eprintln!("UB SDK local command failed: {error:#}");
        }
    }
    Ok(())
}

fn sdk_command(stream: &mut UnixStream, sdk: &Mutex<ArenaSdk>, config: &Config) -> Result<()> {
    ensure!(
        control::local_uid(stream)? == 0,
        "SDK socket accepts only the local root role"
    );
    let request = validate(config, control::recv_frame::<Envelope<SdkRequest>>(stream)?)?;
    let mut retained = None;
    let result = (|| -> Result<SdkReply> {
        let mut sdk = lock(sdk)?;
        let reply = match request {
            SdkRequest::Initialize => {
                sdk.initialize()?;
                SdkReply {
                    pools: Vec::new(),
                    finalized: false,
                    lengths: Vec::new(),
                    coverage_bytes: 0,
                }
            }
            SdkRequest::Attach { pool } => {
                let handle = sdk.attach(&pool)?;
                ensure!(handle.descriptor == pool, "SDK returned a different pool");
                let lengths = handle.segments.iter().map(|s| s.len).collect();
                let coverage_bytes = handle.coverage_bytes;
                retained = Some(handle);
                SdkReply {
                    pools: vec![pool],
                    finalized: false,
                    lengths,
                    coverage_bytes,
                }
            }
            SdkRequest::ReleaseImports => {
                sdk.release_imports()?;
                SdkReply {
                    pools: Vec::new(),
                    finalized: sdk.is_finalized(),
                    lengths: Vec::new(),
                    coverage_bytes: 0,
                }
            }
            SdkRequest::Status => SdkReply {
                pools: sdk.confirmed_pools()?,
                finalized: sdk.is_finalized(),
                lengths: Vec::new(),
                coverage_bytes: 0,
            },
        };
        Ok(reply)
    })();
    control::send_reply(stream, result)?;
    if let Some(handle) = retained {
        control::send_fds(
            stream,
            &handle
                .segments
                .iter()
                .map(|s| s.fd.as_raw_fd())
                .collect::<Vec<_>>(),
        )?;
    }
    Ok(())
}

fn sdk_call(config: &Config, request: SdkRequest) -> Result<(SdkReply, Vec<OwnedFd>)> {
    let attach = matches!(request, SdkRequest::Attach { .. });
    let mut stream = control::local_connect(&config.sdk_socket, config.sdk.uid)?;
    control::send_frame(&mut stream, &wrap(config, request))?;
    let reply: SdkReply = control::recv_reply(&mut stream)?;
    let fds = if attach {
        control::recv_fds(&stream, reply.lengths.len())?
    } else {
        Vec::new()
    };
    Ok((reply, fds))
}

struct RegisteredPool {
    descriptor: PoolDescriptor,
    origin: String,
    segments: Vec<Segment>,
}

struct Segment {
    id: Uuid,
    offset: u64,
    bytes: u64,
    _fd: OwnedFd,
}

#[derive(Clone, Serialize)]
struct DeviceJournal {
    run: String,
    node: String,
    manifest: String,
    volume: Uuid,
    logical_budget_bytes: u64,
    window_bytes: u64,
    phase: &'static str,
    detail: String,
    pools: BTreeMap<String, PoolDescriptor>,
    pool_segments: BTreeMap<String, Vec<Uuid>>,
    bindings: BTreeSet<u64>,
    written: BTreeSet<u64>,
    volumes: BTreeMap<u64, Uuid>,
}

fn device_journal_ops(entry: &DeviceJournal) -> Result<Vec<journal::Op>> {
    let mut ops = vec![
        journal::put(&["phase"], entry.phase)?,
        journal::put(&["detail"], &entry.detail)?,
    ];
    match entry.phase {
        "fill_intent" => ops.push(journal::insert(
            "written",
            entry
                .detail
                .split(':')
                .next()
                .context("fill index missing")?
                .parse()?,
        )),
        "unit_bound" => ops.push(journal::insert("bindings", entry.detail.parse()?)),
        "attach_intent" => ops.push(journal::put(
            &["pools", &entry.detail],
            entry
                .pools
                .get(&entry.detail)
                .context("pool intent missing")?,
        )?),
        "register_segment_intent" => {
            let id = Uuid::parse_str(&entry.detail)?;
            let (pool, segments) = entry
                .pool_segments
                .iter()
                .find(|(_, s)| s.last() == Some(&id))
                .context("segment intent missing")?;
            ops.push(journal::put(&["pool_segments", pool], segments)?);
        }
        "create_shared_volume_intent" => ops.push(journal::put(&["volumes"], &entry.volumes)?),
        _ => {}
    }
    Ok(ops)
}

#[cfg(test)]
mod device_journal_tests {
    use super::*;
    #[test]
    fn incremental_device_journal_retains_fill_binding_pool_and_window_intents() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("root.json");
        let volume = Uuid::now_v7();
        let mut state = DeviceJournal {
            run: "r".into(),
            node: "m".into(),
            manifest: "tag".into(),
            volume,
            logical_budget_bytes: 64u64 << 30,
            window_bytes: DEVICE_BYTES,
            phase: "preparing",
            detail: String::new(),
            pools: BTreeMap::new(),
            pool_segments: BTreeMap::new(),
            bindings: BTreeSet::new(),
            written: BTreeSet::new(),
            volumes: [(0, volume)].into_iter().collect(),
        };
        let mut wal = Journal::create(&path, &state).unwrap();
        let pool = Uuid::now_v7().to_string();
        state.pools.insert(
            pool.clone(),
            PoolDescriptor {
                run: "r".into(),
                owner_node: "m".into(),
                pool_uuid: pool.clone(),
                object_name: format!("aenv_{}", "a".repeat(32)),
                bytes: crate::sdk::POOL_BYTES,
            },
        );
        state.phase = "attach_intent";
        state.detail = pool.clone();
        wal.append(device_journal_ops(&state).unwrap()).unwrap();
        let segment = Uuid::now_v7();
        state.pool_segments.insert(pool, vec![segment]);
        state.phase = "register_segment_intent";
        state.detail = segment.to_string();
        wal.append(device_journal_ops(&state).unwrap()).unwrap();
        state.volumes.insert(1, Uuid::now_v7());
        state.phase = "create_shared_volume_intent";
        state.detail = "1".into();
        wal.append(device_journal_ops(&state).unwrap()).unwrap();
        state.written.insert(16384);
        state.phase = "fill_intent";
        state.detail = "16384:segment:0".into();
        wal.append(device_journal_ops(&state).unwrap()).unwrap();
        state.bindings.insert(16384);
        state.phase = "unit_bound";
        state.detail = "16384".into();
        wal.append(device_journal_ops(&state).unwrap()).unwrap();
        let mut replay = journal::inspect(&path).unwrap();
        replay.as_object_mut().unwrap().remove("_journal");
        assert_eq!(replay, serde_json::to_value(&state).unwrap());
    }
}

struct DeviceState {
    journal: DeviceJournal,
    wal: Journal,
    shared_windows: BTreeMap<u64, (Uuid, Arc<File>)>,
    pools: BTreeMap<String, RegisteredPool>,
    shared_bindings: BTreeMap<(String, u64), (u64, u64)>,
    faulted: bool,
    draining: bool,
    drain_receipt: Option<(Vec<PoolDescriptor>, bool)>,
}

#[derive(Default)]
struct Readers {
    open: bool,
    leases: usize,
    persistent_leases: usize,
    shared_file: Option<Arc<File>>,
}

struct Lease(Arc<Mutex<Readers>>);

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut readers) = self.0.lock() {
            readers.leases -= 1;
        }
    }
}

// Persistent consumer sessions and bounded short reads have separate budgets.
// Readers::leases still counts both, so drain cannot destroy an active device.
struct PersistentLease(Arc<Mutex<Readers>>);

impl PersistentLease {
    fn acquire(readers: &Arc<Mutex<Readers>>) -> Result<Self> {
        let mut state = lock(readers)?;
        ensure!(state.open, "shared lower admission closed");
        ensure!(
            state.persistent_leases < 1024,
            "shared lower consumer session limit reached"
        );
        state.persistent_leases += 1;
        Ok(Self(readers.clone()))
    }
}

impl Drop for PersistentLease {
    fn drop(&mut self) {
        let mut readers = self.0.lock().unwrap_or_else(|error| error.into_inner());
        readers.persistent_leases -= 1;
    }
}

struct Device {
    config: Arc<Config>,
    repository: Option<File>,
    shared_reads: AtomicU64,
    shared_hot_reads: AtomicU64,
    shared_bytes: AtomicU64,
    source_direct_reads: AtomicU64,
    source_direct_bytes: AtomicU64,
    engine: Engine,
    obmm: Obmm,
    volume: Uuid,
    /// Configured shared cache address budget.
    image_bytes: u64,
    coordinator: CoordinatorClient,
    state: Mutex<DeviceState>,
    readers: Arc<Mutex<Readers>>,
    stop: AtomicBool,
    drain_gate: Mutex<()>,
}

impl Device {
    fn phase(&self, state: &mut DeviceState, phase: &'static str, detail: String) -> Result<()> {
        state.journal.phase = phase;
        state.journal.detail = detail;
        let result = (|| -> Result<()> {
            let ops = device_journal_ops(&state.journal)?;
            state.wal.append(ops)?;
            state.wal.checkpoint_if_due(&state.journal);
            Ok(())
        })();
        if result.is_err() {
            state.faulted = true;
        }
        result
    }

    fn shared_window(&self, state: &mut DeviceState, index: u64) -> Result<(Uuid, Arc<File>, u64)> {
        let (window, local, bytes) = shared_address(self.image_bytes, index)?;
        if !state.shared_windows.contains_key(&window) {
            ensure!(
                !state.journal.volumes.contains_key(&window),
                "shared volume creation outcome uncertain"
            );
            let volume = Uuid::now_v7();
            state.journal.volumes.insert(window, volume);
            self.phase(
                state,
                "create_shared_volume_intent",
                format!("{window}:{volume}:{bytes}"),
            )?;
            self.obmm.create_sparse(volume, bytes)?;
            let status = self.obmm.query(volume)?;
            let file = Arc::new(open_device_lower(&status, bytes)?);
            state.shared_windows.insert(window, (volume, file));
            self.phase(state, "shared_volume_created", window.to_string())?;
        }
        let (volume, file) = state
            .shared_windows
            .get(&window)
            .context("shared window missing")?;
        Ok((*volume, file.clone(), local))
    }

    fn fault(&self, error: &anyhow::Error) {
        if let Ok(mut state) = self.state.lock() {
            state.faulted = true;
            let _ = self.phase(&mut state, "uncertain", format!("{error:#}"));
        }
        if let Ok(mut readers) = self.readers.lock() {
            readers.open = false;
        }
    }

    fn attach_pool(&self, state: &mut DeviceState, pool: &PoolDescriptor) -> Result<String> {
        ensure!(
            !state.faulted && !state.draining,
            "device no longer admits pool registration"
        );
        if let Some(existing) = state.pools.get(&pool.pool_uuid) {
            ensure!(&existing.descriptor == pool, "pool identity changed");
            return Ok(existing.origin.clone());
        }
        ensure!(
            !state.journal.pools.contains_key(&pool.pool_uuid),
            "pool attach outcome uncertain"
        );
        ensure!(
            pool.run == self.config.run
                && pool.owner_node == self.config.owner_node
                && pool.bytes == crate::sdk::POOL_BYTES,
            "foreign pool descriptor"
        );
        let pool_id = Uuid::parse_str(&pool.pool_uuid)?;
        state
            .journal
            .pools
            .insert(pool.pool_uuid.clone(), pool.clone());
        self.phase(state, "attach_intent", pool.pool_uuid.clone())?;
        let (reply, fds) = sdk_call(&self.config, SdkRequest::Attach { pool: pool.clone() })?;
        ensure!(
            reply.pools.as_slice() == [pool.clone()]
                && reply
                    .lengths
                    .iter()
                    .try_fold(0u64, |sum, bytes| sum.checked_add(*bytes))
                    == Some(pool.bytes),
            "SDK pool coverage or identity differs"
        );
        ensure!(
            reply.coverage_bytes >= pool.bytes
                && reply.coverage_bytes <= self.config.sdk.coverage_limit_bytes,
            "SDK pool outside accepted backing range"
        );
        let segments = fds.into_iter().zip(reply.lengths).collect::<Vec<_>>();
        let origin = self
            .engine
            .origin(&segments, &pool.object_name, pool.bytes)?;
        let mut registered = Vec::with_capacity(segments.len());
        let mut offset = 0;
        for (i, (fd, bytes)) in segments.into_iter().enumerate() {
            ensure!(
                bytes > 0 && bytes.is_multiple_of(LOAD_BYTES),
                "UB segment cannot fit stable load units"
            );
            let mut hash = Sha256::new();
            hash.update(pool_id.as_bytes());
            hash.update((i as u64).to_be_bytes());
            let mut id = [0_u8; 16];
            id.copy_from_slice(&hash.finalize()[..16]);
            id[6] = (id[6] & 0x0f) | 0x80;
            id[8] = (id[8] & 0x3f) | 0x80;
            let id = Uuid::from_bytes(id);
            state
                .journal
                .pool_segments
                .entry(pool.pool_uuid.clone())
                .or_default()
                .push(id);
            self.phase(state, "register_segment_intent", id.to_string())?;
            self.obmm
                .create_pool(id, fd.as_fd(), 0, bytes, self.config.owner())?;
            registered.push(Segment {
                id,
                offset,
                bytes,
                _fd: fd,
            });
            offset += bytes;
        }
        state.pools.insert(
            pool.pool_uuid.clone(),
            RegisteredPool {
                descriptor: pool.clone(),
                origin: origin.clone(),
                segments: registered,
            },
        );
        self.phase(state, "pool_registered", pool.pool_uuid.clone())?;
        Ok(origin)
    }

    fn slot(&self, state: &DeviceState, pool: &PoolDescriptor, offset: u64) -> Result<(Uuid, u64)> {
        let entry = state
            .pools
            .get(&pool.pool_uuid)
            .context("pool is not registered")?;
        ensure!(
            &entry.descriptor == pool && offset.is_multiple_of(LOAD_BYTES),
            "pool or slot differs"
        );
        for segment in &entry.segments {
            if offset >= segment.offset
                && offset
                    .checked_add(LOAD_BYTES)
                    .is_some_and(|end| end <= segment.offset + segment.bytes)
            {
                return Ok((segment.id, offset - segment.offset));
            }
        }
        bail!("slot lies outside authenticated segments")
    }

    /// Read one aligned load unit from the owner's immutable image, hash it at
    /// runtime and publish it into UB. Returns the digest and length so the
    /// coordinator can hand them to the importing node without a prepared
    /// manifest.
    fn fill(
        &self,
        state: &mut DeviceState,
        pool: &PoolDescriptor,
        offset: u64,
        index: u64,
        source_data: Option<Vec<u8>>,
    ) -> Result<FillOutcome> {
        ensure!(
            self.config.owner() && !state.faulted && !state.draining,
            "only an active owner may fill a slot"
        );
        let (unit_offset, unit_bytes) = load_unit(self.image_bytes, index)?;
        let (segment, local_offset) = self.slot(state, pool, offset)?;
        ensure!(
            state.journal.written.insert(index),
            "existing fill outcome cannot be replayed"
        );
        self.phase(
            state,
            "fill_intent",
            format!("{index}:{segment}:{local_offset}"),
        )?;
        let data = source_data.context("shared fill requires source data")?;
        ensure!(
            data.len() == LOAD_BYTES as usize,
            "unexpected layer block fill"
        );
        let hash: [u8; 32] = Sha256::digest(&data).into();
        self.obmm.fill_slot(segment, local_offset, &data, hash)?;
        let status = self.obmm.query_slot(segment, local_offset)?;
        ensure!(
            status.state == SlotState::Ready && status.bytes == unit_bytes && status.sha256 == hash,
            "owner fill did not verify"
        );
        self.phase(state, "slot_verified", index.to_string())?;
        Ok(FillOutcome {
            sha256: hex::encode(hash),
            bytes: unit_bytes,
        })
    }

    fn drain(&self) -> Result<()> {
        let _gate = lock(&self.drain_gate)?;
        let prior = lock(&self.state)?.drain_receipt.clone();
        if let Some((pools, importer_finalized)) = prior {
            ensure!(
                matches!(
                    self.coordinator.call(CoordRequest::Drained {
                        pools,
                        importer_finalized
                    })?,
                    CoordReply::Ack
                ),
                "drain acknowledgement missing"
            );
            return Ok(());
        }
        ensure!(
            matches!(
                self.coordinator.call(CoordRequest::Status)?,
                CoordReply::Ready { closed: true, .. }
            ),
            "close coordinator admission after stopping both nodes' sandboxes before drain"
        );
        ensure!(
            lock(&self.readers)?.shared_file.is_some()
                || lock(&self.state)?.journal.phase == "serving",
            "device startup has not completed"
        );
        {
            let mut readers = lock(&self.readers)?;
            readers.open = false;
            ensure!(
                readers.leases == 0,
                "close the sandbox ublk devices and retry; DAX descriptors are still leased"
            );
        }
        if self.config.device.shared_blocks {
            ensure!(
                matches!(
                    self.coordinator.call(CoordRequest::Quiescent)?,
                    CoordReply::Ack
                ),
                "directory still has in-flight fills"
            );
        }
        if let Err(error) = self.drain_local() {
            self.fault(&error);
            return Err(error.context("partial teardown retained; reconcile the device journal"));
        }
        let (pools, importer_finalized) = lock(&self.state)?
            .drain_receipt
            .clone()
            .context("drain receipt missing")?;
        ensure!(
            matches!(
                self.coordinator.call(CoordRequest::Drained {
                    pools,
                    importer_finalized
                })?,
                CoordReply::Ack
            ),
            "drain acknowledgement missing"
        );
        Ok(())
    }

    fn drain_local(&self) -> Result<()> {
        ensure!(!lock(&self.state)?.faulted, "local state uncertain");
        let volumes: Vec<_> = lock(&self.state)?
            .journal
            .volumes
            .values()
            .copied()
            .collect();
        for id in &volumes {
            ensure!(
                self.obmm.query(*id)?.active_io == 0,
                "OBMM window still has active reads"
            );
        }
        if self.config.device.shared_blocks {
            eprintln!(
                "UB_SHARED_READS node={} reads={} local_hot_reads={} bytes={}",
                self.config.node,
                self.shared_reads.load(Ordering::Relaxed),
                self.shared_hot_reads.load(Ordering::Relaxed),
                self.shared_bytes.load(Ordering::Relaxed)
            );
        }
        self.stop.store(true, Ordering::Release);
        let mut state = lock(&self.state)?;
        ensure!(!state.faulted, "miss completion could not be confirmed");
        state.draining = true;
        self.phase(&mut state, "drain_intent", String::new())?;
        lock(&self.readers)?.shared_file.take();
        state.shared_windows.clear();
        for id in volumes {
            let volume = self.obmm.query(id)?;
            ensure!(
                volume.active_io == 0 && volume.openers == 0,
                "OBMM window still has openers or reads"
            );
            self.phase(&mut state, "destroy_volume_intent", id.to_string())?;
            self.obmm.destroy(&volume)?;
        }
        let segments: Vec<_> = state
            .pools
            .values()
            .flat_map(|pool| pool.segments.iter().map(|s| s.id))
            .collect();
        for id in segments {
            self.phase(&mut state, "destroy_pool_segment_intent", id.to_string())?;
            self.obmm.destroy_pool(id)?;
        }
        state.pools.clear();
        let (sdk, _) = sdk_call(&self.config, SdkRequest::Status)?;
        let importer = !self.config.owner();
        if importer {
            self.phase(&mut state, "release_imports_intent", String::new())?;
            ensure!(
                sdk_call(&self.config, SdkRequest::ReleaseImports)?
                    .0
                    .finalized,
                "SDK importer did not confirm retirement"
            );
        }
        state.drain_receipt = Some((sdk.pools, importer));
        self.phase(&mut state, "drained", String::new())?;
        Ok(())
    }
}

fn verify_machine(config: &Config) -> Result<()> {
    ensure!(
        unsafe { libc::getuid() == 0 && libc::geteuid() == 0 },
        "OBMM helper requires a privileged host service"
    );
    ensure!(
        std::env::consts::ARCH == "aarch64",
        "stable UB device requires ARM64 Linux"
    );
    let release = fs::read_to_string("/proc/sys/kernel/osrelease")?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let srcversion = fs::read_to_string("/sys/module/obmm/srcversion")?;
    ensure!(
        release.trim() == config.device.kernel_release
            && boot.trim() == config.device.boot_id
            && srcversion.trim() == config.device.module_srcversion,
        "boot, kernel, or OBMM driver does not match this deployment"
    );
    Ok(())
}

pub fn serve_root(config: Arc<Config>) -> Result<()> {
    verify_machine(&config)?;
    check_dir(&config.device.state_dir, 0)?;
    let image_bytes = config.sdk.logical_budget_bytes;
    let volume = Uuid::now_v7();
    let journal_path = config.device.state_dir.join("root.json");
    let journal = DeviceJournal {
        run: config.run.clone(),
        node: config.node.clone(),
        manifest: config.image_tag().to_owned(),
        volume,
        logical_budget_bytes: image_bytes,
        window_bytes: DEVICE_BYTES,
        phase: "preparing",
        detail: String::new(),
        pools: BTreeMap::new(),
        pool_segments: BTreeMap::new(),
        bindings: BTreeSet::new(),
        written: BTreeSet::new(),
        volumes: [(0, volume)].into_iter().collect(),
    };
    let wal = Journal::create(&journal_path, &journal)?;
    let engine = Engine::attest(config.device.engine_pid)?;
    let obmm = Obmm::open()?;
    let coordinator = CoordinatorClient::new(
        &config.tls_client,
        config.run.clone(),
        config.image_tag().to_owned(),
    )?;
    let control = control::local_listener(&config.root_socket, config.sdk.gid)?;
    let broker = control::local_listener(&config.device.broker_socket, config.device.reader_gid)?;
    let device = Arc::new(Device {
        config: config.clone(),
        repository: config
            .device
            .source_repository
            .as_ref()
            .map(open_repository)
            .transpose()?,
        shared_reads: AtomicU64::new(0),
        shared_hot_reads: AtomicU64::new(0),
        shared_bytes: AtomicU64::new(0),
        source_direct_reads: AtomicU64::new(0),
        source_direct_bytes: AtomicU64::new(0),
        engine,
        obmm,
        volume,
        image_bytes,
        coordinator,
        state: Mutex::new(DeviceState {
            journal,
            wal,
            shared_windows: BTreeMap::new(),
            shared_bindings: BTreeMap::new(),
            pools: BTreeMap::new(),
            faulted: false,
            draining: false,
            drain_receipt: None,
        }),
        readers: Default::default(),
        stop: AtomicBool::new(false),
        drain_gate: Mutex::new(()),
    });
    let control_device = device.clone();
    thread::spawn(move || root_listener(control, control_device));
    let result = (|| -> Result<()> {
        wait_for(|| {
            sdk_call(&config, SdkRequest::Status).map(|(reply, _)| (!reply.finalized).then_some(()))
        })?;
        sdk_call(&config, SdkRequest::Initialize)?;
        {
            let mut state = lock(&device.state)?;
            device.phase(&mut state, "create_volume_intent", volume.to_string())?;
            let initial_bytes = if config.device.shared_blocks {
                device.image_bytes.min(DEVICE_BYTES)
            } else {
                device.image_bytes
            };
            device.obmm.create_sparse(volume, initial_bytes)?;
        }
        let status = device.obmm.query(volume)?;
        wait_for(|| match device.coordinator.call(CoordRequest::Ready)? {
            CoordReply::Ready {
                both_ready,
                closed: false,
            } => Ok(both_ready.then_some(())),
            _ => bail!("coordinator admission closed before device startup"),
        })?;
        if config.device.shared_blocks {
            let mut readers = lock(&device.readers)?;
            let file = Arc::new(open_device_lower(
                &status,
                device.image_bytes.min(DEVICE_BYTES),
            )?);
            readers.shared_file = Some(file.clone());
            readers.open = true;
            drop(readers);
            let mut state = lock(&device.state)?;
            state.shared_windows.insert(0, (volume, file));
            device.phase(&mut state, "serving", "shared immutable blocks".to_owned())?;
            return Ok(());
        }
        unreachable!("configuration requires shared blocks");
    })();
    if let Err(error) = result {
        device.fault(&error);
        return Err(error);
    }
    if config.device.shared_blocks {
        return shared_listener(broker, device);
    }
    unreachable!("configuration requires shared blocks")
}

pub fn drain(config: &Config) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "drain must be requested by the local administrator"
    );
    control::find_root(config, RootRequest::Drain)?;
    Ok(())
}

pub fn finish(config: &Config) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0 && config.owner(),
        "global release must be requested by the owner administrator"
    );
    let client = CoordinatorClient::new(
        &config.tls_client,
        config.run.clone(),
        config.image_tag().to_owned(),
    )?;
    ensure!(
        matches!(client.call(CoordRequest::Finish)?, CoordReply::Ack),
        "global release acknowledgement missing"
    );
    Ok(())
}

pub fn close(config: &Config) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0 && config.owner(),
        "close must be requested by the owner administrator"
    );
    let client = CoordinatorClient::new(
        &config.tls_client,
        config.run.clone(),
        config.image_tag().to_owned(),
    )?;
    ensure!(
        matches!(client.call(CoordRequest::Close)?, CoordReply::Ack),
        "close acknowledgement missing"
    );
    Ok(())
}

fn root_listener(listener: UnixListener, device: Arc<Device>) {
    let active = Arc::new(PermitPool::new(16));
    for socket in listener.incoming() {
        let Ok(mut socket) = socket else {
            continue;
        };
        let permit = match active.acquire() {
            Ok(permit) => permit,
            Err(error) => {
                eprintln!("UB root admission failed: {error:#}");
                return;
            }
        };
        let device = device.clone();
        thread::spawn(move || {
            let _permit = permit;
            let result = root_command(&mut socket, &device);
            if let Err(error) = result {
                eprintln!("UB root helper command failed: {error:#}");
            }
        });
    }
}

fn root_command(socket: &mut UnixStream, device: &Device) -> Result<()> {
    let uid = control::local_uid(socket)?;
    let request = validate(
        &device.config,
        control::recv_frame::<Envelope<RootRequest>>(socket)?,
    )?;
    let result = (|| -> Result<RootReply> {
        match request {
            RootRequest::Stats => {
                ensure!(uid == 0, "root statistics require the local administrator");
                let state = lock(&device.state)?;
                Ok(RootReply {
                    origin: None,
                    sha256: None,
                    length: None,
                    stats: Some(serde_json::json!({
                        "run":state.journal.run,"node":state.journal.node,"volume":state.journal.volume,
                        "phase":state.journal.phase,"faulted":state.faulted,"draining":state.draining,
                        "journal":state.wal.stats(),
                        "logicalBudgetBytes":device.image_bytes,"windowBytes":DEVICE_BYTES,
                        "volumeCount":state.journal.volumes.len(),"bindings":state.journal.bindings.len(),
                        "written":state.journal.written.len(),"poolCount":state.journal.pools.len(),
                        "poolBytes":state.journal.pools.values().map(|p| p.bytes).sum::<u64>(),
                        "sampleBindingIndices":state.journal.bindings.iter().take(32).chain(state.journal.bindings.iter().rev().take(32))
                            .copied().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>(),
                        "sharedReads":device.shared_reads.load(Ordering::Relaxed),
                        "sharedHotReads":device.shared_hot_reads.load(Ordering::Relaxed),
                        "sharedBytes":device.shared_bytes.load(Ordering::Relaxed),
                        "sourceReadMode":"direct-no-buffered-fallback",
                        "sourceDirectReads":device.source_direct_reads.load(Ordering::Relaxed),
                        "sourceDirectBytes":device.source_direct_bytes.load(Ordering::Relaxed)
                    })),
                })
            }
            RootRequest::Drain => {
                ensure!(uid == 0, "only the local administrator may drain");
                device.drain()?;
                Ok(RootReply {
                    stats: None,
                    origin: None,
                    sha256: None,
                    length: None,
                })
            }
            RootRequest::Attach { pool } => {
                ensure!(
                    uid == device.config.sdk.uid && device.config.owner(),
                    "only the local owner directory may request an export"
                );
                let mut state = lock(&device.state)?;
                Ok(RootReply {
                    stats: None,
                    origin: Some(device.attach_pool(&mut state, &pool)?),
                    sha256: None,
                    length: None,
                })
            }
            RootRequest::Fill {
                read,
                pool,
                slot_offset,
                index,
            } => {
                ensure!(
                    uid == device.config.sdk.uid && device.config.owner(),
                    "only the local owner directory may request a fill"
                );
                ensure!(
                    device.config.device.shared_blocks == read.is_some(),
                    "fill mode differs"
                );
                let data = read
                    .as_ref()
                    .map(|request| {
                        let data = read_source_block(
                            device
                                .repository
                                .as_ref()
                                .context("source repository missing")?,
                            request,
                        )?;
                        device.source_direct_reads.fetch_add(1, Ordering::Relaxed);
                        device.source_direct_bytes.fetch_add(
                            LOAD_BYTES.min(request.file_bytes - request.block() * LOAD_BYTES),
                            Ordering::Relaxed,
                        );
                        Ok::<Vec<u8>, anyhow::Error>(data)
                    })
                    .transpose()?;
                let mut state = lock(&device.state)?;
                let fill = device.fill(&mut state, &pool, slot_offset, index, data)?;
                if let Some(read) = &read {
                    eprintln!("UB_SHARED_FILLED node={} digest={} block={} index={} pool={} slot={} sha256={}",
                        device.config.node, read.digest, read.block(), index, pool.pool_uuid, slot_offset, fill.sha256);
                }
                Ok(RootReply {
                    stats: None,
                    origin: None,
                    sha256: Some(fill.sha256),
                    length: Some(fill.bytes),
                })
            }
        }
    })();
    control::send_reply(socket, result)
}

/// Walk the configured absolute directory with pinned directory descriptors.
fn open_repository(path: &PathBuf) -> Result<File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut dir = File::open("/")?;
    for component in path.components() {
        if component == std::path::Component::RootDir {
            continue;
        }
        let std::path::Component::Normal(name) = component else {
            bail!("invalid source directory")
        };
        let name = std::ffi::CString::new(name.as_bytes())?;
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("open managed-layers directory");
        }
        dir = unsafe { File::from_raw_fd(fd) };
    }
    Ok(dir)
}

fn read_source_block(repository: &File, read: &BlockRead) -> Result<Vec<u8>> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileExt;
    read.validate()?;
    let name = std::ffi::CString::new(format!("sha256_{}.overlaybd.commit", &read.digest[7..]))?;
    let fd = unsafe {
        libc::openat(
            repository.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_DIRECT,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("open managed lower");
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == read.file_bytes,
        "immutable source identity differs"
    );
    let base = read.block() * LOAD_BYTES;
    let valid = LOAD_BYTES.min(meta.len() - base) as usize;
    // OBMM binds whole units. The last unit's zero padding is private to this layer.
    let mut data = vec![0; LOAD_BYTES as usize];
    // Use one aligned request, including for the final short file unit. Linux
    // may return the exact valid byte count at EOF; never retry that short read
    // at a now-unaligned offset, and never fall back to a buffered descriptor.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    ensure!(
        page >= 4096 && (page as usize).is_power_of_two() && LOAD_BYTES.is_multiple_of(page as u64),
        "unsupported direct source alignment"
    );
    let mut pointer = std::ptr::null_mut();
    let rc = unsafe { libc::posix_memalign(&mut pointer, page as usize, LOAD_BYTES as usize) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc))
            .context("allocate aligned source buffer");
    }
    let mut buffer = DirectBuffer(pointer.cast::<u8>(), LOAD_BYTES as usize);
    let received = loop {
        match file.read_at(buffer.as_mut(), base) {
            Ok(n) => break n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error)
                    .context("read immutable lower with O_DIRECT; buffered fallback prohibited")
            }
        }
    };
    ensure!(
        received == valid,
        "short direct source read: expected {valid}, got {received}"
    );
    ensure!(
        file.metadata()?.len() == read.file_bytes,
        "immutable source length changed during direct read"
    );
    data[..valid].copy_from_slice(&buffer.as_ref()[..valid]);
    Ok(data)
}

fn read_shared(device: &Device, file: &File, read: BlockRead) -> Result<Vec<u8>> {
    read.validate()?;
    let key = (read.digest.clone(), read.block());
    let cached = {
        let state = lock(&device.state)?;
        ensure!(
            !state.faulted && !state.draining,
            "shared device unavailable"
        );
        state.shared_bindings.get(&key).copied()
    };
    let (index, length) = if let Some(binding) = cached {
        binding
    } else {
        let CoordReply::Unit { unit } = device
            .coordinator
            .call(CoordRequest::SharedAcquire { read: read.clone() })?
        else {
            bail!("coordinator omitted shared unit")
        };
        ensure!(
            unit.index < device.image_bytes / LOAD_BYTES && unit.length == LOAD_BYTES,
            "bad shared unit"
        );
        let hash = digest(&unit.sha256)?;
        let binding = (|| -> Result<(u64, u64)> {
            let mut state = lock(&device.state)?;
            ensure!(
                !state.faulted && !state.draining,
                "shared device unavailable"
            );
            if let Some(binding) = state.shared_bindings.get(&key) {
                Ok(*binding)
            } else {
                let origin = device.attach_pool(&mut state, &unit.pool)?;
                ensure!(origin == unit.origin, "shared pool origin differs");
                let (segment, offset) = device.slot(&state, &unit.pool, unit.slot_offset)?;
                device.phase(
                    &mut state,
                    "bind_intent",
                    format!("{}:{}:{}", read.digest, read.block(), unit.index),
                )?;
                if !device.config.owner() {
                    device
                        .obmm
                        .accept_slot(segment, offset, unit.length, hash)?;
                }
                let (volume, _file, local) = device.shared_window(&mut state, unit.index)?;
                device
                    .obmm
                    .bind_slot(volume, local, segment, offset, hash)?;
                state.journal.bindings.insert(unit.index);
                device.phase(&mut state, "unit_bound", unit.index.to_string())?;
                state
                    .shared_bindings
                    .insert(key, (unit.index, read.file_bytes));
                eprintln!(
                    "UB_SHARED_BOUND node={} digest={} block={} index={} pool={} slot={} sha256={}",
                    device.config.node,
                    read.digest,
                    read.block(),
                    unit.index,
                    unit.pool.pool_uuid,
                    unit.slot_offset,
                    unit.sha256
                );
                Ok((unit.index, read.file_bytes))
            }
        })();
        if let Err(error) = &binding {
            device.fault(error);
            let _ = device.coordinator.call(CoordRequest::Halt);
        }
        binding?
    };
    ensure!(length == read.file_bytes, "conflicting layer size");
    let mut data = vec![0; read.bytes as usize];
    let (_volume, window_file, local) = {
        let mut state = lock(&device.state)?;
        device.shared_window(&mut state, index)?
    };
    let _ = file; // Admission still pins the primary window as before.
    overlaybd::backend::demand::read_direct_range(
        &window_file,
        local + read.offset % LOAD_BYTES,
        &mut data,
    )?;
    device.shared_reads.fetch_add(1, Ordering::Relaxed);
    device
        .shared_bytes
        .fetch_add(u64::from(read.bytes), Ordering::Relaxed);
    if cached.is_some() {
        device.shared_hot_reads.fetch_add(1, Ordering::Relaxed);
    }
    Ok(data)
}

fn shared_listener(listener: UnixListener, device: Arc<Device>) -> Result<()> {
    let requests = Arc::new(PermitPool::new(64));
    for stream in listener.incoming() {
        let mut stream = stream?;
        if control::local_uid(&stream)? != device.config.device.reader_uid {
            continue;
        }
        let permit = requests.acquire()?;
        let mut readers = lock(&device.readers)?;
        if !readers.open {
            continue;
        }
        let file = readers
            .shared_file
            .clone()
            .context("missing shared volume")?;
        readers.leases += 1;
        let lease = Lease(device.readers.clone());
        drop(readers);
        let device = device.clone();
        thread::spawn(move || {
            let _lease = lease;
            let result = (|| -> Result<()> {
                let timeout = Some(Duration::from_secs(30));
                stream.set_read_timeout(timeout)?;
                stream.set_write_timeout(timeout)?;
                let mut length = [0u8; 4];
                stream.read_exact(&mut length)?;
                if length == [0; 4] {
                    let _consumer = match PersistentLease::acquire(&device.readers) {
                        Ok(consumer) => consumer,
                        Err(error) => {
                            stream.write_all(&[0])?;
                            return Err(error);
                        }
                    };
                    // An idle lifetime session must not occupy a short-read worker.
                    drop(permit);
                    stream.write_all(&[1])?;
                    stream.set_read_timeout(None)?;
                    let mut end = [0u8; 1];
                    ensure!(stream.read(&mut end)? == 0, "unexpected lease payload");
                    return Ok(());
                }
                let mut framed = std::io::Cursor::new(length).chain(&mut stream);
                let request = control::recv_frame(&mut framed)?;
                let data = match read_shared(&device, &file, request) {
                    Ok(data) => data,
                    Err(error) => {
                        // A short-read transport failure is retryable only for
                        // immutable lookup/read. SDK mutations retain their own
                        // uncertainty/fault guards and are not replayed here.
                        let retryable = error
                            .downcast_ref::<std::io::Error>()
                            .map(|e| {
                                matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock
                                        | std::io::ErrorKind::TimedOut
                                        | std::io::ErrorKind::Interrupted
                                )
                            })
                            .unwrap_or(false);
                        stream.write_all(&[if retryable { 2 } else { 0 }])?;
                        return Err(error);
                    }
                };
                drop(file);
                stream.write_all(&[1])?;
                stream.write_all(&data)?;
                Ok(())
            })();
            if let Err(error) = result {
                eprintln!("shared lower read: {error:#}");
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod shared_source_tests {
    use super::*;

    fn resident_bytes(file: &File, bytes: usize) -> usize {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_NONE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED);
        let mut resident = vec![0u8; bytes.div_ceil(page)];
        let rc = unsafe { libc::mincore(mapping, bytes, resident.as_mut_ptr()) };
        assert_eq!(unsafe { libc::munmap(mapping, bytes) }, 0);
        assert_eq!(rc, 0);
        resident.iter().filter(|v| **v & 1 != 0).count() * page
    }

    #[test]
    fn source_direct_reads_preserve_bytes_and_leave_cold_file_cache_empty() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir
            .path()
            .join(format!("sha256_{}.overlaybd.commit", "b".repeat(64)));
        let bytes = LOAD_BYTES as usize * 2 + 17;
        let source: Vec<u8> = (0..bytes).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &source).unwrap();
        let file = File::open(&path).unwrap();
        file.sync_all().unwrap();
        assert_eq!(
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) },
            0
        );
        assert_eq!(
            resident_bytes(&file, bytes),
            0,
            "fixture must start without data page cache"
        );
        let repository = File::open(dir.path()).unwrap();
        for (offset, requested) in [(0, 1), (LOAD_BYTES + 4095, 29), (LOAD_BYTES * 2, 17)] {
            let read = BlockRead {
                digest: format!("sha256:{}", "b".repeat(64)),
                file_bytes: bytes as u64,
                offset,
                bytes: requested,
            };
            let data = read_source_block(&repository, &read).unwrap();
            let base = read.block() as usize * LOAD_BYTES as usize;
            let valid = (bytes - base).min(LOAD_BYTES as usize);
            assert_eq!(&data[..valid], &source[base..base + valid]);
            assert!(data[valid..].iter().all(|b| *b == 0));
        }
        assert_eq!(
            resident_bytes(&file, bytes),
            0,
            "O_DIRECT source reads must not populate data cache"
        );
    }

    #[test]
    fn source_tail_is_padded_without_reading_another_layer() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir
            .path()
            .join(format!("sha256_{}.overlaybd.commit", "a".repeat(64)));
        let mut source = vec![9; LOAD_BYTES as usize];
        source.extend_from_slice(&[1, 2, 3]);
        fs::write(&path, source).unwrap();
        let repository = File::open(dir.path()).unwrap();
        let mut read = BlockRead {
            digest: format!("sha256:{}", "a".repeat(64)),
            file_bytes: LOAD_BYTES + 3,
            offset: LOAD_BYTES,
            bytes: 3,
        };
        let data = read_source_block(&repository, &read).unwrap();
        assert_eq!(&data[..3], &[1, 2, 3]);
        assert!(data[3..].iter().all(|byte| *byte == 0));
        read.file_bytes += 1;
        assert!(read_source_block(&repository, &read).is_err());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        assert!(read_source_block(&repository, &read).is_err());
    }

    #[test]
    fn source_direct_reads_cover_aligned_eof_and_reject_non_regular_source() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir
            .path()
            .join(format!("sha256_{}.overlaybd.commit", "c".repeat(64)));
        fs::write(&path, vec![71; LOAD_BYTES as usize]).unwrap();
        let repository = File::open(dir.path()).unwrap();
        let read = BlockRead {
            digest: format!("sha256:{}", "c".repeat(64)),
            file_bytes: LOAD_BYTES,
            offset: 0,
            bytes: 1,
        };
        assert_eq!(
            read_source_block(&repository, &read).unwrap(),
            vec![71; LOAD_BYTES as usize]
        );
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(read_source_block(&repository, &read).is_err());
    }
}
