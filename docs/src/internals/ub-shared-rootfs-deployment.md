# Two-node UB rootfs deployment

[简体中文](ub-shared-rootfs-deployment.zh-CN.md)

This runbook deploys the Direct I/O shared lower path. Commands are examples to
execute on the target hosts after reviewing their current state. Do not apply
host-wide cleanup to an active or unknown UB deployment. First read
[the feature and dependency contract](ub-shared-rootfs.md).

## 1. Prepare both hosts

1. Install matching supported kernel/OBMM, UB SDK and engine; verify connectivity
   using the SDK operator's procedures. Provision an ordinary SDK account (`aenv`
   in these examples), including its vendor-required access. Do not run the SDK
   role as root or disable its UID checks.
2. Build/install Server, daemon, CLI, Provider and adapter as documented. Keep all
   artifacts identical on both hosts, including the adapter hash. Server/daemon
   may retain their existing baseline Firecracker dependency.
3. Build or import committed templates with original OverlayBD lowers. Use local
   mode for template construction. Both catalogs must refer to the same immutable
   lower digests and lengths. The owner must hold every requested raw lower under
   its managed source repository; names are `sha256_<hex>.overlaybd.commit`.
4. Provision trusted per-node client certificates and a distinct owner-server
   certificate, signed by the deployment CA. The server certificate must match
   `tlsClient.serverName`; configure the two client leaf DER SHA-256 fingerprints.
   Never commit CA/private keys or disable TLS verification. Client and server
   keys must be distinct. Keep all files owned by root or the SDK UID and not
   group/world writable; private keys must not be group/world readable.

Fingerprint a client certificate, without exposing its private key:

```bash
openssl x509 -in node-a.crt -outform DER | sha256sum
```

Each host needs runtime values (read only):

```bash
id -u aenv
id -g aenv
uname -r
cat /proc/sys/kernel/random/boot_id
cat /sys/module/obmm/srcversion
sha256sum /usr/local/lib/aenv/libaenv-ub.so
```

Obtain the actual UB engine PID from its service supervisor. `enginePid = 0` in
an example is an invalid sentinel, not a usable engine selection. The example
SDK UID/GID are also0 and must be replaced by the ordinary SDK account; validation
rejects them. Module
srcversion and current boot ID must match the configuration at every new startup.

## 2. Complete the per-node configuration

Copy [node-a.json](../../../deploy/ub/examples/node-a.json) and
[node-b.json](../../../deploy/ub/examples/node-b.json). These are deliberately
non-runnable templates. Replace every `REPLACE_WITH_*`, example UID/GID, engine
PID, state path, source repository, and RFC 5737 endpoint with the deployment's
values. Select a new shared 32-lowercase-hex run ID, for example `openssl rand -hex 16`.
Both nodes must use exactly the same run, budget, adapter, owner and certificate
fingerprints. `node`/`peerNode`, boot metadata and local paths differ by host.

| Field | Meaning |
|---|---|
| `run` | Fresh two-node cache generation; not a template ID |
| `ownerNode` | Owns the directory and original lower repository |
| `tlsClient` | Both roots/SDKs connect to the owner's authenticated coordinator |
| `tlsServer` | Present only on the owner; pins the two client certificates |
| `sdk.uid/gid` | Actual ordinary SDK account identity |
| `sdk.region` | Region recognized by the installed SDK |
| `sdk.adapterSha256` | Hash of the installed adapter; update after every rebuild |
| `sdk.stateDir` | Must not exist; SDK creates it; protected parent belongs to SDK UID |
| `logicalBudgetBytes` | Capacity budget, not preallocated RAM; reference value64 GiB |
| `coverageLimitBytes` | Maximum permitted SDK backing coverage; must satisfy SDK validation |
| `device.stateDir` | Fresh root-owned existing directory for root journal/WAL |
| `readerUid/Gid` | Identity/group of daemon clients connecting to the broker |
| `sourceRepository` | Owner only; managed directory of immutable raw lowers |
| `sharedBlocks` | Must be true; old flat/index-based Provider modes are unsupported |

Use separate config copies if necessary for ownership and key permissions:
`/etc/aenv/ub/device.json` for root and `/etc/aenv/ub/sdk.json` for SDK. Their
operational values must match; TLS file paths may differ to use role-owned
private copies of the same identities. The SDK role needs access to the certificate and
key files named by its config; provision private copies with the correct owner
instead of weakening private-key modes.

Example directory preparation (replace `RUN` with the selected run):

```bash
install -d -o root -g aenv -m 0750 /etc/aenv/ub /run/aenv-ub
install -d -o root -g aenv -m 0750 /run/aenv-ub/root
install -d -o aenv -g aenv -m 0750 /run/aenv-ub/sdk
install -d -o root -g root -m 0755 /var/lib/aenv-ub
install -d -o aenv -g aenv -m 0750 /var/lib/aenv-ub/sdk
install -d -o root -g root -m 0700 /var/lib/aenv-ub/root
install -d -o root -g root -m 0700 /var/lib/aenv-ub/root/RUN
```

Set the configuration state paths consistently. Ancestors must be canonical and
not group/world writable. Do not create the final SDK state directory. The sample separates root and SDK socket parents because each listener requires
its immediate parent to belong to its own UID. Both roles must be able to traverse
the other's parent and connect to the group-accessible control socket. If the
daemon uses an ordinary reader group, grant that group traverse access to the
root broker directory without making it writable. Runtime directories under
`/run` must be recreated with these permissions after reboot.

## 3. Start the services

On both hosts validate the completed root configuration:

```bash
agentenv-ub-provider validate /etc/aenv/ub/device.json
```

Start each host's SDK role as the configured ordinary account, then each host's
root role. Keep the processes supervised and logs private. Root startup waits
for SDK initialization and both nodes' readiness, so start both nodes concurrently.

```bash
# Ordinary SDK account, with its matching private key/config access:
agentenv-ub-provider sdk /etc/aenv/ub/sdk.json
# Separate privileged terminal/service:
agentenv-ub-provider root /etc/aenv/ub/device.json
```

[SDK](../../../deploy/ub/agentenv-ub-sdk.service) and
[root](../../../deploy/ub/agentenv-ub-device.service) systemd units are starting
points. Adjust identities, permissions and environment for the installed SDK.
No `Restart=always` is provided: uncertain generations must not be restarted blindly.
Do not stop a Provider while consumers still reference its shared backing.

Set Server configuration on each host:

```toml
[snapshot]
rootfs_backing_mode = "ub_shared"
shared_broker = "/run/aenv-ub/root/shared.sock"
```

Use the actual broker path if directories were separated above. Keep the rest
of the ordinary Server configuration, snapshot store, daemon executable and
Firecracker paths. Configure host network and API port 8000 consistently; authenticate
CLI against that host's Server. `API_ADDR=0.0.0.0:8000` is an explicit example;
protect API access according to the normal deployment guide.

For a foreground Server (after normal host provisioning), an explicit example is:

```bash
API_ADDR=0.0.0.0:8000 server --config /etc/aenv/config.toml
```

Run as the configured Server account, with the repository's required capabilities.
The broker `readerUid/Gid` must match the actual daemon, not the SDK account by
assumption. The example uses reader UID/GID0 for a privileged daemon; replace
these and the directory traversal permissions for an ordinary daemon.

Start the daemon/Server through the repository's existing deployment mechanism.
Check API health, `aenv template ls`, and `aenv ls` on each host. A CLI pointed at
another API does not prove the local Server is running.

## 4. Minimal functional validation

1. Use the same committed template on both nodes. Check digest/length closure
   and select independent sandbox uppers. Create both sandboxes, then read the
   same previously untouched lower data through the actual workload.
2. Save `agentenv-ub-provider status /etc/aenv/ub/device.json` on each node.
   Expect `faulted=false`; after both complete, directory pending count 0.
3. Verify owner `sourceDirectReads/sourceDirectBytes` increase for a first load.
   Repeated access must reuse the shared unit. N's source-read counters may be0.
4. Correlate `UB_SHARED_FILLED` and `UB_SHARED_BOUND` for the same digest/block:
   pool, slot, length, hash and origin must agree. Metadata readiness alone is
   not proof of a true first load or same-slot sharing.
5. Write different data to the same writable path in each sandbox, and verify
   one sandbox cannot observe the other's private upper changes. Preserve the
   raw result; do not infer isolation only from separate sandbox IDs.
6. Delete the test sandboxes and confirm CLI/API empty and no corresponding FC
   or ublk consumers remain. Do not equate sandbox deletion with UB pool retirement.

`status` samples bounded binding indices and reports live counters; `inspect`
replays journal/WAL. Initial JSON files are not live status and must not be used
as an up-to-date pool/binding directory.

## 5. Stop, retire and restart

After both nodes' sandboxes and consumers have stopped:

1. Owner: `agentenv-ub-provider close /etc/aenv/ub/device.json` closes admission.
2. Both nodes: `agentenv-ub-provider drain /etc/aenv/ub/device.json`. If leases,
   active reads or pending fills remain, resolve them and retry; do not bypass
   the failure. Importer drain confirms import release.
3. Owner: `agentenv-ub-provider finish /etc/aenv/ub/device.json` after both drains.
4. Verify SDK retirement and every journaled OBMM window/object, not only the
   first volume. Only then stop the supervised roles and archive their journals.

Never replace this sequence with global UB cleanup, module unloading or killing
an active engine. Partial failures retain state for diagnosis. A reboot is not
proof that remote exports or imports were released. Do not reuse an uncertain
run or delete its state to force a new startup.

After a clean retirement/reboot, recheck engine/kernel/module/boot values, create
new run and state paths, and follow startup again. Complete crash recovery is
not established. To return to local mode, stop shared consumers normally, set
`rootfs_backing_mode="local"`, remove `shared_broker`, then restart Server.

## 6. Failure checks

| Failure | Check |
|---|---|
| Permission/config rejection | Actual role UID/GID, protected ancestors, private key and adapter permissions |
| Startup waits | Both root/SDK roles; mTLS/SAN/fingerprints; coordinator network |
| Engine/schema mismatch | Supported engine hash/size and matching SDK; never disable attestation |
| Missing lower/Direct I/O error | Owner sourceRepository, digest filename, immutable length, filesystem alignment |
| Adapter map/coverage failure | Correct SDK headers/runtime, region, matching adapter hash, available UB quota |
| Restore fails | First FC and daemon error, guest/host dependency versions; do not attribute every FC failure to Provider |
| Drain refuses | Live consumer leases, active I/O, pending directory fill and all volume references |

See [the validation and reproduction contract](ub-shared-rootfs-validation.md)
for the 55-template experiment; the minimal check above does not reproduce its
capacity or latency results.
