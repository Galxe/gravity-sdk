// Copyright © Aptos Foundation
// Parts of the project are originally copyright © Meta Platforms, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    block_storage::tracing::{observe_block, BlockStage},
    consensus_observer::{
        network_message::ConsensusObserverMessage, publisher::ConsensusPublisher,
    },
    counters::log_executor_error_occurred,
    monitor,
    network::{IncomingCommitRequest, NetworkSender},
    network_interface::ConsensusMsg,
    pipeline::{
        buffer::{Buffer, Cursor},
        buffer_item::BufferItem,
        commit_reliable_broadcast::{AckState, CommitMessage},
        execution_schedule_phase::ExecutionRequest,
        execution_wait_phase::{ExecutionResponse, ExecutionWaitRequest},
        ordered_delivery::OrderedDeliveryTracker,
        persisting_phase::PersistingRequest,
        pipeline_phase::CountedRequest,
        signing_phase::{SigningRequest, SigningResponse},
    },
    state_replication::StateComputerCommitCallBackType,
};
use aptos_consensus_types::{
    common::{Author, Round},
    pipeline::commit_vote::CommitVote,
    pipelined_block::PipelinedBlock,
};
use aptos_executor_types::ExecutorResult;
use block_buffer_manager::get_block_buffer_manager;
use bytes::Bytes;
use futures::{
    channel::{
        mpsc::{unbounded, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    future::{AbortHandle, Abortable},
    FutureExt, SinkExt, StreamExt,
};
use gaptos::{
    aptos_bounded_executor::BoundedExecutor,
    aptos_config::config::ConsensusObserverConfig,
    aptos_consensus::counters,
    aptos_crypto::HashValue,
    aptos_logger::prelude::*,
    aptos_network::protocols::{rpc::error::RpcError, wire::handshake::v1::ProtocolId},
    aptos_reliable_broadcast::{DropGuard, ReliableBroadcast},
    aptos_time_service::TimeService,
    aptos_types::{
        account_address::AccountAddress, epoch_change::EpochChangeProof, epoch_state::EpochState,
        ledger_info::LedgerInfoWithSignatures,
    },
};
use once_cell::sync::OnceCell;
use std::{
    collections::{BTreeMap, HashMap},
    f32::consts::E,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};
use tokio::time::{Duration, Instant};
use tokio_retry::strategy::ExponentialBackoff;

pub const COMMIT_VOTE_BROADCAST_INTERVAL_MS: u64 = 1500;
pub const COMMIT_VOTE_REBROADCAST_INTERVAL_MS: u64 = 30000;
pub const LOOP_INTERVAL_MS: u64 = 1500;
const MAX_CACHED_BLOCK_IDS_PER_AUTHOR_PER_COMMIT_VOTE_ROUND: usize = 2;

#[derive(Debug, Default)]
pub struct ResetAck {
    pub error: Option<String>,
}

pub enum ResetSignal {
    Stop,
    TargetRound(u64),
}

pub struct ResetRequest {
    pub generation: u64,
    pub tx: oneshot::Sender<ResetAck>,
    pub signal: ResetSignal,
}

pub struct OrderedBlocks {
    pub generation: u64,
    pub committed_round: Round,
    pub ordered_blocks: Vec<PipelinedBlock>,
    pub ordered_proof: LedgerInfoWithSignatures,
    pub callback: StateComputerCommitCallBackType,
}

impl OrderedBlocks {
    pub fn latest_round(&self) -> Round {
        self.ordered_blocks.last().expect("OrderedBlocks empty.").round()
    }
}

pub type BufferItemRootType = Cursor;
pub type Sender<T> = UnboundedSender<T>;
pub type Receiver<T> = UnboundedReceiver<T>;

pub fn create_channel<T>() -> (Sender<T>, Receiver<T>) {
    unbounded::<T>()
}

/// BufferManager handles the states of ordered blocks and
/// interacts with the execution phase, the signing phase, and
/// the persisting phase.
pub struct BufferManager {
    author: Author,

    buffer: Buffer<BufferItem>,
    delivery_tracker: OrderedDeliveryTracker,

    // the roots point to the first *unprocessed* item.
    // None means no items ready to be processed (either all processed or no item finishes previous
    // stage)
    execution_root: BufferItemRootType,
    execution_schedule_phase_tx: Sender<CountedRequest<ExecutionRequest>>,
    execution_schedule_phase_rx: Receiver<ExecutionWaitRequest>,
    execution_wait_phase_tx: Sender<CountedRequest<ExecutionWaitRequest>>,
    execution_wait_phase_rx: Receiver<ExecutionResponse>,

    signing_root: BufferItemRootType,
    signing_phase_tx: Sender<CountedRequest<SigningRequest>>,
    signing_phase_rx: Receiver<SigningResponse>,

    commit_msg_tx: Arc<NetworkSender>,
    reliable_broadcast: ReliableBroadcast<CommitMessage, ExponentialBackoff>,
    commit_proof_rb_handle: Option<DropGuard>,

    // message received from the network
    commit_msg_rx: Option<
        gaptos::aptos_channels::aptos_channel::Receiver<AccountAddress, IncomingCommitRequest>,
    >,

    persisting_phase_tx: Sender<CountedRequest<PersistingRequest>>,
    persisting_phase_rx: Receiver<ExecutorResult<Round>>,

    block_rx: UnboundedReceiver<OrderedBlocks>,
    reset_rx: UnboundedReceiver<ResetRequest>,

    // self channel to retry execution schedule phase
    execution_schedule_retry_tx: UnboundedSender<()>,
    execution_schedule_retry_rx: UnboundedReceiver<()>,

    stop: bool,

    epoch_state: Arc<EpochState>,

    ongoing_tasks: Arc<AtomicU64>,
    // Since proposal_generator is not aware of reconfiguration any more, the suffix blocks
    // will not have the same timestamp as the reconfig block which violates the invariant
    // that block.timestamp == state.timestamp because no txn is executed in suffix blocks.
    // We change the timestamp field of the block info to maintain the invariant.
    // If the executed blocks are b1 <- b2 <- r <- b4 <- b5 with timestamp t1..t5
    // we replace t5 with t3 (from reconfiguration block) since that's the last timestamp
    // being updated on-chain.
    end_epoch_timestamp: OnceCell<u64>,
    previous_commit_time: Instant,
    reset_flag: Arc<AtomicBool>,
    bounded_executor: BoundedExecutor,
    order_vote_enabled: bool,
    highest_committed_round: Round,
    latest_round: Round,

    // Consensus publisher for downstream observers.
    consensus_observer_config: ConsensusObserverConfig,
    consensus_publisher: Option<Arc<ConsensusPublisher>>,

    commit_vote_cache: BTreeMap<Round, HashMap<HashValue, HashMap<HashValue, CommitVote>>>,
    max_pending_rounds_in_commit_vote_cache: Round,

    // Cache for commit proofs that arrive before the block enters the buffer.
    // When a CommitMessage::Decision arrives but the block is not yet in the buffer,
    // the proof is cached here and applied when the block finishes execution.
    pending_commit_proofs: BTreeMap<Round, LedgerInfoWithSignatures>,
}

/// How an incoming commit vote's round relates to the local commit-vote cache window.
///
/// Mirrors Aptos' pending commit-vote window semantics. Extracted as a pure function so the
/// ack/nack/cache decision can be unit-tested without constructing a full `BufferManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitVoteRoundClass {
    /// `round <= highest_committed_round`: the round is already committed. Ack the vote
    /// (return `true`) without caching, so the sender doesn't think we still lack state.
    AlreadyCommitted,
    /// `round >= max_cached_round`: the round is beyond the pending window. Ignore the vote
    /// (return `false`) to bound the cache and reject premature messages.
    OutsideWindow,
    /// `highest_committed_round < round < max_cached_round`: cache the vote and ack.
    InWindow,
}

fn classify_commit_vote_round(
    round: Round,
    highest_committed_round: Round,
    max_cached_round: Round,
) -> CommitVoteRoundClass {
    if round <= highest_committed_round {
        CommitVoteRoundClass::AlreadyCommitted
    } else if round >= max_cached_round {
        CommitVoteRoundClass::OutsideWindow
    } else {
        CommitVoteRoundClass::InWindow
    }
}

fn can_cache_commit_vote_for_block<V>(
    round_cache: &HashMap<HashValue, HashMap<HashValue, V>>,
    block_id: &HashValue,
    author: &HashValue,
) -> bool {
    if round_cache.contains_key(block_id) {
        return true;
    }

    let cached_block_ids_for_author =
        round_cache.values().filter(|votes_by_author| votes_by_author.contains_key(author)).count();

    cached_block_ids_for_author < MAX_CACHED_BLOCK_IDS_PER_AUTHOR_PER_COMMIT_VOTE_ROUND
}

impl BufferManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        author: Author,
        execution_schedule_phase_tx: Sender<CountedRequest<ExecutionRequest>>,
        execution_schedule_phase_rx: Receiver<ExecutionWaitRequest>,
        execution_wait_phase_tx: Sender<CountedRequest<ExecutionWaitRequest>>,
        execution_wait_phase_rx: Receiver<ExecutionResponse>,
        signing_phase_tx: Sender<CountedRequest<SigningRequest>>,
        signing_phase_rx: Receiver<SigningResponse>,
        commit_msg_tx: Arc<NetworkSender>,
        commit_msg_rx: gaptos::aptos_channels::aptos_channel::Receiver<
            AccountAddress,
            IncomingCommitRequest,
        >,
        persisting_phase_tx: Sender<CountedRequest<PersistingRequest>>,
        persisting_phase_rx: Receiver<ExecutorResult<Round>>,
        block_rx: UnboundedReceiver<OrderedBlocks>,
        reset_rx: UnboundedReceiver<ResetRequest>,
        epoch_state: Arc<EpochState>,
        ongoing_tasks: Arc<AtomicU64>,
        reset_flag: Arc<AtomicBool>,
        executor: BoundedExecutor,
        order_vote_enabled: bool,
        highest_committed_round: Round,
        consensus_observer_config: ConsensusObserverConfig,
        consensus_publisher: Option<Arc<ConsensusPublisher>>,
        max_pending_rounds_in_commit_vote_cache: Round,
    ) -> Self {
        let buffer = Buffer::<BufferItem>::new();

        let rb_backoff_policy =
            ExponentialBackoff::from_millis(2).factor(50).max_delay(Duration::from_secs(5));

        let (tx, rx) = unbounded();

        Self {
            author,

            buffer,
            delivery_tracker: OrderedDeliveryTracker::default(),

            execution_root: None,
            execution_schedule_phase_tx,
            execution_schedule_phase_rx,
            execution_wait_phase_tx,
            execution_wait_phase_rx,

            signing_root: None,
            signing_phase_tx,
            signing_phase_rx,

            reliable_broadcast: ReliableBroadcast::new(
                author,
                epoch_state.verifier.get_ordered_account_addresses(),
                commit_msg_tx.clone(),
                rb_backoff_policy,
                TimeService::real(),
                Duration::from_millis(COMMIT_VOTE_BROADCAST_INTERVAL_MS),
                executor.clone(),
            ),
            commit_proof_rb_handle: None,
            commit_msg_tx,
            commit_msg_rx: Some(commit_msg_rx),

            persisting_phase_tx,
            persisting_phase_rx,

            block_rx,
            reset_rx,

            execution_schedule_retry_tx: tx,
            execution_schedule_retry_rx: rx,

            stop: false,

            epoch_state,
            ongoing_tasks,
            end_epoch_timestamp: OnceCell::new(),
            previous_commit_time: Instant::now(),
            reset_flag,
            bounded_executor: executor,
            order_vote_enabled,
            highest_committed_round,
            latest_round: highest_committed_round,

            consensus_observer_config,
            consensus_publisher,
            commit_vote_cache: BTreeMap::new(),
            max_pending_rounds_in_commit_vote_cache,
            pending_commit_proofs: BTreeMap::new(),
        }
    }

    fn try_add_pending_commit_proof(&mut self, commit_proof: LedgerInfoWithSignatures) -> bool {
        const MAX_PENDING_COMMIT_PROOFS: usize = 100;

        let round = commit_proof.commit_info().round();
        let block_id = commit_proof.commit_info().id();
        if self.highest_committed_round < round {
            if self.pending_commit_proofs.len() >= MAX_PENDING_COMMIT_PROOFS {
                // Cache full. Older pending proofs are more likely to be stale
                // (the local pipeline may have moved past them), so evict the
                // smallest round to make room — but only if the incoming proof
                // is newer than that oldest entry, otherwise we'd drop a newer
                // proof in favor of an older one.
                let oldest_round = *self
                    .pending_commit_proofs
                    .keys()
                    .next()
                    .expect("pending_commit_proofs is full, must be non-empty");
                if round <= oldest_round {
                    warn!(
                        round = round,
                        block_id = block_id,
                        oldest_round = oldest_round,
                        "Pending commit proof cache full and incoming proof not newer than oldest, ignored."
                    );
                    return false;
                }
                if let Some((evicted_round, _)) = self.pending_commit_proofs.pop_first() {
                    warn!(
                        evicted_round = evicted_round,
                        incoming_round = round,
                        "Pending commit proof cache full, evicted oldest to make room."
                    );
                }
            }
            self.pending_commit_proofs.insert(round, commit_proof);
            info!(round = round, block_id = block_id, "Added pending commit proof.");
            true
        } else {
            debug!(
                round = round,
                highest_committed_round = self.highest_committed_round,
                block_id = block_id,
                "Commit proof too old, ignored."
            );
            false
        }
    }

    fn drain_pending_commit_proof_till(
        &mut self,
        round: Round,
    ) -> Option<LedgerInfoWithSignatures> {
        // split at `round + 1`, keeping everything after
        let mut remainder = self.pending_commit_proofs.split_off(&(round + 1));
        // swap: self now has everything > round, to_remove has everything <= round
        std::mem::swap(&mut self.pending_commit_proofs, &mut remainder);
        let to_remove = remainder;
        // return the last (highest round) proof from the removed set
        to_remove.into_iter().last().map(|(_, proof)| proof)
    }

    fn do_reliable_broadcast(&self, message: CommitMessage) -> Option<DropGuard> {
        // If consensus observer is enabled, we don't need to broadcast
        if self.consensus_observer_config.observer_enabled {
            return None;
        }

        // Otherwise, broadcast the message and return the drop guard
        let (abort_handle, abort_registration) = AbortHandle::new_pair();
        let task = self.reliable_broadcast.broadcast(
            message,
            AckState::new(self.epoch_state.verifier.get_ordered_account_addresses_iter()),
        );
        tokio::spawn(Abortable::new(task, abort_registration));
        Some(DropGuard::new(abort_handle))
    }

    fn create_new_request<Request>(&self, req: Request) -> CountedRequest<Request> {
        CountedRequest::new(req, self.ongoing_tasks.clone())
    }

    fn spawn_retry_request<T: Send + 'static>(
        mut sender: Sender<T>,
        request: T,
        duration: Duration,
    ) {
        counters::BUFFER_MANAGER_RETRY_COUNT.inc();
        spawn_named!("retry request", async move {
            tokio::time::sleep(duration).await;
            sender.send(request).await.expect("Failed to send retry request");
        });
    }

    fn cache_commit_vote(&mut self, vote: CommitVote) -> bool {
        let commit_info = vote.commit_info().clone();
        let round = commit_info.round();
        let max_pending_rounds = self.max_pending_rounds_in_commit_vote_cache;
        let highest_committed_round = self.highest_committed_round;
        let max_cached_round = highest_committed_round.saturating_add(max_pending_rounds);

        // Match Aptos' pending commit vote window: only cache votes for rounds ahead
        // of the current commit root and within the configured pending-round window.
        self.commit_vote_cache.retain(|cached_round, _| {
            *cached_round > highest_committed_round && *cached_round < max_cached_round
        });

        match classify_commit_vote_round(round, highest_committed_round, max_cached_round) {
            CommitVoteRoundClass::AlreadyCommitted => {
                debug!(
                    round = round,
                    highest_committed_round = highest_committed_round,
                    block_id = commit_info.id(),
                    "Received a commit vote for an already committed round, acked.",
                );
                return true;
            }
            CommitVoteRoundClass::OutsideWindow => {
                debug!(
                    round = round,
                    highest_committed_round = highest_committed_round,
                    max_cached_round = max_cached_round,
                    block_id = commit_info.id(),
                    "Received a commit vote outside the pending round window, ignored.",
                );
                return false;
            }
            CommitVoteRoundClass::InWindow => {}
        }

        let block_id = commit_info.id();
        let author = HashValue::new(*vote.author());
        let round_cache = self.commit_vote_cache.entry(round).or_default();
        if !can_cache_commit_vote_for_block(round_cache, &block_id, &author) {
            warn!(
                round = round,
                block_id = block_id,
                author = vote.author(),
                max_cached_block_ids = MAX_CACHED_BLOCK_IDS_PER_AUTHOR_PER_COMMIT_VOTE_ROUND,
                "Received too many cached commit-vote block ids from one author in a round.",
            );
            return false;
        }

        round_cache.entry(block_id).or_default().insert(author, vote);
        true
    }

    fn drain_cached_commit_votes(&mut self, round: Round, block_id: &HashValue) -> Vec<CommitVote> {
        let mut remove_round = false;
        let votes = if let Some(round_cache) = self.commit_vote_cache.get_mut(&round) {
            let votes = round_cache
                .remove(block_id)
                .map(|votes| votes.into_values().collect())
                .unwrap_or_default();
            remove_round = round_cache.is_empty();
            votes
        } else {
            vec![]
        };

        if remove_round {
            self.commit_vote_cache.remove(&round);
        }
        votes
    }

    /// process incoming ordered blocks
    /// push them into the buffer and update the roots if they are none.
    async fn process_ordered_blocks(&mut self, mut ordered_blocks: OrderedBlocks) {
        if self.reset_flag.load(Ordering::SeqCst) {
            error!("Rejecting ordered delivery while pipeline reset is incomplete");
            return;
        }
        if let Err(error) = self.delivery_tracker.accept(
            ordered_blocks.generation,
            self.highest_committed_round.max(ordered_blocks.committed_round),
            &mut ordered_blocks.ordered_blocks,
        ) {
            error!(error = ?error, "Rejected ordered execution delivery");
            return;
        }
        if ordered_blocks.ordered_blocks.is_empty() {
            return;
        }
        let OrderedBlocks { ordered_blocks, ordered_proof, callback, .. } = ordered_blocks;

        info!(
            "Receive ordered block {}, the queue size is {}",
            ordered_proof.commit_info(),
            self.buffer.len() + 1,
        );

        let request = self.create_new_request(ExecutionRequest {
            ordered_blocks: ordered_blocks.clone(),
            lifetime_guard: self.create_new_request(()),
        });
        if let Some(consensus_publisher) = &self.consensus_publisher {
            let message = ConsensusObserverMessage::new_ordered_block_message(
                ordered_blocks.clone().into_iter().map(Arc::new).collect(),
                ordered_proof.clone(),
            );
            consensus_publisher.publish_message(message).await;
        }
        self.execution_schedule_phase_tx
            .send(request)
            .await
            .expect("Failed to send execution schedule request");

        let mut item = BufferItem::new_ordered(ordered_blocks, ordered_proof, callback);
        let target_block_id = item.block_id();
        let round = item.commit_info().round();
        for vote in self.drain_cached_commit_votes(round, &target_block_id) {
            if let Err(error) = item.add_signature_if_matched(vote.clone()) {
                error!(
                    commit_info = ?item.commit_info(),
                    target_block_id = ?target_block_id,
                    vote = ?vote,
                    error = ?error,
                    "Failed to add cached commit vote when ordered block entered buffer",
                );
            }
        }
        self.buffer.push_back(item);
    }

    /// Set the execution root to the first not executed item (Ordered) and send execution request
    /// Set to None if not exist
    /// Return Some(block_id) if the block needs to be scheduled for retry
    fn advance_execution_root(&mut self) -> Option<HashValue> {
        let cursor = self.execution_root;
        self.execution_root =
            self.buffer.find_elem_from(cursor.or_else(|| *self.buffer.head_cursor()), |item| {
                item.is_ordered()
            });
        if self.execution_root.is_some() && cursor == self.execution_root {
            // Schedule retry.
            self.execution_root
        } else {
            info!("Advance execution root from {:?} to {:?}", cursor, self.execution_root);
            // Otherwise do nothing, because the execution wait phase is driven by the response of
            // the execution schedule phase, which is in turn fed as soon as the ordered blocks
            // come in.
            None
        }
    }

    /// Set the signing root to the first not signed item (Executed) and send execution request
    /// Set to None if not exist
    async fn advance_signing_root(&mut self) {
        let cursor = self.signing_root;
        self.signing_root =
            self.buffer.find_elem_from(cursor.or_else(|| *self.buffer.head_cursor()), |item| {
                item.is_executed()
            });
        info!("Advance signing root from {:?} to {:?}", cursor, self.signing_root);
        if self.signing_root.is_some() {
            let item = self.buffer.get(&self.signing_root);
            let executed_item = item.unwrap_executed_ref();
            let request = self.create_new_request(SigningRequest {
                ordered_ledger_info: executed_item.ordered_proof.clone(),
                commit_ledger_info: executed_item.partial_commit_proof.ledger_info().clone(),
            });
            if cursor == self.signing_root {
                let sender = self.signing_phase_tx.clone();
                Self::spawn_retry_request(sender, request, Duration::from_millis(100));
            } else {
                self.signing_phase_tx.send(request).await.expect("Failed to send signing request");
            }
        }
    }

    /// Pop the prefix of buffer items until (including) target_block_id
    /// Send persist request.
    async fn advance_head(&mut self, target_block_id: HashValue) {
        let mut blocks_to_persist: Vec<Arc<PipelinedBlock>> = vec![];

        while let Some(item) = self.buffer.pop_front() {
            blocks_to_persist.extend(
                item.get_blocks()
                    .iter()
                    .map(|eb| Arc::new(eb.clone()))
                    .collect::<Vec<Arc<PipelinedBlock>>>(),
            );
            if self.signing_root == Some(item.block_id()) {
                self.signing_root = None;
            }
            if self.execution_root == Some(item.block_id()) {
                self.execution_root = None;
            }
            if item.block_id() == target_block_id {
                let aggregated_item = item.unwrap_aggregated();
                let block = aggregated_item
                    .executed_blocks
                    .last()
                    .expect("executed_blocks should be not empty")
                    .block();
                observe_block(block.timestamp_usecs(), BlockStage::COMMIT_CERTIFIED);
                // As all the validators broadcast commit votes directly to all other validators,
                // the proposer do not have to broadcast commit decision again.
                let commit_proof = aggregated_item.commit_proof.clone();
                if let Some(consensus_publisher) = &self.consensus_publisher {
                    let message =
                        ConsensusObserverMessage::new_commit_decision_message(commit_proof.clone());
                    consensus_publisher.publish_message(message).await;
                }
                counters::SEND_TO_PERSISTING_BLOCK_COUNTER
                    .inc_by(blocks_to_persist.len().try_into().unwrap());
                self.persisting_phase_tx
                    .send(self.create_new_request(PersistingRequest {
                        blocks: blocks_to_persist,
                        commit_ledger_info: aggregated_item.commit_proof,
                        // we use the last callback
                        // this is okay because the callback function (from BlockStore::commit)
                        // takes in the actual blocks and ledger info from the state computer
                        // the encoded values are references to the block_tree, storage, and a
                        // commit root the block_tree and storage are the
                        // same for all the callbacks in the current epoch
                        // the commit root is used in logging only.
                        callback: aggregated_item.callback,
                    }))
                    .await
                    .expect("Failed to send persist request");
                info!("Advance head to {:?}", self.buffer.head_cursor());
                self.previous_commit_time = Instant::now();
                return;
            }
        }
        unreachable!("Aggregated item not found in the list");
    }

    /// Reset any request in buffer manager, this is important to avoid race condition with state
    /// sync. Internal requests are managed with ongoing_tasks.
    /// Incoming ordered blocks are pulled, it should only have existing blocks but no new blocks
    /// until reset finishes.
    async fn reset(&mut self) -> anyhow::Result<()> {
        self.buffer = Buffer::new();
        self.execution_root = None;
        self.signing_root = None;
        self.commit_vote_cache.clear();
        self.pending_commit_proofs.clear();
        self.previous_commit_time = Instant::now();
        self.commit_proof_rb_handle.take();
        // purge the incoming blocks queue
        while let Ok(Some(_)) = self.block_rx.try_next() {}
        // The deadline includes the underlying state-machine mutex wait.
        // Never acknowledge success while an old task can still commit/sign.
        tokio::time::timeout(Duration::from_secs(30), async {
            get_block_buffer_manager().release_inflight_blocks().await;
            while self.ongoing_tasks.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "pipeline reset timed out with {} tasks pending",
                self.ongoing_tasks.load(Ordering::SeqCst),
            )
        })?;
        self.drain_phase_responses();
        Ok(())
    }

    fn drain_phase_responses(&mut self) {
        // Each PipelinePhase sends its response before dropping its counted
        // request. With reset_flag set and every request (including delayed
        // retries) quiesced, no phase can produce another old response. Clear
        // those responses before accepting a replay with different batch bounds.
        debug_assert_eq!(self.ongoing_tasks.load(Ordering::SeqCst), 0);
        while let Ok(Some(_)) = self.execution_schedule_phase_rx.try_next() {}
        while let Ok(Some(_)) = self.execution_wait_phase_rx.try_next() {}
        while let Ok(Some(_)) = self.signing_phase_rx.try_next() {}
        while let Ok(Some(_)) = self.persisting_phase_rx.try_next() {}
    }

    /// It pops everything in the buffer and if reconfig flag is set, it stops the main loop
    async fn process_reset_request(&mut self, request: ResetRequest) {
        let ResetRequest { tx, signal, generation } = request;
        info!("Receive reset");
        self.reset_flag.store(true, Ordering::SeqCst);

        match signal {
            ResetSignal::Stop => self.stop = true,
            ResetSignal::TargetRound(round) => {
                self.highest_committed_round = round;
                self.latest_round = round;
            }
        }

        fail::fail_point!("buffer_manager::before_reset_ack", |_| {});
        if let Err(error) = self.reset().await {
            error!(error = ?error, "Reset failed; keeping old pipeline disabled");
            self.stop = true;
            let _ = tx.send(ResetAck { error: Some(error.to_string()) });
            return;
        }
        self.delivery_tracker.reset(generation, self.highest_committed_round);
        let _ = tx.send(ResetAck::default());
        self.reset_flag.store(false, Ordering::SeqCst);
        info!("Reset finishes");
    }

    async fn process_execution_schedule_response(&mut self, response: ExecutionWaitRequest) {
        // pass through to the execution wait phase
        let request = self.create_new_request(response);
        self.execution_wait_phase_tx
            .send(request)
            .await
            .expect("Failed to send execution wait request.");
    }

    async fn retry_schedule_phase(&mut self) {
        let mut cursor = self.execution_root;
        let mut count = 0;
        while cursor.is_some() {
            let ordered_blocks = self.buffer.get(&cursor).get_blocks().clone();
            let request = self.create_new_request(ExecutionRequest {
                ordered_blocks,
                lifetime_guard: self.create_new_request(()),
            });
            count += 1;
            self.execution_schedule_phase_tx
                .send(request)
                .await
                .expect("Failed to send execution schedule request.");
            cursor = self.buffer.get_next(&cursor);
        }
        info!("Reschedule {} execution requests from {:?}", count, self.execution_root);
    }

    /// Resolves the `EpochBlockInfo` for a batch of executed blocks.
    ///
    /// This is needed to populate epoch transition metadata on the committed `LedgerInfo`,
    /// which downstream consumers (e.g., genesis block construction) rely on for determinism.
    ///
    /// Resolution follows three paths:
    /// 1. **Suffix block (reth cache hit)**: The BlockBufferManager already cached the reconfig
    ///    block's `EpochBlockInfo` with correct `block_id` and `block_number`, but
    ///    `epoch_start_round` and `epoch_start_timestamp_usecs` are zero (reth lacks
    ///    consensus-layer data). We patch these using `end_epoch_timestamp` and the reconfig
    ///    block's round from the current batch.
    /// 2. **Epoch change block**: The last block in the batch triggers reconfiguration itself. We
    ///    construct `EpochBlockInfo` directly from its metadata.
    /// 3. **Normal block**: No epoch change — returns `None`.
    async fn resolve_epoch_block_info(
        &self,
        executed_blocks: &[PipelinedBlock],
        last_block: &PipelinedBlock,
    ) -> Option<gaptos::aptos_types::block_info::EpochBlockInfo> {
        let block_number = last_block.block().block_number().unwrap_or(0);
        let epoch = last_block.block().epoch();

        // Path 1: Check if reth-side BlockBufferManager has cached epoch info (suffix block case).
        if let Some(mut epoch_info) = block_buffer_manager::get_block_buffer_manager()
            .get_epoch_change_block_info(block_number, epoch)
            .await
        {
            info!(
                "[EpochChange] EpochBlockInfo for suffix block {}: round={}, timestamp={}",
                block_number, epoch_info.epoch_start_round, epoch_info.epoch_start_timestamp_usecs,
            );
            return Some(epoch_info);
        }

        // Path 2: This block itself triggers an epoch change.
        let compute_result = last_block.compute_result();
        if compute_result.has_reconfiguration() {
            let block_info = last_block.block_info();
            let mut epoch_info = gaptos::aptos_types::block_info::EpochBlockInfo {
                block_id: last_block.id(),
                block_number,
                epoch_start_round: last_block.round(),
                epoch_start_timestamp_usecs: block_info.timestamp_usecs(),
                block_hash: compute_result.root_hash(),
            };
            // For suffix blocks with reconfiguration flag, use the cached epoch end timestamp
            if let Some(timestamp) = self.end_epoch_timestamp.get().cloned() {
                if block_info.timestamp_usecs() != timestamp
                    && last_block.is_reconfiguration_suffix()
                {
                    epoch_info.epoch_start_timestamp_usecs = timestamp;
                }
            }
            info!(
                "[EpochChange] Built EpochBlockInfo for reconfig block {}: id={}, round={}, timestamp={}",
                block_number, epoch_info.block_id, epoch_info.epoch_start_round, epoch_info.epoch_start_timestamp_usecs,
            );
            return Some(epoch_info);
        }

        // Path 3: Normal block — no epoch change.
        None
    }

    /// If the response is successful, advance the item to Executed, otherwise panic (TODO fix).
    #[allow(clippy::unwrap_used)]
    async fn process_execution_response(&mut self, response: ExecutionResponse) {
        let ExecutionResponse { block_id, inner } = response;
        // find the corresponding item, may not exist if a reset or aggregated happened
        let current_cursor = self.buffer.find_elem_by_key(self.execution_root, block_id);
        if current_cursor.is_none() {
            return;
        }

        let executed_blocks = match inner {
            Ok(result) => result,
            Err(e) => {
                log_executor_error_occurred(
                    e,
                    &counters::BUFFER_MANAGER_RECEIVED_EXECUTOR_ERROR_COUNT,
                    block_id,
                );
                return;
            }
        };
        info!("Receive executed response {}", executed_blocks.last().unwrap().block_info());
        let current_item = self.buffer.get(&current_cursor);

        if current_item.block_id() != block_id {
            error!(
                block_id = block_id,
                expected_block_id = current_item.block_id(),
                "Received result for unexpected block id. Ignoring."
            );
            return;
        }

        // Handle reconfiguration timestamp reconciliation.
        // end epoch timestamp is set to the first block that causes the reconfiguration.
        // once it's set, any subsequent block commit info will be set to this timestamp.
        if self.end_epoch_timestamp.get().is_none() {
            let maybe_reconfig_timestamp = executed_blocks
                .iter()
                .find(|b| b.block_info().has_reconfiguration())
                .map(|b| b.timestamp_usecs());
            if let Some(timestamp) = maybe_reconfig_timestamp {
                debug!("Reconfig happens, set epoch end timestamp to {}", timestamp);
                self.end_epoch_timestamp
                    .set(timestamp)
                    .expect("epoch end timestamp should only be set once");
            }
        }

        let mut iter_block = executed_blocks.last().expect("execute_blocks should not be empty!");
        let compute_result = iter_block.compute_result();
        let epoch_block_info = self.resolve_epoch_block_info(&executed_blocks, iter_block).await;

        let item = self.buffer.take(&current_cursor);
        let round = item.commit_info().round();
        let mut new_item = item.advance_to_executed_or_aggregated(
            executed_blocks,
            &self.epoch_state.verifier,
            self.end_epoch_timestamp.get().cloned(),
            self.order_vote_enabled,
            epoch_block_info,
        );
        // Check if we have a cached commit proof for this round
        if let Some(commit_proof) = self.drain_pending_commit_proof_till(round) {
            if !new_item.is_aggregated() && commit_proof.commit_info().id() == block_id {
                info!("Applying pending commit proof for round {} block {}", round, block_id);
                new_item = new_item.try_advance_to_aggregated_with_ledger_info(commit_proof);
            }
        }
        let aggregated = new_item.is_aggregated();
        self.buffer.set(&current_cursor, new_item);
        if aggregated {
            self.advance_head(block_id).await;
        }
    }

    /// If the signing response is successful, advance the item to Signed and broadcast commit
    /// votes.
    async fn process_signing_response(&mut self, response: SigningResponse) {
        let SigningResponse { signature_result, commit_ledger_info } = response;
        let signature = match signature_result {
            Ok(sig) => sig,
            Err(e) => {
                error!("Signing failed {:?}", e);
                return;
            }
        };
        info!("Receive signing response {}", commit_ledger_info.commit_info());
        // find the corresponding item, may not exist if a reset or aggregated happened
        let current_cursor =
            self.buffer.find_elem_by_key(self.signing_root, commit_ledger_info.commit_info().id());
        if current_cursor.is_some() {
            let item = self.buffer.take(&current_cursor);
            // it is possible that we already signed this buffer item (double check after the final
            // integration)
            if item.is_executed() {
                // we have found the buffer item
                let mut signed_item = item.advance_to_signed(self.author, signature);
                let signed_item_mut = signed_item.unwrap_signed_mut();
                let commit_vote = signed_item_mut.commit_vote.clone();
                let commit_vote = CommitMessage::Vote(commit_vote);
                signed_item_mut.rb_handle =
                    self.do_reliable_broadcast(commit_vote).map(|handle| (Instant::now(), handle));
                self.buffer.set(&current_cursor, signed_item);
            } else {
                self.buffer.set(&current_cursor, item);
            }
        }
    }

    fn add_signature_if_matched_from_cache(
        &mut self,
        item: &mut BufferItem,
        target_block_id: &HashValue,
        round: Round,
    ) {
        for vote in self.drain_cached_commit_votes(round, target_block_id) {
            if let Err(error) = item.add_signature_if_matched(vote.clone()) {
                error!(
                    commit_info = ?item.commit_info(),
                    target_block_id = ?target_block_id,
                    vote = ?vote,
                    error = ?error,
                    "Failed to add commit vote from cache",
                );
            }
        }
    }

    /// process the commit vote messages
    /// it scans the whole buffer for a matching blockinfo
    /// if found, try advancing the item to be aggregated
    fn process_commit_message(&mut self, commit_msg: IncomingCommitRequest) -> Option<HashValue> {
        let IncomingCommitRequest { req, protocol, response_sender } = commit_msg;
        match req {
            CommitMessage::Vote(vote) => {
                // find the corresponding item
                let author = vote.author();
                let commit_info = vote.commit_info().clone();
                info!("Receive commit vote {} from {}", commit_info, author);
                let target_block_id = vote.commit_info().id();
                let current_cursor =
                    self.buffer.find_elem_by_key(*self.buffer.head_cursor(), target_block_id);
                if current_cursor.is_some() {
                    let mut item = self.buffer.take(&current_cursor);
                    self.add_signature_if_matched_from_cache(
                        &mut item,
                        &target_block_id,
                        commit_info.round(),
                    );
                    let new_item = match item.add_signature_if_matched(vote) {
                        Ok(()) => {
                            let response =
                                ConsensusMsg::CommitMessage(Box::new(CommitMessage::Ack(())));
                            if let Ok(bytes) = protocol.to_bytes(&response) {
                                let _ = response_sender.send(Ok(bytes.into()));
                            }
                            item.try_advance_to_aggregated(&self.epoch_state.verifier)
                        }
                        Err(e) => {
                            error!(
                                error = ?e,
                                author = author,
                                commit_info = commit_info,
                                "Failed to add commit vote",
                            );
                            reply_nack(protocol, response_sender);
                            item
                        }
                    };
                    self.buffer.set(&current_cursor, new_item);
                    if self.buffer.get(&current_cursor).is_aggregated() {
                        return Some(target_block_id);
                    } else {
                        return None;
                    }
                } else if self.cache_commit_vote(vote) {
                    let response = ConsensusMsg::CommitMessage(Box::new(CommitMessage::Ack(())));
                    if let Ok(bytes) = protocol.to_bytes(&response) {
                        let _ = response_sender.send(Ok(bytes.into()));
                    }
                } else {
                    reply_nack(protocol, response_sender);
                }
            }
            CommitMessage::Decision(commit_proof) => {
                let target_block_id = commit_proof.ledger_info().commit_info().id();
                let cursor =
                    self.buffer.find_elem_by_key(*self.buffer.head_cursor(), target_block_id);
                info!("Receive commit decision {}", commit_proof.ledger_info().commit_info());
                if cursor.is_some() {
                    let item = self.buffer.take(&cursor);
                    let new_item = item.try_advance_to_aggregated_with_ledger_info(
                        commit_proof.ledger_info().clone(),
                    );
                    let aggregated = new_item.is_aggregated();
                    self.buffer.set(&cursor, new_item);
                    if aggregated {
                        let response =
                            ConsensusMsg::CommitMessage(Box::new(CommitMessage::Ack(())));
                        if let Ok(bytes) = protocol.to_bytes(&response) {
                            let _ = response_sender.send(Ok(bytes.into()));
                        }
                        return Some(target_block_id);
                    }
                } else if self.try_add_pending_commit_proof(commit_proof.ledger_info().clone()) {
                    // Cached for later use when the block arrives
                }
                reply_nack(protocol, response_sender); // TODO: send_commit_proof() doesn't care
                                                       // about the response and this should be
                                                       // direct send not RPC
            }
            CommitMessage::Ack(_) => {
                // It should be filtered out by verify, so we log errors here
                error!("Unexpected ack message");
            }
            CommitMessage::Nack => {
                error!("Unexpected NACK message");
            }
        }
        None
    }

    /// this function retries all the items until the signing root
    /// note that there might be other signed items after the signing root
    async fn rebroadcast_commit_votes_if_needed(&mut self) {
        if self.previous_commit_time.elapsed()
            < Duration::from_millis(COMMIT_VOTE_BROADCAST_INTERVAL_MS)
        {
            return;
        }
        let mut cursor = *self.buffer.head_cursor();
        let mut count = 0;
        while cursor.is_some() {
            {
                let mut item = self.buffer.take(&cursor);
                if !item.is_signed() {
                    self.buffer.set(&cursor, item);
                    break;
                }
                let signed_item = item.unwrap_signed_mut();
                let re_broadcast = match &signed_item.rb_handle {
                    None => true,
                    // Since we don't persist the votes, nodes that crashed would lose the votes
                    // even after send ack, We'll try to re-initiate the
                    // broadcast after 30s.
                    Some((start_time, _)) => {
                        start_time.elapsed()
                            >= Duration::from_millis(COMMIT_VOTE_REBROADCAST_INTERVAL_MS)
                    }
                };
                if re_broadcast {
                    let commit_vote = CommitMessage::Vote(signed_item.commit_vote.clone());
                    signed_item.rb_handle = self
                        .do_reliable_broadcast(commit_vote)
                        .map(|handle| (Instant::now(), handle));
                    count += 1;
                }
                self.buffer.set(&cursor, item);
            }
            cursor = self.buffer.get_next(&cursor);
        }
        if count > 0 {
            info!("Start reliable broadcast {} commit votes", count);
        }
    }

    fn update_buffer_manager_metrics(&self) {
        let mut cursor = *self.buffer.head_cursor();
        let mut pending_ordered = 0;
        let mut pending_executed = 0;
        let mut pending_signed = 0;
        let mut pending_aggregated = 0;

        while cursor.is_some() {
            match self.buffer.get(&cursor) {
                BufferItem::Ordered(_) => {
                    pending_ordered += 1;
                }
                BufferItem::Executed(_) => {
                    pending_executed += 1;
                }
                BufferItem::Signed(_) => {
                    pending_signed += 1;
                }
                BufferItem::Aggregated(_) => {
                    pending_aggregated += 1;
                }
            }
            cursor = self.buffer.get_next(&cursor);
        }

        counters::NUM_BLOCKS_IN_PIPELINE
            .with_label_values(&["ordered"])
            .set(pending_ordered as i64);
        counters::NUM_BLOCKS_IN_PIPELINE
            .with_label_values(&["executed"])
            .set(pending_executed as i64);
        counters::NUM_BLOCKS_IN_PIPELINE.with_label_values(&["signed"]).set(pending_signed as i64);
        counters::NUM_BLOCKS_IN_PIPELINE
            .with_label_values(&["aggregated"])
            .set(pending_aggregated as i64);
    }

    fn need_backpressure(&self) -> bool {
        const MAX_BACKLOG: Round = 20;
        self.highest_committed_round + MAX_BACKLOG < self.latest_round
    }

    pub async fn start(mut self) {
        info!("Buffer manager starts.");
        let (verified_commit_msg_tx, mut verified_commit_msg_rx) = create_channel();
        let mut interval = tokio::time::interval(Duration::from_millis(LOOP_INTERVAL_MS));
        let mut commit_msg_rx = self.commit_msg_rx.take().expect("commit msg rx must exist");
        let epoch_state = self.epoch_state.clone();
        let bounded_executor = self.bounded_executor.clone();
        spawn_named!("buffer manager verification", async move {
            while let Some(commit_msg) = commit_msg_rx.next().await {
                let tx = verified_commit_msg_tx.clone();
                let epoch_state_clone = epoch_state.clone();
                bounded_executor
                    .spawn(async move {
                        match commit_msg.req.verify(&epoch_state_clone.verifier) {
                            Ok(_) => {
                                let _ = tx.unbounded_send(commit_msg);
                            }
                            Err(e) => warn!("Invalid commit message: {}", e),
                        }
                    })
                    .await;
            }
        });
        while !self.stop {
            // advancing the root will trigger sending requests to the pipeline
            counters::EXECUTED_BLOCK_COUNTER
                .set((self.latest_round as f64 - self.highest_committed_round as f64));
            ::tokio::select! {
                Some(blocks) = self.block_rx.next(), if !self.need_backpressure() => {
                    self.latest_round = blocks.latest_round();
                    counters::CREATED_EXECUTED_BLOCK_COUNTER.set(self.latest_round as f64);
                    monitor!("buffer_manager_process_ordered", {
                    self.process_ordered_blocks(blocks).await;
                    if self.execution_root.is_none() {
                        self.advance_execution_root();
                    }});
                },
                Some(reset_event) = self.reset_rx.next() => {
                    monitor!("buffer_manager_process_reset",
                    self.process_reset_request(reset_event).await);
                },
                Some(response) = self.execution_schedule_phase_rx.next() => {
                    monitor!("buffer_manager_process_execution_schedule_response", {
                    self.process_execution_schedule_response(response).await;
                })},
                Some(response) = self.execution_wait_phase_rx.next() => {
                    monitor!("buffer_manager_process_execution_wait_response", {
                    let response_block_id = response.block_id;
                    self.process_execution_response(response).await;
                    if let Some(block_id) = self.advance_execution_root() {
                        // if the response is for the current execution root, retry the schedule phase
                        if response_block_id == block_id {
                            let mut tx = self.execution_schedule_retry_tx.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                // buffer manager can be dropped at the point of sending retry
                                let _ = tx.send(()).await;
                            });
                        }
                    }
                    if self.signing_root.is_none() {
                        self.advance_signing_root().await;
                    }});
                },
                _ = self.execution_schedule_retry_rx.next() => {
                    monitor!("buffer_manager_process_execution_schedule_retry",
                    self.retry_schedule_phase().await);
                },
                Some(response) = self.signing_phase_rx.next() => {
                    monitor!("buffer_manager_process_signing_response", {
                    self.process_signing_response(response).await;
                    self.advance_signing_root().await
                    })
                },
                Some(result) = self.persisting_phase_rx.next() => {
                    match result {
                        Ok(round) => {
                            // see where `need_backpressure()` is called.
                            self.commit_vote_cache.retain(|rnd, _| *rnd > round);
                            self.highest_committed_round = round;
                            counters::FINALIZED_EXECUTED_BLOCK_COUNTER.set(self.highest_committed_round as f64);
                        },
                        Err(e) => {
                            // TODO: consider triggering a pipeline reset here to recover from
                            // persist failures, since the committed blocks have already been
                            // popped from the buffer and cannot be retried without a reset.
                            error!(
                                "Persisting phase failed: {:?}. Pipeline may stall.", e
                            );
                        },
                    }
                },
                Some(rpc_request) = verified_commit_msg_rx.next() => {
                    monitor!("buffer_manager_process_commit_message",
                    if let Some(aggregated_block_id) = self.process_commit_message(rpc_request) {
                        self.advance_head(aggregated_block_id).await;
                        if self.execution_root.is_none() {
                            self.advance_execution_root();
                        }
                        if self.signing_root.is_none() {
                            self.advance_signing_root().await;
                        }
                    });
                }
                _ = interval.tick().fuse() => {
                    monitor!("buffer_manager_process_interval_tick", {
                    self.update_buffer_manager_metrics();
                    self.rebroadcast_commit_votes_if_needed().await
                    });
                },
                // no else branch here because interval.tick will always be available
            }
        }
        info!("Buffer manager stops.");
    }
}

fn reply_nack(protocol: ProtocolId, response_sender: oneshot::Sender<Result<Bytes, RpcError>>) {
    let response = ConsensusMsg::CommitMessage(Box::new(CommitMessage::Nack));
    if let Ok(bytes) = protocol.to_bytes(&response) {
        let _ = response_sender.send(Ok(bytes.into()));
    }
}

#[cfg(test)]
mod commit_vote_round_class_tests {
    use super::{
        can_cache_commit_vote_for_block, classify_commit_vote_round, CommitVoteRoundClass,
    };
    use gaptos::aptos_crypto::HashValue;
    use std::collections::HashMap;

    // highest_committed_round = 10, window = 5  ->  max_cached_round = 15.
    const HCR: u64 = 10;
    const MAX_CACHED: u64 = 15;

    #[test]
    fn already_committed_rounds_are_acked() {
        // Strictly below and exactly at the committed round both count as already committed.
        assert_eq!(
            classify_commit_vote_round(0, HCR, MAX_CACHED),
            CommitVoteRoundClass::AlreadyCommitted
        );
        assert_eq!(
            classify_commit_vote_round(HCR - 1, HCR, MAX_CACHED),
            CommitVoteRoundClass::AlreadyCommitted
        );
        assert_eq!(
            classify_commit_vote_round(HCR, HCR, MAX_CACHED),
            CommitVoteRoundClass::AlreadyCommitted,
            "a vote at exactly highest_committed_round must be acked, not ignored",
        );
    }

    #[test]
    fn in_window_rounds_are_cached() {
        // Open interval (HCR, MAX_CACHED).
        assert_eq!(
            classify_commit_vote_round(HCR + 1, HCR, MAX_CACHED),
            CommitVoteRoundClass::InWindow
        );
        assert_eq!(
            classify_commit_vote_round(MAX_CACHED - 1, HCR, MAX_CACHED),
            CommitVoteRoundClass::InWindow
        );
    }

    #[test]
    fn out_of_window_rounds_are_ignored() {
        // The upper bound is exclusive: a vote exactly at max_cached_round is out of window.
        assert_eq!(
            classify_commit_vote_round(MAX_CACHED, HCR, MAX_CACHED),
            CommitVoteRoundClass::OutsideWindow,
            "max_cached_round itself is outside the pending window",
        );
        assert_eq!(
            classify_commit_vote_round(MAX_CACHED + 100, HCR, MAX_CACHED),
            CommitVoteRoundClass::OutsideWindow
        );
    }

    #[test]
    fn already_committed_takes_precedence_over_window() {
        // Degenerate window (max_cached_round <= highest_committed_round): the already-committed
        // check must win so a committed-round vote is still acked rather than ignored.
        assert_eq!(
            classify_commit_vote_round(HCR, HCR, HCR),
            CommitVoteRoundClass::AlreadyCommitted
        );
    }

    #[test]
    fn commit_vote_cache_limits_new_block_ids_per_author() {
        let author = HashValue::from_u64(1);
        let other_author = HashValue::from_u64(2);
        let existing_block = HashValue::from_u64(10);
        let mut round_cache: HashMap<HashValue, HashMap<HashValue, ()>> = HashMap::new();
        round_cache.insert(existing_block, HashMap::from([(author, ())]));
        round_cache.insert(HashValue::from_u64(11), HashMap::from([(author, ())]));
        round_cache.insert(HashValue::from_u64(12), HashMap::from([(other_author, ())]));

        assert!(can_cache_commit_vote_for_block(&round_cache, &existing_block, &author));
        assert!(!can_cache_commit_vote_for_block(&round_cache, &HashValue::from_u64(13), &author));
        assert!(can_cache_commit_vote_for_block(
            &round_cache,
            &HashValue::from_u64(13),
            &other_author
        ));
    }
}

#[cfg(test)]
mod ordered_delivery_tests {
    use super::*;
    use crate::{
        pipeline::tests::buffer_manager_tests::prepare_buffer_manager,
        rand::rand_gen::test_utils::create_ordered_blocks,
    };
    use gaptos::aptos_types::{aggregate_signature::AggregateSignature, ledger_info::LedgerInfo};

    #[tokio::test]
    async fn receiver_deduplicates_before_scheduling_execution() {
        let executor = BoundedExecutor::new(1, tokio::runtime::Handle::current());
        let (
            mut manager,
            _blocks,
            _reset,
            _messages,
            _network,
            _schedule,
            _wait,
            _sign,
            _persist,
            _hash,
            signers,
            _results,
            _verifier,
        ) = prepare_buffer_manager(executor).await;
        let blocks = create_ordered_blocks(vec![1, 2, 3]).ordered_blocks;
        let proof = LedgerInfoWithSignatures::new(
            LedgerInfo::new(blocks.last().unwrap().block_info(), HashValue::zero()),
            AggregateSignature::empty(),
        );
        let batch = || OrderedBlocks {
            generation: 0,
            committed_round: 0,
            ordered_blocks: blocks.clone(),
            ordered_proof: proof.clone(),
            callback: Box::new(|_, _| {}),
        };
        manager.process_ordered_blocks(batch()).await;
        let pending = manager.ongoing_tasks.load(Ordering::SeqCst);
        assert_eq!(manager.buffer.len(), 1);
        assert!(pending > 0);
        manager.process_ordered_blocks(batch()).await;
        assert_eq!(manager.buffer.len(), 1);
        assert_eq!(manager.ongoing_tasks.load(Ordering::SeqCst), pending);
        let mut stale = batch();
        stale.generation = 1;
        manager.process_ordered_blocks(stale).await;
        assert_eq!(manager.buffer.len(), 1);
        assert_eq!(manager.ongoing_tasks.load(Ordering::SeqCst), pending);
    }
}

#[cfg(test)]
mod reset_response_tests {
    use super::*;
    use crate::{
        pipeline::tests::buffer_manager_tests::prepare_buffer_manager,
        rand::rand_gen::test_utils::create_ordered_blocks,
    };
    use gaptos::aptos_types::{aggregate_signature::AggregateSignature, ledger_info::LedgerInfo};

    #[tokio::test]
    async fn quiesced_reset_discards_old_results_before_rebatched_replay() {
        let executor = BoundedExecutor::new(1, tokio::runtime::Handle::current());
        let (
            mut manager,
            _blocks,
            _reset,
            _messages,
            _network,
            _schedule,
            _wait,
            _sign,
            _persist,
            _hash,
            signers,
            _results,
            _verifier,
        ) = prepare_buffer_manager(executor).await;
        let old_blocks = create_ordered_blocks(vec![1, 2]).ordered_blocks;
        let proof = LedgerInfoWithSignatures::new(
            LedgerInfo::new(old_blocks.last().unwrap().block_info(), HashValue::zero()),
            AggregateSignature::empty(),
        );
        let last_block = old_blocks.last().unwrap().clone();
        let committed_round = old_blocks[0].round();
        let (schedule_tx, schedule_rx) = create_channel();
        let (execution_tx, execution_rx) = create_channel();
        let (signing_tx, signing_rx) = create_channel();
        let (persisting_tx, persisting_rx) = create_channel();
        manager.execution_schedule_phase_rx = schedule_rx;
        manager.execution_wait_phase_rx = execution_rx;
        manager.signing_phase_rx = signing_rx;
        manager.persisting_phase_rx = persisting_rx;

        // A phase's counted request has already finished, but its result is
        // still queued. The old [A, B] result shares B's ID with replayed [B].
        let scheduled_blocks = old_blocks.clone();
        schedule_tx
            .unbounded_send(ExecutionWaitRequest {
                block_id: last_block.id(),
                fut: Box::pin(async move { Ok(scheduled_blocks) }),
            })
            .unwrap();
        execution_tx
            .unbounded_send(ExecutionResponse { block_id: last_block.id(), inner: Ok(old_blocks) })
            .unwrap();
        signing_tx
            .unbounded_send(SigningResponse {
                signature_result: Ok(signers[0].sign(proof.ledger_info()).unwrap()),
                commit_ledger_info: proof.ledger_info().clone(),
            })
            .unwrap();
        persisting_tx.unbounded_send(Ok(committed_round)).unwrap();
        assert_eq!(manager.ongoing_tasks.load(Ordering::SeqCst), 0);

        manager.drain_phase_responses();
        manager.delivery_tracker.reset(1, committed_round);
        manager
            .process_ordered_blocks(OrderedBlocks {
                generation: 1,
                committed_round,
                ordered_blocks: vec![last_block],
                ordered_proof: proof,
                callback: Box::new(|_, _| {}),
            })
            .await;

        assert_eq!(manager.buffer.len(), 1);
        // No old [A, B] response may advance [B], no old signature may sign the
        // replay, and no old persistence result may lower the reset frontier.
        assert!(manager.execution_schedule_phase_rx.try_next().is_err());
        assert!(manager.execution_wait_phase_rx.try_next().is_err());
        assert!(manager.signing_phase_rx.try_next().is_err());
        assert!(manager.persisting_phase_rx.try_next().is_err());
    }
}
