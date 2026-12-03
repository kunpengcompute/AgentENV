# UB shared rootfs lower

[简体中文](ub-shared-rootfs.zh-CN.md)

This feature shares immutable OverlayBD rootfs lower blocks between two Linux
ARM64 hosts. Each sandbox retains its own writable upper. Memory snapshots,
GuestRAM, and attached volumes keep their existing paths.

The supported shared mode is **UB共享模式（源文件使用Direct I/O读取）**.
`local` is the default; select `ub_shared` explicitly. There is no buffered
source-read fallback and no pre-generated template-to-slot index.

## Architecture

```text
Guest -> ublk/OverlayBD -> SharedLowerFile -> local Provider root service
                                              | aligned Direct I/O
                                              v
                                     OBMM read-only device -> shared UB slot
                                              ^
first global miss: owner reads original lower file with Direct I/O,
                  fills and verifies the slot, then publishes READY
```

The Provider is independent of Server and daemon: one privileged root role and
one ordinary-user SDK role per host. The owner SDK role hosts the authenticated
shared directory. It deduplicates `(lower digest, 256 KiB block)` and assigns
pool/slot positions. An importer attaches the same backing, checks origin and
hash, and binds the slot through OBMM. Already bound reads stay local to the
Provider and device; returned bytes still pass through the local Unix socket.

OBMM registers SDK backing and binds device offsets. pmem/DAX support provides
the kernel device access path; this implementation reads the device using
`O_DIRECT`, not a userspace DAX mmap. An SDK pool is 128 MiB. Device windows are
4 GiB and grow on demand within the configured budget; mapping on two hosts does
not allocate a second copy of a shared slot.

Local reads use each host's lower-file page cache. Shared device reads bypass
the device page cache. Source-file Direct I/O also avoids the owner's duplicate
file cache. It does not eliminate upper caches, transient buffers, GuestRAM,
or service overhead. Capacity accounting must include source-file residency
and count each shared pool once.

## Supported environment

- Two ARM64 Linux hosts with working UB connectivity and public NC shared-memory
  SDK headers/libraries. This feature is not emulated without that hardware.
- OBMM stable demand UAPI v1, `/dev/obmm_pmem`, and read-only
  `/dev/ubpmem_roN` devices. The required kernel baseline is
  [feat/obmm-stable-demand-baseline](https://gitcode.com/Igali/kernel/tree/feat/obmm-stable-demand-baseline).
- The reference validation used openEuler 24.03 LTS-SP3 and kernel
  `6.6.0-145.3.34.165.oe2403sp3.aarch64`. Runtime configuration pins kernel release,
  current boot ID, OBMM module srcversion, engine PID, and adapter SHA-256.
- `provenance.rs` intentionally accepts only the reviewed UB engine binary
  (SHA-256 `22ce7d2f4309765d18e4df41a8a2941aacd023cac46d8f135aee0cd4a2e19d45`,
  9,704,056 bytes). This is a compatibility/security guard for the metadata parser,
  not a test stub. A different SDK/engine requires a separate reviewed change;
  do not bypass the guard to deploy an unknown ABI.
- Source files must support aligned Direct I/O. Incompatible filesystems, changed
  lengths, symlinks, and short reads fail rather than silently using buffered I/O.

Exact SDK distribution/source and the reference kernel build commit are not
fully captured. Obtain the matching supported SDK and kernel from your operator;
this document does not claim all dependencies can be rebuilt from public sources.

## Build and dependencies

Build on supported Linux ARM64 with the repository's Rust and native dependencies:

```bash
cargo build --release --locked -p agentenv --bin server -p aenv --bin aenv \
  -p uvm-ublk-daemon --bin uvm-ublk-daemon \
  -p agentenv-ub-provider --bin agentenv-ub-provider
make build-ub-adapter \
  UB_SDK_CXXFLAGS="-I${UB_SDK_INCLUDE}" \
  UB_SDK_LDFLAGS="-L${UB_SDK_LIB} -Wl,-rpath,${UB_SDK_LIB} -lubs_mem"
sha256sum target/release/server target/release/uvm-ublk-daemon \
  target/release/agentenv-ub-provider target/libaenv-ub.so
```

Use the public SDK header `ubs_mem.h` and its matching runtime libraries. Library
names/layout may differ by SDK distribution; use the vendor-specified linker
flags. Install the executables into `/usr/local/bin`, and the adapter into
`/usr/local/lib/aenv/libaenv-ub.so`, root-owned and not group/world writable.
Record toolchain, source commit and all artifact hashes for each deployment.

### Firecracker

This feature reuses the baseline's Firecracker dependency; it adds no new
Firecracker patch:

- [Official v1.15.1 source](https://github.com/firecracker-microvm/firecracker/tree/f82c0bd0f0a74015642a0d452880f3ad10147b14).
- [Patched source](https://github.com/YXalix/firecracker-aenv/tree/b469e84565ffb4e87c74e21a1204839b6cda4657),
  tag `v1.15.1-patch-v3`.
- [Release assets and changes](https://github.com/YXalix/firecracker-aenv/releases/tag/v1.15.1-patch-v3).
- [`config/deps_manifest.toml`](../../../config/deps_manifest.toml) pins the
  download template; use the matching ARM64 release asset.

Existing AgentENV calls use dirty-memory-range metadata and preconfigured TAP
FD support. Disabling `preopen_tap` alone does not make all snapshot operations
compatible with stock Firecracker. Preserve snapshot-format compatibility;
stock replacement has not been validated. These upstream URLs are not an
independent offline source/patch/toolchain archive.

## Configuration and deployment

See [the deployment runbook](ub-shared-rootfs-deployment.md) for complete per-node
configuration, permissions, startup and retirement. Keep node-local paths and
credentials out of committed snapshots. The source templates remain portable;
only the runtime view selects the shared broker.

## Limits

- Two nodes, one directory owner; no arbitrary cluster membership or automatic
  failover. A run identifies one shared cache generation, not one template.
- Multiple templates and sandboxes share immutable blocks; no online eviction.
- New run/state directories are required after normal retirement. Crash recovery
  and automatic reconciliation of uncertain references are not guaranteed.
- The read admission, consumer-lease and control bounds remain those of the
  tested implementation. The 55-template result is not an arbitrary-concurrency
  scalability guarantee.
- memfile/Memfd GuestRAM sharing is a separate feature and is not included.

See [version mapping and verification](ub-shared-rootfs-validation.md).
