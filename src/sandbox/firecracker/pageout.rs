//! Best-effort background pageout for vPaused sandboxes.
//!
//! `v_pause` stops the guest vCPUs immediately (unless `[v_pause].stop_vcpus`
//! keeps them running) and hands the guest-memory pageout to this module
//! instead of performing it synchronously: thousands
//! of concurrent pauses would otherwise funnel every
//! `process_madvise(MADV_PAGEOUT)` call into the host swap subsystem at the
//! same instant, and the burst serializes the whole machine on swap-slot and
//! zswap/zram locks.
//!
//! A fixed pool of worker threads serves one FIFO queue. Each job belongs to
//! one sandbox and advises at most one chunk of guest memory per turn before
//! re-enqueueing itself, so pending sandboxes advance in round-robin order
//! and no large guest starves the rest. A job carries its own pidfd and
//! region list, so workers never hold sandbox locks. `v_resume` and teardown
//! only bump the owning [`PageoutControl`] generation; the worker notices at
//! the next chunk boundary and drops the job, leaving an in-flight chunk to
//! race the resumed guest (safe: MADV_PAGEOUT on a running process is
//! ordinary kernel reclaim — wasteful, never corrupting). Only the snapshot
//! path drains the in-flight chunk, which is bounded by `pageout_chunk_mib`.
//! A chunk that fails to advise (a transient reclaim error, or a zero-progress
//! return) is skipped so one bad range never abandons the rest of the guest's
//! pageout; only a vanished target or an invalid region list ends the job.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use firecracker_client::models::GuestRegionUffdMapping;
use tracing::{debug, warn};

use crate::privileges::CAP_SYS_NICE;
use crate::types::SandboxId;

/// `process_madvise(MADV_PAGEOUT)` needs 4 KiB-aligned host ranges, matching
/// the guest page size reported by Firecracker.
const PAGEOUT_PAGE_SIZE: usize = 4096;

/// The kernel imports iovecs through the read/write path, which silently
/// clamps the length advised by one `process_madvise` call to `MAX_RW_COUNT`
/// (`INT_MAX & PAGE_MASK`, just under 2 GiB) and returns the clamped count as
/// success. Advise in chunks of at most this size so guest memory regions
/// larger than 2 GiB are fully paged out.
const MAX_ADVISE_CHUNK: usize = (i32::MAX as usize) & !(PAGEOUT_PAGE_SIZE - 1);

/// Upper bound on how long `PageoutControl::cancel_and_drain` waits for an
/// in-flight chunk before proceeding. A chunk is bounded by `pageout_chunk_mib`
/// and reclaim throughput; giving up only means a chunk races the caller
/// (safe: reclaiming a running or snapshotted guest is normal kernel
/// behavior), so the wait ends with a warning instead of blocking the
/// lifecycle forever.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Per-sandbox pageout lifecycle shared between the sandbox handle and the
/// worker pool. All operations are lock-free; `v_pause` submits, resume,
/// snapshot, and teardown cancel.
pub(crate) struct PageoutControl {
    /// Id of the newest submitted job; older jobs still queued or running are
    /// dropped once their id no longer matches.
    current_job: AtomicU64,
    /// Chunks currently executing on workers, across every job of this
    /// sandbox. `cancel_and_drain` waits for this to reach zero, so it is
    /// incremented before a worker checks staleness and decremented on every
    /// exit path — no gap where a chunk executes unobserved, and no way for
    /// an older job to clear a newer job's marker.
    executing: AtomicUsize,
    /// Jobs queued or executing. Reaches zero only at terminal points —
    /// completed, fatally failed, or dropped as superseded — so cancel
    /// never decrements it and can never clear a successor's accounting.
    pending: AtomicUsize,
}

impl PageoutControl {
    pub(crate) fn new() -> Self {
        Self {
            current_job: AtomicU64::new(0),
            executing: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
        }
    }

    /// Enqueues a best-effort pageout of `pidfd`'s guest memory `regions`,
    /// superseding any job still queued for this sandbox.
    pub(crate) fn spawn_job(
        control: Arc<Self>,
        sandbox_id: SandboxId,
        pidfd: OwnedFd,
        regions: Vec<GuestRegionUffdMapping>,
    ) {
        let job_id = control.current_job.fetch_add(1, Ordering::SeqCst) + 1;
        control.pending.fetch_add(1, Ordering::SeqCst);
        PAGEOUT_QUEUE.enqueue(PageoutJob {
            id: job_id,
            sandbox_id,
            pidfd,
            regions,
            cursor: PageoutCursor::default(),
            chunk_bytes: pageout_chunk_bytes(),
            control,
        });
    }

    /// Stops any queued or running job from advising further chunks. Cheap
    /// and safe from any context, including `Drop`.
    pub(crate) fn cancel(&self) {
        self.current_job.fetch_add(1, Ordering::SeqCst);
        // Counts cancel requests; whether a job was still queued at this
        // instant is a race the counter does not try to settle.
        metrics::counter!("agentenv_v_pause_pageout_cancellations_total").increment(1);
    }

    /// Cancels, then waits for in-flight chunks to finish. Only the snapshot
    /// path needs the wait; see the module docs for why resume and teardown
    /// cancel without one.
    pub(crate) async fn cancel_and_drain(&self) {
        self.cancel();
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while self.executing.load(Ordering::SeqCst) != 0 {
            if Instant::now() >= deadline {
                warn!(
                    "vPause pageout drain timed out; an in-flight chunk may still race this operation (safe, only wasteful)"
                );
                return;
            }
            tokio::time::sleep(DRAIN_POLL_INTERVAL).await;
        }
    }

    fn is_current(&self, job_id: u64) -> bool {
        self.current_job.load(Ordering::SeqCst) == job_id
    }

    /// Waits until the sandbox's newest pageout job settles: completed,
    /// failed, or cancelled with nothing queued or in flight. Primarily for
    /// tests and diagnostics; production flows rely on best-effort semantics
    /// or on [`PageoutControl::cancel_and_drain`].
    pub(crate) async fn wait_until_settled(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.pending.load(Ordering::SeqCst) == 0
                && self.executing.load(Ordering::SeqCst) == 0
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("vPause pageout did not settle within {timeout:?}");
            }
            tokio::time::sleep(DRAIN_POLL_INTERVAL).await;
        }
    }
}

fn pageout_chunk_bytes() -> usize {
    let chunk_mib = crate::cfg::ConfigManager::global_config()
        .v_pause
        .pageout_chunk_mib
        .max(1);
    chunk_mib.saturating_mul(1024 * 1024)
}

/// One queued pageout. Moves to the back of the queue after every chunk
/// while incomplete, giving round-robin fairness across sandboxes.
struct PageoutJob {
    id: u64,
    sandbox_id: SandboxId,
    pidfd: OwnedFd,
    regions: Vec<GuestRegionUffdMapping>,
    cursor: PageoutCursor,
    chunk_bytes: usize,
    control: Arc<PageoutControl>,
}

/// Position within the region list: index of the region being advised plus
/// the bytes already advised inside it. Regions before the index are fully
/// paged out.
#[derive(Default)]
struct PageoutCursor {
    region_idx: usize,
    region_advised: usize,
}

/// What one `pageout_chunk` turn achieved.
#[derive(Debug, Default)]
struct ChunkOutcome {
    /// Bytes successfully advised to the kernel this turn.
    advised: u64,
    /// Bytes skipped because their `process_madvise` call failed or made no
    /// progress: reclaim continues with the rest of the guest's memory.
    skipped: u64,
    /// Whether the cursor reached the end of the region list.
    complete: bool,
}

/// How a failed `process_madvise` call affects the chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdviseFault {
    /// The target process is gone; the whole job is pointless.
    Fatal,
    /// Interrupted; the same chunk is worth one more attempt.
    Retry,
    /// Transient reclaim trouble; skip the chunk and keep going.
    Skip,
}

fn classify_advise_failure(errno: i32) -> AdviseFault {
    match errno {
        libc::ESRCH => AdviseFault::Fatal,
        libc::EINTR => AdviseFault::Retry,
        _ => AdviseFault::Skip,
    }
}

/// Advises at most `max_bytes` of `regions` starting at `cursor`, advancing
/// the cursor past everything successfully advised or skipped. Returns the
/// bytes advised and skipped, and whether the cursor reached the end of the
/// region list; only a vanished target or an invalid region list errors.
fn pageout_chunk(
    pidfd: RawFd,
    regions: &[GuestRegionUffdMapping],
    cursor: &mut PageoutCursor,
    max_bytes: usize,
) -> Result<ChunkOutcome> {
    let mut outcome = ChunkOutcome::default();
    while cursor.region_idx < regions.len() && (outcome.advised as usize) < max_bytes {
        let region = &regions[cursor.region_idx];
        ensure!(
            region.page_size == PAGEOUT_PAGE_SIZE as i32,
            "unsupported guest page size {}",
            region.page_size
        );
        let base = usize::try_from(region.base_host_virt_addr)
            .context("guest memory base address is invalid")?;
        let len = usize::try_from(region.size).context("guest memory region size is invalid")?;
        ensure!(
            len > 0 && len % PAGEOUT_PAGE_SIZE == 0,
            "guest memory region is not page aligned"
        );
        ensure!(
            base % PAGEOUT_PAGE_SIZE == 0 && base.checked_add(len).is_some(),
            "guest memory region is invalid"
        );
        // The cursor only rests at region boundaries or inside a validated
        // region.
        debug_assert!(cursor.region_advised < len);

        let chunk = (len - cursor.region_advised)
            .min(max_bytes - outcome.advised as usize)
            .min(MAX_ADVISE_CHUNK);
        let iovec = libc::iovec {
            iov_base: (base + cursor.region_advised) as *mut libc::c_void,
            iov_len: chunk,
        };
        // One interrupted call is worth an immediate retry; every other
        // failure reports its errno below.
        let mut result = advise_chunk(pidfd, &iovec);
        if result < 0 && classify_advise_failure(last_errno()) == AdviseFault::Retry {
            result = advise_chunk(pidfd, &iovec);
        }
        let advanced = if result < 0 {
            let errno = last_errno();
            if classify_advise_failure(errno) == AdviseFault::Fatal {
                return Err(std::io::Error::from_raw_os_error(errno)).with_context(|| {
                    format!(
                        "page out guest memory region at {:#x}",
                        base + cursor.region_advised
                    )
                });
            }
            // A transient failure skips the chunk: one bad range must not
            // abandon the rest of the guest's pageout.
            outcome.skipped += chunk as u64;
            chunk
        } else if result == 0 {
            // The kernel reported success without advising anything; skip
            // the chunk instead of looping over the same range.
            outcome.skipped += chunk as u64;
            chunk
        } else {
            outcome.advised += result as u64;
            result as usize
        };
        cursor.region_advised += advanced;
        if cursor.region_advised == len {
            cursor.region_idx += 1;
            cursor.region_advised = 0;
        }
    }
    outcome.complete = cursor.region_idx >= regions.len();
    Ok(outcome)
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn advise_chunk(pidfd: RawFd, iovec: &libc::iovec) -> libc::c_long {
    // SAFETY: `iovec` is valid for the duration of the call and the other
    // arguments are the documented constants.
    unsafe {
        libc::syscall(
            libc::SYS_process_madvise,
            pidfd,
            iovec,
            1usize,
            libc::MADV_PAGEOUT,
            0u32,
        )
    }
}

/// Shared FIFO queue plus a fixed pool of worker threads. The queue lives for
/// the process lifetime; workers are plain threads because every chunk blocks
/// in the kernel for the duration of one `process_madvise`.
struct PageoutQueue {
    sender: Sender<PageoutJob>,
    receiver: Arc<Mutex<Receiver<PageoutJob>>>,
    depth: AtomicU64,
}

static PAGEOUT_QUEUE: LazyLock<Arc<PageoutQueue>> = LazyLock::new(|| {
    let workers = crate::cfg::ConfigManager::global_config()
        .v_pause
        .pageout_workers
        .max(1);
    PageoutQueue::new(workers)
});

impl PageoutQueue {
    fn new(worker_count: usize) -> Arc<Self> {
        let (sender, receiver) = std::sync::mpsc::channel::<PageoutJob>();
        let queue = Arc::new(Self {
            sender,
            receiver: Arc::new(Mutex::new(receiver)),
            depth: AtomicU64::new(0),
        });
        for index in 0..worker_count {
            std::thread::Builder::new()
                .name(format!("aenv-vpause-pageout-{index}"))
                .spawn({
                    let queue = Arc::clone(&queue);
                    move || worker_loop(queue)
                })
                .expect("spawn vPause pageout worker");
        }
        queue
    }

    /// Hands `job` to a worker, keeping the queue-depth gauge in step. The
    /// count rolls back if the queue is gone, which only happens at process
    /// teardown.
    fn enqueue(&self, job: PageoutJob) {
        self.depth.fetch_add(1, Ordering::Relaxed);
        self.publish_depth();
        if self.sender.send(job).is_err() {
            self.depth.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn publish_depth(&self) {
        metrics::gauge!("agentenv_v_pause_pageout_queue_depth")
            .set(self.depth.load(Ordering::Relaxed) as f64);
    }
}

fn worker_loop(queue: Arc<PageoutQueue>) {
    loop {
        let mut job = {
            let guard = queue.receiver.lock().expect("vPause pageout queue lock");
            match guard.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };
        // Account for the dequeue before running so depth never counts a job
        // a worker already owns.
        queue.depth.fetch_sub(1, Ordering::Relaxed);
        queue.publish_depth();

        let PageoutJob {
            id,
            ref sandbox_id,
            ref pidfd,
            ref regions,
            ref mut cursor,
            chunk_bytes,
            ref control,
        } = job;

        // Mark the chunk as executing before checking staleness, so
        // cancel_and_drain never observes an idle pool while a chunk is
        // about to start; every exit path below decrements again.
        control.executing.fetch_add(1, Ordering::SeqCst);
        let outcome = if control.is_current(id) {
            Some(
                // Linux capabilities are thread-scoped and this long-lived
                // worker never execs a child, so scope them directly here
                // instead of paying for a fresh thread per chunk. A panic
                // becomes a failed job, never a dead worker.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    linux_cap::configure_current_process_capabilities(&[CAP_SYS_NICE])
                        .context("scope pageout worker capabilities")?;
                    pageout_chunk(pidfd.as_raw_fd(), regions, cursor, chunk_bytes)
                }))
                .unwrap_or_else(|panic| Err(anyhow!("pageout chunk panicked: {panic:?}"))),
            )
        } else {
            None
        };
        control.executing.fetch_sub(1, Ordering::SeqCst);

        match outcome {
            Some(Ok(chunk)) => {
                if chunk.advised > 0 {
                    metrics::counter!("agentenv_v_pause_pageout_advised_bytes_total")
                        .increment(chunk.advised);
                }
                if chunk.skipped > 0 {
                    warn!(
                        sandbox_id = %sandbox_id,
                        skipped_bytes = chunk.skipped,
                        "vPause pageout skipped unpageable guest memory chunks; reclaim continues"
                    );
                    metrics::counter!("agentenv_v_pause_pageout_skipped_bytes_total")
                        .increment(chunk.skipped);
                }
                if chunk.complete {
                    control.pending.fetch_sub(1, Ordering::SeqCst);
                    debug!(sandbox_id = %sandbox_id, "vPause guest memory pageout complete");
                    metrics::counter!("agentenv_v_pause_pageout_completions_total").increment(1);
                } else if control.is_current(id) {
                    // Round-robin: go to the back of the queue and let other
                    // sandboxes advance one chunk first.
                    queue.enqueue(job);
                } else {
                    control.pending.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Some(Err(error)) => {
                warn!(
                    sandbox_id = %sandbox_id,
                    error = %error,
                    "vPause pageout chunk failed fatally; dropping remaining pageout"
                );
                control.pending.fetch_sub(1, Ordering::SeqCst);
                metrics::counter!("agentenv_v_pause_pageout_failures_total").increment(1);
            }
            // Superseded while queued: this job is terminal, and its
            // successor keeps its own pending accounting.
            None => {
                control.pending.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pidfd_for_current_process() -> Result<rustix::fd::OwnedFd> {
        let pid = rustix::process::Pid::from_raw(std::process::id() as i32).unwrap();
        let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())?;
        Ok(pidfd)
    }

    #[test]
    #[ignore = "requires CAP_SYS_NICE and active swap"]
    fn pageout_chunk_advise_regions_larger_than_max_rw_count() -> Result<()> {
        // One page past the per-syscall clamp: a single process_madvise call
        // silently advises only MAX_ADVISE_CHUNK bytes, so the chunk helper
        // must loop inside the region even with an unbounded budget.
        let len = MAX_ADVISE_CHUNK + PAGEOUT_PAGE_SIZE;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        ensure!(base != libc::MAP_FAILED, "mmap failed");
        // Touch sparsely so reclaim stays fast while covering both chunks.
        let touched: Vec<usize> = (0..len).step_by(2 * 1024 * 1024).collect();
        for &offset in &touched {
            unsafe { base.cast::<u8>().add(offset).write(0x5a) };
        }
        let pidfd = pidfd_for_current_process()?;
        let region = GuestRegionUffdMapping::new(base as i64, len as i64, 0, 4096);
        let mut cursor = PageoutCursor::default();
        let outcome = pageout_chunk(pidfd.as_raw_fd(), &[region], &mut cursor, usize::MAX)?;
        let preserved = touched
            .iter()
            .all(|&offset| unsafe { base.cast::<u8>().add(offset).read() } == 0x5a);
        unsafe { libc::munmap(base, len) };
        assert!(preserved);
        assert_eq!(outcome.advised, len as u64);
        assert_eq!(outcome.skipped, 0);
        assert!(outcome.complete);
        Ok(())
    }

    #[test]
    #[ignore = "requires CAP_SYS_NICE and active swap"]
    fn pageout_chunk_budgets_spans_multiple_calls_and_regions() -> Result<()> {
        let len = 4 * 1024 * 1024;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        ensure!(base != libc::MAP_FAILED, "mmap failed");
        unsafe { base.cast::<u8>().write_bytes(0x5a, len) };
        let pidfd = pidfd_for_current_process()?;
        let regions = [
            GuestRegionUffdMapping::new(base as i64, (len / 2) as i64, 0, 4096),
            GuestRegionUffdMapping::new(
                base.wrapping_add(len / 2) as i64,
                (len / 2) as i64,
                0,
                4096,
            ),
        ];
        let mut cursor = PageoutCursor::default();
        let mut advised_total = 0u64;
        let mut calls = 0;
        loop {
            let outcome = pageout_chunk(pidfd.as_raw_fd(), &regions, &mut cursor, 1024 * 1024)?;
            advised_total += outcome.advised;
            calls += 1;
            if outcome.complete {
                break;
            }
        }
        let preserved =
            (0..len).all(|offset| unsafe { base.cast::<u8>().add(offset).read() } == 0x5a);
        unsafe { libc::munmap(base, len) };
        assert!(preserved);
        assert_eq!(advised_total, len as u64);
        assert_eq!(calls, 4);
        Ok(())
    }

    #[test]
    fn advise_failures_classify_by_errno() {
        assert_eq!(classify_advise_failure(libc::ESRCH), AdviseFault::Fatal);
        assert_eq!(classify_advise_failure(libc::EINTR), AdviseFault::Retry);
        // Anything else — ENOMEM, EIO, EBADF from a bad descriptor — only
        // costs its own chunk.
        assert_eq!(classify_advise_failure(libc::ENOMEM), AdviseFault::Skip);
        assert_eq!(classify_advise_failure(libc::EBADF), AdviseFault::Skip);
    }

    #[test]
    fn pageout_chunk_skips_unpageable_chunks_and_finishes() {
        // A bad pidfd makes every process_madvise fail with EBADF: the
        // chunk must be skipped, not fatal, and the cursor must still walk
        // the whole region list to completion.
        let regions = [
            GuestRegionUffdMapping::new(0x2000_0000, 8192, 0, 4096),
            GuestRegionUffdMapping::new(0x2000_2000, 4096, 0, 4096),
        ];
        let mut cursor = PageoutCursor::default();
        let outcome = pageout_chunk(-1, &regions, &mut cursor, usize::MAX).unwrap();
        assert_eq!(outcome.advised, 0);
        assert_eq!(outcome.skipped, 12288);
        assert!(outcome.complete);
        assert_eq!(cursor.region_idx, 2);
    }

    #[test]
    fn pageout_control_cancel_supersedes_jobs() {
        let control = PageoutControl::new();
        // Job ids start at 1; a cancel before any submit leaves nothing
        // current and is idempotent.
        control.cancel();
        control.cancel();
        assert!(!control.is_current(1));
        assert!(!control.is_current(0));
    }

    #[tokio::test]
    async fn pageout_control_settles_after_supersede() -> Result<()> {
        // A job that is superseded before a worker picks it up is terminal
        // at the dequeue; the pending counter must reach zero instead of
        // sticking (the old boolean latched true in this race).
        let control = Arc::new(PageoutControl::new());
        let idle_fd: OwnedFd = std::fs::File::open("/dev/null")?.into();
        PageoutControl::spawn_job(
            Arc::clone(&control),
            SandboxId::new(),
            idle_fd,
            vec![GuestRegionUffdMapping::new(0x2000_0000, 8192, 0, 4096)],
        );
        control.cancel();
        control.wait_until_settled(Duration::from_secs(5)).await
    }
}
