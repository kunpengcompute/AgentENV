//! Ordinary-user ownership of native, read-only UB arena mappings.
//!
//! The privileged volume worker handles writes and binding. The SDK worker
//! retains the backing anchors until explicitly authorized to retire them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int, CStr, CString};
use std::fs::{self, DirBuilder, File};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{ensure, Context, Result};
use libloading::Library;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const POOL_BYTES: u64 = 128 * 1024 * 1024;
const SEGMENT_ALIGNMENT: u64 = 2 * 1024 * 1024;
const MAX_SEGMENTS: usize = 32;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArenaSdkConfig {
    pub adapter: PathBuf,
    pub adapter_sha256: String,
    pub region: String,
    pub state_dir: PathBuf,
    pub run: String,
    pub node: String,
    pub owner_node: String,
    pub uid: u32,
    pub gid: u32,
    pub logical_budget_bytes: u64,
    pub coverage_limit_bytes: u64,
}

/// The authenticated coordinator's description of a shared arena. The SDK
/// worker checks the shape and run identity again before acting on it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PoolDescriptor {
    pub run: String,
    pub owner_node: String,
    pub pool_uuid: String,
    pub object_name: String,
    pub bytes: u64,
}

impl PoolDescriptor {
    fn for_owner(cfg: &ArenaSdkConfig, pool_uuid: &str) -> Result<Self> {
        Ok(Self {
            run: cfg.run.clone(),
            owner_node: cfg.owner_node.clone(),
            pool_uuid: pool_uuid.to_owned(),
            object_name: object_name(pool_uuid)?,
            bytes: POOL_BYTES,
        })
    }

    fn validate(&self, cfg: &ArenaSdkConfig) -> Result<()> {
        ensure!(
            *self == Self::for_owner(cfg, &self.pool_uuid)?,
            "UB pool descriptor differs from its run or arena identity"
        );
        Ok(())
    }
}

fn object_name(pool_uuid: &str) -> Result<String> {
    let uuid = Uuid::parse_str(pool_uuid).context("parse UB pool UUID")?;
    ensure!(
        uuid.hyphenated().to_string() == pool_uuid,
        "noncanonical UB pool UUID"
    );
    Ok(format!("aenv_{}", uuid.simple()))
}

#[derive(Debug)]
pub struct PoolSegment {
    pub fd: OwnedFd,
    pub len: u64,
}

#[derive(Debug)]
pub struct PoolHandle {
    pub descriptor: PoolDescriptor,
    /// SDK-reported mapped coverage, not incremental physical allocation.
    pub coverage_bytes: u64,
    pub segments: Vec<PoolSegment>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PoolPhase {
    AllocateIntent,
    MapIntent,
    Mapped,
    Ready,
    UnmapIntent,
    Unmapped,
    DeleteIntent,
    Freed,
}

impl PoolPhase {
    fn confirmed(self) -> bool {
        matches!(self, Self::Ready | Self::Unmapped | Self::Freed)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PoolRecord {
    descriptor: PoolDescriptor,
    allocation_owner: bool,
    phase: PoolPhase,
    coverage_bytes: Option<u64>,
    lengths: Vec<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Journal {
    run: String,
    node: String,
    initialize_attempted: bool,
    initialize_acknowledged: bool,
    finalize_attempted: bool,
    finalize_acknowledged: bool,
    pools: BTreeMap<String, PoolRecord>,
}

struct LivePool {
    handle: c_int,
    segments: Vec<PoolSegment>,
}

pub struct ArenaSdk {
    cfg: ArenaSdkConfig,
    journal: Journal,
    native: Option<NativeSdk>,
    live: BTreeMap<String, LivePool>,
    poisoned: bool,
}

impl ArenaSdk {
    /// A fresh worker owns one run. Existing state is kept for explicit
    /// reconciliation and cannot be adopted by this startup path.
    pub fn new(cfg: ArenaSdkConfig) -> Result<Self> {
        validate_role(&cfg)?;
        let parent = cfg
            .state_dir
            .parent()
            .context("SDK state directory needs a parent")?;
        let meta = fs::metadata(parent).context("inspect SDK state parent")?;
        ensure!(
            meta.uid() == 0 || meta.uid() == cfg.uid,
            "invalid SDK state parent owner"
        );
        crate::config::check_dir(parent, meta.uid())?;
        DirBuilder::new()
            .mode(0o700)
            .create(&cfg.state_dir)
            .context("create fresh SDK state directory (existing state is preserved)")?;
        File::open(parent)?.sync_all()?;

        let journal = Journal {
            run: cfg.run.clone(),
            node: cfg.node.clone(),
            initialize_attempted: false,
            initialize_acknowledged: false,
            finalize_attempted: false,
            finalize_acknowledged: false,
            pools: BTreeMap::new(),
        };
        crate::config::create_state(&cfg.state_dir.join("sdk.json"), &journal)?;
        Ok(Self {
            cfg,
            journal,
            native: None,
            live: BTreeMap::new(),
            poisoned: false,
        })
    }

    pub fn initialize(&mut self) -> Result<()> {
        self.ensure_serving()?;
        if self.journal.initialize_acknowledged {
            return Ok(());
        }
        let library = verify_adapter(&self.cfg)?;
        let region = CString::new(self.cfg.region.as_str()).context("invalid UB SDK region")?;
        // dlopen itself may invoke native initializers. The persisted marker
        // precedes loading the verified library and every direct SDK call.
        self.journal.initialize_attempted = true;
        self.persist()?;
        self.native = Some(NativeSdk::load(library)?);
        self.native()?.initialize(&region)?;
        self.journal.initialize_acknowledged = true;
        self.persist()
    }

    pub fn create(&mut self, pool_uuid: &str) -> Result<PoolDescriptor> {
        ensure!(
            self.is_owner(),
            "only the configured SDK owner may allocate pools"
        );
        let descriptor = PoolDescriptor::for_owner(&self.cfg, pool_uuid)?;
        self.adopt(&descriptor, true)?;
        Ok(descriptor)
    }

    pub fn attach(&mut self, descriptor: &PoolDescriptor) -> Result<PoolHandle> {
        descriptor.validate(&self.cfg)?;
        self.ensure_serving()?;
        if !self.is_owner() {
            self.adopt(descriptor, false)?;
        }
        let record = self.confirmed_record(descriptor)?;
        let pool = self
            .live
            .get(&descriptor.pool_uuid)
            .context("SDK anchor is absent")?;
        let segments = pool
            .segments
            .iter()
            .map(|segment| {
                Ok(PoolSegment {
                    fd: segment
                        .fd
                        .try_clone()
                        .context("duplicate readonly UB descriptor")?,
                    len: segment.len,
                })
            })
            .collect::<Result<_>>()?;
        Ok(PoolHandle {
            descriptor: descriptor.clone(),
            coverage_bytes: record.coverage_bytes.context("SDK coverage is absent")?,
            segments,
        })
    }

    pub fn release_imports(&mut self) -> Result<()> {
        ensure!(!self.is_owner(), "owner anchors require global retirement");
        self.retire(false)
    }

    /// The caller must authenticate both local-drain receipts before calling.
    pub fn finish_owner(&mut self) -> Result<()> {
        ensure!(
            self.is_owner(),
            "only the allocation owner may release shared pools"
        );
        self.retire(true)
    }

    pub fn is_finalized(&self) -> bool {
        self.journal.finalize_acknowledged && !self.poisoned
    }

    pub fn is_preserving(&self) -> bool {
        self.poisoned
            || (self.journal.initialize_attempted && !self.journal.initialize_acknowledged)
            || (self.journal.finalize_attempted && !self.journal.finalize_acknowledged)
            || self
                .journal
                .pools
                .values()
                .any(|record| !record.phase.confirmed())
    }

    pub fn confirmed_pools(&self) -> Result<Vec<PoolDescriptor>> {
        ensure!(
            !self.is_preserving(),
            "SDK outcome uncertain; pool evidence is unavailable"
        );
        Ok(self
            .journal
            .pools
            .values()
            .filter(|record| record.phase == PoolPhase::Ready)
            .map(|record| record.descriptor.clone())
            .collect())
    }

    fn is_owner(&self) -> bool {
        self.cfg.node == self.cfg.owner_node
    }

    fn ensure_serving(&self) -> Result<()> {
        ensure!(
            !self.is_preserving() && !self.journal.finalize_attempted,
            "SDK outcome uncertain or worker is finalized"
        );
        Ok(())
    }

    fn native(&self) -> Result<&NativeSdk> {
        self.native
            .as_ref()
            .context("SDK library has not been loaded")
    }

    fn confirmed_record(&self, descriptor: &PoolDescriptor) -> Result<&PoolRecord> {
        let record = self
            .journal
            .pools
            .get(&descriptor.pool_uuid)
            .context("unknown SDK pool")?;
        ensure!(
            record.phase == PoolPhase::Ready && record.descriptor == *descriptor,
            "SDK pool has no confirmed readonly mapping for this descriptor"
        );
        Ok(record)
    }

    fn adopt(&mut self, descriptor: &PoolDescriptor, allocate: bool) -> Result<()> {
        self.ensure_serving()?;
        descriptor.validate(&self.cfg)?;
        ensure!(
            allocate == self.is_owner(),
            "owner must allocate; importer may only map"
        );
        let pool = &descriptor.pool_uuid;
        if self.journal.pools.contains_key(pool) {
            self.confirmed_record(descriptor)?;
            return Ok(());
        }
        let reserved = self
            .journal
            .pools
            .values()
            .try_fold(descriptor.bytes, |sum, record| {
                sum.checked_add(record.descriptor.bytes)
                    .context("logical SDK budget overflow")
            })?;
        ensure!(
            reserved <= self.cfg.logical_budget_bytes,
            "UB arena logical budget exhausted"
        );
        let object = CString::new(descriptor.object_name.as_str())?;
        self.initialize()?;
        self.journal.pools.insert(
            pool.clone(),
            PoolRecord {
                descriptor: descriptor.clone(),
                allocation_owner: allocate,
                phase: if allocate {
                    PoolPhase::AllocateIntent
                } else {
                    PoolPhase::MapIntent
                },
                coverage_bytes: None,
                lengths: Vec::new(),
            },
        );
        self.persist()?;
        if allocate {
            self.native()?.allocate(&object, descriptor.bytes)?;
            self.mark(pool, PoolPhase::MapIntent)?;
        }
        let (rc, handle, coverage) = self.native()?.map_readonly(&object, descriptor.bytes);
        if handle != 0 {
            // The bridge can return a handle alongside a failure after mapping.
            // Keep it and the MAP_INTENT instead of issuing a compensating call.
            self.live.insert(
                pool.clone(),
                LivePool {
                    handle,
                    segments: Vec::new(),
                },
            );
        }
        sdk_result("map readonly", rc)?;
        ensure!(handle > 0, "SDK returned an invalid mapping handle");
        let record = self
            .journal
            .pools
            .get_mut(pool)
            .context("SDK journal entry disappeared")?;
        record.coverage_bytes = Some(coverage);
        record.phase = PoolPhase::Mapped;
        self.persist()?;
        let covered = self.journal.pools.values().try_fold(0u64, |sum, record| {
            sum.checked_add(
                record
                    .coverage_bytes
                    .context("confirmed SDK coverage is absent")?,
            )
            .context("SDK coverage overflow")
        })?;
        ensure!(
            descriptor.bytes <= coverage && covered <= self.cfg.coverage_limit_bytes,
            "SDK reported invalid coverage or exceeded the post-map inspection limit"
        );
        let segments = self.native()?.segments(handle, descriptor.bytes)?;
        let lengths = segments.iter().map(|segment| segment.len).collect();
        self.live
            .get_mut(pool)
            .context("SDK mapping disappeared")?
            .segments = segments;
        let record = self
            .journal
            .pools
            .get_mut(pool)
            .context("SDK journal entry disappeared")?;
        record.lengths = lengths;
        self.mark(pool, PoolPhase::Ready)
    }

    fn retire(&mut self, deallocate: bool) -> Result<()> {
        ensure!(
            !self.is_preserving(),
            "SDK outcome uncertain; retain all objects"
        );
        if self.is_finalized() {
            return Ok(());
        }
        let pools: Vec<_> = self.journal.pools.keys().cloned().collect();
        for pool in pools {
            let record = &self.journal.pools[&pool];
            let final_phase = if deallocate {
                PoolPhase::Freed
            } else {
                PoolPhase::Unmapped
            };
            if record.phase == final_phase {
                continue;
            }
            ensure!(
                record.phase == PoolPhase::Ready,
                "unexpected final SDK pool phase"
            );
            let object = CString::new(record.descriptor.object_name.as_str())?;
            self.mark(&pool, PoolPhase::UnmapIntent)?;
            let live = self.live.get_mut(&pool).context("SDK mapping is absent")?;
            live.segments.clear();
            let handle = live.handle;
            self.native()?.unmap(handle)?;
            self.live.remove(&pool);
            if deallocate {
                self.mark(&pool, PoolPhase::DeleteIntent)?;
                self.native()?.deallocate(&object)?;
            }
            self.mark(&pool, final_phase)?;
        }
        self.journal.finalize_attempted = true;
        self.persist()?;
        if let Some(native) = &self.native {
            native.finalize()?;
        }
        self.journal.finalize_acknowledged = true;
        self.persist()
    }

    fn mark(&mut self, pool: &str, phase: PoolPhase) -> Result<()> {
        self.journal
            .pools
            .get_mut(pool)
            .context("SDK journal entry disappeared")?
            .phase = phase;
        self.persist()
    }

    fn persist(&mut self) -> Result<()> {
        let result =
            crate::config::replace_json(&self.cfg.state_dir.join("sdk.json"), &self.journal, 0o600);
        if result.is_err() {
            self.poisoned = true;
        }
        result.context("persist UB SDK intent or receipt")
    }
}

impl Drop for ArenaSdk {
    fn drop(&mut self) {
        // No implicit SDK actions. Keep native library state alive on an
        // unresolved path while the role process still exists. dlclose could
        // otherwise run native destructors before explicit reconciliation.
        if !self.is_finalized() {
            if let Some(native) = self.native.take() {
                std::mem::forget(native);
            }
        }
    }
}

fn validate_role(cfg: &ArenaSdkConfig) -> Result<()> {
    ensure!(
        cfg.uid > 0 && cfg.gid > 0,
        "SDK worker needs an ordinary UID and GID"
    );
    // SAFETY: these identity queries do not modify process state.
    ensure!(
        unsafe {
            libc::getuid() == cfg.uid
                && libc::geteuid() == cfg.uid
                && libc::getgid() == cfg.gid
                && libc::getegid() == cfg.gid
        },
        "SDK worker identity differs from its configuration"
    );
    let status =
        fs::read_to_string("/proc/thread-self/status").context("read SDK worker capabilities")?;
    for field in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
        let value = status
            .lines()
            .find_map(|line| line.strip_prefix(field))
            .context("SDK worker capability field is absent")?;
        ensure!(
            u64::from_str_radix(value.trim(), 16)? == 0,
            "SDK worker must have zero capabilities"
        );
    }
    ensure!(
        cfg.run.len() == 32
            && is_lower_hex(&cfg.run)
            && !cfg.node.is_empty()
            && !cfg.owner_node.is_empty(),
        "invalid SDK run or node identity"
    );
    ensure!(
        (1..128).contains(&cfg.region.len())
            && !cfg.region.contains('\0')
            && cfg.adapter.is_absolute()
            && crate::config::digest(&cfg.adapter_sha256).is_ok(),
        "invalid SDK adapter or region configuration"
    );
    validate_budget(cfg.logical_budget_bytes, cfg.coverage_limit_bytes)?;
    Ok(())
}

/// Configuration limits, independent of the SDK worker's process identity.
/// No allocation is performed here; actual availability is checked by the SDK.
pub fn validate_budget(logical: u64, coverage: u64) -> Result<()> {
    ensure!(
        logical >= POOL_BYTES && logical % POOL_BYTES == 0,
        "logical SDK budget must be a positive multiple of the pool size (128 MiB)"
    );
    ensure!(
        coverage >= logical && coverage <= isize::MAX as u64,
        "SDK coverage limit must cover the logical budget and fit the host address space"
    );
    Ok(())
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn verify_adapter(cfg: &ArenaSdkConfig) -> Result<File> {
    let mut library =
        crate::config::open_owned(&cfg.adapter, false).context("open pinned UB SDK adapter")?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = library.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    ensure!(
        <[u8; 32]>::from(digest.finalize()) == crate::config::digest(&cfg.adapter_sha256)?,
        "SDK adapter digest differs"
    );
    Ok(library)
}

type Code = unsafe extern "C" fn() -> c_int;
type Name = unsafe extern "C" fn(*const c_char) -> c_int;
type Allocate = unsafe extern "C" fn(*const c_char, u64) -> c_int;
type Map = unsafe extern "C" fn(*const c_char, u64, c_int, *mut c_int, *mut u64) -> c_int;
type Unmap = unsafe extern "C" fn(c_int) -> c_int;
type OpenFds = unsafe extern "C" fn(c_int, u64, *mut c_int, *mut u64, u32, *mut u32) -> c_int;

struct NativeSdk {
    _library: Library,
    _image: File,
    configure: Name,
    initialize: Code,
    allocate: Allocate,
    map: Map,
    open_fds: OpenFds,
    unmap: Unmap,
    deallocate: Name,
    finalize: Code,
}

impl NativeSdk {
    fn load(image: File) -> Result<Self> {
        // The C bridge has process-global SDK state. Each role process is
        // assigned one worker; a second loader cannot reconfigure that state.
        static LOADED: AtomicBool = AtomicBool::new(false);
        ensure!(
            LOADED
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "this process has already attempted to load the UB SDK"
        );
        let path = format!("/proc/self/fd/{}", image.as_raw_fd());
        // SAFETY: the caller verified the pinned inode against its adapter digest.
        // The symbol signatures below match sdk_adapter.cpp ABI version 3.
        let library = unsafe { Library::new(path) }.context("load UB SDK adapter")?;
        unsafe {
            let version = library.get::<Code>(b"aenv_ub_abi_version\0")?;
            ensure!(version() == 3, "UB SDK adapter ABI differs");
            Ok(Self {
                configure: *library.get(b"aenv_ub_configure_region\0")?,
                initialize: *library.get(b"aenv_ub_initialize\0")?,
                allocate: *library.get(b"aenv_ub_allocate\0")?,
                map: *library.get(b"aenv_ub_map\0")?,
                open_fds: *library.get(b"aenv_ub_open_readonly_fds\0")?,
                unmap: *library.get(b"aenv_ub_unmap\0")?,
                deallocate: *library.get(b"aenv_ub_deallocate\0")?,
                finalize: *library.get(b"aenv_ub_finalize\0")?,
                _library: library,
                _image: image,
            })
        }
    }

    fn initialize(&self, region: &CStr) -> Result<()> {
        sdk_result("configure region", unsafe {
            (self.configure)(region.as_ptr())
        })?;
        sdk_result("initialize", unsafe { (self.initialize)() })
    }

    fn allocate(&self, name: &CStr, bytes: u64) -> Result<()> {
        sdk_result("allocate", unsafe { (self.allocate)(name.as_ptr(), bytes) })
    }

    fn map_readonly(&self, name: &CStr, bytes: u64) -> (c_int, c_int, u64) {
        let (mut handle, mut coverage) = (0, 0);
        let rc = unsafe { (self.map)(name.as_ptr(), bytes, 0, &mut handle, &mut coverage) };
        (rc, handle, coverage)
    }

    fn segments(&self, handle: c_int, bytes: u64) -> Result<Vec<PoolSegment>> {
        let mut fds = [-1; MAX_SEGMENTS];
        let mut lengths = [0; MAX_SEGMENTS];
        let mut count = 0;
        let rc = unsafe {
            (self.open_fds)(
                handle,
                bytes,
                fds.as_mut_ptr(),
                lengths.as_mut_ptr(),
                MAX_SEGMENTS as u32,
                &mut count,
            )
        };
        take_segments(rc, count, fds, lengths, bytes)
    }

    fn unmap(&self, handle: c_int) -> Result<()> {
        sdk_result("unmap", unsafe { (self.unmap)(handle) })
    }

    fn deallocate(&self, name: &CStr) -> Result<()> {
        sdk_result("deallocate", unsafe { (self.deallocate)(name.as_ptr()) })
    }

    fn finalize(&self) -> Result<()> {
        sdk_result("finalize", unsafe { (self.finalize)() })
    }
}

fn sdk_result(operation: &str, rc: c_int) -> Result<()> {
    ensure!(rc == 0, "UB SDK {operation} failed: rc={rc}");
    Ok(())
}

fn take_segments(
    rc: c_int,
    count: u32,
    fds: [c_int; MAX_SEGMENTS],
    lengths: [u64; MAX_SEGMENTS],
    bytes: u64,
) -> Result<Vec<PoolSegment>> {
    let mut unique = BTreeSet::new();
    let mut segments = Vec::new();
    let mut valid = true;
    for (index, (fd, len)) in fds.into_iter().zip(lengths).enumerate() {
        if fd >= 0 && unique.insert(fd) {
            // SAFETY: the bridge transfers ownership of populated FD slots.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            valid &= index < count as usize && len > 0 && len % SEGMENT_ALIGNMENT == 0;
            segments.push(PoolSegment { fd: owned, len });
        } else {
            valid &= index >= count as usize && fd == -1 && len == 0;
        }
    }
    sdk_result("open readonly descriptors", rc)?;
    let length = segments
        .iter()
        .try_fold(0u64, |sum, segment| sum.checked_add(segment.len));
    ensure!(
        valid
            && (1..=MAX_SEGMENTS as u32).contains(&count)
            && segments.len() == count as usize
            && length == Some(bytes),
        "SDK returned incomplete or misaligned device segments"
    );
    for segment in &segments {
        let fd = segment.fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        ensure!(
            flags >= 0
                && flags & libc::O_ACCMODE == libc::O_RDONLY
                && flags & libc::O_SYNC == libc::O_SYNC
                && descriptor_flags >= 0
                && descriptor_flags & libc::FD_CLOEXEC != 0,
            "SDK passed a descriptor without readonly synchronous close-on-exec access"
        );
        ensure!(
            fs::metadata(format!("/proc/self/fd/{fd}"))?
                .file_type()
                .is_char_device(),
            "SDK descriptor is not a character device"
        );
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    #[test]
    fn configurable_budget_limits() {
        use super::{validate_budget, POOL_BYTES};
        assert!(validate_budget(4 << 30, 4 << 30).is_ok());
        assert!(validate_budget(64 << 30, 64 << 30).is_ok());
        assert!(validate_budget(128 << 30, 128 << 30).is_ok());
        assert!(validate_budget(0, POOL_BYTES).is_err());
        assert!(validate_budget(POOL_BYTES + 1, POOL_BYTES * 2).is_err());
        assert!(validate_budget(POOL_BYTES * 2, POOL_BYTES).is_err());
        assert!(validate_budget(POOL_BYTES, u64::MAX).is_err());
    }
    use super::*;
    use std::fs::OpenOptions;
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn pool_name_requires_canonical_uuid() {
        let id = "d9080733-a9b2-420b-a6bc-ba3e3f937f30";
        assert_eq!(
            object_name(id).unwrap(),
            "aenv_d9080733a9b2420ba6bcba3e3f937f30"
        );
        assert!(object_name(&id.to_ascii_uppercase()).is_err());
        assert!(object_name(&id.replace('-', "")).is_err());
    }

    #[test]
    fn native_intents_never_count_as_consistent_state() {
        for phase in [
            PoolPhase::AllocateIntent,
            PoolPhase::MapIntent,
            PoolPhase::Mapped,
            PoolPhase::UnmapIntent,
            PoolPhase::DeleteIntent,
        ] {
            assert!(!phase.confirmed(), "{phase:?}");
        }
        for phase in [PoolPhase::Ready, PoolPhase::Unmapped, PoolPhase::Freed] {
            assert!(phase.confirmed(), "{phase:?}");
        }
    }

    #[test]
    fn rejects_missing_exported_descriptors() {
        assert!(take_segments(0, 1, [-1; MAX_SEGMENTS], [0; MAX_SEGMENTS], POOL_BYTES).is_err());
    }

    #[test]
    fn accepts_only_readonly_sync_device_handles() {
        fn export(writable: bool) -> Result<Vec<PoolSegment>> {
            let device = OpenOptions::new()
                .read(true)
                .write(writable)
                .custom_flags(libc::O_SYNC | libc::O_CLOEXEC)
                .open("/dev/null")?;
            let mut fds = [-1; MAX_SEGMENTS];
            let mut lengths = [0; MAX_SEGMENTS];
            fds[0] = device.into_raw_fd();
            lengths[0] = POOL_BYTES;
            take_segments(0, 1, fds, lengths, POOL_BYTES)
        }
        assert!(export(false).is_ok());
        assert!(export(true).is_err());
    }
}
