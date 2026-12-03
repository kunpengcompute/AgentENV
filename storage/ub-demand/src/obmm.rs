//! Stable OBMM v1 UAPI and read-only device access.
//!
//! The caller journals resource mutations, retains SDK leases, and coordinates
//! peer retirement. Dropping these Rust handles does not release kernel
//! objects, unmount anything, or authorize release of shared backing.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use overlaybd::backend::demand_layout::{DEVICE_BYTES, LOAD_BYTES};

const ABI: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SegmentRequest {
    fd: i32,
    reserved: u32,
    offset: u64,
    bytes: u64,
}

#[repr(C)]
#[derive(Default)]
struct StatusRequest {
    version: u32,
    reserved: u32,
    uuid: [u8; 16],
    id: u32,
    state: u32,
    major: u32,
    minor: u32,
    bytes: u64,
    openers: u64,
    active_io: u64,
    block_reads: u64,
    block_bytes: u64,
    dax_accesses: u64,
    dax_span_bytes: u64,
}

impl StatusRequest {
    fn new(uuid: Uuid, id: u32) -> Result<Self> {
        Ok(Self {
            version: ABI,
            uuid: identity(uuid)?,
            id,
            ..Default::default()
        })
    }
}

#[repr(C)]
struct SparseRequest {
    version: u32,
    reserved: u32,
    uuid: [u8; 16],
    logical_bytes: u64,
    image_bytes: u64,
}

#[repr(C)]
struct PoolCreate {
    version: u32,
    writer: u32,
    uuid: [u8; 16],
    segment: SegmentRequest,
}

#[repr(C)]
struct PoolFill {
    version: u32,
    bytes: u32,
    uuid: [u8; 16],
    slot_offset: u64,
    user_data: u64,
    sha256: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct PoolSlot {
    version: u32,
    state: u32,
    uuid: [u8; 16],
    slot_offset: u64,
    bytes: u32,
    reserved: u32,
    sha256: [u8; 32],
}

#[repr(C)]
struct PoolBind {
    version: u32,
    reserved: u32,
    uuid: [u8; 16],
    pool_uuid: [u8; 16],
    slot_offset: u64,
    logical_offset: u64,
    sha256: [u8; 32],
}

const fn command<T>(direction: u32, number: u32) -> u32 {
    (direction << 30) | ((mem::size_of::<T>() as u32) << 16) | (0xb8 << 8) | number
}

const STATUS: u32 = command::<StatusRequest>(3, 1);
const DESTROY: u32 = command::<StatusRequest>(1, 2);
const SPARSE_CREATE: u32 = command::<SparseRequest>(1, 3);
const POOL_CREATE: u32 = command::<PoolCreate>(1, 8);
const POOL_FILL: u32 = command::<PoolFill>(1, 9);
const POOL_ACCEPT: u32 = command::<PoolFill>(1, 10);
const POOL_SLOT: u32 = command::<PoolSlot>(3, 11);
const POOL_BIND: u32 = command::<PoolBind>(1, 12);
const POOL_DESTROY: u32 = command::<PoolSlot>(1, 13);

fn identity(uuid: Uuid) -> Result<[u8; 16]> {
    ensure!(!uuid.is_nil(), "OBMM object UUID must be nonzero");
    Ok(*uuid.as_bytes())
}

fn ioctl<T>(fd: &impl AsRawFd, request: u32, value: &mut T) -> io::Result<()> {
    // SAFETY: every use below supplies the matching initialized UAPI object,
    // including the complete variable-tail buffer for FIEMAP.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, value as *mut T) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn page_size() -> Result<u64> {
    // SAFETY: _SC_PAGESIZE takes no auxiliary arguments.
    let value = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    ensure!(value >= 4096, "invalid kernel page size");
    let value = value as u64;
    ensure!(
        value.is_power_of_two() && LOAD_BYTES % value == 0,
        "kernel page size differs from stable OBMM geometry"
    );
    Ok(value)
}

fn fd_flags(fd: &impl AsRawFd) -> io::Result<libc::c_int> {
    // SAFETY: F_GETFL takes no auxiliary arguments.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(flags)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VolumeStatus {
    pub uuid: Uuid,
    pub id: u32,
    pub major: u32,
    pub minor: u32,
    pub bytes: u64,
    pub openers: u64,
    pub active_io: u64,
}

impl VolumeStatus {
    fn device(self) -> u64 {
        libc::makedev(self.major, self.minor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    Empty,
    Filling,
    Ready,
    Poisoned,
}

#[derive(Debug, Clone, Copy)]
pub struct SlotStatus {
    pub state: SlotState,
    pub bytes: u64,
    pub sha256: [u8; 32],
}

pub struct Obmm {
    file: File,
    page: u64,
}

impl Obmm {
    pub fn open() -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open("/dev/obmm_pmem")
            .context("open stable OBMM control device")?;
        let metadata = file.metadata()?;
        let registered = fs::read_to_string("/sys/class/misc/obmm_pmem/dev")?;
        let (major, minor) = parse_device(registered.trim())?;
        ensure!(
            metadata.file_type().is_char_device()
                && metadata.uid() == 0
                && metadata.mode() & 0o7777 == 0o600
                && metadata.rdev() == libc::makedev(major, minor),
            "stable OBMM control device identity or permissions differ"
        );
        Ok(Self {
            file,
            page: page_size()?,
        })
    }

    pub fn create_sparse(&self, volume: Uuid, image_bytes: u64) -> Result<()> {
        ensure!(
            (1..=DEVICE_BYTES).contains(&image_bytes) && image_bytes % self.page == 0,
            "invalid sparse image length or page alignment"
        );
        let mut request = SparseRequest {
            version: ABI,
            reserved: 0,
            uuid: identity(volume)?,
            logical_bytes: DEVICE_BYTES,
            image_bytes,
        };
        ioctl(&self.file, SPARSE_CREATE, &mut request)
            .context("create stable OBMM volume; reconcile UUID before any retry")
    }

    pub fn query(&self, volume: Uuid) -> Result<VolumeStatus> {
        let mut request = StatusRequest::new(volume, 0)?;
        ioctl(&self.file, STATUS, &mut request).context("query stable OBMM volume")?;
        ensure!(
            request.version == ABI
                && request.reserved == 0
                && request.uuid == *volume.as_bytes()
                && request.state == 2
                && request.major != 0
                && request.bytes == DEVICE_BYTES,
            "stable OBMM volume response differs"
        );
        Ok(VolumeStatus {
            uuid: volume,
            id: request.id,
            major: request.major,
            minor: request.minor,
            bytes: request.bytes,
            openers: request.openers,
            active_io: request.active_io,
        })
    }

    pub fn destroy(&self, observed: &VolumeStatus) -> Result<()> {
        let current = self.query(observed.uuid)?;
        ensure!(
            current.id == observed.id
                && current.device() == observed.device()
                && current.bytes == observed.bytes,
            "stable OBMM volume identity changed before retirement"
        );
        ensure!(
            current.openers == 0 && current.active_io == 0,
            "stable OBMM volume still has openers or active I/O"
        );
        let mut request = StatusRequest::new(observed.uuid, observed.id)?;
        ioctl(&self.file, DESTROY, &mut request).context("destroy stable OBMM volume")?;
        confirm_absent(self.query(observed.uuid), "stable OBMM volume")
    }

    pub fn create_pool(
        &self,
        pool: Uuid,
        fd: BorrowedFd<'_>,
        offset: u64,
        bytes: u64,
        writer: bool,
    ) -> Result<()> {
        ensure!(
            offset % LOAD_BYTES == 0
                && bytes % LOAD_BYTES == 0
                && (1..=DEVICE_BYTES).contains(&bytes)
                && offset.checked_add(bytes).is_some(),
            "invalid stable OBMM pool coverage"
        );
        let flags = fd_flags(&fd)?;
        let file = File::from(fd.try_clone_to_owned()?);
        ensure!(
            flags & libc::O_ACCMODE == libc::O_RDONLY
                && flags & libc::O_SYNC == libc::O_SYNC
                && file.metadata()?.file_type().is_char_device(),
            "pool requires a read-only O_SYNC OBMM character descriptor"
        );
        let mut request = PoolCreate {
            version: ABI,
            writer: u32::from(writer),
            uuid: identity(pool)?,
            segment: SegmentRequest {
                fd: file.as_raw_fd(),
                reserved: 0,
                offset,
                bytes,
            },
        };
        ioctl(&self.file, POOL_CREATE, &mut request)
            .context("register stable OBMM pool range; reconcile UUID before any retry")
    }

    pub fn fill_slot(&self, pool: Uuid, offset: u64, data: &[u8], sha256: [u8; 32]) -> Result<()> {
        let bytes = data.len() as u64;
        self.check_unit(offset, bytes)?;
        ensure!(
            <[u8; 32]>::from(Sha256::digest(data)) == sha256,
            "source bytes differ from the pinned manifest unit"
        );
        // The kernel copies this buffer synchronously, before taking its
        // volume mutex. `data` stays alive through the ioctl.
        let mut request = PoolFill {
            version: ABI,
            bytes: bytes as u32,
            uuid: identity(pool)?,
            slot_offset: offset,
            user_data: data.as_ptr() as usize as u64,
            sha256,
        };
        ioctl(&self.file, POOL_FILL, &mut request)
            .context("write and verify stable OBMM owner slot; do not repeat an uncertain fill")
    }

    pub fn accept_slot(&self, pool: Uuid, offset: u64, bytes: u64, sha256: [u8; 32]) -> Result<()> {
        self.check_unit(offset, bytes)?;
        let mut request = PoolFill {
            version: ABI,
            bytes: bytes as u32,
            uuid: identity(pool)?,
            slot_offset: offset,
            user_data: 0,
            sha256,
        };
        ioctl(&self.file, POOL_ACCEPT, &mut request).context("verify imported stable OBMM slot")
    }

    pub fn query_slot(&self, pool: Uuid, offset: u64) -> Result<SlotStatus> {
        check_unit_offset(offset)?;
        let mut request = PoolSlot {
            version: ABI,
            uuid: identity(pool)?,
            slot_offset: offset,
            ..Default::default()
        };
        ioctl(&self.file, POOL_SLOT, &mut request).context("query stable OBMM pool slot")?;
        ensure!(
            request.version == ABI
                && request.uuid == *pool.as_bytes()
                && request.slot_offset == offset
                && request.reserved == 0,
            "stable OBMM pool slot identity differs"
        );
        let state = match request.state {
            0 => {
                ensure!(
                    request.bytes == 0 && request.sha256 == [0; 32],
                    "unfilled stable OBMM slot contains publication metadata"
                );
                SlotState::Empty
            }
            1 => SlotState::Filling,
            2 => SlotState::Ready,
            3 => SlotState::Poisoned,
            _ => bail!("unknown stable OBMM pool slot state"),
        };
        if state != SlotState::Empty {
            self.check_unit(offset, u64::from(request.bytes))?;
        }
        Ok(SlotStatus {
            state,
            bytes: u64::from(request.bytes),
            sha256: request.sha256,
        })
    }

    pub fn bind_slot(
        &self,
        volume: Uuid,
        logical_offset: u64,
        pool: Uuid,
        slot_offset: u64,
        sha256: [u8; 32],
    ) -> Result<()> {
        check_unit_offset(logical_offset)?;
        check_unit_offset(slot_offset)?;
        let mut request = PoolBind {
            version: ABI,
            reserved: 0,
            uuid: identity(volume)?,
            pool_uuid: identity(pool)?,
            slot_offset,
            logical_offset,
            sha256,
        };
        ioctl(&self.file, POOL_BIND, &mut request).context("bind verified stable OBMM slot")
    }

    pub fn destroy_pool(&self, pool: Uuid) -> Result<()> {
        let mut request = PoolSlot {
            version: ABI,
            uuid: identity(pool)?,
            ..Default::default()
        };
        ioctl(&self.file, POOL_DESTROY, &mut request).context("destroy local stable OBMM pool")?;
        confirm_absent(self.query_slot(pool, 0), "local stable OBMM pool")
    }

    fn check_unit(&self, offset: u64, bytes: u64) -> Result<()> {
        check_unit_offset(offset)?;
        ensure!(
            (1..=LOAD_BYTES).contains(&bytes) && bytes % self.page == 0,
            "invalid stable OBMM unit length"
        );
        Ok(())
    }
}

fn check_unit_offset(offset: u64) -> Result<()> {
    ensure!(
        offset < DEVICE_BYTES && offset % LOAD_BYTES == 0,
        "invalid stable OBMM unit offset"
    );
    Ok(())
}

fn confirm_absent<T>(status: Result<T>, kind: &str) -> Result<()> {
    match status {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.raw_os_error() == Some(libc::ENOENT)) =>
        {
            Ok(())
        }
        Err(error) => Err(error.context(format!("absence of {kind} is uncertain"))),
        Ok(_) => bail!("{kind} still exists after retirement"),
    }
}

fn parse_device(text: &str) -> Result<(u32, u32)> {
    let (major, minor) = text.split_once(':').context("expected major:minor")?;
    Ok((major.parse()?, minor.parse()?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
fn cvt(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn open_owned_block_device(volume: &VolumeStatus, flags: libc::c_int) -> Result<File> {
    let name = format!("/dev/ubpmem_ro{}", volume.id);
    let device = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | flags)
        .open(&name)
        .with_context(|| format!("open stable block device {name}"))?;
    let metadata = device.metadata()?;
    ensure!(
        metadata.file_type().is_block_device() && metadata.rdev() == volume.device(),
        "stable block device differs from the observed OBMM volume"
    );
    // SAFETY: BLKRASET takes an unsigned long scalar in 512-byte sectors;
    // BLKRAGET writes an unsigned long to the supplied output pointer.
    cvt(unsafe { libc::ioctl(device.as_raw_fd(), 0x1262, 0 as libc::c_ulong) })
        .context("disable read-ahead on the new private stable volume")?;
    let mut sectors: libc::c_ulong = 0;
    cvt(unsafe { libc::ioctl(device.as_raw_fd(), 0x1263, &mut sectors) })
        .context("verify stable volume read-ahead")?;
    ensure!(sectors == 0, "stable volume read-ahead was not disabled");
    Ok(device)
}

fn block_device_bytes(device: &File) -> Result<u64> {
    let mut bytes: u64 = 0;
    // SAFETY: BLKGETSIZE64 writes one unsigned 64-bit byte count to the pointer
    // supplied; the descriptor is a block device opened for reading.
    cvt(unsafe { libc::ioctl(device.as_raw_fd(), 0x8008_1272, &mut bytes) })
        .context("read stable volume size")?;
    Ok(bytes)
}

pub fn open_device_lower(volume: &VolumeStatus, image_bytes: u64) -> Result<File> {
    ensure!(
        (1..=DEVICE_BYTES).contains(&image_bytes),
        "device lower image exceeds the stable device"
    );
    let file = open_owned_block_device(volume, libc::O_DIRECT)?;
    // `stat` reports zero for these DAX devices, so the size has to come from
    // the block layer, exactly as `blockdev --getsize64` does.
    let bytes = block_device_bytes(&file)?;
    ensure!(
        bytes >= image_bytes,
        "block device holds {} bytes, the published image needs {}",
        bytes,
        image_bytes
    );
    Ok(file)
}
