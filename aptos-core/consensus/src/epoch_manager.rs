// Copyright © Aptos Foundation
// Parts of the project are originally copyright © Meta Platforms, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    block_storage::{
        pending_blocks::PendingBlocks,
        tracing::{observe_block, BlockStage},
        BlockReader, BlockStore, ForwardEpochSyncService,
    },
    consensus_observer::publisher::ConsensusPublisher,
    dag::{compute_initial_block_and_ledger_info, DagBootstrapper, DagCommitSigner, StorageAdapter},
    error::{error_kind, DbError},
    liveness::{
        cached_proposer_election::CachedProposerElection,
        leader_reputation::{
            extract_epoch_to_proposers, AptosDBBackend, ConsensusDBReputationAnchorBackend,
            LeaderReputation, ProposerAndVoterHeuristic, ReputationHeuristic,
        },
        proposal_generator::{
            ChainHealthBackoffConfig, PipelineBackpressureConfig, ProposalGenerator,
        },
        proposer_election::ProposerElection,
        rotating_proposer_election::{choose_leader, RotatingProposer},
        round_proposer_election::RoundProposer,
        round_state::{ExponentialTimeInterval, RoundState},
        unequivocal_proposer_election::UnequivocalProposerElection,
    },
    logging::{LogEvent, LogSchema},
    metrics_safety_rules::MetricsSafetyRules,
    monitor,
    network::{
        self, IncomingBatchRetrievalRequest, IncomingBlockRetrievalRequest, IncomingDAGRequest,
        IncomingForwardEpochSyncRequest, IncomingRandGenRequest, IncomingRpcRequest,
        IncomingSyncInfoRequest, NetworkReceivers, NetworkSender,
    },
    network_interface::{ConsensusMsg, ConsensusNetworkClient},
    payload_client::{
        mixed::MixedPayloadClient, user::quorum_store_client::QuorumStoreClient, PayloadClient,
    },
    payload_manager::{DirectMempoolPayloadManager, TPayloadManager},
    persistent_liveness_storage::{LedgerRecoveryData, PersistentLivenessStorage, RecoveryData},
    pipeline::execution_client::TExecutionClient,
    quorum_store::{
        quorum_store_builder::{DirectMempoolInnerBuilder, InnerBuilder, QuorumStoreBuilder},
        quorum_store_coordinator::CoordinatorCommand,
        quorum_store_db::QuorumStoreStorage,
    },
    rand::rand_gen::{
        storage::interface::RandStorage,
        types::{AugmentedData, RandConfig},
    },
    recovery_manager::RecoveryManager,
    round_manager::{self, RoundManager, UnverifiedEvent, VerifiedEvent},
    util::time_service::TimeService,
};
use anyhow::{anyhow, bail, ensure, Context};
use aptos_consensus_types::{
    common::{Author, Round},
    delayed_qc_msg::DelayedQcMsg,
    epoch_retrieval::EpochRetrievalRequest,
    forward_epoch_sync::{
        ForwardEpochSyncError, ForwardEpochSyncResponse, ForwardEpochSyncResponseV1,
    },
    proof_of_store::ProofCache,
    sync_info::SyncInfo,
};
use aptos_mempool::QuorumStoreRequest;
use aptos_safety_rules::{safety_rules_manager, PersistentSafetyStorage, SafetyRulesManager};
use block_buffer_manager::get_block_buffer_manager;
use fail::fail_point;
use futures::{
    channel::{
        mpsc,
        mpsc::{unbounded, Sender, UnboundedSender},
        oneshot,
    },
    SinkExt, StreamExt,
};
use gaptos::{
    aptos_bounded_executor::BoundedExecutor,
    aptos_channels::{aptos_channel, message_queues::QueueStyle},
    aptos_config::{
        config::{
            ConsensusConfig, DagConsensusConfig, ExecutionConfig, NodeConfig, NodeType,
            QcAggregatorType,
        },
        network_id::{NetworkId, PeerNetworkId},
    },
    aptos_consensus::counters,
    aptos_crypto::bls12381::PrivateKey,
    aptos_dkg::{
        pvss::{traits::Transcript, Player},
        weighted_vuf::traits::WeightedVUF,
    },
    aptos_event_notifications::{ReconfigNotification, ReconfigNotificationListener},
    aptos_infallible::{duration_since_epoch, Mutex},
    aptos_logger::prelude::*,
    aptos_network::{
        application::interface::{NetworkClient, NetworkClientInterface},
        protocols::network::Event,
    },
    aptos_types::{
        account_address::AccountAddress,
        dkg::{real_dkg::maybe_dk_from_bls_sk, DKGState, DKGTrait, DefaultDKG},
        epoch_change::EpochChangeProof,
        epoch_state::EpochState,
        jwks::SupportedOIDCProviders,
        on_chain_config::{
            Features, LeaderReputationType, OnChainConfigPayload, OnChainConfigProvider,
            OnChainConsensusConfig, OnChainExecutionConfig, OnChainJWKConsensusConfig,
            OnChainRandomnessConfig, ProposerElectionType, RandomnessConfigMoveStruct,
            RandomnessConfigSeqNum, ValidatorSet,
        },
        randomness::{RandKeys, WvufPP, WVUF},
        validator_signer::ValidatorSigner,
        validator_verifier::ValidatorVerifier,
    },
    aptos_validator_transaction_pool::VTxnPoolState,
};
use itertools::Itertools;
use mini_moka::sync::Cache;
use proposer_reth_map;
use rand::{prelude::StdRng, thread_rng, Rng, SeedableRng};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    hash::Hash,
    mem::{discriminant, Discriminant},
    sync::Arc,
    time::Duration,
};

/// Range of rounds (window) that we might be calling proposer election
/// functions with at any given time, in addition to the proposer history length.
const PROPOSER_ELECTION_CACHING_WINDOW_ADDITION: usize = 3;
/// Number of rounds we expect storage to be ahead of the proposer round,
/// used for fetching data from DB.
const PROPOSER_ROUND_BEHIND_STORAGE_BUFFER: usize = 10;

#[allow(clippy::large_enum_variant)]
pub enum LivenessStorageData {
    FullRecoveryData(RecoveryData),
    PartialRecoveryData(LedgerRecoveryData),
}

// Manager the components that shared across epoch and spawn per-epoch RoundManager with
// epoch-specific input.
pub struct EpochManager<P: OnChainConfigProvider> {
    author: Author,
    config: ConsensusConfig,
    #[allow(unused)]
    execution_config: ExecutionConfig,
    randomness_override_seq_num: u64,
    time_service: Arc<dyn TimeService>,
    self_sender: gaptos::aptos_channels::UnboundedSender<Event<ConsensusMsg>>,
    network_sender: ConsensusNetworkClient<NetworkClient<ConsensusMsg>>,
    timeout_sender: gaptos::aptos_channels::Sender<Round>,
    quorum_store_enabled: bool,
    quorum_store_to_mempool_sender: Sender<QuorumStoreRequest>,
    execution_client: Arc<dyn TExecutionClient>,
    storage: Arc<dyn PersistentLivenessStorage>,
    safety_rules_manager: SafetyRulesManager,
    vtxn_pool: VTxnPoolState,
    reconfig_events: ReconfigNotificationListener<P>,
    // channels to rand manager
    rand_manager_msg_tx: Option<aptos_channel::Sender<AccountAddress, IncomingRandGenRequest>>,
    // channels to round manager
    round_manager_tx: Option<
        aptos_channel::Sender<(Author, Discriminant<VerifiedEvent>), (Author, VerifiedEvent)>,
    >,
    buffered_proposal_tx: Option<aptos_channel::Sender<Author, VerifiedEvent>>,
    round_manager_close_tx: Option<oneshot::Sender<oneshot::Sender<()>>>,
    epoch_state: Option<Arc<EpochState>>,
    block_retrieval_tx:
        Option<aptos_channel::Sender<AccountAddress, IncomingBlockRetrievalRequest>>,
    forward_epoch_sync_tx:
        Option<aptos_channel::Sender<AccountAddress, IncomingForwardEpochSyncRequest>>,
    /// Outlives the per-epoch block stores so served indexes survive the node's own epoch changes.
    forward_epoch_sync_service: Arc<ForwardEpochSyncService>,
    sync_info_request_tx: Option<aptos_channel::Sender<AccountAddress, IncomingSyncInfoRequest>>,
    quorum_store_msg_tx: Option<aptos_channel::Sender<AccountAddress, VerifiedEvent>>,
    quorum_store_coordinator_tx: Option<Sender<CoordinatorCommand>>,
    quorum_store_storage: Arc<dyn QuorumStoreStorage>,
    batch_retrieval_tx:
        Option<aptos_channel::Sender<AccountAddress, IncomingBatchRetrievalRequest>>,
    bounded_executor: BoundedExecutor,
    // recovery_mode is set to true when the recovery manager is spawned
    recovery_mode: bool,
    node_type: NodeType,
    is_current_epoch_validator: bool,
    aptos_time_service: gaptos::aptos_time_service::TimeService,
    dag_rpc_tx: Option<aptos_channel::Sender<AccountAddress, IncomingDAGRequest>>,
    dag_shutdown_tx: Option<oneshot::Sender<oneshot::Sender<()>>>,
    dag_config: DagConsensusConfig,
    payload_manager: Arc<dyn TPayloadManager>,
    rand_storage: Arc<dyn RandStorage<AugmentedData>>,
    proof_cache: ProofCache,
    consensus_publisher: Option<Arc<ConsensusPublisher>>,
    pending_blocks: Arc<Mutex<PendingBlocks>>,
    key_storage: PersistentSafetyStorage,
    // For fast block sync from VFN
    sync_info_tx: mpsc::Sender<Option<(Author, Box<SyncInfo>)>>,
    sync_info_rx: mpsc::Receiver<Option<(Author, Box<SyncInfo>)>>,
    inflight_request_sync_info: bool,
    last_sync_info_peer: Option<Author>,
    sync_info_failures: u32,
    next_sync_info_request: tokio::time::Instant,
}

/// For non-validator consensus paths (sync-path BlockRetrieval / SyncInfoRequest /
/// BatchRetrieval), map the node's static identity to the `NetworkId` it uses to
/// reach upstream peers. VFN talks to its validator via `Vfn`; PFN talks to
/// VFN/IVFN via `Public`. A mis-configured node that is classified as `Validator`
/// but has fallen out of the active validator set falls back to `Vfn` — this
/// preserves the pre-PFN behavior.
fn fullnode_side_network_id(node_type: NodeType) -> NetworkId {
    match node_type {
        NodeType::Validator | NodeType::ValidatorFullnode => NetworkId::Vfn,
        NodeType::PublicFullnode => NetworkId::Public,
    }
}

fn sync_info_network_id(node_type: NodeType, is_validator: bool) -> NetworkId {
    if is_validator { NetworkId::Validator } else { fullnode_side_network_id(node_type) }
}

fn next_sync_info_peer(peers: &mut Vec<Author>, previous: Option<Author>) -> Option<Author> {
    peers.sort_unstable();
    peers.dedup();
    previous
        .and_then(|previous| peers.iter().find(|peer| **peer > previous).copied())
        .or_else(|| peers.first().copied())
}

fn sync_info_retry_delay(is_validator: bool, failures: u32) -> Duration {
    if failures == 0 {
        Duration::from_millis(if is_validator { 2_000 } else { 200 })
    } else {
        Duration::from_millis(200u64.saturating_mul(1u64 << failures.min(6)).min(10_000))
    }
}

impl<P: OnChainConfigProvider> EpochManager<P> {
    #[allow(clippy::too_many_arguments, clippy::unwrap_used)]
    pub(crate) fn new(
        node_config: &NodeConfig,
        time_service: Arc<dyn TimeService>,
        self_sender: gaptos::aptos_channels::UnboundedSender<Event<ConsensusMsg>>,
        network_sender: ConsensusNetworkClient<NetworkClient<ConsensusMsg>>,
        timeout_sender: gaptos::aptos_channels::Sender<Round>,
        quorum_store_to_mempool_sender: Sender<QuorumStoreRequest>,
        execution_client: Arc<dyn TExecutionClient>,
        storage: Arc<dyn PersistentLivenessStorage>,
        quorum_store_storage: Arc<dyn QuorumStoreStorage>,
        reconfig_events: ReconfigNotificationListener<P>,
        bounded_executor: BoundedExecutor,
        aptos_time_service: gaptos::aptos_time_service::TimeService,
        vtxn_pool: VTxnPoolState,
        rand_storage: Arc<dyn RandStorage<AugmentedData>>,
        consensus_publisher: Option<Arc<ConsensusPublisher>>,
    ) -> Self {
        let node_type = NodeType::extract_from_config(node_config);
        // Read author from identity_blob_path in safety_rules config
        let author = node_config
            .consensus
            .safety_rules
            .initial_safety_rules_config
            .identity_blob()
            .expect("identity_blob must be configured in safety_rules.initial_safety_rules_config")
            .account_address
            .expect("account_address must be set in identity blob");
        if node_type.is_validator() {
            assert_eq!(
                node_config
                    .validator_network
                    .as_ref()
                    .expect("validator network must be set")
                    .peer_id(),
                author,
                "validator network peer id must match author"
            );
        }
        for network in node_config.full_node_networks.iter() {
            assert_eq!(network.peer_id(), author, "full node network peer id must match author");
        }
        let config = node_config.consensus.clone();
        let execution_config = node_config.execution.clone();
        let dag_config = node_config.dag_consensus.clone();
        let sr_config = &node_config.consensus.safety_rules;
        let safety_rules_manager = SafetyRulesManager::new(sr_config);
        let key_storage = safety_rules_manager::storage(sr_config);
        let (sync_info_tx, sync_info_rx) = mpsc::channel(1);
        Self {
            author,
            config,
            execution_config,
            randomness_override_seq_num: node_config.randomness_override_seq_num,
            time_service,
            self_sender,
            network_sender,
            timeout_sender,
            // This default value is updated at epoch start
            quorum_store_enabled: true,
            quorum_store_to_mempool_sender,
            execution_client,
            storage,
            safety_rules_manager,
            vtxn_pool,
            reconfig_events,
            rand_manager_msg_tx: None,
            round_manager_tx: None,
            round_manager_close_tx: None,
            buffered_proposal_tx: None,
            epoch_state: None,
            block_retrieval_tx: None,
            forward_epoch_sync_tx: None,
            forward_epoch_sync_service: Arc::new(ForwardEpochSyncService::from_env()),
            sync_info_request_tx: None,
            quorum_store_msg_tx: None,
            quorum_store_coordinator_tx: None,
            quorum_store_storage,
            batch_retrieval_tx: None,
            bounded_executor,
            recovery_mode: false,
            node_type,
            is_current_epoch_validator: false,
            dag_rpc_tx: None,
            dag_shutdown_tx: None,
            aptos_time_service,
            dag_config,
            payload_manager: Arc::new(DirectMempoolPayloadManager::new()),
            rand_storage,
            proof_cache: Cache::builder()
                .max_capacity(node_config.consensus.proof_cache_capacity)
                .initial_capacity(1_000)
                .time_to_live(Duration::from_secs(20))
                .build(),
            consensus_publisher,
            pending_blocks: Arc::new(Mutex::new(PendingBlocks::new())),
            key_storage,
            sync_info_tx,
            sync_info_rx,
            inflight_request_sync_info: false,
            last_sync_info_peer: None,
            sync_info_failures: 0,
            next_sync_info_request: tokio::time::Instant::now(),
        }
    }

    fn epoch_state(&self) -> &EpochState {
        self.epoch_state.as_ref().expect("EpochManager not started yet")
    }

    fn epoch(&self) -> u64 {
        self.epoch_state().epoch
    }

    fn create_round_state(
        &self,
        time_service: Arc<dyn TimeService>,
        timeout_sender: gaptos::aptos_channels::Sender<Round>,
        delayed_qc_tx: UnboundedSender<DelayedQcMsg>,
        qc_aggregator_type: QcAggregatorType,
    ) -> RoundState {
        let time_interval = Box::new(ExponentialTimeInterval::new(
            Duration::from_millis(self.config.round_initial_timeout_ms),
            self.config.round_timeout_backoff_exponent_base,
            self.config.round_timeout_backoff_max_exponent,
        ));
        RoundState::new(
            time_interval,
            time_service,
            timeout_sender,
            delayed_qc_tx,
            qc_aggregator_type,
            self.is_current_epoch_validator,
        )
    }

    /// Create a proposer election handler based on proposers
    fn create_proposer_election(
        &self,
        epoch_state: &EpochState,
        onchain_config: &OnChainConsensusConfig,
    ) -> Arc<dyn ProposerElection + Send + Sync> {
        let proposers =
            epoch_state.verifier.get_ordered_account_addresses_iter().collect::<Vec<_>>();
        match &onchain_config.proposer_election_type() {
            ProposerElectionType::RotatingProposer(contiguous_rounds) => {
                Arc::new(RotatingProposer::new(proposers, *contiguous_rounds))
            }
            // We don't really have a fixed proposer!
            ProposerElectionType::FixedProposer(contiguous_rounds) => {
                let proposer = choose_leader(proposers);
                Arc::new(RotatingProposer::new(vec![proposer], *contiguous_rounds))
            }
            ProposerElectionType::LeaderReputation(leader_reputation_type) => {
                let (
                    heuristic,
                    window_size,
                    weight_by_voting_power,
                    use_history_from_previous_epoch_max_count,
                ) = match &leader_reputation_type {
                    LeaderReputationType::ProposerAndVoter(proposer_and_voter_config) |
                    LeaderReputationType::ProposerAndVoterV2(proposer_and_voter_config) => {
                        let proposer_window_size = proposers.len() *
                            proposer_and_voter_config.proposer_window_num_validators_multiplier;
                        let voter_window_size = proposers.len() *
                            proposer_and_voter_config.voter_window_num_validators_multiplier;
                        let heuristic: Box<dyn ReputationHeuristic> =
                            Box::new(ProposerAndVoterHeuristic::new(
                                self.author,
                                proposer_and_voter_config.active_weight,
                                proposer_and_voter_config.inactive_weight,
                                proposer_and_voter_config.failed_weight,
                                proposer_and_voter_config.failure_threshold_percent,
                                voter_window_size,
                                proposer_window_size,
                                leader_reputation_type.use_reputation_window_from_stale_end(),
                            ));
                        (
                            heuristic,
                            std::cmp::max(proposer_window_size, voter_window_size),
                            proposer_and_voter_config.weight_by_voting_power,
                            proposer_and_voter_config.use_history_from_previous_epoch_max_count,
                        )
                    }
                };

                let seek_len = onchain_config.leader_reputation_exclude_round() as usize +
                    onchain_config.max_failed_authors_to_store() +
                    PROPOSER_ROUND_BEHIND_STORAGE_BUFFER;

                let backend =
                    Arc::new(AptosDBBackend::new(window_size, seek_len, self.storage.aptos_db()));
                let voting_powers: Vec<_> = if weight_by_voting_power {
                    proposers
                        .iter()
                        .map(|p| {
                            epoch_state
                                .verifier
                                .get_voting_power(p)
                                .expect("INVARIANT VIOLATION: proposer not in verifier set")
                        })
                        .collect()
                } else {
                    vec![1; proposers.len()]
                };

                let epoch_to_proposers = self.extract_epoch_proposers(
                    epoch_state,
                    use_history_from_previous_epoch_max_count,
                    proposers,
                    (window_size + seek_len) as u64,
                );

                info!(
                    "Starting epoch {}: proposers across epochs for leader election: {:?}",
                    epoch_state.epoch,
                    epoch_to_proposers
                        .iter()
                        .map(|(epoch, proposers)| (epoch, proposers.len()))
                        .sorted()
                        .collect::<Vec<_>>()
                );

                let proposer_election = Box::new(
                    LeaderReputation::new(
                        epoch_state.epoch,
                        epoch_to_proposers,
                        voting_powers,
                        backend,
                        heuristic,
                        onchain_config.leader_reputation_exclude_round(),
                        leader_reputation_type.use_root_hash_for_seed(),
                        self.config.window_for_chain_health,
                    )
                    .with_reputation_anchor_backend(Arc::new(
                        ConsensusDBReputationAnchorBackend::new(self.storage.consensus_db()),
                    )),
                );
                // CachedProposerElection uses LeaderReputation's anchor-aware cache key, so cached
                // rounds are invalidated when the committed reputation anchor advances.
                Arc::new(CachedProposerElection::new(
                    epoch_state.epoch,
                    proposer_election,
                    onchain_config.max_failed_authors_to_store() +
                        PROPOSER_ELECTION_CACHING_WINDOW_ADDITION,
                ))
            }
            ProposerElectionType::RoundProposer(round_proposers) => {
                // Hardcoded to the first proposer
                let default_proposer =
                    proposers.first().expect("INVARIANT VIOLATION: proposers is empty");
                // TODO(gravity_alex): optimize this
                let proposers = round_proposers
                    .iter()
                    .map(|(round, author)| {
                        (*round, AccountAddress::from_bytes(author.bytes()).unwrap())
                    })
                    .collect();
                Arc::new(RoundProposer::new(proposers, *default_proposer))
            }
        }
    }

    fn extract_epoch_proposers(
        &self,
        epoch_state: &EpochState,
        _use_history_from_previous_epoch_max_count: u32,
        proposers: Vec<AccountAddress>,
        _needed_rounds: u64,
    ) -> HashMap<u64, Vec<AccountAddress>> {
        // In Gravity chain, fetching epoch ending ledger infos for past epochs
        // may hang or remain unimplemented in the storage wrapper.
        // We directly return the current epoch's proposers.
        HashMap::from([(epoch_state.epoch, proposers)])
    }

    fn process_epoch_retrieval(
        &mut self,
        request: EpochRetrievalRequest,
        peer_id: AccountAddress,
    ) -> anyhow::Result<()> {
        debug!(
            LogSchema::new(LogEvent::ReceiveEpochRetrieval)
                .remote_peer(peer_id)
                .epoch(self.epoch()),
            "[EpochManager] receive {}", request,
        );
        let proof = self
            .storage
            .aptos_db()
            .get_epoch_ending_ledger_infos(request.start_epoch, request.end_epoch)
            .map_err(DbError::from)
            .context("[EpochManager] Failed to get epoch proof")?;
        let msg = ConsensusMsg::EpochChangeProof(Box::new(proof));
        if let Err(err) = self.network_sender.send_to(peer_id, msg) {
            warn!(
                "[EpochManager] Failed to send epoch proof to {}, with error: {:?}",
                peer_id, err,
            );
        }
        Ok(())
    }

    fn process_different_epoch(
        &mut self,
        different_epoch: u64,
        peer_id: AccountAddress,
    ) -> anyhow::Result<()> {
        debug!(
            LogSchema::new(LogEvent::ReceiveMessageFromDifferentEpoch)
                .remote_peer(peer_id)
                .epoch(self.epoch()),
            remote_epoch = different_epoch,
        );
        match different_epoch.cmp(&self.epoch()) {
            Ordering::Less => {
                if self.epoch_state().verifier.get_voting_power(&self.author).is_some() {
                    // Ignore message from lower epoch if we're part of the validator set, the node
                    // would eventually see messages from higher epoch and
                    // request a proof
                    sample!(
                        SampleRate::Duration(Duration::from_secs(1)),
                        debug!("Discard message from lower epoch {} from {}", different_epoch, peer_id);
                    );
                    Ok(())
                } else {
                    // reply back the epoch change proof if we're not part of the validator set
                    // since we won't broadcast timeout in this epoch
                    monitor!(
                        "process_epoch_retrieval",
                        self.process_epoch_retrieval(
                            EpochRetrievalRequest {
                                start_epoch: different_epoch,
                                end_epoch: self.epoch(),
                            },
                            peer_id
                        )
                    )
                }
            }
            // We request proof to join higher epoch
            Ordering::Greater => {
                let epoch = self.epoch();
                let Some(sender) = self.round_manager_tx.as_ref() else {
                    warn!("Received epoch change request from {} but Round Manager is not initialized", peer_id);
                    return Ok(());
                };

                let event = VerifiedEvent::EpochChange(epoch);
                if let Err(e) = sender.push((peer_id, discriminant(&event)), (peer_id, event)) {
                    error!("Failed to send event to round manager {:?}", e);
                }
                Ok(())
            }
            Ordering::Equal => {
                bail!("[EpochManager] Same epoch should not come to process_different_epoch");
            }
        }
    }

    async fn initiate_new_epoch(&mut self, proof: EpochChangeProof) -> anyhow::Result<()> {
        let ledger_info =
            proof.verify(self.epoch_state()).context("[EpochManager] Invalid EpochChangeProof")?;
        info!(
            LogSchema::new(LogEvent::NewEpoch).epoch(ledger_info.ledger_info().next_block_epoch()),
            "Received verified epoch change",
        );

        // shutdown existing processor first to avoid race condition with state sync.
        self.shutdown_current_processor().await;
        *self.pending_blocks.lock() = PendingBlocks::new();
        // make sure storage is on this ledger_info too, it should be no-op if it's already
        // committed panic if this doesn't succeed since the current processors are already
        // shutdown.
        self.execution_client
            .sync_to(ledger_info.clone())
            .await
            .context(format!("[EpochManager] State sync to new epoch {}", ledger_info))
            .expect("Failed to sync to new epoch");
        let reconfig_notification = monitor!("reconfig", self.await_reconfig_notification().await);
        monitor!("reconfig", self.start_new_epoch(reconfig_notification.on_chain_configs).await);
        Ok(())
    }

    fn spawn_block_retrieval_task(
        &mut self,
        epoch: u64,
        block_store: Arc<BlockStore>,
        max_blocks_allowed: u64,
    ) {
        let (request_tx, mut request_rx) = aptos_channel::new::<_, IncomingBlockRetrievalRequest>(
            QueueStyle::KLAST,
            10,
            Some(&counters::BLOCK_RETRIEVAL_TASK_MSGS),
        );
        let task = async move {
            info!(epoch = epoch, "Block retrieval task starts");
            while let Some(request) = request_rx.next().await {
                info!("receive a block retrieval req. block id is {}", request.req.block_id());
                if request.req.num_blocks() > max_blocks_allowed {
                    warn!(
                        "Ignore block retrieval with too many blocks: {}",
                        request.req.num_blocks()
                    );
                    continue;
                }
                if let Err(e) = monitor!(
                    "process_block_retrieval",
                    block_store.process_block_retrieval(request).await
                ) {
                    warn!(epoch = epoch, error = ?e, kind = error_kind(&e));
                }
            }
            info!(epoch = epoch, "Block retrieval task stops");
        };
        self.block_retrieval_tx = Some(request_tx);
        tokio::spawn(task);
    }

    fn spawn_forward_epoch_sync_task(
        &mut self,
        epoch: u64,
        block_store: Arc<BlockStore>,
        max_blocks_allowed: u64,
    ) {
        let (request_tx, mut request_rx) =
            aptos_channel::new::<_, IncomingForwardEpochSyncRequest>(QueueStyle::FIFO, 1, None);
        // Admission (one Prepare and one Fetch handler per peer, the cold-build and Fetch quotas)
        // lives in the block store's serving state, so a cache hit is never queued behind a cold
        // build and a refused request is answered by the task spawned for it.
        let task = async move {
            info!(epoch = epoch, "Forward epoch sync task starts");
            while let Some(request) = request_rx.next().await {
                let block_store = block_store.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        block_store.process_forward_epoch_sync(request, max_blocks_allowed).await
                    {
                        warn!(epoch = epoch, error = ?error, kind = error_kind(&error));
                    }
                });
            }
            info!(epoch = epoch, "Forward epoch sync task stops");
        };
        self.forward_epoch_sync_tx = Some(request_tx);
        tokio::spawn(task);
    }

    fn respond_forward_epoch_sync_error(
        request: IncomingForwardEpochSyncRequest,
        error: ForwardEpochSyncError,
    ) {
        let response = ConsensusMsg::ForwardEpochSyncResponse(Box::new(
            ForwardEpochSyncResponse::V1(ForwardEpochSyncResponseV1::Error(error)),
        ));
        match request.protocol.to_bytes(&response) {
            Ok(bytes) => {
                let _ = request.response_sender.send(Ok(bytes.into()));
            }
            Err(encode_error) => {
                warn!(error = ?encode_error, "Failed to encode forward epoch sync error");
            }
        }
    }

    fn spawn_sync_info_retrieval_task(&mut self, epoch: u64, block_store: Arc<BlockStore>) {
        let (request_tx, mut request_rx) =
            aptos_channel::new::<_, IncomingSyncInfoRequest>(QueueStyle::KLAST, 10, None);
        let task = async move {
            info!(epoch = epoch, "Sync info retrieval task starts");
            while let Some(request) = request_rx.next().await {
                let response = Box::new(block_store.sync_info());
                let response_bytes =
                    request.protocol.to_bytes(&ConsensusMsg::SyncInfo(response)).unwrap();
                request
                    .response_sender
                    .send(Ok(response_bytes.into()))
                    .map_err(|_| anyhow::anyhow!("Failed to send sync info response"));
            }
            info!(epoch = epoch, "Sync info retrieval task stops");
        };
        self.sync_info_request_tx = Some(request_tx);
        tokio::spawn(task);
    }

    async fn shutdown_current_processor(&mut self) {
        if let Some(close_tx) = self.round_manager_close_tx.take() {
            // Release the previous RoundManager, especially the SafetyRule client
            let (ack_tx, ack_rx) = oneshot::channel();
            close_tx.send(ack_tx).expect("[EpochManager] Fail to drop round manager");
            ack_rx.await.expect("[EpochManager] Fail to drop round manager");
        }
        self.round_manager_tx = None;

        if let Some(close_tx) = self.dag_shutdown_tx.take() {
            // Release the previous RoundManager, especially the SafetyRule client
            let (ack_tx, ack_rx) = oneshot::channel();
            close_tx.send(ack_tx).expect("[EpochManager] Fail to drop DAG bootstrapper");
            ack_rx.await.expect("[EpochManager] Fail to drop DAG bootstrapper");
        }
        self.dag_shutdown_tx = None;

        // Shutdown the previous rand manager
        self.rand_manager_msg_tx = None;

        // Shutdown the previous buffer manager, to release the SafetyRule client
        self.execution_client.end_epoch().await;

        // Shutdown the block retrieval task by dropping the sender
        self.block_retrieval_tx = None;
        self.forward_epoch_sync_tx = None;
        self.batch_retrieval_tx = None;

        if let Some(mut quorum_store_coordinator_tx) = self.quorum_store_coordinator_tx.take() {
            let (ack_tx, ack_rx) = oneshot::channel();
            quorum_store_coordinator_tx
                .send(CoordinatorCommand::Shutdown(ack_tx))
                .await
                .expect("Could not send shutdown indicator to QuorumStore");
            ack_rx.await.expect("Failed to stop QuorumStore");
        }
    }

    async fn start_recovery_manager(
        &mut self,
        ledger_data: LedgerRecoveryData,
        onchain_consensus_config: OnChainConsensusConfig,
        epoch_state: Arc<EpochState>,
        network_sender: Arc<NetworkSender>,
    ) {
        let (recovery_manager_tx, recovery_manager_rx) =
            aptos_channel::new(QueueStyle::KLAST, 10, Some(&counters::ROUND_MANAGER_CHANNEL_MSGS));
        self.round_manager_tx = Some(recovery_manager_tx);
        let (close_tx, close_rx) = oneshot::channel();
        self.round_manager_close_tx = Some(close_tx);
        let recovery_manager = RecoveryManager::new(
            epoch_state,
            network_sender,
            self.storage.clone(),
            self.execution_client.clone(),
            ledger_data.committed_round(),
            self.config
                .max_blocks_per_sending_request(onchain_consensus_config.quorum_store_enabled()),
            self.payload_manager.clone(),
            onchain_consensus_config.order_vote_enabled(),
            self.pending_blocks.clone(),
        );
        tokio::spawn(recovery_manager.start(recovery_manager_rx, close_rx));
    }

    async fn init_payload_provider(
        &mut self,
        epoch_state: &EpochState,
        network_sender: NetworkSender,
        consensus_config: &OnChainConsensusConfig,
        consensus_key: Arc<PrivateKey>,
    ) -> (Arc<dyn TPayloadManager>, QuorumStoreClient, QuorumStoreBuilder) {
        // Start QuorumStore
        let (consensus_to_quorum_store_tx, consensus_to_quorum_store_rx) =
            mpsc::channel(self.config.intra_consensus_channel_buffer_size);

        let quorum_store_config = if consensus_config.is_dag_enabled() {
            self.dag_config.quorum_store.clone()
        } else {
            self.config.quorum_store.clone()
        };

        let mut quorum_store_builder = if self.quorum_store_enabled {
            info!("Building QuorumStore");
            QuorumStoreBuilder::QuorumStore(InnerBuilder::new(
                self.epoch(),
                PeerNetworkId::new(
                    if self.is_current_epoch_validator {
                        NetworkId::Validator
                    } else {
                        fullnode_side_network_id(self.node_type)
                    },
                    self.author,
                ),
                epoch_state.verifier.len() as u64,
                quorum_store_config,
                consensus_to_quorum_store_rx,
                self.quorum_store_to_mempool_sender.clone(),
                self.config.mempool_txn_pull_timeout_ms,
                self.storage.aptos_db().clone(),
                network_sender,
                epoch_state.verifier.clone(),
                self.proof_cache.clone(),
                self.config.safety_rules.backend.clone(),
                self.quorum_store_storage.clone(),
                !consensus_config.is_dag_enabled(),
                consensus_key,
            ))
        } else {
            info!("Building DirectMempool");
            QuorumStoreBuilder::DirectMempool(DirectMempoolInnerBuilder::new(
                consensus_to_quorum_store_rx,
                self.quorum_store_to_mempool_sender.clone(),
                self.config.mempool_txn_pull_timeout_ms,
            ))
        };

        let (payload_manager, quorum_store_msg_tx) =
            quorum_store_builder.init_payload_manager(self.consensus_publisher.clone());
        self.quorum_store_msg_tx = quorum_store_msg_tx;
        self.payload_manager = payload_manager.clone();

        let payload_client = QuorumStoreClient::new(
            consensus_to_quorum_store_tx,
            self.config.quorum_store_pull_timeout_ms,
            self.config.wait_for_full_blocks_above_recent_fill_threshold,
            self.config.wait_for_full_blocks_above_pending_blocks,
        );
        (payload_manager, payload_client, quorum_store_builder)
    }

    fn set_epoch_start_metrics(&self, epoch_state: &EpochState) {
        counters::EPOCH.set(epoch_state.epoch as i64);
        counters::CURRENT_EPOCH_VALIDATORS.set(epoch_state.verifier.len() as i64);

        counters::TOTAL_VOTING_POWER.set(epoch_state.verifier.total_voting_power() as f64);
        counters::VALIDATOR_VOTING_POWER
            .set(epoch_state.verifier.get_voting_power(&self.author).unwrap_or(0) as f64);
        epoch_state.verifier.get_ordered_account_addresses_iter().for_each(|peer_id| {
            counters::ALL_VALIDATORS_VOTING_POWER
                .with_label_values(&[&peer_id.to_string()])
                .set(epoch_state.verifier.get_voting_power(&peer_id).unwrap_or(0) as i64)
        });
    }

    async fn start_round_manager(
        &mut self,
        consensus_key: Arc<PrivateKey>,
        recovery_data: RecoveryData,
        epoch_state: Arc<EpochState>,
        onchain_consensus_config: OnChainConsensusConfig,
        onchain_execution_config: OnChainExecutionConfig,
        onchain_randomness_config: OnChainRandomnessConfig,
        onchain_jwk_consensus_config: OnChainJWKConsensusConfig,
        network_sender: Arc<NetworkSender>,
        payload_client: Arc<dyn PayloadClient>,
        payload_manager: Arc<dyn TPayloadManager>,
        rand_config: Option<RandConfig>,
        fast_rand_config: Option<RandConfig>,
        require_block_randomness: bool,
        rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
    ) {
        let epoch = epoch_state.epoch;
        info!(
            epoch = epoch_state.epoch,
            validators = epoch_state.verifier.to_string(),
            root_block = %recovery_data.root_block(),
            "Starting new epoch",
        );

        info!(epoch = epoch, "Update SafetyRules");

        let mut safety_rules =
            MetricsSafetyRules::new(self.safety_rules_manager.client(), self.storage.clone());
        if let Err(error) = safety_rules.perform_initialize() {
            error!(epoch = epoch, error = error, "Unable to initialize safety rules.",);
        }
        let (delayed_qc_tx, delayed_qc_rx) = unbounded();

        info!(epoch = epoch, "Create RoundState");
        let round_state = self.create_round_state(
            self.time_service.clone(),
            self.timeout_sender.clone(),
            delayed_qc_tx,
            self.config.qc_aggregator_type.clone(),
        );

        let chain_health_backoff_config =
            ChainHealthBackoffConfig::new(self.config.chain_health_backoff.clone());
        let pipeline_backpressure_config = PipelineBackpressureConfig::new(
            self.config.pipeline_backpressure.clone(),
            self.config.execution_backpressure.clone(),
        );

        let safety_rules_container = Arc::new(Mutex::new(safety_rules));

        self.execution_client
            .start_epoch(
                consensus_key.clone(),
                epoch_state.clone(),
                safety_rules_container.clone(),
                payload_manager.clone(),
                &onchain_consensus_config,
                &onchain_execution_config,
                &onchain_randomness_config,
                rand_config,
                fast_rand_config.clone(),
                rand_msg_rx,
                recovery_data.root_block().round(),
                Some(self.storage.consensus_db().clone()),
            )
            .await;
        let consensus_sk = consensus_key;

        let maybe_pipeline_builder = if self.config.enable_pipeline {
            info!(epoch = epoch, "Create PipelineBuilder");
            let signer = Arc::new(ValidatorSigner::new(self.author, consensus_sk.clone()));
            Some(self.execution_client.pipeline_builder(signer))
        } else {
            None
        };

        info!(epoch = epoch, "Create BlockStore");
        // Read the last vote, before "moving" `recovery_data`
        let last_vote = recovery_data.last_vote();

        let block_store = Arc::new(
            BlockStore::async_new(
                Arc::clone(&self.storage),
                recovery_data,
                self.execution_client.clone(),
                self.config.max_pruned_blocks_in_mem,
                Arc::clone(&self.time_service),
                self.config.vote_back_pressure_limit,
                payload_manager,
                onchain_consensus_config.order_vote_enabled(),
                self.is_current_epoch_validator,
                self.pending_blocks.clone(),
                onchain_randomness_config.randomness_enabled(),
                require_block_randomness,
                epoch_state.clone(),
                self.forward_epoch_sync_service.clone(),
            )
            .await,
        );

        let (round_manager_tx, round_manager_rx) =
            aptos_channel::new(QueueStyle::KLAST, 10, Some(&counters::ROUND_MANAGER_CHANNEL_MSGS));

        self.round_manager_tx = Some(round_manager_tx.clone());
        let max_blocks_allowed = self
            .config
            .max_blocks_per_receiving_request(onchain_consensus_config.quorum_store_enabled());

        let validator_components = if self.is_current_epoch_validator {
            info!(epoch = epoch, "Create ProposerElection");
            let proposer_election =
                self.create_proposer_election(&epoch_state, &onchain_consensus_config);
            info!(epoch = epoch, "Create ProposalGenerator");
            // txn manager is required both by proposal generator (to pull the proposers)
            // and by event processor (to update their status).
            let proposal_generator = ProposalGenerator::new(
                self.author,
                block_store.clone(),
                payload_client,
                self.time_service.clone(),
                Duration::from_millis(self.config.quorum_store_poll_time_ms),
                self.config.max_sending_block_txns,
                self.config.max_sending_block_txns_after_filtering,
                self.config.max_sending_block_bytes,
                self.config.max_sending_inline_txns,
                self.config.max_sending_inline_bytes,
                onchain_consensus_config.max_failed_authors_to_store(),
                self.config.min_max_txns_in_block_after_filtering_from_backpressure,
                pipeline_backpressure_config,
                chain_health_backoff_config,
                self.quorum_store_enabled,
                onchain_consensus_config.effective_validator_txn_config(),
                self.config.quorum_store.allow_batches_without_pos_in_proposal,
            );
            Some(round_manager::ValidatorComponents::new(
                Arc::new(UnequivocalProposerElection::new(proposer_election)),
                Arc::new(proposal_generator),
                safety_rules_container,
            ))
        } else {
            None
        };

        let (buffered_proposal_tx, buffered_proposal_rx) =
            aptos_channel::new(QueueStyle::KLAST, 10, Some(&counters::ROUND_MANAGER_CHANNEL_MSGS));
        self.buffered_proposal_tx = Some(buffered_proposal_tx.clone());
        let mut round_manager = RoundManager::new(
            epoch_state.clone(),
            block_store.clone(),
            round_state,
            network_sender,
            self.storage.clone(),
            onchain_consensus_config,
            buffered_proposal_tx,
            self.config.clone(),
            onchain_randomness_config,
            onchain_jwk_consensus_config,
            fast_rand_config,
            validator_components,
            fullnode_side_network_id(self.node_type),
        );

        round_manager.init(last_vote).await;

        let (close_tx, close_rx) = oneshot::channel();
        self.round_manager_close_tx = Some(close_tx);
        tokio::spawn(round_manager.start(
            round_manager_rx,
            buffered_proposal_rx,
            delayed_qc_rx,
            close_rx,
        ));

        self.spawn_block_retrieval_task(epoch, block_store.clone(), max_blocks_allowed);
        if crate::forward_epoch_sync_enabled() {
            self.spawn_forward_epoch_sync_task(epoch, block_store.clone(), max_blocks_allowed);
        } else {
            info!(epoch = epoch, "Forward epoch sync service is not enabled");
        }
        self.spawn_sync_info_retrieval_task(epoch, block_store);
    }

    fn start_quorum_store(&mut self, quorum_store_builder: QuorumStoreBuilder) {
        if let Some((quorum_store_coordinator_tx, batch_retrieval_rx)) =
            quorum_store_builder.start()
        {
            self.quorum_store_coordinator_tx = Some(quorum_store_coordinator_tx);
            self.batch_retrieval_tx = Some(batch_retrieval_rx);
        }
    }

    fn start_quorum_store_consumer_only(&mut self, quorum_store_builder: QuorumStoreBuilder) {
        if let Some(batch_retrieval_rx) = quorum_store_builder.start_consumer_only() {
            self.batch_retrieval_tx = Some(batch_retrieval_rx);
        }
    }

    fn create_network_sender(&mut self, epoch_state: &EpochState) -> NetworkSender {
        NetworkSender::new(
            self.author,
            self.network_sender.clone(),
            self.self_sender.clone(),
            epoch_state.verifier.clone(),
        )
    }

    fn try_get_rand_config_for_new_epoch(
        &self,
        consensus_key: Arc<PrivateKey>,
        new_epoch_state: &EpochState,
        onchain_randomness_config: &OnChainRandomnessConfig,
        maybe_dkg_state: anyhow::Result<DKGState>,
        consensus_config: &OnChainConsensusConfig,
    ) -> Result<(RandConfig, Option<RandConfig>), NoRandomnessReason> {
        if !consensus_config.is_vtxn_enabled() {
            return Err(NoRandomnessReason::VTxnDisabled);
        }
        if !onchain_randomness_config.randomness_enabled() {
            return Err(NoRandomnessReason::FeatureDisabled);
        }
        let new_epoch = new_epoch_state.epoch;

        let dkg_state = maybe_dkg_state.map_err(NoRandomnessReason::DKGStateResourceMissing)?;
        let dkg_session = dkg_state
            .last_completed
            .ok_or_else(|| NoRandomnessReason::DKGCompletedSessionResourceMissing)?;
        if dkg_session.metadata.dealer_epoch + 1 != new_epoch_state.epoch {
            return Err(NoRandomnessReason::CompletedSessionTooOld);
        }
        let dkg_pub_params = DefaultDKG::new_public_params(&dkg_session.metadata, dkg_session.start_time_us);
        let my_index = new_epoch_state
            .verifier
            .address_to_validator_index()
            .get(&self.author)
            .copied()
            .ok_or_else(|| NoRandomnessReason::NotInValidatorSet)?;

        let dkg_decrypt_key = maybe_dk_from_bls_sk(consensus_key.as_ref())
            .map_err(NoRandomnessReason::ErrConvertingConsensusKeyToDecryptionKey)?;
        let transcript = bcs::from_bytes::<<DefaultDKG as DKGTrait>::Transcript>(
            dkg_session.transcript.as_slice(),
        )
        .map_err(NoRandomnessReason::TranscriptDeserializationError)?;

        let vuf_pp = WvufPP::from(&dkg_pub_params.pvss_config.pp);

        // No need to verify the transcript.

        // keys for randomness generation
        let (sk, pk) = DefaultDKG::decrypt_secret_share_from_transcript(
            &dkg_pub_params,
            &transcript,
            my_index as u64,
            &dkg_decrypt_key,
        )
        .map_err(NoRandomnessReason::SecretShareDecryptionFailed)?;

        let fast_randomness_is_enabled = onchain_randomness_config.fast_randomness_enabled() &&
            sk.fast.is_some() &&
            pk.fast.is_some() &&
            transcript.fast.is_some() &&
            dkg_pub_params.pvss_config.fast_wconfig.is_some();

        let pk_shares = (0..new_epoch_state.verifier.len())
            .map(|id| {
                transcript
                    .main
                    .get_public_key_share(&dkg_pub_params.pvss_config.wconfig, &Player { id })
            })
            .collect::<Vec<_>>();

        // Recover existing augmented key pair or generate a new one
        let (augmented_key_pair, fast_augmented_key_pair) = if let Some((_, key_pair)) = self
            .rand_storage
            .get_key_pair_bytes()
            .map_err(NoRandomnessReason::RandDbNotAvailable)?
            .filter(|(epoch, _)| *epoch == new_epoch)
        {
            info!(epoch = new_epoch, "Recovering existing augmented key");
            bcs::from_bytes(&key_pair).map_err(NoRandomnessReason::KeyPairDeserializationError)?
        } else {
            info!(epoch = new_epoch_state.epoch, "Generating a new augmented key");
            let mut rng =
                StdRng::from_rng(thread_rng()).map_err(NoRandomnessReason::RngCreationError)?;
            let augmented_key_pair = WVUF::augment_key_pair(&vuf_pp, sk.main, pk.main, &mut rng);
            let fast_augmented_key_pair = if fast_randomness_is_enabled {
                if let (Some(sk), Some(pk)) = (sk.fast, pk.fast) {
                    Some(WVUF::augment_key_pair(&vuf_pp, sk, pk, &mut rng))
                } else {
                    None
                }
            } else {
                None
            };
            self.rand_storage
                .save_key_pair_bytes(
                    new_epoch,
                    bcs::to_bytes(&(augmented_key_pair.clone(), fast_augmented_key_pair.clone()))
                        .map_err(NoRandomnessReason::KeyPairSerializationError)?,
                )
                .map_err(NoRandomnessReason::KeyPairPersistError)?;
            (augmented_key_pair, fast_augmented_key_pair)
        };

        let (ask, apk) = augmented_key_pair;

        let keys = RandKeys::new(ask, apk, pk_shares, new_epoch_state.verifier.len());

        let rand_config = RandConfig::new(
            self.author,
            new_epoch,
            new_epoch_state.verifier.clone(),
            vuf_pp.clone(),
            keys,
            dkg_pub_params.pvss_config.wconfig.clone(),
        );

        //let fast_rand_config = if let (Some((ask, apk)), Some(trx), Some(wconfig)) = (
        //    fast_augmented_key_pair,
        //    transcript.fast.as_ref(),
        //    dkg_pub_params.pvss_config.fast_wconfig.as_ref(),
        //) {
        //    let pk_shares = (0..new_epoch_state.verifier.len())
        //        .map(|id| trx.get_public_key_share(wconfig, &Player { id }))
        //        .collect::<Vec<_>>();

        //    let fast_keys = RandKeys::new(ask, apk, pk_shares, new_epoch_state.verifier.len());
        //    let fast_wconfig = wconfig.clone();

        //    Some(RandConfig::new(
        //        self.author,
        //        new_epoch,
        //        new_epoch_state.verifier.clone(),
        //        vuf_pp,
        //        fast_keys,
        //        fast_wconfig,
        //    ))
        //} else {
        //    None
        //};

        Ok((rand_config, None))
    }

    fn should_require_block_randomness(
        consensus_config: &OnChainConsensusConfig,
        randomness_config: &OnChainRandomnessConfig,
        dkg_state: &anyhow::Result<DKGState>,
        epoch: u64,
    ) -> bool {
        if !consensus_config.is_vtxn_enabled() || !randomness_config.randomness_enabled() {
            return false;
        }

        dkg_state
            .as_ref()
            .ok()
            .and_then(|state| state.last_completed.as_ref())
            .and_then(|session| session.metadata.dealer_epoch.checked_add(1))
            .is_some_and(|target_epoch| target_epoch == epoch)
    }

    async fn start_new_epoch(&mut self, payload: OnChainConfigPayload<P>) {
        info!("start to start new epoch for epoch: {:?}", payload.epoch());
        let validator_set: ValidatorSet =
            payload.get().expect("failed to get ValidatorSet from payload");
        info!("validator_set read from config storage is : {:?}", validator_set);

        // Update global proposer reth address map for current epoch
        proposer_reth_map::update_proposer_reth_index_map(&validator_set);
        info!("Updated proposer reth address map for epoch {}", payload.epoch());

        self.is_current_epoch_validator = false;
        if self.node_type.is_validator() {
            for validator in validator_set.active_validators.iter() {
                if validator.account_address == self.author {
                    self.is_current_epoch_validator = true;
                    info!("node is current epoch validator: {:?}", self.author);
                    break;
                }
            }
        }

        let epoch_state = Arc::new(EpochState {
            epoch: payload.epoch(),
            verifier: Arc::new((&validator_set).into()),
        });

        self.epoch_state = Some(epoch_state.clone());

        let onchain_consensus_config: anyhow::Result<OnChainConsensusConfig> = payload.get();
        // use default for following configs to debug
        let onchain_execution_config: anyhow::Result<OnChainExecutionConfig> = payload.get();
        let onchain_randomness_config_seq_num: anyhow::Result<RandomnessConfigSeqNum> =
            payload.get();
        let randomness_config_move_struct: anyhow::Result<RandomnessConfigMoveStruct> =
            payload.get();
        let onchain_jwk_consensus_config: anyhow::Result<OnChainJWKConsensusConfig> = payload.get();
        let dkg_state = payload.get::<DKGState>();

        if let Err(error) = &onchain_consensus_config {
            error!("Failed to read on-chain consensus config {}", error);
        }

        if let Err(error) = &randomness_config_move_struct {
            error!("Failed to read on-chain randomness config {}", error);
        }

        self.epoch_state = Some(epoch_state.clone());

        let consensus_config = onchain_consensus_config.unwrap_or_default();
        // Dump the decoded consensus config once per epoch reconfiguration so
        // operators can verify what the chain actually parsed after a
        // governance-driven config swap (setForNextEpoch -> applyPendingConfig).
        // Fires at most once per epoch boundary; Debug format is fine for a
        // rare, structural log.
        info!(
            epoch = epoch_state.epoch,
            "OnChainConsensusConfig loaded for new epoch: {:#?}", consensus_config,
        );
        let execution_config = onchain_execution_config
            .unwrap_or_else(|_| OnChainExecutionConfig::default_if_missing());
        let onchain_randomness_config_seq_num = onchain_randomness_config_seq_num
            .unwrap_or_else(|_| RandomnessConfigSeqNum::default_if_missing());

        info!(
            epoch = epoch_state.epoch,
            local = self.randomness_override_seq_num,
            onchain = onchain_randomness_config_seq_num.seq_num,
            "Checking randomness config override."
        );
        if self.randomness_override_seq_num > onchain_randomness_config_seq_num.seq_num {
            warn!("Randomness will be force-disabled by local config!");
        }

        let onchain_randomness_config = OnChainRandomnessConfig::from_configs(
            self.randomness_override_seq_num,
            onchain_randomness_config_seq_num.seq_num,
            randomness_config_move_struct.ok(),
        );

        let jwk_consensus_config = onchain_jwk_consensus_config.unwrap_or_else(|_| {
            // `jwk_consensus_config` not yet initialized, falling back to the old configs.
            Self::equivalent_jwk_consensus_config_from_deprecated_resources(&payload)
        });

        let loaded_consensus_key = match self.load_consensus_key(&epoch_state.verifier) {
            Ok(k) => Arc::new(k),
            Err(e) => {
                panic!("load_consensus_key failed: {e}");
            }
        };

        let require_block_randomness = Self::should_require_block_randomness(
            &consensus_config,
            &onchain_randomness_config,
            &dkg_state,
            epoch_state.epoch,
        );

        let rand_configs = self.try_get_rand_config_for_new_epoch(
            loaded_consensus_key.clone(),
            &epoch_state,
            &onchain_randomness_config,
            dkg_state,
            &consensus_config,
        );

        let (rand_config, fast_rand_config) = match rand_configs {
            Ok((rand_config, fast_rand_config)) => (Some(rand_config), fast_rand_config),
            Err(reason) => {
                if onchain_randomness_config.randomness_enabled() {
                    if epoch_state.epoch > 2 {
                        error!(
                            "Failed to get randomness config for new epoch [{}]: {:?}",
                            epoch_state.epoch, reason
                        );
                    } else {
                        warn!(
                            "Failed to get randomness config for new epoch [{}]: {:?}",
                            epoch_state.epoch, reason
                        );
                    }
                }
                (None, None)
            }
        };

        info!(
            "[Randomness] start_new_epoch: epoch={}, rand_config={:?}, fast_rand_config={:?}",
            epoch_state.epoch, rand_config, fast_rand_config
        );

        info!("start to initialize shared component epoch {}", epoch_state.epoch);

        let (network_sender, payload_client, payload_manager) = self
            .initialize_shared_component(
                &epoch_state,
                &consensus_config,
                loaded_consensus_key.clone(),
            )
            .await;

        let (rand_msg_tx, rand_msg_rx) = aptos_channel::new::<AccountAddress, IncomingRandGenRequest>(
            QueueStyle::KLAST,
            10,
            None,
        );

        self.rand_manager_msg_tx = Some(rand_msg_tx);
        if consensus_config.is_dag_enabled() {
            self.start_new_epoch_with_dag(
                epoch_state,
                loaded_consensus_key.clone(),
                consensus_config,
                execution_config,
                onchain_randomness_config,
                jwk_consensus_config,
                network_sender,
                payload_client,
                payload_manager,
                rand_config,
                fast_rand_config,
                rand_msg_rx,
            )
            .await
        } else {
            self.start_new_epoch_with_joltean(
                epoch_state,
                loaded_consensus_key.clone(),
                consensus_config,
                execution_config,
                onchain_randomness_config,
                jwk_consensus_config,
                network_sender,
                payload_client,
                payload_manager,
                rand_config,
                fast_rand_config,
                require_block_randomness,
                rand_msg_rx,
            )
            .await
        }
    }

    async fn initialize_shared_component(
        &mut self,
        epoch_state: &EpochState,
        consensus_config: &OnChainConsensusConfig,
        consensus_key: Arc<PrivateKey>,
    ) -> (NetworkSender, Arc<dyn PayloadClient>, Arc<dyn TPayloadManager>) {
        self.set_epoch_start_metrics(epoch_state);
        self.quorum_store_enabled = self.enable_quorum_store(consensus_config);
        let network_sender = self.create_network_sender(epoch_state);
        let (payload_manager, quorum_store_client, quorum_store_builder) = self
            .init_payload_provider(
                epoch_state,
                network_sender.clone(),
                consensus_config,
                consensus_key,
            )
            .await;
        let effective_vtxn_config = consensus_config.effective_validator_txn_config();
        debug!("effective_vtxn_config={:?}", effective_vtxn_config);
        let mixed_payload_client = MixedPayloadClient::new(
            effective_vtxn_config,
            Arc::new(self.vtxn_pool.clone()),
            Arc::new(quorum_store_client),
        );

        if self.is_current_epoch_validator {
            self.start_quorum_store(quorum_store_builder);
        } else {
            self.start_quorum_store_consumer_only(quorum_store_builder);
        }

        (network_sender, Arc::new(mixed_payload_client), payload_manager)
    }

    async fn start_new_epoch_with_joltean(
        &mut self,
        epoch_state: Arc<EpochState>,
        consensus_key: Arc<PrivateKey>,
        consensus_config: OnChainConsensusConfig,
        execution_config: OnChainExecutionConfig,
        onchain_randomness_config: OnChainRandomnessConfig,
        jwk_consensus_config: OnChainJWKConsensusConfig,
        network_sender: NetworkSender,
        payload_client: Arc<dyn PayloadClient>,
        payload_manager: Arc<dyn TPayloadManager>,
        rand_config: Option<RandConfig>,
        fast_rand_config: Option<RandConfig>,
        require_block_randomness: bool,
        rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
    ) {
        match self.storage.start(consensus_config.order_vote_enabled(), epoch_state.epoch).await {
            LivenessStorageData::FullRecoveryData(initial_data) => {
                self.recovery_mode = false;
                info!("init data {:?}", initial_data.root_block());
                self.start_round_manager(
                    consensus_key,
                    initial_data,
                    epoch_state,
                    consensus_config,
                    execution_config,
                    onchain_randomness_config,
                    jwk_consensus_config,
                    Arc::new(network_sender),
                    payload_client,
                    payload_manager,
                    rand_config,
                    fast_rand_config,
                    require_block_randomness,
                    rand_msg_rx,
                )
                .await
            }
            LivenessStorageData::PartialRecoveryData(ledger_data) => {
                self.recovery_mode = true;
                self.start_recovery_manager(
                    ledger_data,
                    consensus_config,
                    epoch_state,
                    Arc::new(network_sender),
                )
                .await
            }
        }
    }

    async fn start_new_epoch_with_dag(
        &mut self,
        epoch_state: Arc<EpochState>,
        loaded_consensus_key: Arc<PrivateKey>,
        onchain_consensus_config: OnChainConsensusConfig,
        on_chain_execution_config: OnChainExecutionConfig,
        onchain_randomness_config: OnChainRandomnessConfig,
        onchain_jwk_consensus_config: OnChainJWKConsensusConfig,
        network_sender: NetworkSender,
        payload_client: Arc<dyn PayloadClient>,
        payload_manager: Arc<dyn TPayloadManager>,
        rand_config: Option<RandConfig>,
        fast_rand_config: Option<RandConfig>,
        rand_msg_rx: aptos_channel::Receiver<AccountAddress, IncomingRandGenRequest>,
    ) {
        let epoch = epoch_state.epoch;
        let signer = Arc::new(ValidatorSigner::new(self.author, loaded_consensus_key.clone()));
        let commit_signer = Arc::new(DagCommitSigner::new(signer.clone()));

        assert!(
            onchain_consensus_config.decoupled_execution(),
            "decoupled execution must be enabled"
        );
        let latest_ledger_info = self.storage.aptos_db().get_latest_ledger_info()
            .expect("unable to get latest ledger info");
        // A persisted end-of-epoch LI belongs to the old epoch. Use the same
        // virtual genesis frontier as the DAG adapter for receiver deduplication.
        let (_, pipeline_ledger_info) = compute_initial_block_and_ledger_info(latest_ledger_info);
        let highest_committed_round = pipeline_ledger_info.commit_info().round();

        self.execution_client
            .start_epoch(
                loaded_consensus_key,
                epoch_state.clone(),
                commit_signer,
                payload_manager.clone(),
                &onchain_consensus_config,
                &on_chain_execution_config,
                &onchain_randomness_config,
                rand_config,
                fast_rand_config,
                rand_msg_rx,
                highest_committed_round,
                Some(self.storage.consensus_db().clone()),
            )
            .await;

        let onchain_dag_consensus_config = onchain_consensus_config.unwrap_dag_config_v1();
        let epoch_to_validators = self.extract_epoch_proposers(
            &epoch_state,
            onchain_dag_consensus_config.dag_ordering_causal_history_window as u32,
            epoch_state.verifier.get_ordered_account_addresses(),
            onchain_dag_consensus_config.dag_ordering_causal_history_window as u64,
        );
        let dag_storage = Arc::new(StorageAdapter::new(
            epoch,
            epoch_to_validators,
            self.storage.consensus_db(),
            self.storage.aptos_db(),
        ));

        let network_sender_arc = Arc::new(network_sender);

        let bootstrapper = DagBootstrapper::new(
            self.author,
            self.dag_config.clone(),
            onchain_dag_consensus_config.clone(),
            signer,
            epoch_state.clone(),
            dag_storage,
            network_sender_arc.clone(),
            network_sender_arc.clone(),
            network_sender_arc,
            self.aptos_time_service.clone(),
            payload_manager,
            payload_client,
            self.execution_client.get_execution_channel().expect("unable to get execution channel"),
            self.execution_client.clone(),
            onchain_consensus_config.quorum_store_enabled(),
            onchain_consensus_config.effective_validator_txn_config(),
            onchain_randomness_config,
            onchain_jwk_consensus_config,
            self.bounded_executor.clone(),
            self.config.quorum_store.allow_batches_without_pos_in_proposal,
        );

        let (dag_rpc_tx, dag_rpc_rx) = aptos_channel::new(QueueStyle::FIFO, 10, None);
        self.dag_rpc_tx = Some(dag_rpc_tx);
        let (dag_shutdown_tx, dag_shutdown_rx) = oneshot::channel();
        self.dag_shutdown_tx = Some(dag_shutdown_tx);

        tokio::spawn(bootstrapper.start(dag_rpc_rx, dag_shutdown_rx));
    }

    fn enable_quorum_store(&mut self, onchain_config: &OnChainConsensusConfig) -> bool {
        fail_point!("consensus::start_new_epoch::disable_qs", |_| false);
        // TODO(gravity_byteyue): Use onchain config in the future
        std::env::var("ENABLE_QUORUM_STORE").ok().and_then(|s| s.parse().ok()).unwrap_or(true)
        // onchain_config.quorum_store_enabled()
    }

    /// Filter out consensus messages that are not relevant to the current epoch role.
    /// Return false if the message is filtered out, true otherwise.
    fn consensus_msg_filter(&self, peer_id: &AccountAddress, consensus_msg: &ConsensusMsg) -> bool {
        match consensus_msg {
            ConsensusMsg::EpochChangeProof(_) => peer_id == &self.author,
            _ => self.is_current_epoch_validator,
        }
    }

    async fn process_message(
        &mut self,
        peer_id: AccountAddress,
        consensus_msg: ConsensusMsg,
    ) -> anyhow::Result<()> {
        if !self.consensus_msg_filter(&peer_id, &consensus_msg) {
            info!("consensus msg from {peer_id} is filtered out: {consensus_msg:?}");
            return Ok(());
        }

        fail_point!("consensus::process::any", |_| {
            Err(anyhow::anyhow!("Injected error in process_message"))
        });

        if let ConsensusMsg::ProposalMsg(proposal) = &consensus_msg {
            observe_block(
                proposal.proposal().timestamp_usecs(),
                BlockStage::EPOCH_MANAGER_RECEIVED,
            );
        }
        // we can't verify signatures from a different epoch
        let maybe_unverified_event = self.check_epoch(peer_id, consensus_msg).await?;

        if let Some(unverified_event) = maybe_unverified_event {
            // filter out quorum store messages if quorum store has not been enabled
            match self.filter_quorum_store_events(peer_id, &unverified_event) {
                Ok(true) => {}
                Ok(false) => return Ok(()), /* This occurs when the quorum store is not enabled, */
                // but the recovery mode is enabled. We filter out
                // the messages, but don't raise any error.
                Err(err) => return Err(err),
            }
            // same epoch -> run well-formedness + signature check
            let epoch_state = self
                .epoch_state
                .clone()
                .ok_or_else(|| anyhow::anyhow!("Epoch state is not available"))?;
            let proof_cache = self.proof_cache.clone();
            let quorum_store_enabled = self.quorum_store_enabled;
            let quorum_store_msg_tx = self.quorum_store_msg_tx.clone();
            let buffered_proposal_tx = self.buffered_proposal_tx.clone();
            let round_manager_tx = self.round_manager_tx.clone();
            let my_peer_id = self.author;
            let max_num_batches = self.config.quorum_store.receiver_max_num_batches;
            let max_batch_expiry_gap_usecs =
                self.config.quorum_store.batch_expiry_gap_when_init_usecs;
            let payload_manager = self.payload_manager.clone();
            let pending_blocks = self.pending_blocks.clone();
            self.bounded_executor
                .spawn(async move {
                    match monitor!(
                        "verify_message",
                        unverified_event.clone().verify(
                            peer_id,
                            &epoch_state.verifier,
                            &proof_cache,
                            quorum_store_enabled,
                            peer_id == my_peer_id,
                            max_num_batches,
                            max_batch_expiry_gap_usecs,
                        )
                    ) {
                        Ok(verified_event) => {
                            Self::forward_event(
                                quorum_store_msg_tx,
                                round_manager_tx,
                                buffered_proposal_tx,
                                peer_id,
                                verified_event,
                                payload_manager,
                                pending_blocks,
                            );
                        }
                        Err(e) => {
                            error!(
                                SecurityEvent::ConsensusInvalidMessage,
                                remote_peer = peer_id,
                                error = ?e,
                                unverified_event = unverified_event
                            );
                        }
                    }
                })
                .await;
        }
        Ok(())
    }

    async fn check_epoch(
        &mut self,
        peer_id: AccountAddress,
        msg: ConsensusMsg,
    ) -> anyhow::Result<Option<UnverifiedEvent>> {
        match msg {
            ConsensusMsg::ProposalMsg(_) |
            ConsensusMsg::SyncInfo(_) |
            ConsensusMsg::VoteMsg(_) |
            ConsensusMsg::OrderVoteMsg(_) |
            ConsensusMsg::CommitVoteMsg(_) |
            ConsensusMsg::CommitDecisionMsg(_) |
            ConsensusMsg::BatchMsg(_) |
            ConsensusMsg::BatchRequestMsg(_) |
            ConsensusMsg::SignedBatchInfo(_) |
            ConsensusMsg::ProofOfStoreMsg(_) => {
                let event: UnverifiedEvent = msg.into();
                debug!("event epoch: {:?} and self epoch {:?}", event.epoch(), self.epoch());
                if event.epoch()? == self.epoch() {
                    return Ok(Some(event));
                } else {
                    monitor!(
                        "process_different_epoch_consensus_msg",
                        self.process_different_epoch(event.epoch()?, peer_id)
                    )?;
                }
            }
            ConsensusMsg::EpochChangeProof(proof) => {
                let msg_epoch = proof.epoch()?;
                debug!(
                    LogSchema::new(LogEvent::ReceiveEpochChangeProof)
                        .remote_peer(peer_id)
                        .epoch(self.epoch()),
                    "Proof from epoch {}", msg_epoch,
                );
                if msg_epoch == self.epoch() {
                    monitor!("process_epoch_proof", self.initiate_new_epoch(*proof).await)?;
                } else {
                    info!(
                        remote_peer = peer_id,
                        "[EpochManager] Unexpected epoch proof from epoch {}, local epoch {}",
                        msg_epoch,
                        self.epoch()
                    );
                    counters::EPOCH_MANAGER_ISSUES_DETAILS
                        .with_label_values(&["epoch_proof_wrong_epoch"])
                        .inc();
                }
            }
            ConsensusMsg::EpochRetrievalRequest(request) => {
                ensure!(
                    request.end_epoch <= self.epoch(),
                    "[EpochManager] Received EpochRetrievalRequest beyond what we have locally"
                );
                monitor!(
                    "process_epoch_retrieval",
                    self.process_epoch_retrieval(*request, peer_id)
                )?;
            }
            _ => {
                bail!("[EpochManager] Unexpected messages: {:?}", msg);
            }
        }
        Ok(None)
    }

    fn filter_quorum_store_events(
        &mut self,
        peer_id: AccountAddress,
        event: &UnverifiedEvent,
    ) -> anyhow::Result<bool> {
        match event {
            UnverifiedEvent::BatchMsg(_) |
            UnverifiedEvent::SignedBatchInfo(_) |
            UnverifiedEvent::ProofOfStoreMsg(_) => {
                if self.quorum_store_enabled {
                    Ok(true) // This states that we shouldn't filter out the event
                } else if self.recovery_mode {
                    Ok(false) // This states that we should filter out the event, but without an
                              // error
                } else {
                    Err(anyhow::anyhow!(
                        "Quorum store is not enabled locally, but received msg from sender: {}",
                        peer_id,
                    ))
                }
            }
            _ => Ok(true), // This states that we shouldn't filter out the event
        }
    }

    fn forward_event_to<K: Eq + Hash + Clone, V>(
        mut maybe_tx: Option<aptos_channel::Sender<K, V>>,
        key: K,
        value: V,
    ) -> anyhow::Result<()> {
        if let Some(tx) = &mut maybe_tx {
            tx.push(key, value)
        } else {
            bail!("channel not initialized");
        }
    }

    fn forward_event(
        quorum_store_msg_tx: Option<aptos_channel::Sender<AccountAddress, VerifiedEvent>>,
        round_manager_tx: Option<
            aptos_channel::Sender<(Author, Discriminant<VerifiedEvent>), (Author, VerifiedEvent)>,
        >,
        buffered_proposal_tx: Option<aptos_channel::Sender<Author, VerifiedEvent>>,
        peer_id: AccountAddress,
        event: VerifiedEvent,
        payload_manager: Arc<dyn TPayloadManager>,
        pending_blocks: Arc<Mutex<PendingBlocks>>,
    ) {
        if let VerifiedEvent::ProposalMsg(proposal) = &event {
            observe_block(
                proposal.proposal().timestamp_usecs(),
                BlockStage::EPOCH_MANAGER_VERIFIED,
            );
        }
        if let Err(e) = match event {
            quorum_store_event @ (VerifiedEvent::SignedBatchInfo(_) |
            VerifiedEvent::ProofOfStoreMsg(_) |
            VerifiedEvent::BatchMsg(_)) => {
                Self::forward_event_to(quorum_store_msg_tx, peer_id, quorum_store_event)
                    .context("quorum store sender")
            }
            proposal_event @ VerifiedEvent::ProposalMsg(_) => {
                if let VerifiedEvent::ProposalMsg(p) = &proposal_event {
                    if let Some(payload) = p.proposal().payload() {
                        payload_manager
                            .prefetch_payload_data(payload, p.proposal().timestamp_usecs());
                    }
                    pending_blocks.lock().insert_block(p.proposal().clone());
                }

                Self::forward_event_to(buffered_proposal_tx, peer_id, proposal_event)
                    .context("proposal precheck sender")
            }
            round_manager_event => Self::forward_event_to(
                round_manager_tx,
                (peer_id, discriminant(&round_manager_event)),
                (peer_id, round_manager_event),
            )
            .context("round manager sender"),
        } {
            warn!("Failed to forward event: {}", e);
        }
    }

    /// Filter out rpc requests that are not relevant to the current epoch role.
    /// Return false if the request is filtered out, true otherwise.
    fn rpc_request_filter(&self, peer_id: &Author, request: &IncomingRpcRequest) -> bool {
        match request {
            IncomingRpcRequest::BlockRetrieval(_) |
            IncomingRpcRequest::ForwardEpochSync(_) |
            IncomingRpcRequest::SyncInfoRequest(_) |
            IncomingRpcRequest::BatchRetrieval(_) => true,
            _ => self.is_current_epoch_validator,
        }
    }

    fn process_rpc_request(
        &mut self,
        peer_id: Author,
        request: IncomingRpcRequest,
    ) -> anyhow::Result<()> {
        if !self.rpc_request_filter(&peer_id, &request) {
            info!("rpc request from {peer_id} is filtered out: {request:?}");
            return Ok(());
        }

        fail_point!("consensus::process::any", |_| {
            Err(anyhow::anyhow!("Injected error in process_rpc_request"))
        });

        match request.epoch() {
            Some(epoch) if epoch != self.epoch() => {
                monitor!(
                    "process_different_epoch_rpc_request",
                    self.process_different_epoch(epoch, peer_id)
                )?;
                return Ok(());
            }
            None => {
                ensure!(
                    matches!(request, IncomingRpcRequest::BlockRetrieval(_)) ||
                        matches!(request, IncomingRpcRequest::ForwardEpochSync(_)) ||
                        matches!(request, IncomingRpcRequest::BatchRetrieval(_)) ||
                        matches!(request, IncomingRpcRequest::SyncInfoRequest(_))
                );
            }
            _ => {}
        }

        match request {
            IncomingRpcRequest::BlockRetrieval(request) => {
                if let Some(tx) = &self.block_retrieval_tx {
                    tx.push(peer_id, request)
                } else {
                    error!("Round manager not started");
                    Ok(())
                }
            }
            IncomingRpcRequest::ForwardEpochSync(request) => {
                if let Some(tx) = &self.forward_epoch_sync_tx {
                    let (status_tx, status_rx) = oneshot::channel();
                    tx.push_with_feedback(peer_id, request, Some(status_tx))?;
                    tokio::spawn(async move {
                        if let Ok(aptos_channel::ElementStatus::Dropped(request)) = status_rx.await
                        {
                            warn!(
                                remote_peer = request.sender,
                                "Reject forward epoch sync request because the queue is full"
                            );
                            Self::respond_forward_epoch_sync_error(
                                request,
                                ForwardEpochSyncError::Busy,
                            );
                        }
                    });
                    Ok(())
                } else {
                    // Switched off is permanent for this node; not started only lasts until the
                    // next round manager is up (epoch transition), so it is worth waiting on.
                    let error = if crate::forward_epoch_sync_enabled() {
                        ForwardEpochSyncError::Busy
                    } else {
                        ForwardEpochSyncError::Disabled
                    };
                    warn!(
                        remote_peer = peer_id,
                        error = ?error,
                        "Reject forward epoch sync request because the service is disabled or not started"
                    );
                    Self::respond_forward_epoch_sync_error(request, error);
                    Ok(())
                }
            }
            IncomingRpcRequest::BatchRetrieval(request) => {
                if let Some(tx) = &self.batch_retrieval_tx {
                    tx.push(peer_id, request)
                } else {
                    Err(anyhow::anyhow!("Quorum store not started"))
                }
            }
            IncomingRpcRequest::DAGRequest(request) => {
                if let Some(tx) = &self.dag_rpc_tx {
                    tx.push(peer_id, request)
                } else {
                    Err(anyhow::anyhow!("DAG not bootstrapped"))
                }
            }
            IncomingRpcRequest::CommitRequest(request) => {
                self.execution_client.send_commit_msg(peer_id, request)
            }
            IncomingRpcRequest::RandGenRequest(request) => {
                if let Some(tx) = &self.rand_manager_msg_tx {
                    tx.push(peer_id, request)
                } else {
                    bail!("Rand manager not started");
                }
            }
            IncomingRpcRequest::SyncInfoRequest(request) => {
                if let Some(tx) = &self.sync_info_request_tx {
                    tx.push(peer_id, request)
                } else {
                    error!("Round manager not started");
                    Ok(())
                }
            }
        }
    }

    /// Proactively reconcile with a peer even when no new proposal/timeout arrives.
    fn request_sync_info(&mut self) {
        if self.inflight_request_sync_info ||
            tokio::time::Instant::now() < self.next_sync_info_request
        {
            return;
        }
        let network_id = sync_info_network_id(self.node_type, self.is_current_epoch_validator);
        let peers = match self.network_sender.network_client.get_available_peers() {
            Ok(peers) => peers,
            Err(error) => {
                warn!("Cannot enumerate sync info peers: {error}");
                self.schedule_next_sync_info(false);
                return;
            }
        };
        let mut candidates = peers
            .iter()
            .filter(|peer| peer.network_id() == network_id && peer.peer_id() != self.author)
            .map(|peer| peer.peer_id())
            .filter(|peer| !self.is_current_epoch_validator ||
                self.epoch_state().verifier.get_voting_power(peer).is_some())
            .collect::<Vec<_>>();
        let Some(peer) = next_sync_info_peer(&mut candidates, self.last_sync_info_peer) else {
            self.schedule_next_sync_info(false);
            return;
        };
        self.last_sync_info_peer = Some(peer);
        let mut sync_info_tx = self.sync_info_tx.clone();
        let client = self.network_sender.network_client.clone();
        tokio::spawn(async move {
            let timeout = Duration::from_secs(5);
            let result = tokio::time::timeout(
                timeout,
                client.send_to_peer_rpc(
                    ConsensusMsg::SyncInfoRequest,
                    timeout,
                    PeerNetworkId::new(network_id, peer),
                ),
            )
            .await;
            let response = match result {
                Ok(Ok(ConsensusMsg::SyncInfo(sync_info))) => Some((peer, sync_info)),
                other => {
                    warn!("Sync info request from peer {peer} failed: {other:?}");
                    None
                }
            };
            let _ = sync_info_tx.send(response).await;
        });
        self.inflight_request_sync_info = true;
    }

    fn schedule_next_sync_info(&mut self, success: bool) {
        self.sync_info_failures = if success { 0 } else { self.sync_info_failures.saturating_add(1) };
        self.next_sync_info_request = tokio::time::Instant::now() +
            sync_info_retry_delay(self.is_current_epoch_validator, self.sync_info_failures);
    }

    /// Forward responses to the existing epoch/certificate validation paths.
    fn advance_block_sync(&self, peer_id: Author, sync_info: Box<SyncInfo>) {
        info!("advancing block sync from peer {peer_id}. epoch: {}, highest_ordered_round: {}, highest_commit_round: {}", sync_info.epoch(), sync_info.highest_ordered_round(), sync_info.highest_commit_round());
        let self_epoch = self.epoch();
        match sync_info.epoch().cmp(&self_epoch) {
            Ordering::Greater => {
                let Some(sender) = self.round_manager_tx.as_ref() else {
                    warn!("Received block sync epoch change from {} but Round Manager is not initialized", peer_id);
                    return;
                };
                let event = VerifiedEvent::EpochChange(self_epoch);
                if let Err(e) = sender.push((peer_id, discriminant(&event)), (peer_id, event)) {
                    error!("Failed to send event to round manager {:?}", e);
                }
            }
            Ordering::Equal => {
                let Some(sender) = self.round_manager_tx.as_ref() else {
                    warn!(
                        "Received block sync info from {} but Round Manager is not initialized",
                        peer_id
                    );
                    return;
                };
                let event = VerifiedEvent::UnverifiedSyncInfo(sync_info);
                if let Err(e) = sender.push((peer_id, discriminant(&event)), (peer_id, event)) {
                    error!("Failed to send event to round manager {:?}", e);
                }
            }
            Ordering::Less => {
                info!(
                    "fullnode received sync info in a lower epoch ({}) than self epoch ({})",
                    sync_info.epoch(),
                    self_epoch
                );
            }
        }
    }

    fn process_local_timeout(&mut self, round: u64) {
        // FIXME(nekomoto): This is a temporary fix to skip unexpected local timeout from
        // non-validator.
        if !self.is_current_epoch_validator {
            error!("Not current epoch validator, skipping local timeout for round {round}");
            return;
        }
        let Some(sender) = self.round_manager_tx.as_ref() else {
            warn!("Received local timeout for round {} without Round Manager", round);
            return;
        };

        let peer_id = self.author;
        let event = VerifiedEvent::LocalTimeout(round);
        if let Err(e) = sender.push((peer_id, discriminant(&event)), (peer_id, event)) {
            error!("Failed to send event to round manager {:?}", e);
        }
    }

    async fn await_reconfig_notification(&mut self) -> ReconfigNotification<P> {
        self.reconfig_events
            .next()
            .await
            .expect("Reconfig sender dropped, unable to start new epoch")
    }

    pub async fn start(
        mut self,
        mut round_timeout_sender_rx: gaptos::aptos_channels::Receiver<Round>,
        mut network_receivers: NetworkReceivers,
    ) {
        // initial start of the processor
        let reconfig_notification = self.await_reconfig_notification().await;
        // Update block buffer manager with the correct epoch from epoch_state
        get_block_buffer_manager().init_epoch(reconfig_notification.on_chain_configs.epoch()).await;
        self.start_new_epoch(reconfig_notification.on_chain_configs).await;

        let mut request_sync_info_interval = tokio::time::interval(Duration::from_millis(
            std::env::var("GRAVITY_REQUEST_SYNC_INFO_INTERVAL_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(200)
                .max(1),
        ));

        loop {
            tokio::select! {
                // Handles Direct Send/Broadcast messages (e.g. ProposalMsg, VoteMsg, etc).
                // "Fire and forget" style messages that do not require an immediate response.
                (peer, msg) = network_receivers.consensus_messages.select_next_some() => {
                    debug!("consensus message peer {:?} msg {:?}", peer, msg);
                    monitor!("epoch_manager_process_consensus_messages",
                    if let Err(e) = self.process_message(peer, msg).await {
                        error!(epoch = self.epoch(), error = ?e, kind = error_kind(&e));
                    });
                },
                (peer, msg) = network_receivers.quorum_store_messages.select_next_some() => {
                    monitor!("epoch_manager_process_quorum_store_messages",
                    if let Err(e) = self.process_message(peer, msg).await {
                        error!(epoch = self.epoch(), error = ?e, kind = error_kind(&e));
                    });
                },
                // Handles RPC (Request-Response) style messages (e.g. BlockRetrievalRequest, SyncInfoRequest).
                // These requests expect a response sent back via a one-shot channel.
                (peer, request) = network_receivers.rpc_rx.select_next_some() => {
                    monitor!("epoch_manager_process_rpc",
                    if let Err(e) = self.process_rpc_request(peer, request) {
                        error!(epoch = self.epoch(), error = ?e, kind = error_kind(&e));
                    });
                },
                round = round_timeout_sender_rx.select_next_some() => {
                    monitor!("epoch_manager_process_round_timeout",
                    self.process_local_timeout(round));
                },
                // Consume sync info from request sync info task
                result = self.sync_info_rx.next() => {
                    if let Some(result) = result {
                        self.inflight_request_sync_info = false;
                        self.schedule_next_sync_info(result.is_some());
                        if let Some((peer, sync_info)) = result {
                            self.advance_block_sync(peer, sync_info);
                        }
                    } else {
                        info!("sync info receiver dropped, stopping epoch manager");
                        break;
                    }
                },
                // Request sync info from a random peer every interval
                _ = request_sync_info_interval.tick() => {
                    self.request_sync_info();
                }
            }
            // Continually capture the time of consensus process to ensure that clock skew between
            // validators is reasonable and to find any unusual (possibly byzantine) clock behavior.
            counters::OP_COUNTERS
                .gauge("time_since_epoch_ms")
                .set(duration_since_epoch().as_millis() as i64);
        }
    }

    /// Before `JWKConsensusConfig` is initialized, convert from `Features` and
    /// `SupportedOIDCProviders` instead.
    fn equivalent_jwk_consensus_config_from_deprecated_resources(
        payload: &OnChainConfigPayload<P>,
    ) -> OnChainJWKConsensusConfig {
        // let features = payload.get::<Features>().ok();
        // let oidc_providers = payload.get::<SupportedOIDCProviders>().ok();
        // OnChainJWKConsensusConfig::from((features, oidc_providers))
        OnChainJWKConsensusConfig::Off
    }

    fn load_consensus_key(&self, vv: &ValidatorVerifier) -> anyhow::Result<PrivateKey> {
        match vv.get_public_key(&self.author) {
            Some(pk) => self
                .key_storage
                .consensus_sk_by_pk(pk)
                .map_err(|e| anyhow!("could not find sk by pk: {:?}", e)),
            None => {
                warn!("could not find my pk in validator set, loading default sk!");
                self.key_storage
                    .default_consensus_sk()
                    .map_err(|e| anyhow!("could not load default sk: {e}"))
            }
        }
    }
}

#[derive(Debug)]
pub enum NoRandomnessReason {
    VTxnDisabled,
    FeatureDisabled,
    DKGStateResourceMissing(anyhow::Error),
    DKGCompletedSessionResourceMissing,
    CompletedSessionTooOld,
    NotInValidatorSet,
    ConsensusKeyUnavailable,
    ErrConvertingConsensusKeyToDecryptionKey(anyhow::Error),
    TranscriptDeserializationError(bcs::Error),
    SecretShareDecryptionFailed(anyhow::Error),
    RngCreationError(rand::Error),
    RandDbNotAvailable(anyhow::Error),
    KeyPairDeserializationError(bcs::Error),
    KeyPairSerializationError(bcs::Error),
    KeyPairPersistError(anyhow::Error),
    MyPkNotFoundInValidatorSet,
}

#[cfg(test)]
mod sync_info_recovery_tests {
    use super::*;

    #[test]
    fn validator_recovery_uses_validator_network() {
        assert_eq!(sync_info_network_id(NodeType::Validator, true), NetworkId::Validator);
        assert_eq!(sync_info_network_id(NodeType::Validator, false), NetworkId::Vfn);
        assert_eq!(sync_info_network_id(NodeType::PublicFullnode, false), NetworkId::Public);
    }

    #[test]
    fn recovery_rotates_peers_and_bounds_backoff() {
        let a = AccountAddress::ONE;
        let b = AccountAddress::from_hex_literal("0x2").unwrap();
        let mut peers = vec![b, a, b];
        assert_eq!(next_sync_info_peer(&mut peers, None), Some(a));
        assert_eq!(next_sync_info_peer(&mut peers, Some(a)), Some(b));
        assert_eq!(next_sync_info_peer(&mut peers, Some(b)), Some(a));
        assert_eq!(next_sync_info_peer(&mut vec![], Some(a)), None);
        assert!(sync_info_retry_delay(true, 2) > sync_info_retry_delay(true, 1));
        assert_eq!(sync_info_retry_delay(true, u32::MAX), Duration::from_secs(10));
    }
}
