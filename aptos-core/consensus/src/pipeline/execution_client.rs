// Copyright © Aptos Foundation
// Parts of the project are originally copyright © Meta Platforms, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    consensus_observer::publisher::ConsensusPublisher,
    consensusdb::ConsensusDB,
    error::StateSyncError,
    network::{IncomingCommitRequest, IncomingRandGenRequest, NetworkSender},
    network_interface::{ConsensusMsg, ConsensusNetworkClient},
    payload_manager::TPayloadManager,
    pipeline::{
        buffer_manager::{OrderedBlocks, ResetAck, ResetRequest, ResetSignal},
        decoupled_execution_utils::prepare_phases_and_buffer_manager,
        signing_phase::CommitSignerProvider,
    },
    rand::rand_gen::{
        rand_manager::RandManager,
        storage::interface::RandStorage,
        types::{AugmentedData, RandConfig, Share},
    },
    state_computer::ExecutionProxy,
    state_replication::{StateComputer, StateComputerCommitCallBackType},
    transaction_deduper::create_transaction_deduper,
    transaction_shuffler::create_transaction_shuffler,
};
use anyhow::Result;
use aptos_consensus_types::{
    common::{Author, Round},
    pipelined_block::PipelinedBlock,
};
use aptos_executor_types::{ExecutorError, ExecutorResult};
use fail::fail_point;
use futures::{
    channel::{mpsc::UnboundedSender, oneshot},
    SinkExt,
};
use futures_channel::mpsc::unbounded;
use gaptos::{
    aptos_bounded_executor::BoundedExecutor,
    aptos_channels::{aptos_channel, message_queues::QueueStyle},
    aptos_config::config::{ConsensusConfig, ConsensusObserverConfig},
    aptos_crypto::bls12381::PrivateKey,
    aptos_infallible::RwLock,
    aptos_logger::prelude::*,
    aptos_network::{application::interface::NetworkClient, protocols::network::Event},
    aptos_types::{
        epoch_state::EpochState,
        ledger_info::LedgerInfoWithSignatures,
        on_chain_config::{
            OnChainConsensusConfig, OnChainExecutionConfig, OnChainRandomnessConfig,
        },
        validator_signer::ValidatorSigner,
    },
    move_core_types::account_address::AccountAddress,
};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio::time::{Duration, Instant};

use super::pipeline_builder::PipelineBuilder;
use gaptos::aptos_consensus::counters;

#[async_trait::async_trait]
pub trait TExecutionClient: Send + Sync {
    /// Initialize the execution phase for a new epoch.
    async fn start_epoch(
        &self,
        maybe_consensus_key: Arc<PrivateKey>,
        epoch_state: Arc<EpochState>,
        commit_signer_provider: Arc<dyn CommitSignerProvider>,
        payload_manager: Arc<dyn TPayloadManager>,
        onchain_consensus_config: &OnChainConsensusConfig,
        onchain_execution_config: &OnChainExecutionConfig,
        onchain_randomness_config: &OnChainRandomnessConfig,
        rand_config: Option<RandConfig>,
        fast_rand_config: Option<RandConfig>,
        rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
        highest_committed_round: Round,
        consensus_db: Option<Arc<ConsensusDB>>,
    );

    /// This is needed for some DAG tests. Clean this up as a TODO.
    fn get_execution_channel(&self) -> Option<UnboundedSender<OrderedBlocks>>;

    /// A synchronous DAG adapter captures this generation when bootstrapped.
    /// None means reset/state sync has not established a usable pipeline.
    fn execution_generation(&self) -> Option<u64> {
        Some(0)
    }

    /// Send ordered blocks to the real execution phase through the channel.
    async fn finalize_order(
        &self,
        blocks: &[Arc<PipelinedBlock>],
        ordered_proof: LedgerInfoWithSignatures,
        callback: StateComputerCommitCallBackType,
    ) -> ExecutorResult<()>;

    fn send_commit_msg(
        &self,
        peer_id: AccountAddress,
        commit_msg: IncomingCommitRequest,
    ) -> Result<()>;

    /// Synchronize to a commit that not present locally.
    async fn sync_to(&self, target: LedgerInfoWithSignatures) -> Result<(), StateSyncError>;

    /// Resets the internal state of the rand and buffer managers.
    async fn reset(&self, target: &LedgerInfoWithSignatures) -> Result<()>;

    /// Shutdown the current processor at the end of the epoch.
    async fn end_epoch(&self);

    /// Returns a pipeline builder for the current epoch.
    fn pipeline_builder(&self, signer: Arc<ValidatorSigner>) -> PipelineBuilder;
}

struct BufferManagerHandle {
    generation: u64,
    available: bool,
    // False only before start_epoch or after successful end_epoch quiescence.
    pipeline_active: bool,
    committed_round: Arc<AtomicU64>,
    pub execute_tx: Option<UnboundedSender<OrderedBlocks>>,
    pub commit_tx: Option<aptos_channel::Sender<AccountAddress, IncomingCommitRequest>>,
    pub reset_tx_to_buffer_manager: Option<UnboundedSender<ResetRequest>>,
    pub reset_tx_to_rand_manager: Option<UnboundedSender<ResetRequest>>,
}

struct PipelineReset {
    generation: u64,
    rand_tx: Option<UnboundedSender<ResetRequest>>,
    buffer_tx: UnboundedSender<ResetRequest>,
}

impl BufferManagerHandle {
    pub fn new() -> Self {
        Self {
            generation: 0,
            available: false,
            pipeline_active: false,
            committed_round: Arc::new(AtomicU64::new(0)),
            execute_tx: None,
            commit_tx: None,
            reset_tx_to_buffer_manager: None,
            reset_tx_to_rand_manager: None,
        }
    }

    pub fn init(
        &mut self,
        execute_tx: UnboundedSender<OrderedBlocks>,
        commit_tx: aptos_channel::Sender<AccountAddress, IncomingCommitRequest>,
        reset_tx_to_buffer_manager: UnboundedSender<ResetRequest>,
        reset_tx_to_rand_manager: Option<UnboundedSender<ResetRequest>>,
        committed_round: Round,
    ) {
        self.generation = 0;
        self.available = true;
        self.pipeline_active = true;
        self.committed_round = Arc::new(AtomicU64::new(committed_round));
        self.execute_tx = Some(execute_tx);
        self.commit_tx = Some(commit_tx);
        self.reset_tx_to_buffer_manager = Some(reset_tx_to_buffer_manager);
        self.reset_tx_to_rand_manager = reset_tx_to_rand_manager;
    }

    fn begin_reset(&mut self) -> Result<Option<PipelineReset>> {
        self.available = false;
        if !self.pipeline_active {
            return Ok(None);
        }
        Ok(Some(PipelineReset {
            generation: self
                .generation
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("execution generation exhausted"))?,
            rand_tx: self.reset_tx_to_rand_manager.clone(),
            buffer_tx: self
                .reset_tx_to_buffer_manager
                .clone()
                .ok_or_else(|| anyhow::anyhow!("active pipeline buffer reset channel missing"))?,
        }))
    }

    pub fn reset(
        &mut self,
    ) -> (Option<UnboundedSender<ResetRequest>>, Option<UnboundedSender<ResetRequest>>) {
        let reset_tx_to_rand_manager = self.reset_tx_to_rand_manager.take();
        let reset_tx_to_buffer_manager = self.reset_tx_to_buffer_manager.take();
        self.execute_tx = None;
        self.available = false;
        self.commit_tx = None;
        (reset_tx_to_rand_manager, reset_tx_to_buffer_manager)
    }
}

pub struct ExecutionProxyClient {
    consensus_config: ConsensusConfig,
    execution_proxy: Arc<ExecutionProxy>,
    author: Author,
    self_sender: gaptos::aptos_channels::UnboundedSender<Event<ConsensusMsg>>,
    network_sender: ConsensusNetworkClient<NetworkClient<ConsensusMsg>>,
    bounded_executor: BoundedExecutor,
    // channels to buffer manager
    handle: Arc<RwLock<BufferManagerHandle>>,
    // Serialize delivery with reset so no old-generation batch crosses the reset boundary.
    delivery_lifecycle: tokio::sync::Mutex<()>,
    rand_storage: Arc<dyn RandStorage<AugmentedData>>,
    consensus_observer_config: ConsensusObserverConfig,
    consensus_publisher: Option<Arc<ConsensusPublisher>>,
}

impl ExecutionProxyClient {
    pub fn new(
        consensus_config: ConsensusConfig,
        execution_proxy: Arc<ExecutionProxy>,
        author: Author,
        self_sender: gaptos::aptos_channels::UnboundedSender<Event<ConsensusMsg>>,
        network_sender: ConsensusNetworkClient<NetworkClient<ConsensusMsg>>,
        bounded_executor: BoundedExecutor,
        rand_storage: Arc<dyn RandStorage<AugmentedData>>,
        consensus_observer_config: ConsensusObserverConfig,
        consensus_publisher: Option<Arc<ConsensusPublisher>>,
    ) -> Self {
        Self {
            consensus_config,
            execution_proxy,
            author,
            self_sender,
            network_sender,
            bounded_executor,
            handle: Arc::new(RwLock::new(BufferManagerHandle::new())),
            delivery_lifecycle: tokio::sync::Mutex::new(()),
            rand_storage,
            consensus_observer_config,
            consensus_publisher,
        }
    }

    async fn reset_pipeline(&self, target: &LedgerInfoWithSignatures) -> Result<()> {
        let Some(PipelineReset { generation, rand_tx, buffer_tx }) =
            self.handle.write().begin_reset()?
        else {
            // Epoch transition syncs durable state after the old pipeline has stopped.
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(40);
        if let Some(tx) = rand_tx {
            reset_and_wait(
                tx,
                ResetSignal::TargetRound(target.commit_info().round()),
                generation,
                deadline,
            )
            .await?;
        }
        reset_and_wait(
            buffer_tx,
            ResetSignal::TargetRound(target.commit_info().round()),
            generation,
            deadline,
        )
        .await?;
        let mut handle = self.handle.write();
        handle.generation = generation;
        handle.committed_round.store(target.commit_info().round(), Ordering::Release);
        handle.available = true;
        Ok(())
    }

    fn spawn_decoupled_execution(
        &self,
        consensus_sk: Arc<PrivateKey>,
        commit_signer_provider: Arc<dyn CommitSignerProvider>,
        epoch_state: Arc<EpochState>,
        rand_config: Option<RandConfig>,
        fast_rand_config: Option<RandConfig>,
        onchain_consensus_config: &OnChainConsensusConfig,
        rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
        highest_committed_round: Round,
        consensus_observer_config: ConsensusObserverConfig,
        consensus_publisher: Option<Arc<ConsensusPublisher>>,
        consensus_db: Option<Arc<ConsensusDB>>,
    ) {
        let network_sender = NetworkSender::new(
            self.author,
            self.network_sender.clone(),
            self.self_sender.clone(),
            epoch_state.verifier.clone(),
        );

        let (reset_buffer_manager_tx, reset_buffer_manager_rx) = unbounded::<ResetRequest>();

        let (commit_msg_tx, commit_msg_rx) =
            aptos_channel::new::<AccountAddress, IncomingCommitRequest>(
                QueueStyle::FIFO,
                100,
                Some(&counters::BUFFER_MANAGER_MSGS),
            );

        let (execution_ready_block_tx, execution_ready_block_rx, maybe_reset_tx_to_rand_manager) =
            if let Some(rand_config) = rand_config {
                let (ordered_block_tx, ordered_block_rx) = unbounded::<OrderedBlocks>();
                let (rand_ready_block_tx, rand_ready_block_rx) = unbounded::<OrderedBlocks>();

                let (reset_tx_to_rand_manager, reset_rand_manager_rx) = unbounded::<ResetRequest>();
                let signer = Arc::new(ValidatorSigner::new(self.author, consensus_sk.clone()));

                let rand_manager = RandManager::<Share, AugmentedData>::new(
                    self.author,
                    epoch_state.clone(),
                    signer,
                    rand_config,
                    fast_rand_config,
                    rand_ready_block_tx,
                    Arc::new(network_sender.clone()),
                    self.rand_storage.clone(),
                    self.bounded_executor.clone(),
                    &self.consensus_config.rand_rb_config,
                    consensus_db.unwrap(),
                );

                tokio::spawn(rand_manager.start(
                    ordered_block_rx,
                    rand_msg_rx,
                    reset_rand_manager_rx,
                    self.bounded_executor.clone(),
                    highest_committed_round,
                ));

                (ordered_block_tx, rand_ready_block_rx, Some(reset_tx_to_rand_manager))
            } else {
                let (ordered_block_tx, ordered_block_rx) = unbounded();
                (ordered_block_tx, ordered_block_rx, None)
            };

        self.handle.write().init(
            execution_ready_block_tx,
            commit_msg_tx,
            reset_buffer_manager_tx,
            maybe_reset_tx_to_rand_manager,
            highest_committed_round,
        );

        let (
            execution_schedule_phase,
            execution_wait_phase,
            signing_phase,
            persisting_phase,
            buffer_manager,
        ) = prepare_phases_and_buffer_manager(
            self.author,
            self.execution_proxy.clone(),
            commit_signer_provider,
            network_sender,
            commit_msg_rx,
            self.execution_proxy.clone(),
            execution_ready_block_rx,
            reset_buffer_manager_rx,
            epoch_state,
            self.bounded_executor.clone(),
            onchain_consensus_config.order_vote_enabled(),
            highest_committed_round,
            consensus_observer_config,
            consensus_publisher,
            self.consensus_config.max_pending_rounds_in_commit_vote_cache,
        );

        tokio::spawn(execution_schedule_phase.start());
        tokio::spawn(execution_wait_phase.start());
        tokio::spawn(signing_phase.start());
        tokio::spawn(persisting_phase.start());
        info!("buffer_manager.start");
        tokio::spawn(buffer_manager.start());
    }
}

#[async_trait::async_trait]
impl TExecutionClient for ExecutionProxyClient {
    async fn start_epoch(
        &self,
        maybe_consensus_key: Arc<PrivateKey>,
        epoch_state: Arc<EpochState>,
        commit_signer_provider: Arc<dyn CommitSignerProvider>,
        payload_manager: Arc<dyn TPayloadManager>,
        onchain_consensus_config: &OnChainConsensusConfig,
        onchain_execution_config: &OnChainExecutionConfig,
        onchain_randomness_config: &OnChainRandomnessConfig,
        rand_config: Option<RandConfig>,
        fast_rand_config: Option<RandConfig>,
        rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
        highest_committed_round: Round,
        consensus_db: Option<Arc<ConsensusDB>>,
    ) {
        let _lifecycle = self.delivery_lifecycle.lock().await;
        let maybe_rand_msg_tx = self.spawn_decoupled_execution(
            maybe_consensus_key,
            commit_signer_provider,
            epoch_state.clone(),
            rand_config,
            fast_rand_config,
            onchain_consensus_config,
            rand_msg_rx,
            highest_committed_round,
            self.consensus_observer_config,
            self.consensus_publisher.clone(),
            consensus_db,
        );

        let transaction_shuffler =
            create_transaction_shuffler(onchain_execution_config.transaction_shuffler_type());
        let block_executor_onchain_config =
            onchain_execution_config.block_executor_onchain_config();
        let transaction_deduper =
            create_transaction_deduper(onchain_execution_config.transaction_deduper_type());
        let randomness_enabled = onchain_consensus_config.is_vtxn_enabled()
            && onchain_randomness_config.randomness_enabled();
        self.execution_proxy.new_epoch(
            &epoch_state,
            payload_manager,
            transaction_shuffler,
            block_executor_onchain_config,
            transaction_deduper,
            randomness_enabled,
        );

        maybe_rand_msg_tx
    }

    fn get_execution_channel(&self) -> Option<UnboundedSender<OrderedBlocks>> {
        self.handle.read().execute_tx.clone()
    }

    fn execution_generation(&self) -> Option<u64> {
        let handle = self.handle.read();
        handle.available.then_some(handle.generation)
    }

    async fn finalize_order(
        &self,
        blocks: &[Arc<PipelinedBlock>],
        ordered_proof: LedgerInfoWithSignatures,
        callback: StateComputerCommitCallBackType,
    ) -> ExecutorResult<()> {
        let _lifecycle = self.delivery_lifecycle.lock().await;
        if blocks.is_empty() {
            return Err(ExecutorError::InternalError { error: "empty ordered delivery".into() });
        }
        let (generation, execute_tx, committed) = {
            let handle = self.handle.read();
            if !handle.available {
                return Err(ExecutorError::InternalError {
                    error: "execution pipeline unavailable during or after failed reset".into(),
                });
            }
            (handle.generation, handle.execute_tx.clone(), handle.committed_round.clone())
        };
        for block in blocks {
            block.set_insertion_time();
        }
        let committed_round = committed.load(Ordering::Acquire);
        enqueue_ordered_blocks(
            execute_tx,
            OrderedBlocks {
                generation,
                committed_round,
                ordered_blocks: blocks.iter().map(|b| (**b).clone()).collect(),
                ordered_proof,
                callback: Box::new(move |blocks, proof| {
                    let round = proof.commit_info().round();
                    callback(blocks, proof);
                    committed.fetch_max(round, Ordering::AcqRel);
                }),
            },
        )
    }

    fn send_commit_msg(
        &self,
        peer_id: AccountAddress,
        commit_msg: IncomingCommitRequest,
    ) -> Result<()> {
        if let Some(tx) = &self.handle.read().commit_tx {
            tx.push(peer_id, commit_msg)
        } else {
            counters::EPOCH_MANAGER_ISSUES_DETAILS
                .with_label_values(&["buffer_manager_not_started"])
                .inc();
            warn!("Buffer manager not started");
            Ok(())
        }
    }

    async fn sync_to(&self, target: LedgerInfoWithSignatures) -> Result<(), StateSyncError> {
        fail_point!("consensus::sync_to", |_| {
            Err(anyhow::anyhow!("Injected error in sync_to").into())
        });
        let _lifecycle = self.delivery_lifecycle.lock().await;
        self.reset_pipeline(&target).await?;
        self.handle.write().available = false;
        self.execution_proxy.sync_to(target).await?;
        let mut handle = self.handle.write();
        handle.available = handle.pipeline_active;
        Ok(())
    }

    async fn reset(&self, target: &LedgerInfoWithSignatures) -> Result<()> {
        let _lifecycle = self.delivery_lifecycle.lock().await;
        self.reset_pipeline(target).await
    }

    async fn end_epoch(&self) {
        let _lifecycle = self.delivery_lifecycle.lock().await;
        let (rand_tx, buffer_tx) = {
            let mut handle = self.handle.write();
            assert!(
                !handle.pipeline_active || handle.reset_tx_to_buffer_manager.is_some(),
                "active pipeline lost its shutdown channel"
            );
            handle.reset()
        };
        let deadline = Instant::now() + Duration::from_secs(40);
        for tx in [rand_tx, buffer_tx].into_iter().flatten() {
            reset_and_wait(tx, ResetSignal::Stop, 0, deadline)
                .await
                .expect("failed to quiesce old epoch pipeline");
        }
        self.execution_proxy.end_epoch();
        self.handle.write().pipeline_active = false;
    }

    fn pipeline_builder(&self, signer: Arc<ValidatorSigner>) -> PipelineBuilder {
        self.execution_proxy.pipeline_builder(signer)
    }
}

/// Channel admission is fallible. The caller retains its certified pending path on error.
fn enqueue_ordered_blocks(
    sender: Option<UnboundedSender<OrderedBlocks>>,
    blocks: OrderedBlocks,
) -> ExecutorResult<()> {
    sender
        .ok_or_else(|| ExecutorError::InternalError {
            error: "ordered execution channel missing".into(),
        })?
        .unbounded_send(blocks)
        .map_err(|_| ExecutorError::InternalError {
            error: "ordered execution channel closed".into(),
        })
}

async fn reset_and_wait(
    mut sender: UnboundedSender<ResetRequest>,
    signal: ResetSignal,
    generation: u64,
    deadline: Instant,
) -> Result<()> {
    tokio::time::timeout_at(deadline, async {
        let (tx, rx) = oneshot::channel::<ResetAck>();
        sender
            .send(ResetRequest { generation, tx, signal })
            .await
            .map_err(|_| anyhow::anyhow!("pipeline reset channel closed"))?;
        let ack =
            rx.await.map_err(|_| anyhow::anyhow!("pipeline reset acknowledgement dropped"))?;
        anyhow::ensure!(ack.error.is_none(), "pipeline reset failed: {:?}", ack.error);
        Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("pipeline reset acknowledgement timed out"))?
}

pub struct DummyExecutionClient;

#[async_trait::async_trait]
impl TExecutionClient for DummyExecutionClient {
    async fn start_epoch(
        &self,
        _maybe_consensus_key: Arc<PrivateKey>,
        _epoch_state: Arc<EpochState>,
        _commit_signer_provider: Arc<dyn CommitSignerProvider>,
        _payload_manager: Arc<dyn TPayloadManager>,
        _onchain_consensus_config: &OnChainConsensusConfig,
        _onchain_execution_config: &OnChainExecutionConfig,
        _onchain_randomness_config: &OnChainRandomnessConfig,
        _rand_config: Option<RandConfig>,
        _fast_rand_config: Option<RandConfig>,
        _rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
        _highest_committed_round: Round,
        _consensus_db: Option<Arc<ConsensusDB>>,
    ) {
    }

    fn get_execution_channel(&self) -> Option<UnboundedSender<OrderedBlocks>> {
        None
    }

    async fn finalize_order(
        &self,
        _: &[Arc<PipelinedBlock>],
        _: LedgerInfoWithSignatures,
        _: StateComputerCommitCallBackType,
    ) -> ExecutorResult<()> {
        Ok(())
    }

    fn send_commit_msg(&self, _: AccountAddress, _: IncomingCommitRequest) -> Result<()> {
        Ok(())
    }

    async fn sync_to(&self, _: LedgerInfoWithSignatures) -> Result<(), StateSyncError> {
        Ok(())
    }

    async fn reset(&self, _: &LedgerInfoWithSignatures) -> Result<()> {
        Ok(())
    }

    async fn end_epoch(&self) {}

    fn pipeline_builder(&self, signer: Arc<ValidatorSigner>) -> PipelineBuilder {
        todo!()
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    use crate::rand::rand_gen::test_utils::create_ordered_blocks;
    use futures::StreamExt;

    #[test]
    fn stopped_epoch_allows_sync_but_active_missing_channel_fails_closed() {
        let mut handle = BufferManagerHandle::new();
        assert!(handle.begin_reset().unwrap().is_none());
        assert!(!handle.available);
        let (blocks, _) = unbounded();
        let (commits, _) = aptos_channel::new(QueueStyle::FIFO, 1, None);
        let (reset, _) = unbounded();
        handle.init(blocks, commits, reset, None, 0);
        assert!(handle.begin_reset().unwrap().is_some());
        assert!(!handle.available);
        let _ = handle.reset();
        // Taking channels alone is not proof that the old tasks stopped.
        assert!(handle.begin_reset().is_err());
        assert!(!handle.available);
        // This transition is made by end_epoch only after both successful ACKs.
        handle.pipeline_active = false;
        assert!(handle.begin_reset().unwrap().is_none());
        assert!(!handle.available);
    }

    #[tokio::test]
    async fn missing_or_closed_channel_returns_error_and_same_batch_can_retry() {
        let original = create_ordered_blocks(vec![1]);
        let id = original.ordered_blocks[0].id();
        let batch = || OrderedBlocks {
            generation: original.generation,
            committed_round: original.committed_round,
            ordered_blocks: original.ordered_blocks.clone(),
            ordered_proof: original.ordered_proof.clone(),
            callback: Box::new(|_, _| {}),
        };
        assert!(enqueue_ordered_blocks(None, batch()).is_err());
        let (tx, rx) = unbounded();
        drop(rx);
        assert!(enqueue_ordered_blocks(Some(tx), batch()).is_err());
        let (tx, mut rx) = unbounded();
        enqueue_ordered_blocks(Some(tx), batch()).unwrap();
        assert_eq!(rx.next().await.unwrap().ordered_blocks[0].id(), id);
    }

    #[tokio::test]
    async fn reset_requires_successful_ack_and_has_deadline() {
        let (tx, mut rx) = unbounded();
        let receiver = async {
            let request: ResetRequest = rx.next().await.unwrap();
            assert_eq!(request.generation, 7);
            assert!(matches!(request.signal, ResetSignal::TargetRound(42)));
            request.tx.send(ResetAck::default()).unwrap();
        };
        let reset = reset_and_wait(
            tx,
            ResetSignal::TargetRound(42),
            7,
            Instant::now() + Duration::from_secs(1),
        );
        let (result, ()) = tokio::join!(reset, receiver);
        result.unwrap();

        let (tx, mut rx) = unbounded();
        let receiver = async {
            let request: ResetRequest = rx.next().await.unwrap();
            request.tx.send(ResetAck { error: Some("old work still active".into()) }).unwrap();
        };
        let (result, ()) = tokio::join!(
            reset_and_wait(tx, ResetSignal::Stop, 8, Instant::now() + Duration::from_secs(1)),
            receiver,
        );
        assert!(result.unwrap_err().to_string().contains("old work still active"));

        let (tx, _rx) = unbounded();
        let error =
            reset_and_wait(tx, ResetSignal::Stop, 8, Instant::now() + Duration::from_millis(10))
                .await
                .unwrap_err();
        assert!(error.to_string().contains("timed out"));

        let (tx, rx) = unbounded();
        drop(rx);
        assert!(reset_and_wait(tx, ResetSignal::Stop, 8, Instant::now() + Duration::from_secs(1))
            .await
            .is_err());
    }
}
