use crate::config::Config;
use crate::control::{find_root, CoordReply, CoordRequest, Envelope, RootRequest, Unit};
use crate::journal::{self, Journal, Op};
use crate::sdk::{ArenaSdk, PoolDescriptor, POOL_BYTES};
use anyhow::{bail, ensure, Context, Result};
use overlaybd::backend::demand_layout::LOAD_BYTES;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use uuid::Uuid;

#[derive(Clone, Serialize)]
struct Pool {
    id: String,
    descriptor: Option<PoolDescriptor>,
    origin: Option<String>,
    used: u64,
}

#[derive(Clone, Serialize)]
struct PublishedUnit {
    unit: Unit,
    ready: bool,
}

#[derive(Clone, Serialize)]
struct DirectoryState {
    run: String,
    manifest: String,
    logical_budget_bytes: u64,
    ready: BTreeSet<String>,
    drained: BTreeMap<String, Vec<PoolDescriptor>>,
    pools: Vec<Pool>,
    node_pools: BTreeMap<String, BTreeSet<String>>,
    units: BTreeMap<u64, PublishedUnit>,
    block_indices: BTreeMap<String, (u64, u64)>,
    layer_sizes: BTreeMap<String, u64>,
    pending: BTreeSet<u64>,
    closed: bool,
    faulted: bool,
    released: bool,
}

fn flags_delta(state: &DirectoryState) -> Result<Vec<Op>> {
    Ok(vec![
        journal::put(&["pending"], &state.pending)?,
        journal::put(&["closed"], state.closed)?,
        journal::put(&["faulted"], state.faulted)?,
        journal::put(&["released"], state.released)?,
    ])
}
fn unit_delta(state: &DirectoryState, index: u64, issued: bool) -> Result<Vec<Op>> {
    let mut ops = vec![journal::put(
        &["units", &index.to_string()],
        state
            .units
            .get(&index)
            .context("unit journal entry missing")?,
    )?];
    if issued {
        ops.push(journal::put(&["node_pools"], &state.node_pools)?);
    }
    Ok(ops)
}
fn reservation_delta(state: &DirectoryState, index: u64) -> Result<Vec<Op>> {
    let last = state.pools.len().checked_sub(1).context("pool missing")?;
    Ok(vec![
        journal::put(&["pools", &last.to_string()], &state.pools[last])?,
        journal::put(
            &["units", &index.to_string()],
            state.units.get(&index).context("reservation missing")?,
        )?,
    ])
}

pub struct Directory {
    config: Arc<Config>,
    sdk: Arc<Mutex<ArenaSdk>>,
    state: Mutex<DirectoryState>,
    completed: Condvar,
    wal: Mutex<Journal>,
}

impl Directory {
    pub fn new(config: Arc<Config>, sdk: Arc<Mutex<ArenaSdk>>) -> Result<Self> {
        let path = config
            .sdk
            .state_dir
            .parent()
            .context("SDK state must have parent")?
            .join(format!("directory-{}.json", config.run));
        let state = DirectoryState {
            run: config.run.clone(),
            manifest: config.image_tag().to_owned(),
            logical_budget_bytes: config.sdk.logical_budget_bytes,
            ready: BTreeSet::new(),
            drained: BTreeMap::new(),
            pools: Vec::new(),
            node_pools: BTreeMap::new(),
            units: BTreeMap::new(),
            block_indices: BTreeMap::new(),
            layer_sizes: BTreeMap::new(),
            pending: BTreeSet::new(),
            closed: false,
            faulted: false,
            released: false,
        };
        let wal = Journal::create(&path, &state)?;
        Ok(Self {
            config,
            sdk,
            state: Mutex::new(state),
            completed: Condvar::new(),
            wal: Mutex::new(wal),
        })
    }

    fn save(&self, state: &mut DirectoryState) -> Result<()> {
        // Infrequent lifecycle/pool metadata, not the complete unit directory.
        let ops = vec![
            journal::put(&["ready"], &state.ready)?,
            journal::put(&["drained"], &state.drained)?,
            journal::put(&["node_pools"], &state.node_pools)?,
        ];
        self.persist(state, ops)
    }

    fn persist(&self, state: &mut DirectoryState, mut ops: Vec<Op>) -> Result<()> {
        ops.extend(flags_delta(state)?);
        let result = (|| -> Result<()> {
            let mut wal = lock(&self.wal)?;
            wal.append(ops)?;
            wal.checkpoint_if_due(state);
            Ok(())
        })();
        if result.is_err() {
            state.faulted = true;
            state.closed = true;
        }
        result
    }

    fn save_unit(&self, state: &mut DirectoryState, index: u64, issued: bool) -> Result<()> {
        let ops = unit_delta(state, index, issued)?;
        self.persist(state, ops)
    }

    fn save_pool(&self, state: &mut DirectoryState) -> Result<()> {
        let index = state
            .pools
            .len()
            .checked_sub(1)
            .context("pool intent missing")?;
        let op = journal::put(&["pools", &index.to_string()], &state.pools[index])?;
        self.persist(state, vec![op])
    }

    pub fn handle(&self, node: &str, envelope: Envelope<CoordRequest>) -> Result<CoordReply> {
        ensure!(
            envelope.run == self.config.run
                && envelope.manifest == self.config.image_tag()
                && self.config.nodes().contains(node),
            "coordinator run, node, or image differs"
        );
        let mut state = lock(&self.state)?;
        let nodes = self.config.nodes();
        match envelope.request {
            CoordRequest::Stats { indices } => {
                ensure!(indices.len() <= 64, "too many statistics sample indices");
                let ready = state.units.values().filter(|u| u.ready).count() as u64;
                Ok(CoordReply::Stats {
                    stats: serde_json::json!({
                        "run":state.run,"closed":state.closed,"faulted":state.faulted,"released":state.released,
                        "pending":state.pending.len(),"poolCount":state.pools.len(),
                        "allocatedBytes":state.pools.iter().filter_map(|p| p.descriptor.as_ref()).map(|p| p.bytes).sum::<u64>(),
                        "readyUnits":ready,"readyBytes":ready * LOAD_BYTES,
                        "journal":lock(&self.wal)?.stats(),
                        "sampleUnits":indices.iter().filter_map(|i| state.units.get(i)).filter(|u| u.ready).map(|u| &u.unit).collect::<Vec<_>>()
                    }),
                })
            }
            CoordRequest::Quiescent => {
                ensure!(
                    state.closed && !state.faulted && state.pending.is_empty(),
                    "directory must be closed with all fills confirmed before local drain"
                );
                Ok(CoordReply::Ack)
            }
            CoordRequest::Ready => {
                ensure!(
                    !state.closed && !state.faulted,
                    "directory admission is closed"
                );
                if state.ready.insert(node.to_string()) {
                    self.save(&mut state)?;
                }
                Ok(CoordReply::Ready {
                    both_ready: state.ready == nodes,
                    closed: state.closed,
                })
            }
            CoordRequest::Status => Ok(CoordReply::Ready {
                both_ready: state.ready == nodes,
                closed: state.closed || state.faulted,
            }),
            CoordRequest::SharedAcquire { read } => {
                drop(state);
                self.acquire_shared(node, read)
                    .map(|unit| CoordReply::Unit { unit })
            }
            CoordRequest::Halt => {
                state.closed = true;
                self.save(&mut state)?;
                Ok(CoordReply::Ack)
            }
            CoordRequest::Close => {
                ensure!(
                    node == self.config.owner_node && !state.faulted,
                    "only a healthy owner may close global admission"
                );
                state.closed = true;
                self.save(&mut state)?;
                Ok(CoordReply::Ack)
            }
            CoordRequest::Drained {
                mut pools,
                importer_finalized,
            } => {
                ensure!(
                    state.closed
                        && !state.faulted
                        && state.pending.is_empty()
                        && state.ready.contains(node),
                    "close admission first; unconfirmed state requires reconciliation"
                );
                validate_drain(
                    &state,
                    node,
                    &self.config.owner_node,
                    &mut pools,
                    importer_finalized,
                )?;
                if let Some(recorded) = state.drained.get(node) {
                    ensure!(*recorded == pools, "conflicting drain receipt");
                } else {
                    state.drained.insert(node.to_string(), pools);
                    self.save(&mut state)?;
                }
                Ok(CoordReply::Ack)
            }
            CoordRequest::Finish => {
                ensure!(
                    node == self.config.owner_node && !state.faulted,
                    "only a healthy owner can finish"
                );
                ensure!(
                    state.drained.keys().cloned().collect::<BTreeSet<_>>() == nodes,
                    "both nodes must drain before global release"
                );
                if !state.released {
                    state.closed = true;
                    self.save(&mut state)?;
                    if let Err(error) = lock(&self.sdk)?.finish_owner() {
                        state.faulted = true;
                        self.save(&mut state)?;
                        return Err(error.context("global SDK release outcome uncertain"));
                    }
                    state.released = true;
                    self.save(&mut state)?;
                }
                Ok(CoordReply::Ack)
            }
        }
    }

    // Pool allocation is serialized, but source I/O runs outside the directory
    // mutex. Other blocks and READY lookups can proceed while a fill is in flight.
    fn acquire_shared(
        &self,
        node: &str,
        read: overlaybd::backend::shared_lower::BlockRead,
    ) -> Result<Unit> {
        read.validate()?;
        let mut state = lock(&self.state)?;
        ensure!(self.config.device.shared_blocks, "shared mode required");
        ensure!(
            !state.closed
                && !state.faulted
                && state.ready == self.config.nodes()
                && state.drained.is_empty(),
            "shared admission closed"
        );
        let count = state.block_indices.len();
        let index = shared_index(&mut state, &read, self.config.sdk.logical_budget_bytes)?;
        if state.block_indices.len() != count {
            let key = format!("{}:{}", read.digest, read.block());
            let ops = vec![
                journal::put(&["block_indices", &key], (index, read.file_bytes))?,
                journal::put(&["layer_sizes", &read.digest], read.file_bytes)?,
            ];
            self.persist(&mut state, ops)?;
        }
        let mut published = false;
        while state.pending.contains(&index) {
            state = self
                .completed
                .wait(state)
                .map_err(|_| anyhow::anyhow!("directory lock poisoned"))?;
        }
        ensure!(!state.closed && !state.faulted, "shared admission closed");
        if lookup_unit(&state, index)?.is_none() {
            let reservation = self.reserve(&mut state, index);
            let unit = match reservation {
                Ok(unit) => unit,
                Err(error) => {
                    state.closed = true;
                    state.faulted = true;
                    self.save(&mut state)?;
                    return Err(error.context("allocation uncertain; retained for reconciliation"));
                }
            };
            state.pending.insert(index);
            drop(state);
            let result = find_root(
                &self.config,
                RootRequest::Fill {
                    read: Some(read),
                    pool: unit.pool,
                    slot_offset: unit.slot_offset,
                    index,
                },
            );
            state = lock(&self.state)?;
            state.pending.remove(&index);
            self.completed.notify_all();
            let publication = (|| -> Result<()> {
                let reply = result?;
                let filled = state.units.get_mut(&index).context("reservation lost")?;
                filled.unit.sha256 = reply.sha256.context("fill omitted digest")?;
                crate::config::digest(&filled.unit.sha256)?;
                filled.unit.length = reply.length.context("fill omitted length")?;
                ensure!(
                    filled.unit.length == LOAD_BYTES,
                    "invalid shared fill length"
                );
                filled.ready = true;
                published = true;
                Ok(())
            })();
            if let Err(error) = publication {
                state.closed = true;
                state.faulted = true;
                self.save(&mut state)?;
                return Err(error.context("fill uncertain; retained for reconciliation"));
            }
        }
        let unit = lookup_unit(&state, index)?.context("publication missing")?;
        let issued = state
            .node_pools
            .entry(node.to_owned())
            .or_default()
            .insert(unit.pool.pool_uuid.clone());
        if issued || published {
            self.save_unit(&mut state, index, issued)?;
        }
        Ok(unit)
    }

    fn reserve(&self, state: &mut DirectoryState, index: u64) -> Result<Unit> {
        if state
            .pools
            .last()
            .is_none_or(|pool| pool.used == POOL_BYTES / LOAD_BYTES)
        {
            let id = Uuid::now_v7().to_string();
            state.pools.push(Pool {
                id: id.clone(),
                descriptor: None,
                origin: None,
                used: 0,
            });
            self.save_pool(state)?;
            let pool = lock(&self.sdk)?.create(&id)?;
            state.pools.last_mut().unwrap().descriptor = Some(pool.clone());
            self.save_pool(state)?;
            let reply = find_root(&self.config, RootRequest::Attach { pool })?;
            state.pools.last_mut().unwrap().origin = reply.origin;
            self.save_pool(state)?;
        }
        let pool = state
            .pools
            .last_mut()
            .context("missing pool after allocation")?;
        let unit = Unit {
            index,
            pool: pool
                .descriptor
                .clone()
                .context("pool allocation not confirmed")?,
            slot_offset: pool.used * LOAD_BYTES,
            length: 0,
            sha256: String::new(),
            origin: pool
                .origin
                .clone()
                .context("owner export mapping unconfirmed")?,
        };
        pool.used += 1;
        // Record the reservation before asking for the fill so a crash
        // leaves a recoverable intent rather than a silent double-fill.
        state.units.insert(
            index,
            PublishedUnit {
                unit: Unit {
                    index,
                    pool: unit.pool.clone(),
                    slot_offset: unit.slot_offset,
                    length: 0,
                    sha256: String::new(),
                    origin: unit.origin.clone(),
                },
                ready: false,
            },
        );
        let ops = reservation_delta(state, index)?;
        self.persist(state, ops)?;
        Ok(unit)
    }
}

fn shared_index(
    state: &mut DirectoryState,
    read: &overlaybd::backend::shared_lower::BlockRead,
    budget: u64,
) -> Result<u64> {
    read.validate()?;
    if let Some(size) = state.layer_sizes.get(&read.digest) {
        ensure!(
            *size == read.file_bytes,
            "conflicting immutable layer length"
        );
    }
    let key = format!("{}:{}", read.digest, read.block());
    if let Some((index, _)) = state.block_indices.get(&key) {
        return Ok(*index);
    }
    let index = state.block_indices.len() as u64;
    ensure!(index < budget / LOAD_BYTES, "shared cache budget exhausted");
    state
        .layer_sizes
        .insert(read.digest.clone(), read.file_bytes);
    state.block_indices.insert(key, (index, read.file_bytes));
    Ok(index)
}

fn lookup_unit(state: &DirectoryState, index: u64) -> Result<Option<Unit>> {
    match state.units.get(&index) {
        None => Ok(None),
        Some(unit) if unit.ready => Ok(Some(unit.unit.clone())),
        Some(_) => bail!("existing fill result is uncertain"),
    }
}

fn validate_drain(
    state: &DirectoryState,
    node: &str,
    owner: &str,
    pools: &mut [PoolDescriptor],
    importer_finalized: bool,
) -> Result<()> {
    ensure!(
        importer_finalized == (node != owner),
        "incorrect role drain disposition"
    );
    let used = state.node_pools.get(node);
    let mut expected = state
        .pools
        .iter()
        .filter(|pool| node == owner || used.is_some_and(|set| set.contains(&pool.id)))
        .map(|pool| pool.descriptor.clone().context("pool allocation uncertain"))
        .collect::<Result<Vec<_>>>()?;
    expected.sort_by(|a, b| a.pool_uuid.cmp(&b.pool_uuid));
    pools.sort_by(|a, b| a.pool_uuid.cmp(&b.pool_uuid));
    ensure!(
        expected == pools,
        "node's drained pool set differs from issued assignments"
    );
    Ok(())
}

pub fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| anyhow::anyhow!("UB demand state lock is poisoned"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_directory_records_replay_reservation_ready_and_lifecycle_without_full_table() {
        let mut state = state();
        let descriptor = pool("p0");
        let digest = format!("sha256:{}", "a".repeat(64));
        let file_bytes = 501 * LOAD_BYTES;
        state.pools.push(Pool {
            id: "p0".into(),
            descriptor: Some(descriptor.clone()),
            origin: Some("origin".into()),
            used: 500,
        });
        state.layer_sizes.insert(digest.clone(), file_bytes);
        for index in 0..500u64 {
            state
                .block_indices
                .insert(format!("{digest}:{index}"), (index, file_bytes));
            state.units.insert(
                index,
                PublishedUnit {
                    ready: true,
                    unit: Unit {
                        index,
                        pool: descriptor.clone(),
                        slot_offset: index * LOAD_BYTES,
                        length: LOAD_BYTES,
                        sha256: "cc".repeat(32),
                        origin: "origin".into(),
                    },
                },
            );
        }
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("directory.json");
        let mut wal = Journal::create(&path, &state).unwrap();
        let read = overlaybd::backend::shared_lower::BlockRead {
            digest: digest.clone(),
            file_bytes,
            offset: 500 * LOAD_BYTES,
            bytes: 1,
        };
        let index = shared_index(&mut state, &read, 64u64 << 30).unwrap();
        assert_eq!(index, 500);
        let key = format!("{digest}:{index}");
        let mut ops = vec![
            journal::put(&["block_indices", &key], (index, file_bytes)).unwrap(),
            journal::put(&["layer_sizes", &digest], file_bytes).unwrap(),
        ];
        ops.extend(flags_delta(&state).unwrap());
        wal.append(ops).unwrap();
        state.pools[0].used += 1;
        state.units.insert(
            index,
            PublishedUnit {
                ready: false,
                unit: Unit {
                    index,
                    pool: descriptor,
                    slot_offset: index * LOAD_BYTES,
                    length: 0,
                    sha256: String::new(),
                    origin: "origin".into(),
                },
            },
        );
        let mut ops = reservation_delta(&state, index).unwrap();
        ops.extend(flags_delta(&state).unwrap());
        wal.append(ops).unwrap();
        assert_eq!(
            journal::inspect(&path).unwrap()["units"]["500"]["ready"],
            false
        );
        state.pending.insert(index);
        wal.append(flags_delta(&state).unwrap()).unwrap();
        state.pending.remove(&index);
        let unit = state.units.get_mut(&index).unwrap();
        unit.ready = true;
        unit.unit.length = LOAD_BYTES;
        unit.unit.sha256 = "dd".repeat(32);
        state
            .node_pools
            .insert("B".into(), ["p0".to_owned()].into());
        let mut ops = unit_delta(&state, index, true).unwrap();
        ops.extend(flags_delta(&state).unwrap());
        wal.append(ops).unwrap();
        state.closed = true;
        wal.append(flags_delta(&state).unwrap()).unwrap();
        let mut replay = journal::inspect(&path).unwrap();
        replay.as_object_mut().unwrap().remove("_journal");
        assert_eq!(replay, serde_json::to_value(&state).unwrap());
        assert!(std::fs::metadata(path.with_extension("wal")).unwrap().len() < 16 * 1024);
    }

    #[test]
    fn shared_keys_deduplicate_across_templates_and_enforce_global_size() {
        use overlaybd::backend::shared_lower::BlockRead;
        let mut state = state();
        let mut read = BlockRead {
            digest: format!("sha256:{}", "a".repeat(64)),
            file_bytes: 2 * LOAD_BYTES,
            offset: 0,
            bytes: 1,
        };
        assert_eq!(shared_index(&mut state, &read, 2 * LOAD_BYTES).unwrap(), 0);
        assert_eq!(shared_index(&mut state, &read, 2 * LOAD_BYTES).unwrap(), 0);
        read.offset = LOAD_BYTES;
        read.file_bytes += 1;
        assert!(shared_index(&mut state, &read, 2 * LOAD_BYTES).is_err());
        read.file_bytes -= 1;
        assert_eq!(shared_index(&mut state, &read, 2 * LOAD_BYTES).unwrap(), 1);
        read.digest = format!("sha256:{}", "b".repeat(64));
        assert!(shared_index(&mut state, &read, 2 * LOAD_BYTES).is_err());
        assert_eq!(state.block_indices.len(), 2);
        assert_eq!(state.layer_sizes.len(), 1);
    }

    fn state() -> DirectoryState {
        DirectoryState {
            run: "aa".repeat(16),
            manifest: "bb".repeat(32),
            logical_budget_bytes: 64u64 << 30,
            ready: BTreeSet::new(),
            drained: BTreeMap::new(),
            pools: Vec::new(),
            node_pools: BTreeMap::new(),
            units: BTreeMap::new(),
            block_indices: BTreeMap::new(),
            layer_sizes: BTreeMap::new(),
            pending: BTreeSet::new(),
            closed: false,
            faulted: false,
            released: false,
        }
    }

    fn pool(id: &str) -> PoolDescriptor {
        PoolDescriptor {
            run: "aa".repeat(16),
            owner_node: "A".into(),
            pool_uuid: id.into(),
            object_name: format!("aenv_{id}"),
            bytes: POOL_BYTES,
        }
    }

    #[test]
    fn pending_unit_never_yields_a_slot_and_ready_unit_reuses_assignment() {
        let mut state = state();
        assert!(lookup_unit(&state, 12).unwrap().is_none());
        state.units.insert(
            12,
            PublishedUnit {
                unit: Unit {
                    index: 12,
                    pool: pool("a"),
                    slot_offset: LOAD_BYTES,
                    length: LOAD_BYTES,
                    sha256: "cc".repeat(32),
                    origin: "dd".repeat(32),
                },
                ready: false,
            },
        );
        assert!(lookup_unit(&state, 12).is_err());
        state.units.get_mut(&12).unwrap().ready = true;
        let unit = lookup_unit(&state, 12).unwrap().unwrap();
        assert_eq!(
            (unit.index, unit.pool.pool_uuid.as_str(), unit.slot_offset),
            (12, "a", LOAD_BYTES)
        );
    }

    #[test]
    fn importer_must_confirm_every_issued_pool_and_finalization() {
        let mut state = state();
        state.pools = ["first", "second"]
            .into_iter()
            .map(|id| Pool {
                id: id.into(),
                descriptor: Some(pool(id)),
                origin: None,
                used: 1,
            })
            .collect();
        state
            .node_pools
            .insert("B".into(), ["first".to_string()].into());
        assert!(validate_drain(&state, "B", "A", &mut [], true).is_err());
        assert!(validate_drain(&state, "B", "A", &mut [pool("first")], false).is_err());
        assert!(
            validate_drain(&state, "B", "A", &mut [pool("first"), pool("second")], true).is_err()
        );
        validate_drain(&state, "B", "A", &mut [pool("first")], true).unwrap();
        assert!(validate_drain(&state, "A", "A", &mut [pool("first")], false).is_err());
        validate_drain(
            &state,
            "A",
            "A",
            &mut [pool("second"), pool("first")],
            false,
        )
        .unwrap();
    }
}
