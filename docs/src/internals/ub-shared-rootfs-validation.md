# Version mapping, review and reproduction

[简体中文](ub-shared-rootfs-validation.zh-CN.md)

## Source and integration base

The feature source is `feat/ub-demand-layered-source`, pinned to
`862fad865713c97f0c81e04cf50967a08aab847c`. This official PR is based on `boostkit/AgentENV:cow_1205` at
`8d3893bb6ed9cdde281d0cbc2673f4d5a90e4c85`. It imports the cleaned
`ubshare-rootfs` revision `663ef3b9c72e22e42b66ad0d85cc18e3e87429e3`,
originally prepared on `master` at `f0ab9d9e3a28cc28ee2e9d3fdfb16a499a215c7f`.
The integration base is not the source of the UB implementation. No memfile branch was imported.

The reference two-node Direct I/O 55-template test used a mixed, verified build:

| Component | Source commit | Reference artifact SHA-256 |
|---|---|---|
| Server | a3aecb05accd4ac5d43ba8fc93fff24dd89fda83 | 6ec0351532f96d6170d3051da04868383d8b5aaa96a52699d96779335c61a165 |
| ublk-daemon | a3aecb05accd4ac5d43ba8fc93fff24dd89fda83 | 02305bef2a450045a70202ed8dcff86f118248956362c0f5eba4db41fe538650 |
| Provider | e1c2798a1ce09b9aabde4e1883a08c97ef8fc0e1 | 2117cb5e20168508fbefd07effb03f8101b650c79d1900709996db2a0e0df158 |
| SDK adapter | 8e746d4b43f4e965b5364a1db79013164a5cb29e | d71053232de42bc10a3412383a2983daa66e5125b73bcb365f262c6a40f6cce6 |

Reference CLI SHA-256: `4ca811b81cf3020666a516b144f4ae272dcac197d08666960673c225fc15c082`.
These identify historical artifacts; a rebuild of this PR is a new artifact,
not automatically byte-identical or independently validated by those hashes.

## Cleanup and behavior mapping

| Source file/functionality | PR location | Change and behavior |
|---|---|---|
| shared lower read/lease/framed socket protocol | overlaybd backend/shared_lower.rs | Same production read, admission, cancellation and lease functions; optional experiment trace wrapper removed |
| source Direct I/O and protected repository walk | ub-demand runtime.rs | Same read_source_block/open_repository; alignment, exact tail length, no-follow, no buffered fallback preserved |
| shared binding, address/window allocation | ub-demand runtime.rs | Same read_shared/shared_address/shared_window/attach_pool/slot functions |
| directory reservation, deduplication and publication | ub-demand directory.rs | Same acquire_shared/shared_index/reserve and journal delta functions; unreachable raw-index Acquire branch removed |
| journal, SDK, origin verification and C++ adapter | ub-demand | Same implementation apart from Rust formatting; reviewed engine identity guard retained |
| shared slot UAPI/device opening | ub-demand obmm.rs | Active ioctl/device checks preserved; unused ext4 mount/FIEMAP and polled-miss helpers removed |
| owner fill | ub-demand runtime.rs | Keep shared branch; remove only layered/container fallback branch. Configuration now requires sharedBlocks=true |
| root startup/retirement | ub-demand runtime.rs | Retain shared startup, lease/active-I/O gates, pending-fill quiescence, all-window retirement and importer-before-owner release; remove unused legacy mount/miss-thread state |
| configuration/runtime view | src/cfg.rs, runtime_support.rs, overlaybd config.rs | Only local/ub_shared exposed; default local has the original path. Old index/container configuration rejected. Runtime view remains content-addressed and immutable |
| snapshot and daemon lifecycle | sandbox.rs, posixfs/runtime.rs, daemon/server.rs | Retain verified UB-specific device deletion/reference checks; ordinary local device reuse preserved |
| original local backend/IoCtx | existing master files | Restored unchanged; experiment-only read tracer excluded |
| packaging | workspace, Makefile, release/install/container, deploy/ub | Include Provider; explicit adapter build/test commands and configurable examples |
| reports/tasks/site artifacts | not imported | No raw logs, relay code, private workload or experiment reports |

The [function audit](ub-shared-rootfs-core-audit.json) compares 46 selected functions
and files after applying the same rustfmt and normalizing comments, whitespace
and trailing commas. 45 match; serve_sdk only loses the obsolete optional-manifest
validation call. This is review evidence, not a proof of end-to-end equivalence.
Removed legacy branches, default-mode narrowing and the shared-view annotation
rejection are reviewed separately. No data-path algorithm, limit, lock scope or
release ordering was intentionally changed for a valid shared configuration.

This PR includes a test-only SDK fixture to exercise adapter table capacity and
handle reuse. It is never linked into the production adapter or deployed. This
is an existing regression test, not a runtime stub.

## Verification of this PR

- Rust formatting/parser checks: completed on changed/new Rust files.
- Core-function comparison and local-backend comparison: completed as above.
- Locked offline Cargo workspace metadata: passed (21 workspace members).
- Documentation/configuration/link and sensitive-content review: performed before
  publication; templates contain marked replacement values and RFC5737 addresses.
- ARM64 cargo check/tests: attempted locally but blocked before application
  checking. Windows refuses to start Cargo's generated serde_core build helper
  (`Access denied`). This is not a passing build and does not rule out compile errors.
- C++ adapter syntax/test: attempted locally; compiler returned `AccessDenied`.
- Native Linux/ARM64 compile, tests and real hardware validation: pending.
- M/N services were not changed and the 55-template experiment was not rerun.

The PR remains draft until native checks complete. Do not interpret the original
experiment as validation of this cleaned branch.

Run on the supported Linux build host:

```bash
cargo fmt --all --check
cargo check --locked -p agentenv-ub-provider --tests
cargo test --locked -p agentenv-ub-provider
cargo test --locked -p overlaybd --lib
cargo test --locked -p uvm-ublk-daemon --lib
cargo check --locked -p agentenv --bin server -p uvm-ublk-daemon
make test-ub-adapter
```

Then build with the real SDK, perform the runbook's two-node minimal validation,
and compare source counters, same-slot evidence, private uppers and normal
retirement. Do not pass off mock adapter tests as hardware validation.

## 55-template reproduction contract

Obtain the original committed template set and replay input from the workload
custodian; restricted images/traces are not part of this PR. Input SHA-256:
`c21ba6a9a05db5cd3d6459e55c2b18fbd7f577f4320910e4e8392a09f4582e03`.

| Item | Reference condition |
|---|---|
| Scale | Same 55 templates on each host, 55 concurrent sandboxes/host, 110 total |
| Sandbox resources | 2 vCPU, 4096 MiB each |
| Host | Dual Kunpeng 950 7592C, 192 physical cores/384 threads, 4 NUMA, approximately 1505.29 GiB MemTotal; NVMe/ext4 |
| Lower set | 307 unique raw files, 637 template references, 66,793,914,368 actual bytes |
| Workload | 4598 input records including 55 terminators; 4543 executed actions/host |
| Timing | Original action order/delays and login-shell contract; Guest 300s/CLI 330s command deadlines |
| UB | Fresh two-node run; 64 GiB budget, 128 MiB pools, 256 KiB units, 4 GiB windows; ublk capacity 2048 |
| Cold state | Evict only the selected lower files after preparation and verify mincore residency 0; UB pools/bindings 0. Do not assume a process restart creates a cold state |
| Execution | Start both 55-way batches; preserve local endpoint before external rendezvous; retain failure/cancellation results; delete only after endpoint collection |
| Functional result | Every sandbox and action accounted for; distinguish business nonzero exits from platform timeout/transport failure |
| Capacity | Compare both hosts' lower residency plus global unique UB allocated bytes at the same labeled stage; READY is effective payload, not allocated capacity |
| Other memory | Report upper, memory-snapshot backing, GuestRAM, services and Host metrics separately; do not add overlapping RSS/PSS/Cached |
| Statistics | One run per mode; replay includes deliberate delay; no statistical-significance or pure-I/O-speed claims |

Reference run: both hosts completed 55 trajectories/4543 actions, 555 business
nonzero exits each, no platform timeout/transport failures. Both lower-file
residencies were 0; unique UB allocation 12.25 GiB, versus local lower residency
22.17 GiB. This is a lower-specific historical result, not this PR's new result.
The original Direct I/O run retained its pool at the measurement endpoint;
normal retirement must be verified independently during new deployment.

Use identical templates/input/resources on local and shared tests. Keep raw
endpoint timestamps, source direct counters, pool/slot/hash/origin evidence and
cleanup evidence private with artifact hashes. The workload and full SDK build
provenance remain external reproduction prerequisites. Do not substitute a
synthetic workload and claim the original benefit was reproduced.

## Official integration and next55-template run

The official base also contains upper-data Direct I/O and vPause pageout worker
changes. Both are retained, not reverted to the historical experiment version.
Consequently this branch is a new test version: preserve the historical input
and conditions, rebuild all required artifacts, and record their new hashes.
Run native build/tests and minimal sharing/retirement checks before55-way replay.
For a new local/UB performance comparison, use this same integrated base for both
modes; do not compare a changed upper-I/O path against old local numbers as a
strict controlled pair. Historical22.17/12.25 GiB values remain reference only.
