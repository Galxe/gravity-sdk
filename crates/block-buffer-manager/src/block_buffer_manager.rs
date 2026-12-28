use anyhow::format_err;
use aptos_executor_types::StateComputeResult;
use gaptos::{
    api_types::{self, account::ExternalAccountAddress, u256_define::TxnHash},
    aptos_types::{
        block_info::EpochBlockInfo, epoch_state::EpochState, idl::convert_validator_set,
    },
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{
        mpsc::{self, Receiver, Sender},
        Mutex, Notify,
    },
    time::Instant,
};

use tracing::{debug, info, warn};

use gaptos::api_types::{
    compute_res::{ComputeRes, TxnStatus},
    events::contract_event::GravityEvent,
    u256_define::BlockId,
    ExternalBlock, VerifiedTxn, VerifiedTxnWithAccountSeqNum,
};

// Type alias to reduce complexity
type TxFilterFn = Box<dyn Fn((ExternalAccountAddress, u64, TxnHash)) -> bool>;

pub struct TxnItem {
    pub txns: Vec<VerifiedTxnWithAccountSeqNum>,
    pub gas_limit: u64,
    pub insert_time: SystemTime,
}

pub trait TxPool: Send + Sync + 'static {
    /// Return the best transactions to include in a block.
    ///
    /// `limit` bounds the number of transactions; `max_bytes` bounds their
    /// cumulative payload size. `max_bytes` is a prefetch hint used to avoid
    /// eagerly draining a cached iterator far past the byte budget — the
    /// consensus-facing byte limit is enforced authoritatively by the caller
    /// (`Mempool::get_batch_inner`), which measures the fully-serialized
    /// transaction rather than just the payload bytes.
    fn best_txns(
        &self,
        filter: Option<TxFilterFn>,
        limit: usize,
        max_bytes: u64,
    ) -> Box<dyn Iterator<Item = VerifiedTxn>>;

    fn get_broadcast_txns(
        &self,
        filter: Option<TxFilterFn>,
    ) -> Box<dyn Iterator<Item = VerifiedTxn>>;

    // add external txns to the tx pool
    fn add_external_txn(&self, txns: VerifiedTxn) -> bool;

    fn remove_txns(&self, txns: Vec<VerifiedTxn>);
}

pub struct EmptyTxPool {}

impl EmptyTxPool {
    pub fn boxed() -> Box<dyn TxPool> {
        Box::new(Self {})
    }
}

impl TxPool for EmptyTxPool {
    fn best_txns(
        &self,
        _filter: Option<TxFilterFn>,
        _limit: usize,
        _max_bytes: u64,
    ) -> Box<dyn Iterator<Item = VerifiedTxn>> {
        Box::new(vec![].into_iter())
    }

    fn get_broadcast_txns(
        &self,
        _filter: Option<TxFilterFn>,
    ) -> Box<dyn Iterator<Item = VerifiedTxn>> {
        Box::new(vec![].into_iter())
    }

    fn add_external_txn(&self, _txns: VerifiedTxn) -> bool {
        false
    }

    fn remove_txns(&self, _txns: Vec<VerifiedTxn>) {}
}

pub struct TxnBuffer {
    // (txns, gas_limit)
    txns: Mutex<Vec<TxnItem>>,
}

pub struct BlockHashRef {
    pub block_id: BlockId,
    pub num: u64,
    pub hash: Option<[u8; 32]>,
    pub persist_notifier: Option<Sender<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub epoch: u64,
    pub block_number: u64,
}

impl BlockKey {
    pub fn new(epoch: u64, block_number: u64) -> Self {
        Self { epoch, block_number }
    }
}

#[derive(Debug)]
pub enum BlockState {
    Ordered {
        block: ExternalBlock,
        parent_id: BlockId,
        round: u64,
    },
    Computed {
        id: BlockId,
        compute_result: StateComputeResult,
    },
    Committed {
        hash: Option<[u8; 32]>,
        compute_result: StateComputeResult,
        id: BlockId,
        persist_notifier: Option<Sender<()>>,
    },
    /// Historical block recovered from storage, only has block id
    Historical {
        id: BlockId,
    },
}

impl BlockState {
    pub fn get_block_id(&self) -> BlockId {
        match self {
            BlockState::Ordered { block, .. } => block.block_meta.block_id,
            BlockState::Computed { id, .. } => *id,
            BlockState::Committed { id, .. } => *id,
            BlockState::Historical { id } => *id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[repr(u8)]
pub enum BufferState {
    Uninitialized,
    Ready,
    EpochChange,
}

#[derive(Default)]
pub struct BlockProfile {
    pub set_ordered_block_time: Option<SystemTime>,
    pub get_ordered_blocks_time: Option<SystemTime>,
    pub set_compute_res_time: Option<SystemTime>,
    pub get_executed_res_time: Option<SystemTime>,
    pub set_commit_blocks_time: Option<SystemTime>,
    pub get_committed_blocks_time: Option<SystemTime>,
}

pub struct BlockStateMachine {
    sender: tokio::sync::broadcast::Sender<()>,
    blocks: HashMap<BlockKey, BlockState>,
    profile: HashMap<BlockKey, BlockProfile>,
    latest_commit_block_number: u64,
    latest_finalized_block_number: u64,
    block_number_to_block_id: HashMap<u64, BlockId>,
    current_epoch: u64,
    next_epoch: Option<u64>,
    /// Moved from separate Mutex to eliminate nested locking.
    latest_epoch_change_block_number: u64,
    /// Cached epoch change metadata for suffix block handling.
    /// Set when a reconfig block is detected in `set_compute_res`, cleared in
    /// `release_inflight_blocks`. The `epoch_block_info` is fully populated at
    /// creation — `epoch_start_round` and `epoch_start_timestamp_usecs` are
    /// passed down from the consensus layer via `set_ordered_blocks`.
    /// Also serves as the source of truth for `is_suffix_block` and
    /// `get_epoch_change_block_info`, so the reth and consensus sides stay in sync.
    epoch_change_block_info: Option<EpochChangeCache>,
    /// Set after `release_inflight_blocks` has advanced `current_epoch` and pruned suffix blocks.
    /// This flag is consumed by the reth execution loop through `consume_epoch_change`.
    epoch_change_ready: bool,
}

impl BlockStateMachine {
    /// Returns true if the given block is a suffix block after an epoch change.
    fn is_suffix_block(&self, block_num: u64) -> bool {
        self.epoch_change_block_info
            .as_ref()
            .is_some_and(|cache| block_num > cache.epoch_block_info.block_number)
    }

    /// Returns true when a commit notification belongs to an old in-flight block that
    /// was intentionally dropped during epoch-change cleanup.
    fn is_stale_commit_after_epoch_change(&self, epoch: u64, block_num: u64) -> bool {
        epoch < self.current_epoch ||
            self.epoch_change_block_info.as_ref().is_some_and(|cache| {
                epoch == self.current_epoch && block_num > cache.epoch_block_info.block_number
            })
    }

    /// Record a profile measurement for the given block key.
    fn record_profile(&mut self, key: BlockKey, f: impl FnOnce(&mut BlockProfile)) {
        f(self.profile.entry(key).or_default());
    }
}

/// Caches the epoch change block's metadata.
/// Used by suffix blocks to carry consistent epoch transition info.
#[derive(Clone, Debug)]
pub struct EpochChangeCache {
    pub epoch_block_info: EpochBlockInfo,
    /// The new `EpochState` produced by the reconfig block. Suffix blocks reuse this
    /// when returning their dummy compute result so `has_reconfiguration() == true`,
    /// keeping the consensus-side `is_reconfiguration_suffix()` invariant intact
    /// (see `BufferItem::advance_to_executed_or_aggregated`). We intentionally do
    /// NOT reuse the reconfig block's full `StateComputeResult` — that would leak
    /// per-block execution output (root hash, txn status, events) to unrelated blocks.
    pub epoch_state: EpochState,
}

pub struct BlockBufferManagerConfig {
    pub wait_for_change_timeout: Duration,
    pub max_wait_timeout: Duration,
    pub remove_committed_blocks_interval: Duration,
    pub max_block_size: usize,
}

impl Default for BlockBufferManagerConfig {
    fn default() -> Self {
        Self {
            wait_for_change_timeout: Duration::from_millis(100),
            max_wait_timeout: Duration::from_secs(5),
            remove_committed_blocks_interval: Duration::from_secs(1),
            max_block_size: 256,
        }
    }
}

/// Manages the lifecycle of blocks through the GCEI pipeline:
/// Ordered -> Computed -> Committed.
///
/// # Epoch Transition Behavior
///
/// During epoch transitions, different validators may temporarily observe
/// different `current_epoch` values. This is expected and safe because:
///
/// 1. AptosBFT consensus ensures all validators converge to the same epoch.
/// 2. Blocks require 2/3+ quorum to commit, preventing finalization from a stale epoch.
/// 3. Epoch mismatches are handled gracefully: `set_ordered_blocks` drops mismatched blocks, and
///    `get_ordered_blocks` returns an error that the caller retries.
///
/// The divergence window is bounded by network propagation + processing time,
/// typically under 1 second.
pub struct BlockBufferManager {
    txn_buffer: TxnBuffer,
    block_state_machine: Mutex<BlockStateMachine>,
    buffer_state: AtomicU8,
    config: BlockBufferManagerConfig,
    // latest_epoch_change_block_number moved into BlockStateMachine
    ready_notifier: Arc<Notify>,
}

impl BlockBufferManager {
    pub fn new(config: BlockBufferManagerConfig) -> Arc<Self> {
        let (sender, _recv) = tokio::sync::broadcast::channel(1024);
        let block_buffer_manager = Self {
            txn_buffer: TxnBuffer { txns: Mutex::new(Vec::new()) },
            block_state_machine: Mutex::new(BlockStateMachine {
                sender,
                blocks: HashMap::new(),
                latest_commit_block_number: 0,
                latest_finalized_block_number: 0,
                block_number_to_block_id: HashMap::new(),
                profile: HashMap::new(),
                current_epoch: 0,
                next_epoch: None,
                latest_epoch_change_block_number: 0,
                epoch_change_block_info: None,
                epoch_change_ready: false,
            }),
            buffer_state: AtomicU8::new(BufferState::Uninitialized as u8),
            config,
            ready_notifier: Arc::new(Notify::new()),
        };
        let block_buffer_manager = Arc::new(block_buffer_manager);
        let clone = block_buffer_manager.clone();
        // spawn task to remove committed blocks
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(clone.config.remove_committed_blocks_interval).await;
                clone.remove_committed_blocks().await.unwrap();
            }
        });
        block_buffer_manager
    }

    async fn remove_committed_blocks(&self) -> Result<(), anyhow::Error> {
        let mut block_state_machine = self.block_state_machine.lock().await;
        if block_state_machine.blocks.len() < self.config.max_block_size {
            return Ok(());
        }
        let latest_persist_block_num = block_state_machine.latest_finalized_block_number;
        info!("remove_committed_blocks latest_persist_block_num: {:?}", latest_persist_block_num);
        block_state_machine.blocks.retain(|key, _| key.block_number >= latest_persist_block_num);
        block_state_machine.profile.retain(|key, _| key.block_number >= latest_persist_block_num);
        let _ = block_state_machine.sender.send(());
        Ok(())
    }

    pub async fn init(
        &self,
        latest_commit_block_number: u64,
        block_number_to_block_id_with_epoch: HashMap<u64, (u64, BlockId)>,
        initial_epoch: u64,
    ) -> anyhow::Result<()> {
        info!(
            "init block_buffer_manager with latest_commit_block_number: {:?} block_number_to_block_id count: {} initial_epoch: {}",
            latest_commit_block_number, block_number_to_block_id_with_epoch.len(), initial_epoch
        );
        let commit_block = if block_number_to_block_id_with_epoch.is_empty() {
            if latest_commit_block_number > 0 {
                return Err(format_err!(
                    "BlockBufferManager::init: latest_commit_block_number {} requires a non-empty block_number_to_block_id_with_epoch map",
                    latest_commit_block_number
                ));
            }
            None
        } else {
            Some(
                block_number_to_block_id_with_epoch
                    .get(&latest_commit_block_number)
                    .copied()
                    .ok_or_else(|| {
                        format_err!(
                            "BlockBufferManager::init: latest_commit_block_number {} not found in block_number_to_block_id_with_epoch map",
                            latest_commit_block_number
                        )
                    })?,
            )
        };

        let mut block_state_machine = self.block_state_machine.lock().await;
        // When init, the latest_finalized_block_number is the same as latest_commit_block_number
        block_state_machine.latest_commit_block_number = latest_commit_block_number;
        block_state_machine.latest_finalized_block_number = latest_commit_block_number;
        // Extract block_id only for block_number_to_block_id mapping
        block_state_machine.block_number_to_block_id = block_number_to_block_id_with_epoch
            .iter()
            .map(|(block_num, (_epoch, block_id))| (*block_num, *block_id))
            .collect();
        // Initialize current_epoch from the parameter
        block_state_machine.current_epoch = initial_epoch;
        if let Some((commit_block_epoch, commit_block_id)) = commit_block {
            block_state_machine.blocks.insert(
                BlockKey::new(commit_block_epoch, latest_commit_block_number),
                BlockState::Historical { id: commit_block_id },
            );
            // Access via block_state_machine instead of separate mutex
            block_state_machine.latest_epoch_change_block_number = 0;
        }
        self.buffer_state.store(BufferState::Ready as u8, Ordering::SeqCst);
        // Notify all waiters that buffer is ready
        self.ready_notifier.notify_waiters();
        Ok(())
    }

    /// Update the current epoch. Called by EpochManager at start to set the correct epoch
    /// from epoch_state after reconfig notification.
    pub async fn init_epoch(&self, epoch: u64) {
        info!("init_epoch: updating current_epoch to {}", epoch);
        let mut block_state_machine = self.block_state_machine.lock().await;
        block_state_machine.current_epoch = epoch;
    }

    // Helper method to wait for changes
    async fn wait_for_change(&self, timeout: Duration) -> Result<(), anyhow::Error> {
        let mut receiver = {
            let block_state_machine = self.block_state_machine.lock().await;
            block_state_machine.sender.subscribe()
        };

        tokio::select! {
            _ = receiver.recv() => Ok(()),
            _ = tokio::time::sleep(timeout) => Err(anyhow::anyhow!("Timeout waiting for change"))
        }
    }

    pub async fn recv_unbroadcasted_txn(&self) -> Result<Vec<VerifiedTxn>, anyhow::Error> {
        Err(anyhow::anyhow!("recv_unbroadcasted_txn is not yet implemented"))
    }

    pub async fn push_txns(&self, txns: &mut Vec<VerifiedTxnWithAccountSeqNum>, gas_limit: u64) {
        tracing::info!("push_txns txns len: {:?}", txns.len());
        let mut pool_txns = self.txn_buffer.txns.lock().await;
        pool_txns.push(TxnItem {
            txns: std::mem::take(txns),
            gas_limit,
            insert_time: SystemTime::now(),
        });
    }

    pub fn is_ready(&self) -> bool {
        self.buffer_state.load(Ordering::SeqCst) != BufferState::Uninitialized as u8
    }

    async fn wait_until_ready(&self) {
        while !self.is_ready() {
            let notified = self.ready_notifier.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.is_ready() {
                break;
            }

            notified.await;
        }
    }

    pub fn is_epoch_change(&self) -> bool {
        self.buffer_state.load(Ordering::SeqCst) == BufferState::EpochChange as u8
    }

    /// Consume the epoch change and return (new_epoch, epoch_change_block_number).
    /// Also resets `latest_epoch_change_block_number` to 0: this field doubles as a
    /// pending-epoch-change flag, and `release_inflight_blocks` uses it to decide
    /// which blocks to retain (reset-to-0 means "drop everything leftover").
    /// Suffix-block lookups no longer depend on this field — they use
    /// `epoch_change_block_info` directly, which lives until `release_inflight_blocks`.
    /// `epoch_change_ready` is set by `release_inflight_blocks` after the mutex-protected
    /// epoch state has been advanced. Consumers must observe this flag while holding the same
    /// mutex so the epoch and transition state have a clear happens-before relation.
    pub async fn consume_epoch_change(&self) -> (u64, u64) {
        let mut block_state_machine = self.block_state_machine.lock().await;
        let epoch_change_block_number = block_state_machine.latest_epoch_change_block_number;

        // Use next_epoch if available (set by calculate_new_epoch_state),
        // otherwise fall back to current_epoch.
        let new_epoch = block_state_machine.next_epoch.unwrap_or(block_state_machine.current_epoch);

        // DO NOT advance current_epoch here. It MUST only be advanced in `release_inflight_blocks`
        // when the consensus pipeline officially transitions.

        block_state_machine.latest_epoch_change_block_number = 0;

        // DO NOT clear epoch_change_block_info here. Suffix handling in get_executed_res and
        // get_epoch_change_block_info relies on it to identify suffix blocks and return dummy
        // execution results. It will be cleared in release_inflight_blocks. Only now signal
        // that the epoch change has been consumed.
        block_state_machine.epoch_change_ready = false;
        self.buffer_state.store(BufferState::Ready as u8, Ordering::SeqCst);

        // If epoch_change_block_number is 0, it means this is a redundant call
        // (release_inflight_blocks can set buffer_state=EpochChange again after
        // a previous consume). Use latest_commit_block_number as fallback to
        // prevent the caller from resetting start_ordered_block to 1.
        let effective_block_number = if epoch_change_block_number == 0 {
            block_state_machine.latest_commit_block_number
        } else {
            epoch_change_block_number
        };

        (new_epoch, effective_block_number)
    }

    // Access via block_state_machine instead of separate mutex
    pub async fn latest_epoch_change_block_number(&self) -> u64 {
        let bsm = self.block_state_machine.lock().await;
        bsm.latest_epoch_change_block_number
    }

    pub async fn pop_txns(
        &self,
        max_size: usize,
        gas_limit: u64,
    ) -> Result<Vec<VerifiedTxnWithAccountSeqNum>, anyhow::Error> {
        let mut txn_buffer = self.txn_buffer.txns.lock().await;
        let mut total_gas_limit = 0u64;
        let mut count = 0usize;
        let total_txn = txn_buffer.iter().map(|item| item.txns.len()).sum::<usize>();
        tracing::info!("pop_txns total_txn: {:?}", total_txn);

        // GSDK-024: Fixed off-by-one — account for every item's gas uniformly.
        // The split_point is the index of the first item that would exceed the limit.
        let split_point = txn_buffer
            .iter()
            .position(|item| {
                if total_gas_limit + item.gas_limit > gas_limit || count >= max_size {
                    return true;
                }
                total_gas_limit += item.gas_limit;
                count += 1;
                false
            })
            .unwrap_or(txn_buffer.len());

        // Avoid head-of-line blocking when the first buffered batch is larger than `gas_limit`.
        // In that case `split_point` is `0`; drain one batch so the queue can keep making progress.
        let valid_item = if split_point == 0 && !txn_buffer.is_empty() && max_size > 0 {
            warn!(
                "first txn batch gas {} exceeds limit {}, draining one batch to avoid stalling",
                txn_buffer[0].gas_limit, gas_limit
            );
            txn_buffer.drain(0..1).collect::<Vec<_>>()
        } else {
            txn_buffer.drain(0..split_point).collect::<Vec<_>>()
        };
        drop(txn_buffer);
        let mut result = Vec::new();
        for mut item in valid_item {
            result.extend(std::mem::take(&mut item.txns));
        }
        Ok(result)
    }

    pub async fn set_ordered_blocks(
        &self,
        parent_id: BlockId,
        block: ExternalBlock,
        round: u64,
    ) -> Result<(), anyhow::Error> {
        self.wait_until_ready().await;
        info!(
            "set_ordered_blocks {:?} num {:?} epoch {:?} parent_id {:?}",
            block.block_meta.block_id,
            block.block_meta.block_number,
            block.block_meta.epoch,
            parent_id
        );
        let mut block_state_machine = self.block_state_machine.lock().await;
        let current_epoch = block_state_machine.current_epoch;

        if block_state_machine.epoch_change_ready {
            return Err(anyhow::anyhow!(
                "set_ordered_blocks: epoch change is waiting to be consumed at block {}",
                block_state_machine.latest_epoch_change_block_number
            ));
        }

        // Check epoch validity with metrics for dropped blocks
        if block.block_meta.epoch < current_epoch {
            warn!(
                "set_ordered_blocks: ignoring block {} with old epoch {} (current epoch: {}). \
                 Metric: block_buffer_manager_dropped_blocks{{reason=old_epoch}}",
                block.block_meta.block_number, block.block_meta.epoch, current_epoch
            );
            return Ok(());
        }

        if block.block_meta.epoch > current_epoch {
            // Future-epoch blocks should not arrive under correct consensus.
            // Return an error to surface the issue.
            let msg = format!(
                "set_ordered_blocks: block {} has future epoch {} (current epoch: {}). \
                 Metric: block_buffer_manager_dropped_blocks{{reason=future_epoch}}",
                block.block_meta.block_number, block.block_meta.epoch, current_epoch
            );
            warn!("{}", msg);
            return Err(anyhow::anyhow!("{msg}"));
        }

        // At this point: block.block_meta.epoch == current_epoch
        // Check if block (epoch, number) already exists
        let block_key = BlockKey::new(block.block_meta.epoch, block.block_meta.block_number);
        if let Some(existing_state) = block_state_machine.blocks.get(&block_key) {
            let existing_block_id = existing_state.get_block_id();
            if existing_block_id == block.block_meta.block_id {
                warn!(
                    "set_ordered_blocks: block {} with epoch {} and id {:?} already exists",
                    block.block_meta.block_number,
                    block.block_meta.epoch,
                    block.block_meta.block_id
                );
            } else {
                warn!(
                    "set_ordered_blocks: block {} with epoch {} already exists with different id (existing: {:?}, new: {:?})",
                    block.block_meta.block_number, block.block_meta.epoch, existing_block_id, block.block_meta.block_id
                );
            }
            return Ok(());
        }
        let block_num = block.block_meta.block_number;
        // Try to find parent in current epoch first, then try previous epoch
        // Guard against underflow when block_number == 0
        let actual_parent_id = if let Some(parent_block_num) = block_num.checked_sub(1) {
            let parent_key_current = BlockKey::new(block.block_meta.epoch, parent_block_num);
            let parent_key_prev_epoch = if block.block_meta.epoch > 0 {
                Some(BlockKey::new(block.block_meta.epoch - 1, parent_block_num))
            } else {
                None
            };
            let actual_parent = block_state_machine.blocks.get(&parent_key_current).or_else(|| {
                parent_key_prev_epoch.and_then(|key| block_state_machine.blocks.get(&key))
            });
            match actual_parent {
                Some(state) => state.get_block_id(),
                None => {
                    info!("block number {} with no parent", block_num);
                    parent_id
                }
            }
        } else {
            // block_number == 0, no parent to look up
            info!("block number 0, using provided parent_id");
            parent_id
        };
        let parent_id = if actual_parent_id == parent_id {
            parent_id
        } else {
            // TODO(gravity_alex): assert epoch
            info!("set_ordered_blocks parent_id is not the same as actual_parent_id {:?} {:?}, might be epoch change", parent_id, actual_parent_id);
            actual_parent_id
        };

        block_state_machine
            .blocks
            .insert(block_key, BlockState::Ordered { block: block.clone(), parent_id, round });

        // Record time for set_ordered_blocks
        let profile =
            block_state_machine.profile.entry(block_key).or_insert_with(BlockProfile::default);
        profile.set_ordered_block_time = Some(SystemTime::now());

        let _ = block_state_machine.sender.send(());
        Ok(())
    }

    pub async fn get_ordered_blocks(
        &self,
        start_num: u64,
        max_size: Option<usize>,
        expected_epoch: u64,
    ) -> Result<Vec<(ExternalBlock, BlockId)>, anyhow::Error> {
        self.wait_until_ready().await;

        let start = Instant::now();
        info!(
            "call get_ordered_blocks start_num: {:?} max_size: {:?} expected_epoch: {:?}",
            start_num, max_size, expected_epoch
        );
        loop {
            if start.elapsed() > self.config.max_wait_timeout {
                return Err(anyhow::anyhow!(
                    "Timeout waiting for ordered blocks after {:?} block_number: {:?}",
                    start.elapsed(),
                    start_num
                ));
            }

            let mut block_state_machine = self.block_state_machine.lock().await;

            // Check transition state while holding the same mutex as current_epoch. This avoids
            // a TOCTOU race where the atomic transition flag changes between the external check
            // and the block map read.
            if block_state_machine.epoch_change_ready ||
                block_state_machine.current_epoch != expected_epoch
            {
                return Err(anyhow::anyhow!("Buffer is in epoch change"));
            }

            // get block num, block num + 1
            let mut result = Vec::new();
            let mut current_num = start_num;
            loop {
                let block_key = BlockKey::new(expected_epoch, current_num);
                match block_state_machine.blocks.get(&block_key) {
                    Some(BlockState::Ordered { block, parent_id, .. }) => {
                        result.push((block.clone(), *parent_id));
                        // Record time for get_ordered_blocks
                        block_state_machine.record_profile(block_key, |p| {
                            p.get_ordered_blocks_time = Some(SystemTime::now());
                        });
                    }
                    Some(_state) => {
                        // Block exists but is not Ordered (e.g., already Computed as a suffix
                        // after epoch change). Stop collecting — don't error, just break.
                        break;
                    }
                    None => {
                        // No more blocks available
                        break;
                    }
                }
                if result.len() >= max_size.unwrap_or(usize::MAX) {
                    break;
                }
                current_num += 1;
            }

            // If no blocks available, wait.
            // If start_num is a suffix block, we purposefully don't return an error here anymore
            // so that release_inflight_blocks is the sole driver of the epoch change. We will just
            // wait until release_inflight_blocks updates current_epoch and wakes us up.
            if result.is_empty() {
                // Release lock before waiting
                drop(block_state_machine);
                // Wait for changes and try again
                match self.wait_for_change(self.config.wait_for_change_timeout).await {
                    Ok(_) => continue,
                    Err(_) => continue, // Timeout on the wait, retry
                }
            }

            return Ok(result);
        }
    }

    pub async fn get_executed_res(
        &self,
        block_id: BlockId,
        block_num: u64,
        epoch: u64,
    ) -> Result<StateComputeResult, anyhow::Error> {
        self.wait_until_ready().await;
        let start = Instant::now();
        info!("get_executed_res start {:?} num {:?}", block_id, block_num);
        loop {
            if start.elapsed() > self.config.max_wait_timeout {
                return Err(anyhow::anyhow!(
                    "get_executed_res timeout for block {:?} after {:?} block_number: {:?}",
                    block_id,
                    start.elapsed(),
                    block_num
                ));
            }

            let mut block_state_machine = self.block_state_machine.lock().await;
            let block_key = BlockKey::new(epoch, block_num);
            if let Some(block) = block_state_machine.blocks.get(&block_key) {
                match block {
                    BlockState::Computed { id, compute_result } => {
                        if *id != block_id {
                            return Err(anyhow::anyhow!(
                                "get_executed_res: block id mismatch for Computed block: expected {block_id:?}, got {id:?}"
                            ));
                        }

                        // Record time for get_executed_res
                        let compute_res_clone = compute_result.clone();
                        block_state_machine.record_profile(block_key, |p| {
                            p.get_executed_res_time = Some(SystemTime::now());
                        });
                        info!(
                            "get_executed_res done with id {:?} num {:?} res {:?}",
                            block_id, block_num, compute_res_clone,
                        );
                        return Ok(compute_res_clone);
                    }
                    BlockState::Ordered { .. } => {
                        // Suffix blocks after epoch change: reth won't compute them,
                        // so return a dummy result to unblock consensus. We carry only
                        // the new `epoch_state` through (not the reconfig block's full
                        // `StateComputeResult`) so suffix blocks satisfy
                        // `is_reconfiguration_suffix()` without leaking per-block
                        // execution output (root hash, txn status, events) to unrelated
                        // blocks — see `BufferItem::advance_to_executed_or_aggregated`.
                        if block_state_machine.is_suffix_block(block_num) {
                            let dummy_result = StateComputeResult::new_dummy_with_epoch_state(
                                block_state_machine
                                    .epoch_change_block_info
                                    .as_ref()
                                    .expect("is_suffix_block implies epoch_change_block_info set")
                                    .epoch_state
                                    .clone(),
                            );
                            info!(
                                "[EpochChange] get_executed_res: suffix block {:?} num {:?}",
                                block_id, block_num,
                            );
                            block_state_machine.blocks.insert(
                                block_key,
                                BlockState::Computed {
                                    id: block_id,
                                    compute_result: dummy_result.clone(),
                                },
                            );
                            let _ = block_state_machine.sender.send(());
                            return Ok(dummy_result);
                        }

                        // Release lock before waiting
                        drop(block_state_machine);

                        // Wait for changes and try again
                        match self.wait_for_change(self.config.wait_for_change_timeout).await {
                            Ok(_) => continue,
                            Err(_) => continue, // Timeout on the wait, retry
                        }
                    }
                    BlockState::Committed { hash: _, compute_result, id, persist_notifier: _ } => {
                        warn!(
                            "get_executed_res done with id {:?} num {:?} res {:?}",
                            block_id, id, compute_result
                        );
                        if *id != block_id {
                            return Err(anyhow::anyhow!(
                                "get_executed_res: block id mismatch for Committed block: expected {block_id:?}, got {id:?}"
                            ));
                        }
                        return Ok(compute_result.clone());
                    }
                    BlockState::Historical { id } => {
                        // Historical blocks don't have compute_result, this is an error case
                        return Err(anyhow::anyhow!(
                            "Cannot get executed result for historical block {id:?} num {block_num:?}"
                        ));
                    }
                }
            } else {
                if epoch < block_state_machine.current_epoch {
                    // Old-epoch bypass: same reasoning as the suffix block branch above —
                    // never leak the epoch change block's real compute_result (which carries
                    // `has_reconfiguration() == true`) to an unrelated block.
                    let dummy_result = StateComputeResult::new_dummy();
                    info!(
                        "[EpochChange] get_executed_res: bypassed old epoch block {:?} num {:?} \
                         (epoch {} < current {})",
                        block_id, block_num, epoch, block_state_machine.current_epoch
                    );
                    return Ok(dummy_result);
                }

                // invariant: the missed block is removed after epoch change
                // Access via block_state_machine (already held)
                let latest_epoch_change_block_number =
                    block_state_machine.latest_epoch_change_block_number;
                let msg = format!("There is no Ordered Block but try to get executed result for block {block_id:?} and block num {block_num:?}, latest epoch change block number {latest_epoch_change_block_number:?}");
                warn!("{}", msg);
                return Err(anyhow::anyhow!("{msg}"));
            }
        }
    }

    async fn calculate_new_epoch_state(
        &self,
        events: &[GravityEvent],
        block_num: u64,
        block_state_machine: &mut BlockStateMachine,
    ) -> Result<Option<EpochState>, anyhow::Error> {
        if events.is_empty() {
            return Ok(None);
        }
        let new_epoch_event = events.iter().find(|event| match event {
            GravityEvent::NewEpoch(_, _) => true,
            GravityEvent::ObservedJWKsUpdated(number, _) => {
                info!("ObservedJWKsUpdated number: {:?}", number);
                false
            }
            _ => false,
        });
        if new_epoch_event.is_none() {
            return Ok(None);
        }
        let new_epoch_event = new_epoch_event.unwrap();
        let (new_epoch, bytes) = match new_epoch_event {
            GravityEvent::NewEpoch(new_epoch, bytes) => (new_epoch, bytes),
            _ => return Err(anyhow::anyhow!("New epoch event is not NewEpoch")),
        };
        let api_validator_set = bcs::from_bytes::<
            api_types::on_chain_config::validator_set::ValidatorSet,
        >(bytes)
        .map_err(|e| format_err!("[on-chain config] Failed to deserialize into config: {e}"))?;
        let validator_set = convert_validator_set(api_validator_set)
            .map_err(|e| format_err!("[on-chain config] Failed to convert validator set: {e}"))?;
        info!(
            "block number {} get validator set from new epoch {} event {:?}",
            block_num, new_epoch, validator_set
        );
        // Access via block_state_machine (already held by caller)
        block_state_machine.latest_epoch_change_block_number = block_num;

        // Store the new epoch in next_epoch instead of updating current_epoch immediately
        // The current_epoch will be updated in release_inflight_blocks when the epoch change is
        // finalized
        let old_epoch = block_state_machine.current_epoch;
        block_state_machine.next_epoch = Some(*new_epoch);
        info!(
            "calculate_new_epoch_state: setting next_epoch to {} (current_epoch: {}) at block {}",
            new_epoch, old_epoch, block_num
        );

        Ok(Some(EpochState::new(*new_epoch, (&validator_set).into())))
    }

    /// Called when an epoch change is detected in `set_compute_res`.
    /// Stores the epoch change cache and sets dummy compute results for all
    /// already-ordered suffix blocks in the same epoch, unblocking consensus.
    #[allow(clippy::too_many_arguments)]
    fn handle_epoch_change_suffix_blocks(
        block_state_machine: &mut BlockStateMachine,
        epoch_change_block_num: u64,
        epoch: u64,
        block_id: BlockId,
        block_timestamp_usecs: u64,
        block_round: u64,
        block_hash: [u8; 32],
        epoch_state: EpochState,
    ) {
        // Store the epoch change block's info so suffix blocks and
        // sign_commit_vote can reference it.
        block_state_machine.epoch_change_block_info = Some(EpochChangeCache {
            epoch_block_info: EpochBlockInfo {
                block_id: gaptos::aptos_crypto::HashValue::new(block_id.0),
                block_number: epoch_change_block_num,
                epoch_start_round: block_round,
                epoch_start_timestamp_usecs: block_timestamp_usecs,
                block_hash: gaptos::aptos_crypto::HashValue::new(block_hash),
            },
            epoch_state: epoch_state.clone(),
        });

        let suffix_keys: Vec<(BlockKey, BlockId)> = block_state_machine
            .blocks
            .iter()
            .filter_map(|(key, state)| {
                if key.epoch == epoch &&
                    key.block_number > epoch_change_block_num &&
                    matches!(state, BlockState::Ordered { .. })
                {
                    Some((*key, state.get_block_id()))
                } else {
                    None
                }
            })
            .collect();

        for (suffix_key, suffix_block_id) in &suffix_keys {
            let dummy_result = StateComputeResult::new_dummy_with_epoch_state(epoch_state.clone());
            block_state_machine.blocks.insert(
                *suffix_key,
                BlockState::Computed { id: *suffix_block_id, compute_result: dummy_result },
            );
            block_state_machine.record_profile(*suffix_key, |p| {
                p.set_compute_res_time = Some(SystemTime::now());
            });
            info!(
                "[EpochChange] set_compute_res: suffix block {:?} num {:?} epoch {:?} \
                 (dummy result, epoch change at block {})",
                suffix_block_id, suffix_key.block_number, suffix_key.epoch, epoch_change_block_num,
            );
        }

        if !suffix_keys.is_empty() {
            info!(
                "[EpochChange] epoch change at block {}, set {} suffix blocks with dummy results",
                epoch_change_block_num,
                suffix_keys.len(),
            );
        }
    }

    pub async fn set_compute_res(
        &self,
        block_id: BlockId,
        block_hash: [u8; 32],
        block_num: u64,
        epoch: u64,
        txn_status: Arc<Option<Vec<TxnStatus>>>,
        events: Vec<GravityEvent>,
    ) -> Result<(), anyhow::Error> {
        self.wait_until_ready().await;

        let mut block_state_machine = self.block_state_machine.lock().await;
        let block_key = BlockKey::new(epoch, block_num);
        if let Some(BlockState::Ordered { block, round, .. }) =
            block_state_machine.blocks.get(&block_key)
        {
            if block.block_meta.block_id != block_id {
                return Err(anyhow::anyhow!(
                    "set_compute_res: block id mismatch: expected {:?}, got {:?}",
                    block_id,
                    block.block_meta.block_id
                ));
            }
            let txn_len = block.txns.len();
            let block_timestamp_usecs = block.block_meta.usecs;
            let block_round = *round;
            let events_len = events.len();
            let new_epoch_state = self
                .calculate_new_epoch_state(&events, block_num, &mut block_state_machine)
                .await?;
            let epoch_change_state = new_epoch_state.clone();
            let compute_result = StateComputeResult::new(
                ComputeRes { data: block_hash, txn_num: txn_len as u64, txn_status, events },
                new_epoch_state,
                None,
            );
            block_state_machine.blocks.insert(
                block_key,
                BlockState::Computed { id: block_id, compute_result: compute_result.clone() },
            );

            // Record time for set_compute_res
            block_state_machine.record_profile(block_key, |p| {
                p.set_compute_res_time = Some(SystemTime::now());
            });
            let profile = block_state_machine.profile.get(&block_key);
            info!(
                "set_compute_res id {:?} num {:?} hash {:?} and exec time {:?}ms for {:?} txns and {:?} events",
                block_id,
                block_num,
                BlockId::from_bytes(block_hash.as_slice()),
                profile.and_then(|p| p.set_compute_res_time).unwrap_or(SystemTime::UNIX_EPOCH)
                    .duration_since(profile.and_then(|p| p.get_ordered_blocks_time).unwrap_or(SystemTime::UNIX_EPOCH))
                    .unwrap_or(Duration::ZERO)
                    .as_millis(),
                txn_len,
                events_len,
            );

            // Non-blocking epoch change: when an epoch change is detected, immediately
            // set dummy compute results for all subsequent Ordered blocks in the same epoch.
            // This avoids blocking consensus while waiting for reth to process (and discard)
            // these suffix blocks. Reth will independently detect the stale epoch and silently
            // discard them without sending any ExecutionResult, so there is no conflict.
            if let Some(epoch_state) = epoch_change_state {
                Self::handle_epoch_change_suffix_blocks(
                    &mut block_state_machine,
                    block_num,
                    epoch,
                    block_id,
                    block_timestamp_usecs,
                    block_round,
                    block_hash,
                    epoch_state,
                );
            }

            let _ = block_state_machine.sender.send(());
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "There is no Ordered Block but try to push compute result for block {block_id:?}"
        ))
    }

    /// Wait for Reth to persist any epoch-ending block in this batch.
    pub async fn set_commit_blocks_and_wait(
        &self,
        block_ids: &[BlockHashRef],
        epoch: u64,
    ) -> anyhow::Result<()> {
        for mut notifier in self.set_commit_blocks(block_ids, epoch).await? {
            // Reth can shut down while a commit is in flight. A dropped sender
            // does not confirm that the epoch boundary made it to disk.
            notifier.recv().await.ok_or_else(|| {
                format_err!(
                    "execution layer closed before confirming persistence for epoch {epoch}"
                )
            })?;
        }
        Ok(())
    }

    pub async fn set_commit_blocks(
        &self,
        block_ids: &[BlockHashRef],
        epoch: u64,
    ) -> Result<Vec<Receiver<()>>, anyhow::Error> {
        self.wait_until_ready().await;
        let mut persist_notifiers = Vec::new();
        let mut block_state_machine = self.block_state_machine.lock().await;
        for block_id_num_hash in block_ids {
            info!(
                "push_commit_blocks id {:?} num {:?}",
                block_id_num_hash.block_id, block_id_num_hash.num
            );
            let block_key = BlockKey::new(epoch, block_id_num_hash.num);

            let is_suffix = block_state_machine.is_suffix_block(block_id_num_hash.num);

            if let Some(state) = block_state_machine.blocks.get_mut(&block_key) {
                match state {
                    BlockState::Computed { id, compute_result } => {
                        if *id == block_id_num_hash.block_id {
                            let mut persist_notifier = None;
                            if compute_result.epoch_state().is_some() && !is_suffix {
                                info!(
                                    "push_commit_blocks num {:?} push persist_notifier",
                                    block_id_num_hash.num
                                );
                                let (tx, rx) = mpsc::channel(1);
                                persist_notifier = Some(tx);
                                persist_notifiers.push(rx);
                            }
                            *state = BlockState::Committed {
                                hash: block_id_num_hash.hash,
                                compute_result: compute_result.clone(),
                                id: block_id_num_hash.block_id,
                                persist_notifier,
                            };

                            // Record time for set_commit_blocks
                            block_state_machine.record_profile(block_key, |p| {
                                p.set_commit_blocks_time = Some(SystemTime::now());
                            });
                        } else {
                            return Err(anyhow::anyhow!(
                                "Computed Block id and number is not equal id: {:?}={:?} num: {:?}",
                                block_id_num_hash.block_id,
                                *id,
                                block_id_num_hash.num
                            ));
                        }
                    }
                    BlockState::Committed { hash, compute_result: _, id, persist_notifier: _ } => {
                        if !is_suffix && *id != block_id_num_hash.block_id {
                            return Err(anyhow::anyhow!(
                                "Committed Block id mismatch: {:?}={:?} hash: {:?}={:?}",
                                block_id_num_hash.block_id,
                                *id,
                                block_id_num_hash.hash,
                                *hash
                            ));
                        }
                    }
                    BlockState::Ordered { .. } => {
                        return Err(anyhow::anyhow!(
                            "Set commit block meet ordered block for block id {:?} num {}",
                            block_id_num_hash.block_id,
                            block_id_num_hash.num
                        ));
                    }
                    BlockState::Historical { id } => {
                        // Historical blocks are already committed/persisted, just verify the id
                        // matches
                        if *id != block_id_num_hash.block_id {
                            return Err(anyhow::anyhow!(
                                "Historical Block id mismatch: {:?} != {:?} num: {}",
                                block_id_num_hash.block_id,
                                *id,
                                block_id_num_hash.num
                            ));
                        }
                    }
                }
            } else {
                if block_state_machine
                    .is_stale_commit_after_epoch_change(epoch, block_id_num_hash.num)
                {
                    warn!(
                        "Discard stale commit block after epoch change id {:?} num {} commit_epoch {} current_epoch {}",
                        block_id_num_hash.block_id,
                        block_id_num_hash.num,
                        epoch,
                        block_state_machine.current_epoch,
                    );
                    continue;
                }
                return Err(anyhow::anyhow!(
                    "There is no Block but try to push commit block for block {:?} num {}",
                    block_id_num_hash.block_id,
                    block_id_num_hash.num
                ));
            }
        }
        let _ = block_state_machine.sender.send(());
        Ok(persist_notifiers)
    }

    pub async fn get_committed_blocks(
        &self,
        start_num: u64,
        max_size: Option<usize>,
        epoch: u64,
    ) -> Result<Vec<BlockHashRef>, anyhow::Error> {
        self.wait_until_ready().await;
        info!("get_committed_blocks start_num: {:?} max_size: {:?}", start_num, max_size);
        let start = Instant::now();

        loop {
            if start.elapsed() > self.config.max_wait_timeout {
                return Err(anyhow::anyhow!(
                    "Timeout waiting for committed blocks after {:?} block_number: {:?}",
                    start.elapsed(),
                    start_num
                ));
            }

            let mut block_state_machine_guard = self.block_state_machine.lock().await;
            let block_state_machine = &mut *block_state_machine_guard;
            let mut result = Vec::new();
            let mut current_num = start_num;
            loop {
                // Non-blocking epoch change: skip suffix blocks after epoch change.
                // These blocks have dummy execution results and were never executed by reth,
                // so they must not enter the reth commit path (which would panic on get_block_id).
                if block_state_machine.is_suffix_block(current_num) {
                    info!(
                        "[EpochChange] get_committed_blocks: skipping suffix block {}",
                        current_num,
                    );
                    break;
                }

                let block_key = BlockKey::new(epoch, current_num);
                match block_state_machine.blocks.get_mut(&block_key) {
                    Some(BlockState::Committed {
                        hash,
                        compute_result: _,
                        id,
                        persist_notifier,
                    }) => {
                        result.push(BlockHashRef {
                            block_id: *id,
                            num: current_num,
                            hash: *hash,
                            persist_notifier: persist_notifier.take(),
                        });

                        // Record time for get_committed_blocks
                        block_state_machine.record_profile(block_key, |p| {
                            p.get_committed_blocks_time = Some(SystemTime::now());
                        });
                    }
                    _ => {
                        break;
                    }
                }
                if result.len() >= max_size.unwrap_or(usize::MAX) {
                    break;
                }
                current_num += 1;
            }
            if result.is_empty() {
                // Release lock before waiting
                drop(block_state_machine_guard);
                // Wait for changes and try again
                match self.wait_for_change(self.config.wait_for_change_timeout).await {
                    Ok(_) => continue,
                    Err(_) => continue, // Timeout on the wait, retry
                }
            } else {
                return Ok(result);
            }
        }
    }

    pub async fn set_state(
        &self,
        latest_commit_block_number: u64,
        latest_finalized_block_number: u64,
    ) -> Result<(), anyhow::Error> {
        info!(
            "set latest_commit_block_number {}, latest_finalized_block_number {:?}",
            latest_commit_block_number, latest_finalized_block_number
        );
        let mut block_state_machine = self.block_state_machine.lock().await;
        block_state_machine.latest_commit_block_number = latest_commit_block_number;
        block_state_machine.latest_finalized_block_number = latest_finalized_block_number;
        let _ = block_state_machine.sender.send(());
        Ok(())
    }

    pub async fn latest_commit_block_number(&self) -> u64 {
        let block_state_machine = self.block_state_machine.lock().await;
        block_state_machine.latest_commit_block_number
    }

    pub async fn block_number_to_block_id(&self) -> HashMap<u64, BlockId> {
        self.wait_until_ready().await;
        let block_state_machine = self.block_state_machine.lock().await;
        block_state_machine.block_number_to_block_id.clone()
    }

    pub async fn get_current_epoch(&self) -> u64 {
        self.wait_until_ready().await;
        let block_state_machine = self.block_state_machine.lock().await;
        block_state_machine.current_epoch
    }

    /// Returns the stored EpochBlockInfo if the given block is a suffix block
    /// (same epoch as the epoch change, block_number > epoch change block number).
    /// Returns None for normal blocks or blocks in a different epoch.
    ///
    /// Uses `epoch_change_block_info` as the source of truth — the same predicate as
    /// `is_suffix_block` — so that the reth side and the consensus side always agree
    /// on whether a block is a suffix block, including in the window between
    /// `consume_epoch_change` and `release_inflight_blocks`.
    pub async fn get_epoch_change_block_info(
        &self,
        block_num: u64,
        epoch: u64,
    ) -> Option<EpochBlockInfo> {
        let block_state_machine = self.block_state_machine.lock().await;
        let cache = block_state_machine.epoch_change_block_info.as_ref()?;
        if block_num > cache.epoch_block_info.block_number &&
            epoch == block_state_machine.current_epoch
        {
            Some(cache.epoch_block_info.clone())
        } else {
            None
        }
    }

    pub async fn release_inflight_blocks(&self) {
        let mut block_state_machine = self.block_state_machine.lock().await;
        // Access via block_state_machine instead of separate mutex
        let latest_epoch_change_block_number = block_state_machine.latest_epoch_change_block_number;
        let old_epoch = block_state_machine.current_epoch;
        let has_pending_epoch_change = latest_epoch_change_block_number != 0 ||
            block_state_machine.next_epoch.is_some() ||
            block_state_machine.epoch_change_block_info.is_some();

        if !has_pending_epoch_change {
            debug!(
                "release_inflight_blocks: no pending epoch change, skip release. current_epoch: {}",
                block_state_machine.current_epoch
            );
            return;
        }

        // Update current_epoch from next_epoch if it exists
        if let Some(next_epoch) = block_state_machine.next_epoch.take() {
            block_state_machine.current_epoch = next_epoch;
            info!(
                "release_inflight_blocks: updating current_epoch from {} to {} at block {}",
                old_epoch, next_epoch, latest_epoch_change_block_number
            );
        }

        info!(
            "release_inflight_blocks latest_epoch_change_block_number: {:?}, current_epoch: {}",
            latest_epoch_change_block_number, block_state_machine.current_epoch
        );

        block_state_machine
            .blocks
            .retain(|key, _| key.block_number <= latest_epoch_change_block_number);

        // Clear epoch change block info — epoch transition is complete,
        // new epoch blocks should not carry stale epoch info.
        block_state_machine.epoch_change_block_info = None;

        block_state_machine
            .profile
            .retain(|key, _| key.block_number <= latest_epoch_change_block_number);
        block_state_machine.epoch_change_ready = true;
        self.buffer_state.store(BufferState::EpochChange as u8, Ordering::SeqCst);
        let _ = block_state_machine.sender.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{sleep, timeout};

    fn test_config() -> BlockBufferManagerConfig {
        BlockBufferManagerConfig {
            wait_for_change_timeout: Duration::from_millis(5),
            max_wait_timeout: Duration::from_millis(100),
            remove_committed_blocks_interval: Duration::from_secs(60),
            max_block_size: 256,
        }
    }

    #[tokio::test]
    async fn init_returns_error_without_partial_state_when_commit_block_missing() {
        let manager = BlockBufferManager::new(BlockBufferManagerConfig::default());
        let mut block_number_to_block_id = HashMap::new();
        block_number_to_block_id.insert(9, (1, BlockId([9; 32])));

        let error = manager.init(10, block_number_to_block_id, 1).await.unwrap_err();

        assert!(error.to_string().contains("latest_commit_block_number 10 not found"));
        assert!(!manager.is_ready());
        let block_state_machine = manager.block_state_machine.lock().await;
        assert_eq!(block_state_machine.latest_commit_block_number, 0);
        assert_eq!(block_state_machine.latest_finalized_block_number, 0);
        assert!(block_state_machine.block_number_to_block_id.is_empty());
        assert_eq!(block_state_machine.current_epoch, 0);
    }

    #[tokio::test]
    async fn init_returns_error_without_partial_state_when_non_genesis_map_is_empty() {
        let manager = BlockBufferManager::new(BlockBufferManagerConfig::default());

        let error = manager.init(10, HashMap::new(), 1).await.unwrap_err();

        assert!(error.to_string().contains("requires a non-empty"));
        assert!(!manager.is_ready());
        let block_state_machine = manager.block_state_machine.lock().await;
        assert_eq!(block_state_machine.latest_commit_block_number, 0);
        assert_eq!(block_state_machine.latest_finalized_block_number, 0);
        assert!(block_state_machine.block_number_to_block_id.is_empty());
        assert_eq!(block_state_machine.current_epoch, 0);
    }

    #[tokio::test]
    async fn get_current_epoch_waits_until_init_marks_buffer_ready() {
        let manager = BlockBufferManager::new(test_config());
        assert!(!manager.is_ready());

        let waiter = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.get_current_epoch().await })
        };

        sleep(Duration::from_millis(10)).await;
        assert!(!waiter.is_finished(), "waiter returned before init marked buffer ready");

        manager.init(0, HashMap::new(), 42).await.unwrap();

        let epoch = timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter timed out after init")
            .expect("waiter task panicked");
        assert_eq!(epoch, 42);
    }

    #[tokio::test]
    async fn get_current_epoch_returns_immediately_when_buffer_is_already_ready() {
        let manager = BlockBufferManager::new(test_config());
        manager.init(0, HashMap::new(), 7).await.unwrap();

        let epoch = timeout(Duration::from_millis(50), manager.get_current_epoch())
            .await
            .expect("ready buffer should not wait for another notification");

        assert_eq!(epoch, 7);
    }

    #[tokio::test]
    async fn epoch_commit_requires_an_explicit_persistence_ack() {
        for acknowledge in [true, false] {
            let manager = BlockBufferManager::new(test_config());
            manager.init(0, HashMap::new(), 1).await.unwrap();
            let id = BlockId([1; 32]);
            manager.block_state_machine.lock().await.blocks.insert(
                BlockKey::new(1, 1),
                BlockState::Computed {
                    id,
                    compute_result: StateComputeResult::new_dummy_with_epoch_state(
                        EpochState::empty(),
                    ),
                },
            );
            let batch = [BlockHashRef {
                block_id: id,
                num: 1,
                hash: Some([2; 32]),
                persist_notifier: None,
            }];
            let wait = manager.set_commit_blocks_and_wait(&batch, 1);
            tokio::pin!(wait);
            // Poll once to register the waiter before simulating the execution layer.
            tokio::select! {
                biased;
                result = &mut wait => panic!("commit finished before persistence: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            let mut blocks = manager.get_committed_blocks(1, Some(1), 1).await.unwrap();
            let tx = blocks[0].persist_notifier.take().unwrap();
            if acknowledge {
                tx.send(()).await.unwrap();
            }
            drop(tx);
            assert_eq!(wait.await.is_ok(), acknowledge);
        }
    }

    #[tokio::test]
    async fn get_committed_blocks_does_not_advance_finalized_watermark_before_persist_ack() {
        let manager = BlockBufferManager::new(test_config());
        manager.init(0, HashMap::new(), 1).await.unwrap();

        let block_id = BlockId([1; 32]);
        let block_key = BlockKey::new(1, 1);
        {
            let mut block_state_machine = manager.block_state_machine.lock().await;
            block_state_machine.blocks.insert(
                block_key,
                BlockState::Committed {
                    hash: Some([2; 32]),
                    compute_result: StateComputeResult::with_root_hash(
                        gaptos::aptos_crypto::HashValue::new([3; 32]),
                    ),
                    id: block_id,
                    persist_notifier: None,
                },
            );
        }

        let committed_blocks = manager.get_committed_blocks(1, Some(1), 1).await.unwrap();
        assert_eq!(committed_blocks.len(), 1);
        assert_eq!(committed_blocks[0].block_id, block_id);

        {
            let block_state_machine = manager.block_state_machine.lock().await;
            assert_eq!(block_state_machine.latest_commit_block_number, 0);
            assert_eq!(block_state_machine.latest_finalized_block_number, 0);
        }

        manager.set_state(1, 1).await.unwrap();

        let block_state_machine = manager.block_state_machine.lock().await;
        assert_eq!(block_state_machine.latest_commit_block_number, 1);
        assert_eq!(block_state_machine.latest_finalized_block_number, 1);
    }
}
