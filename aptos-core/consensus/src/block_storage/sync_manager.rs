// Copyright © Aptos Foundation
// Parts of the project are originally copyright © Meta Platforms, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    block_storage::{
        pending_blocks::PendingBlocks,
        tracing::{observe_block, BlockStage},
        BlockReader, BlockStore,
    },
    consensusdb::schema::{
        epoch_by_block_number::EpochByBlockNumberSchema, ledger_info::LedgerInfoSchema,
    },
    epoch_manager::LivenessStorageData,
    logging::{LogEvent, LogSchema},
    monitor,
    network::{IncomingBlockRetrievalRequest, NetworkSender},
    network_interface::ConsensusMsg,
    payload_manager::TPayloadManager,
    persistent_liveness_storage::PersistentLivenessStorage,
};
use anyhow::{anyhow, bail, ensure};
use aptos_consensus_types::{
    block::Block,
    block_retrieval::{
        BlockRetrievalRequest, BlockRetrievalResponse, BlockRetrievalStatus, NUM_PEERS_PER_RETRY,
        NUM_RETRIES, RETRY_INTERVAL_MSEC, RPC_TIMEOUT_MSEC,
    },
    common::Author,
    quorum_cert::QuorumCert,
    sync_info::SyncInfo,
    wrapped_ledger_info::WrappedLedgerInfo,
};
use fail::fail_point;
use futures::{stream::FuturesUnordered, FutureExt, StreamExt};
use futures_channel::oneshot;
use gaptos::{
    aptos_config::network_id::{NetworkId, PeerNetworkId},
    aptos_consensus::counters::{
        BLOCKS_FETCHED_FROM_NETWORK_IN_BLOCK_RETRIEVER,
        BLOCKS_FETCHED_FROM_NETWORK_WHILE_FAST_FORWARD_SYNC,
        BLOCKS_FETCHED_FROM_NETWORK_WHILE_INSERTING_QUORUM_CERT, LATE_EXECUTION_WITH_ORDER_VOTE_QC,
        SUCCESSFUL_EXECUTED_WITH_ORDER_VOTE_QC, SUCCESSFUL_EXECUTED_WITH_REGULAR_QC,
    },
    aptos_crypto::HashValue,
    aptos_infallible::Mutex,
    aptos_logger::prelude::*,
    aptos_metrics_core::{register_int_gauge_vec, IntGaugeHelper, IntGaugeVec},
    aptos_schemadb::batch::SchemaBatch,
    aptos_types::{
        account_address::AccountAddress,
        epoch_change::EpochChangeProof,
        ledger_info::{self, LedgerInfoWithSignatures},
    },
};
use num_traits::ToPrimitive;
use once_cell::sync::Lazy;
use rand::{prelude::*, Rng};
use sha3::digest::generic_array::typenum::Le;
use std::{clone::Clone, cmp::min, hash::Hash, sync::Arc, time::Duration};
use tokio::{time, time::timeout};

#[path = "sync_manager/forward_epoch_sync.rs"]
mod forward_epoch_sync;
pub use forward_epoch_sync::{EpochSyncOutcome, ForwardEpochSyncService};

static CUR_BLOCK_SYNC_BLOCK_SUM_GAUGE: Lazy<IntGaugeVec> = Lazy::new(|| {
    register_int_gauge_vec!(
        "aptos_current_block_sync_block_sum",
        "Current block_sync block sum",
        &[]
    )
    .unwrap()
});

static BLOCK_SYNC_GAUGE: Lazy<IntGaugeVec> =
    Lazy::new(|| register_int_gauge_vec!("aptos_block_sync", "is block_sync or not", &[]).unwrap());

#[derive(Debug, PartialEq, Eq)]
/// Whether we need to do block retrieval if we want to insert a Quorum Cert.
pub enum NeedFetchResult {
    QCRoundBeforeRoot,
    QCAlreadyExist,
    QCBlockExist,
    NeedFetch,
}

fn legacy_epoch_randomness_to_persist<'a>(
    blocks: impl Iterator<Item = (Option<u64>, Option<&'a [u8]>)>,
    epoch_change_block_number: Option<u64>,
) -> Vec<(u64, Vec<u8>)> {
    blocks
        .filter_map(|(block_number, randomness)| {
            let block_number = block_number?;
            if epoch_change_block_number.is_some_and(|boundary| block_number > boundary) {
                return None;
            }
            randomness.map(|randomness| (block_number, randomness.to_vec()))
        })
        .collect()
}

fn validate_ordered_ancestor(
    block: &Block,
    certificate: &QuorumCert,
    epoch: u64,
    committed_round: u64,
) -> anyhow::Result<()> {
    ensure!(block.id() == certificate.certified_block().id(), "Certified block ID mismatch");
    ensure!(block.epoch() == epoch && certificate.certified_block().epoch() == epoch,
        "Certified block epoch mismatch");
    ensure!(block.round() == certificate.certified_block().round() && block.round() > committed_round,
        "Certified block round is outside the pending range");
    ensure!(block.quorum_cert().certified_block().epoch() == epoch &&
        block.quorum_cert().certified_block().round() < block.round(),
        "Certified ancestry must descend within the current epoch");
    Ok(())
}

impl BlockStore {
    fn is_epoch_change_li_boundary_locally_committed(&self, li: &LedgerInfoWithSignatures) -> bool {
        let commit_root = self.commit_root();
        // For non-blocking epoch changes, the epoch-change LI may commit a suffix block after the
        // actual epoch boundary. Recovery intentionally filters out those suffix blocks and only
        // commits up to `epoch_block_info`, so checking against `li.commit_info()` would prevent us
        // from sending the epoch-change proof and leave execution waiting for the first suffix
        // block.
        let epoch_block_info = li.commit_info().epoch_block_info();
        let committed = if let Some(epoch_info) = epoch_block_info {
            match commit_root.block().block_number() {
                Some(root_number) if root_number > epoch_info.block_number => true,
                Some(root_number) if root_number == epoch_info.block_number => {
                    commit_root.id() == epoch_info.block_id
                }
                _ => false,
            }
        } else {
            commit_root.id() == li.commit_info().id()
        };

        if !committed {
            warn!(
                "[FastForwardSync] skip epoch change proof because local commit root has not reached \
                 epoch-change boundary: boundary_block_id={}, boundary_block_number={:?}, \
                 local_root_id={}, local_root_block_number={:?}, local_root_round={}",
                epoch_block_info
                    .map(|info| info.block_id)
                    .unwrap_or_else(|| li.commit_info().id()),
                epoch_block_info.map(|info| info.block_number),
                commit_root.id(),
                commit_root.block().block_number(),
                commit_root.round(),
            );
        }

        committed
    }

    /// Replays the non-durable completion signal for an epoch whose blocks and ledger info are
    /// already durable. This must be safe to call after restart: `send_epoch_change` only queues a
    /// message to the local EpochManager, so a crash can lose that message after the epoch boundary
    /// itself has been committed.
    async fn send_committed_epoch_change(
        &self,
        retriever: &BlockRetriever,
        ledger_info: &LedgerInfoWithSignatures,
    ) -> anyhow::Result<()> {
        ensure!(
            ledger_info.ledger_info().ends_epoch(),
            "Cannot complete epoch sync with a non-epoch-ending ledger info"
        );
        ensure!(
            self.is_epoch_change_li_boundary_locally_committed(ledger_info),
            "Epoch-change boundary is not locally committed"
        );
        retriever
            .network
            .send_epoch_change(EpochChangeProof::new(
                vec![ledger_info.clone()],
                /* more = */ false,
            ))
            .await;
        Ok(())
    }

    /// Check if we're far away from this ledger info and need to sync.
    /// This ensures that the block referred by the ledger info is not in buffer manager.
    pub fn need_sync_for_ledger_info(&self, li: &LedgerInfoWithSignatures) -> bool {
        // TODO move min gap to fallback (30) to config.
        (self.ordered_root().round() < li.commit_info().round() &&
            !self.block_exists(li.commit_info().id())) ||
            self.commit_root().round() + 30.max(2 * self.vote_back_pressure_limit) <
                li.commit_info().round()
    }

    pub fn need_sync_to_highest_quorum_cert(&self, hqc: &QuorumCert) -> bool {
        (self.ordered_root().round() < hqc.certified_block().round() &&
            !self.block_exists(hqc.certified_block().id()))
    }

    /// Checks if quorum certificate can be inserted in block store without RPC
    /// Returns the enum to indicate the detailed status.
    pub fn need_fetch_for_quorum_cert(&self, qc: &QuorumCert) -> NeedFetchResult {
        if qc.certified_block().round() < self.ordered_root().round() {
            return NeedFetchResult::QCRoundBeforeRoot;
        }
        if self.get_quorum_cert_for_block(qc.certified_block().id()).is_some() {
            return NeedFetchResult::QCAlreadyExist;
        }
        if self.block_exists(qc.certified_block().id()) {
            return NeedFetchResult::QCBlockExist;
        }
        NeedFetchResult::NeedFetch
    }

    /// Fetches dependencies for given sync_info.quorum_cert
    /// If gap is large, performs state sync using sync_to_highest_ordered_cert
    /// Inserts sync_info.quorum_cert into block store as the last step
    pub async fn add_certs(
        &self,
        sync_info: &SyncInfo,
        mut retriever: BlockRetriever,
    ) -> anyhow::Result<()> {
        if self.is_validator &&
            !self.need_sync_for_ledger_info(sync_info.highest_commit_cert().ledger_info())
        {
            // Recover the pending ordering window without importing execution metadata.
            // Validators genuinely behind committed state retain the existing state-sync
            // path, which can recover even after peers prune the local committed anchor.
            return self.fetch_certified_ordered_path(sync_info, &mut retriever).await;
        }
        BLOCK_SYNC_GAUGE.set_with(&[], 1);
        self.sync_to_highest_commit_cert(sync_info.highest_commit_cert().clone(), &mut retriever)
            .await?;

        // When the local ordered round is very old than the received sync_info, this function will
        // (1) resets the block store with highest commit cert = sync_info.highest_quorum_cert()
        // (2) insert all the blocks between (inclusive) highest_commit_cert.commit_info().id() to
        // highest_quorum_cert.certified_block().id() into the block store and storage
        // (3) insert the quorum cert for all the above blocks into the block store and storage
        // (4) executes all the blocks that are ordered while inserting the above quorum certs
        self.sync_to_highest_quorum_cert(
            sync_info.highest_quorum_cert().clone(),
            sync_info.highest_commit_cert().clone(),
            &mut retriever,
        )
        .await?;

        // The insert_ordered_cert(order_cert) function call expects that
        // order_cert.commit_info().id() block is already stored in block_store. So, we
        // first call insert_quorum_cert(highest_quorum_cert). This call will ensure that
        // the highest ceritified block along with all its ancestors are inserted
        // into the block store.
        self.insert_quorum_cert(sync_info.highest_quorum_cert(), &mut retriever).await?;

        // Even though we inserted the highest_quorum_cert (and its ancestors) in the above step,
        // we still need to insert ordered cert explicitly. This will send the highest ordered block
        // to execution.
        if self.order_vote_enabled {
            self.insert_ordered_cert(&sync_info.highest_ordered_cert()).await?;
        } else {
            // When order votes are disabled, the highest_ordered_cert().certified_block().id() need
            // not be one of the ancestors of highest_quorum_cert.certified_block().id()
            // due to forks. So, we call insert_quorum_cert instead of
            // insert_ordered_cert as in the above case. This will ensure that
            // highest_ordered_cert().certified_block().id() is inserted the block store.
            self.insert_quorum_cert(
                &self
                    .highest_ordered_cert()
                    .as_ref()
                    .clone()
                    .into_quorum_cert(self.order_vote_enabled)?,
                &mut retriever,
            )
            .await?;
        }

        if let Some(tc) = sync_info.highest_2chain_timeout_cert() {
            self.insert_2chain_timeout_certificate(Arc::new(tc.clone()))?;
        }
        self.replay_ordered_path_if_needed().await?;
        BLOCK_SYNC_GAUGE.set_with(&[], 0);
        Ok(())
    }

    async fn fetch_certified_ordered_path(
        &self,
        sync_info: &SyncInfo,
        retriever: &mut BlockRetriever,
    ) -> anyhow::Result<()> {
        ensure!(sync_info.epoch() == self.epoch_state.epoch, "Ordered recovery epoch mismatch");
        // The caller already verifies SyncInfo, but keep the trust boundary local to this entry.
        sync_info.verify(&self.epoch_state.verifier)?;
        self.fetch_quorum_cert(sync_info.highest_quorum_cert().clone(), retriever).await?;
        let ordered = sync_info.highest_ordered_cert();
        if !self.order_vote_enabled {
            self.fetch_quorum_cert(ordered.clone().into_quorum_cert(false)?, retriever).await?;
        }
        ensure!(
            ordered.commit_info().round() <= self.commit_root().round() ||
                self.get_block(ordered.commit_info().id()).is_some(),
            "Ordered recovery response does not contain the certified target"
        );
        if ordered.commit_info().round() > self.commit_root().round() {
            self.recovery_path_from_commit_root(ordered.commit_info().id())?;
            self.inner.write().insert_ordered_cert(ordered);
        }
        if let Some(tc) = sync_info.highest_2chain_timeout_cert() {
            self.insert_2chain_timeout_certificate(Arc::new(tc.clone()))?;
        }
        self.replay_ordered_path_if_needed().await?;
        // A verified commit certificate can wake the normal commit pipeline. It is not
        // persisted as execution state, and cannot supply missing randomness.
        let commit = sync_info.highest_commit_cert();
        if commit.commit_info().round() > self.commit_root().round() {
            retriever.network.send_commit_proof(commit.ledger_info().clone()).await;
        }
        Ok(())
    }

    pub async fn insert_quorum_cert(
        &self,
        qc: &QuorumCert,
        retriever: &mut BlockRetriever,
    ) -> anyhow::Result<()> {
        match self.need_fetch_for_quorum_cert(qc) {
            NeedFetchResult::NeedFetch => self.fetch_quorum_cert(qc.clone(), retriever).await?,
            NeedFetchResult::QCBlockExist => self.insert_single_quorum_cert(qc.clone(), false)?,
            NeedFetchResult::QCAlreadyExist => return self.replay_ordered_path_if_needed().await,
            _ => (),
        }
        if self.ordered_root().round() < qc.commit_info().round() {
            SUCCESSFUL_EXECUTED_WITH_REGULAR_QC.inc();
            self.send_for_execution(qc.into_wrapped_ledger_info(), false, None).await?;
            if qc.ends_epoch() {
                retriever
                    .network
                    .broadcast_epoch_change(EpochChangeProof::new(
                        vec![qc.ledger_info().clone()],
                        /* more = */ false,
                    ))
                    .await;
            }
        }
        Ok(())
    }

    // Before calling this function, we need to maintain an invariant that
    // ordered_cert.commit_info().id() is already in the block store. So, currently
    // insert_ordered_cert calls are preceded by insert_quorum_cert calls to ensure this.
    pub async fn insert_ordered_cert(
        &self,
        ordered_cert: &WrappedLedgerInfo,
    ) -> anyhow::Result<()> {
        if ordered_cert.commit_info().round() > self.commit_root().round() {
            self.recovery_path_from_commit_root(ordered_cert.commit_info().id())?;
            self.inner.write().insert_ordered_cert(ordered_cert.clone());
        }
        if self.ordered_root().round() < ordered_cert.ledger_info().ledger_info().round() {
            if let Some(ordered_block) = self.get_block(ordered_cert.commit_info().id()) {
                if !ordered_block.block().is_nil_block() {
                    observe_block(ordered_block.block().timestamp_usecs(), BlockStage::OC_ADDED);
                }
                SUCCESSFUL_EXECUTED_WITH_ORDER_VOTE_QC.inc();
                self.send_for_execution(ordered_cert.clone(), false, None).await?;
            } else {
                bail!("Ordered block not found in block store when inserting ordered cert");
            }
        } else {
            LATE_EXECUTION_WITH_ORDER_VOTE_QC.inc();
            self.replay_ordered_path_if_needed().await?;
        }
        Ok(())
    }

    /// Insert the quorum certificate separately from the block, used to split the processing of
    /// updating the consensus state(with qc) and deciding whether to vote(with block)
    /// The missing ancestors are going to be retrieved from the given peer. If a given peer
    /// fails to provide the missing ancestors, the qc is not going to be added.
    async fn fetch_quorum_cert(
        &self,
        qc: QuorumCert,
        retriever: &mut BlockRetriever,
    ) -> anyhow::Result<()> {
        ensure!(qc.certified_block().epoch() == self.epoch_state.epoch, "Fetched QC epoch mismatch");
        let root = self.commit_root();
        if qc.certified_block().round() < root.round() {
            return Ok(());
        }
        let mut pending = vec![];
        let mut retrieve_qc = qc.clone();
        loop {
            if self.block_exists(retrieve_qc.certified_block().id()) {
                // A normal QC may certify a fork above the committed root. Require a
                // local committed anchor here; ordered-chain compatibility is checked
                // separately before an ordering proof is delivered to execution.
                ensure!(self.path_from_commit_root(retrieve_qc.certified_block().id()).is_some(),
                    "Fetched QC ancestry does not meet the local committed root");
                break;
            }
            ensure!(retrieve_qc.certified_block().round() > root.round(),
                "Fetched path misses the local committed anchor");
            BLOCKS_FETCHED_FROM_NETWORK_WHILE_INSERTING_QUORUM_CERT.inc_by(1);
            let (mut blocks, _, _) = retriever
                .retrieve_blocks_in_range(
                    retrieve_qc.certified_block().id(),
                    1,
                    retrieve_qc.certified_block().id(),
                    if self.is_validator {
                        qc.ledger_info().get_voters(&retriever.available_peers)
                    } else {
                        retriever.available_peers.clone()
                    },
                    self.payload_manager.clone(),
                )
                .await?;
            ensure!(blocks.len() == 1, "Expected exactly one certified ancestor block");
            // Extras have no authentication relation to the signed block. Never use them
            // for live ordered recovery, regardless of whether randomness is Some/None.
            let (block, _, _) = blocks.remove(0);
            validate_ordered_ancestor(&block, &retrieve_qc, self.epoch_state.epoch, root.round())?;
            retrieve_qc = block.quorum_cert().clone();
            pending.push(block);
        }
        // Validation reached the trusted local anchor before any fetched material is written.
        while let Some(block) = pending.pop() {
            let block_qc = block.quorum_cert().clone();
            self.insert_single_quorum_cert(block_qc, false)?;
            self.insert_block(block, false).await?;
        }
        self.insert_single_quorum_cert(qc, false)
    }

    /// Check the highest ordered cert sent by peer to see if we're behind and start a fast
    /// forward sync if the committed block doesn't exist in our tree.
    /// It works as follows:
    /// 1. request the gap blocks from the peer (from highest_ledger_info to highest_ordered_cert)
    /// 2. We persist the gap blocks to storage before start sync to ensure we could restart if we
    /// crash in the middle of the sync.
    /// 3. We prune the old tree and replace with a new tree built with the 3-chain.
    async fn sync_to_highest_quorum_cert(
        &self,
        highest_quorum_cert: QuorumCert,
        highest_commit_cert: WrappedLedgerInfo,
        retriever: &mut BlockRetriever,
    ) -> anyhow::Result<()> {
        if !self.need_sync_to_highest_quorum_cert(&highest_quorum_cert) {
            return Ok(());
        }
        // Use max(remote_hcc, local_hcc) as the lower bound for fast_forward_sync.
        // The remote peer's HCC may be stale (lower round than local). If we blindly
        // use it, we would fetch blocks from a range whose parent blocks have already
        // been pruned locally, causing a "Parent block not found" panic.
        let local_hcc = self.highest_commit_cert();
        let effective_commit_cert =
            if local_hcc.commit_info().round() > highest_commit_cert.commit_info().round() {
                local_hcc.as_ref().clone()
            } else {
                highest_commit_cert.clone()
            };
        self.fast_forward_sync(&highest_quorum_cert, &effective_commit_cert, retriever).await?;
        Ok(())
    }

    async fn fast_forward_sync_by_epoch_legacy(
        &self,
        mut retriever: BlockRetriever,
        epoch: u64,
    ) -> anyhow::Result<()> {
        info!("[Fast_Forward_sync] epoch {}", epoch);
        let highest_commit_cert = self.highest_commit_cert();
        let payload_manager = self.payload_manager.clone();
        let storage = self.storage.clone();
        let (blocks, quorum_certs, mut ledger_infos) = retriever
            .retrieve_block_by_epoch(
                epoch,
                highest_commit_cert.commit_info().id(),
                retriever.available_peers.clone(),
                payload_manager.clone(),
            )
            .await?;

        // Drop blocks at or below the local commit root. `retrieve_block_by_epoch`
        // may over-fetch a few blocks past the target (the peer's response batch
        // can extend into the range already pruned locally), which would later
        // cause `rebuild → BlockTree::insert_block` to panic with
        // "Parent block not found". This mirrors the fix pattern in PR #607
        // (max(local_hcc, remote_hcc) in sync_to_highest_quorum_cert) applied
        // to the epoch-change twin path.
        let hcc_round = highest_commit_cert.commit_info().round();
        let (blocks, quorum_certs): (Vec<_>, Vec<_>) = blocks
            .into_iter()
            .zip(quorum_certs.into_iter())
            .filter(|((block, _, _), _)| block.round() > hcc_round)
            .unzip();

        // An epoch-ending LI can commit a suffix after the actual reconfiguration block.
        // Those suffix block numbers belong to the next epoch and may already have
        // randomness in the local DB, which is keyed only by block number. Use the
        // signed epoch boundary rather than the LI's suffix commit block as the limit.
        let epoch_change_block_number = ledger_infos
            .iter()
            .filter(|li| li.ledger_info().epoch() == epoch && li.ledger_info().ends_epoch())
            .max_by_key(|li| li.ledger_info().version())
            .map(|li| {
                li.verify_signatures(retriever.network.validators())?;
                Ok::<_, anyhow::Error>(
                    li.ledger_info()
                        .commit_info()
                        .epoch_block_info()
                        .map(|info| info.block_number)
                        .unwrap_or_else(|| li.ledger_info().block_number()),
                )
            })
            .transpose()?;
        let epoch_change_block_number = if epoch_change_block_number.is_some() {
            epoch_change_block_number
        } else {
            // Older peers can omit the epoch-ending LI from a paged response. If the local
            // node already has the signed boundary, it still lets us distinguish the old
            // epoch's suffix from next-epoch randomness at the same block number.
            let db = storage.consensus_db();
            match db.get_all::<EpochByBlockNumberSchema>() {
                Ok(epoch_boundaries) => {
                    let mut local_boundary = None;
                    for (block_number, stored_epoch) in epoch_boundaries {
                        if stored_epoch != epoch {
                            continue;
                        }
                        match db.get::<LedgerInfoSchema>(&block_number) {
                            Ok(Some(li))
                                if li.ledger_info().epoch() == epoch &&
                                    li.ledger_info().ends_epoch() &&
                                    li.ledger_info()
                                        .commit_info()
                                        .epoch_block_info()
                                        .is_some_and(|info| {
                                            info.block_number == block_number
                                        }) &&
                                    li.verify_signatures(retriever.network.validators())
                                        .is_ok() =>
                            {
                                local_boundary = Some(block_number);
                                break;
                            }
                            Ok(_) => {}
                            Err(error) => warn!(
                                epoch = epoch,
                                block_number = block_number,
                                error = ?error,
                                "Failed to read local epoch boundary LI"
                            ),
                        }
                    }
                    local_boundary
                }
                Err(error) => {
                    warn!(epoch = epoch, error = ?error, "Failed to read local epoch boundaries");
                    None
                }
            }
        };

        if blocks.is_empty() {
            info!(
                "[Fast_Forward_sync] all fetched blocks at or below local HCC round {}, nothing to sync",
                hcc_round
            );
            let latest_li = ledger_infos
                .iter()
                .filter(|ledger_info| ledger_info.ledger_info().ends_epoch())
                .max_by_key(|ledger_info| ledger_info.ledger_info().version())
                .ok_or_else(|| {
                    anyhow!(
                        "No epoch-ending ledger info available to resume completed epoch {}",
                        epoch
                    )
                })?;
            self.send_committed_epoch_change(&retriever, latest_li).await?;
            return Ok(());
        }

        for (i, (block, _, _)) in blocks.iter().enumerate() {
            assert_eq!(block.id(), quorum_certs[i].certified_block().id());
            if let Some(payload) = block.payload() {
                payload_manager.prefetch_payload_data(payload, block.timestamp_usecs());
            }
        }
        let block_numbers = blocks
            .iter()
            .filter(|(_, block_number, _)| block_number.is_some())
            .map(|(block, block_number, _)| (block.epoch(), block_number.unwrap(), block.id()))
            .collect::<Vec<(u64, u64, HashValue)>>();
        storage.save_tree(
            blocks.iter().map(|(block, _, _)| block.clone()).collect(),
            quorum_certs,
            block_numbers,
        )?;
        storage.consensus_db().put_randomness(&legacy_epoch_randomness_to_persist(
            blocks
                .iter()
                .map(|(_, block_number, randomness)| (*block_number, randomness.as_deref())),
            epoch_change_block_number,
        ))?;

        if ledger_infos.is_empty() {
            info!(
                "[Fast_Forward_sync] no ledger_infos returned, skipping rebuild (epoch {})",
                epoch
            );
            return Ok(());
        }

        ledger_infos.reverse();
        let mut ledger_info_batch = SchemaBatch::new();
        for ledger_info in &ledger_infos {
            storage
                .consensus_db()
                .ledger_db
                .metadata_db()
                .put_ledger_info(ledger_info, &mut ledger_info_batch)?;
        }
        storage.consensus_db().ledger_db.metadata_db().write_schemas(ledger_info_batch)?;

        let (root, blocks, quorum_certs) =
            match storage.start(false, ledger_infos.last().unwrap().ledger_info().epoch()).await {
                LivenessStorageData::FullRecoveryData(recovery_data) => recovery_data,
                _ => panic!("Failed to construct recovery data after fast forward sync"),
            }
            .take();
        storage.consensus_db().ledger_db.metadata_db().update_latest_ledger_info();

        self.rebuild(root, blocks, quorum_certs).await;

        let latest_li = ledger_infos.last().unwrap();
        if latest_li.ledger_info().ends_epoch() {
            self.send_committed_epoch_change(&retriever, latest_li).await?;
        }
        Ok(())
    }

    pub async fn fast_forward_sync(
        &self,
        highest_quorum_cert: &QuorumCert,
        highest_commit_cert: &WrappedLedgerInfo,
        retriever: &mut BlockRetriever,
    ) -> anyhow::Result<()> {
        info!(
            LogSchema::new(LogEvent::StateSync).remote_peer(retriever.preferred_peer),
            "Start block sync to commit cert: {}, quorum cert: {}",
            highest_commit_cert,
            highest_quorum_cert,
        );

        // we fetch the blocks from
        let num_blocks = highest_quorum_cert.certified_block().round() -
            highest_commit_cert.ledger_info().ledger_info().round() +
            1;

        // although unlikely, we might wrap num_blocks around on a 32-bit machine
        assert!(num_blocks < std::usize::MAX as u64);

        BLOCKS_FETCHED_FROM_NETWORK_WHILE_FAST_FORWARD_SYNC.inc_by(num_blocks);
        let (mut blocks, _, mut ledger_infos) = retriever
            .retrieve_blocks_in_range(
                highest_quorum_cert.certified_block().id(),
                num_blocks,
                highest_commit_cert.commit_info().id(),
                if self.is_validator {
                    highest_quorum_cert.ledger_info().get_voters(&retriever.available_peers)
                } else {
                    retriever.available_peers.clone()
                },
                self.payload_manager.clone(),
            )
            .await?;

        assert_eq!(
            blocks.first().expect("blocks are empty").0.id(),
            highest_quorum_cert.certified_block().id(),
            "Expecting in the retrieval response, first block should be {}, but got {}",
            highest_quorum_cert.certified_block().id(),
            blocks.first().expect("blocks are empty").0.id(),
        );

        let mut quorum_certs = vec![highest_quorum_cert.clone()];
        quorum_certs.extend(
            blocks.iter().take(blocks.len() - 1).map(|(block, _, _)| block.quorum_cert().clone()),
        );
        assert_eq!(blocks.len(), quorum_certs.len());
        info!("[FastForwardSync] Fetched {} blocks. Requested num_blocks {}. Initial block hash {:?}, target block hash {:?}",
            blocks.len(), num_blocks, highest_quorum_cert.certified_block().id(), highest_commit_cert.commit_info().id()
        );
        for (i, (block, _, _)) in blocks.iter().enumerate() {
            assert_eq!(block.id(), quorum_certs[i].certified_block().id());
        }
        let block_numbers = blocks
            .iter()
            .filter(|(_, block_number, _)| block_number.is_some())
            .map(|(block, block_number, _)| (block.epoch(), block_number.unwrap(), block.id()))
            .collect::<Vec<(u64, u64, HashValue)>>();
        self.storage.save_tree(
            blocks.iter().map(|(block, _, _)| block.clone()).collect(),
            quorum_certs.clone(),
            block_numbers,
        )?;
        self.storage.consensus_db().put_randomness(
            &blocks
                .iter()
                .filter(|(_, _, randomness)| randomness.is_some())
                .map(|(_, block_number, randomness)| {
                    (block_number.unwrap(), randomness.as_ref().unwrap().clone())
                })
                .collect(),
        )?;
        if ledger_infos.is_empty() {
            info!("[FastForwardSync] no ledger_infos returned, skipping rebuild");
            return Ok(());
        }

        ledger_infos.reverse();
        let mut ledger_info_batch = SchemaBatch::new();
        for ledger_info in &ledger_infos {
            self.storage
                .consensus_db()
                .ledger_db
                .metadata_db()
                .put_ledger_info(ledger_info, &mut ledger_info_batch)?;
        }
        self.storage.consensus_db().ledger_db.metadata_db().write_schemas(ledger_info_batch)?;
        self.storage.consensus_db().ledger_db.metadata_db().update_latest_ledger_info();
        // we do not need to update block_tree.highest_commit_decision_ledger_info here
        // because the block_tree is going to rebuild itself.
        blocks.reverse();
        quorum_certs.reverse();
        if !self.is_validator {
            self.append_blocks_for_sync(blocks, quorum_certs).await;
        } else {
            let target = highest_commit_cert.ledger_info();
            info!(
                "[FastForwardSync] validator reset and rebuild to commit round {}, block {}",
                target.commit_info().round(),
                target.commit_info().id(),
            );
            self.execution_client.reset(target).await?;

            let (root, blocks, quorum_certs) = match self
                .storage
                .start(false, ledger_infos.last().unwrap().ledger_info().epoch())
                .await
            {
                LivenessStorageData::FullRecoveryData(recovery_data) => recovery_data,
                _ => panic!("Failed to construct recovery data after fast forward sync"),
            }
            .take();
            self.storage.consensus_db().ledger_db.metadata_db().update_latest_ledger_info();

            self.rebuild(root, blocks, quorum_certs).await;
        }
        let latest_li = ledger_infos.last().unwrap();
        if latest_li.ledger_info().ends_epoch() &&
            self.is_epoch_change_li_boundary_locally_committed(latest_li)
        {
            retriever
                .network
                .send_epoch_change(EpochChangeProof::new(
                    vec![latest_li.clone()],
                    /* more = */ false,
                ))
                .await;
        }
        Ok(())
    }

    /// Fast forward in the decoupled-execution pipeline if the block exists there
    async fn sync_to_highest_commit_cert(
        &self,
        highest_commit_cert: WrappedLedgerInfo,
        retriever: &mut BlockRetriever,
    ) -> anyhow::Result<()> {
        let ledger_info = highest_commit_cert.ledger_info();

        // Check if there are blocks missing randomness on the path
        let (has_missing_randomness, sync_from_cert_opt) =
            self.find_missing_randomness_block_on_path(ledger_info);

        info!(
            "find_missing_randomness_block_on_path result: has_missing_randomness={}, sync_from_cert_round={:?}, highest_ordered_round={}, highest_commit_round={}, ledger_info_round={}",
            has_missing_randomness,
            sync_from_cert_opt.as_ref().map(|cert| cert.ledger_info().commit_info().round()),
            self.highest_ordered_cert().commit_info().round(),
            self.highest_commit_cert().commit_info().round(),
            ledger_info.commit_info().round()
        );

        // Step 1: If the block already exists between commit root and ordered root,
        // send a commit decision to buffer_manager to unblock the commit pipeline.
        if self.commit_root().round() < ledger_info.commit_info().round() &&
            self.block_exists(ledger_info.commit_info().id()) &&
            self.ordered_root().round() >= ledger_info.commit_info().round()
        {
            info!("sync_to_highest_commit_cert: block exists between commit root and ordered root {:?}, {:?}", self.commit_root().round(), ledger_info.commit_info().round());
            let proof = ledger_info.clone();
            let network = retriever.network.clone();
            tokio::spawn(async move { network.send_commit_proof(proof).await });
        }

        // Step 2: If blocks are missing, sync them
        if self.ordered_root().round() < ledger_info.commit_info().round() &&
            !self.block_exists(ledger_info.commit_info().id()) ||
            has_missing_randomness
        {
            // Determine sync start point: use the check result if available, otherwise use
            // highest_commit_cert
            let sync_from_cert = sync_from_cert_opt.unwrap_or_else(|| self.highest_commit_cert());

            if sync_from_cert.commit_info().round() < ledger_info.commit_info().round() {
                // if the block doesnt exist after ordered root
                let highest_commit_cert_qc =
                    highest_commit_cert.clone().into_quorum_cert(self.order_vote_enabled).unwrap();
                self.fast_forward_sync(&highest_commit_cert_qc, &sync_from_cert, retriever).await?;
            }
        }
        Ok(())
    }

    /// Retrieve a n chained blocks from the block store starting from
    /// an initial parent id, returning with <n (as many as possible) if
    /// id or its ancestors can not be found.
    ///
    /// The current version of the function is not really async, but keeping it this way for
    /// future possible changes.
    pub async fn process_block_retrieval(
        &self,
        request: IncomingBlockRetrievalRequest,
    ) -> anyhow::Result<()> {
        fail_point!("consensus::process_block_retrieval", |_| {
            Err(anyhow::anyhow!("Injected error in process_block_retrieval"))
        });
        let mut blocks = vec![];
        let mut quorum_certs = vec![];
        let mut status = BlockRetrievalStatus::Succeeded;

        // Step 1: Determine the retrieval epoch and starting block ID
        // If epoch is specified in the request:
        //   - If block_id is not zero, use the specified epoch and block_id
        //   - If block_id is zero, find the last block of that epoch as the starting point
        // If epoch is not specified, use the current ordered root's epoch
        let (retrieval_epoch, mut id) = if let Some(epoch) = request.req.epoch() {
            if request.req.block_id() != HashValue::zero() {
                // Use the epoch and block_id specified in the request
                (epoch, request.req.block_id())
            } else {
                // block_id is zero, need to find the last block of this epoch
                // Find the block number corresponding to this epoch
                let all_epoch_blocks =
                    self.storage.consensus_db().get_all::<EpochByBlockNumberSchema>().map_err(
                        |e| anyhow::anyhow!("Failed to get epoch by block number: {:?}", e),
                    )?;
                let target_block_number = all_epoch_blocks
                    .into_iter()
                    .find(|(_, eppch_)| *eppch_ == epoch)
                    .map(|(block_number, _)| block_number)
                    .ok_or_else(|| {
                        anyhow::anyhow!("Cannot find block number for epoch {}", epoch)
                    })?;

                // Get the ledger info to find the end block ID
                let wrapped_ledger_info = self
                    .storage
                    .consensus_db()
                    .get::<LedgerInfoSchema>(&target_block_number)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to get ledger info for block number {}: {:?}",
                            target_block_number,
                            e
                        )
                    })?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Ledger info not found for block number {}",
                            target_block_number
                        )
                    })?;
                let end_block_id = wrapped_ledger_info.ledger_info().consensus_block_id();

                // Find the quorum cert for the end block in this epoch
                let start_key = (epoch, HashValue::zero());
                let end_key = (epoch, HashValue::new([u8::MAX; HashValue::LENGTH]));
                let qc_range =
                    self.storage.consensus_db().get_qc_range(&start_key, &end_key).map_err(
                        |e| anyhow::anyhow!("Failed to get QC range for epoch {}: {:?}", epoch, e),
                    )?;
                let qc = qc_range
                    .into_iter()
                    .find(|qc| qc.commit_info().id() == end_block_id)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Cannot find QC for end block id {} in epoch {}",
                            end_block_id,
                            epoch
                        )
                    })?
                    .clone();

                // Get the block corresponding to the QC
                let block = self
                    .storage
                    .consensus_db()
                    .get_block(epoch, qc.certified_block().id())
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to get block for QC certified block {}: {:?}",
                            qc.certified_block().id(),
                            e
                        )
                    })?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Block not found for QC certified block {}",
                            qc.certified_block().id()
                        )
                    })?;

                // Get randomness if it exists for this block
                let randomness = match block.block_number() {
                    Some(block_number) => {
                        self.storage.consensus_db().get_randomness(block_number).map_err(|e| {
                            anyhow::anyhow!(
                                "Failed to get randomness for block number {}: {:?}",
                                block_number,
                                e
                            )
                        })?
                    }
                    None => None,
                };

                // Add the initial block and QC to the result
                quorum_certs.push(qc);
                blocks.push((block.clone(), block.block_number(), randomness));

                // Get the start block_id (consensus_block_id of the last block in this epoch)
                let start_wrapped_ledger_info = self
                    .storage
                    .consensus_db()
                    .get::<LedgerInfoSchema>(&target_block_number)
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to get ledger info for start block: {:?}", e)
                    })?
                    .ok_or_else(|| anyhow::anyhow!("Ledger info not found for start block"))?;
                (epoch, start_wrapped_ledger_info.ledger_info().consensus_block_id())
            }
        } else {
            // No epoch specified, use the current ordered root's epoch
            (self.ordered_root().epoch(), request.req.block_id())
        };
        // Log the retrieval parameters
        let target_block_id_str = request
            .req
            .target_block_id()
            .map(|id| id.to_string())
            .unwrap_or_else(|| "None".to_string());
        info!(
            "process_block_retrieval origin_block_id {}, target_block_id {}, retrieval_epoch {}",
            request.req.block_id(),
            target_block_id_str,
            retrieval_epoch
        );

        // Step 2: Retrieve blocks along the parent chain
        // Continue retrieving blocks until we reach the requested number or encounter a termination
        // condition
        while (blocks.len() as u64) < request.req.num_blocks() {
            let mut parent_id = HashValue::zero();
            let mut parent_is_genesis_block = false;

            // Try to get the block from memory first (faster)
            if let Some(executed_block) = self.get_block(id) {
                // Get the quorum cert for this block
                let qc = match self.get_quorum_cert_for_block(id) {
                    Some(qc) => qc,
                    None => {
                        info!("Cannot find quorum cert for block id {}", id);
                        status = BlockRetrievalStatus::QuorumCertNotFound;
                        break;
                    }
                };
                // Check if parent is the genesis block (round == 0 indicates genesis or epoch
                // boundary)
                parent_is_genesis_block = qc.vote_data().parent().id() != HashValue::zero() &&
                    qc.vote_data().parent().round() == 0;
                quorum_certs.push((*qc).clone());

                // Get randomness if available (for randomness-enabled blocks)
                let randomness = match executed_block.block().block_number() {
                    Some(block_number) => {
                        self.storage.consensus_db().get_randomness(block_number).unwrap_or_else(
                            |e| {
                                warn!(
                                    "Failed to get randomness for block number {}: {:?}",
                                    block_number, e
                                );
                                None
                            },
                        )
                    }
                    None => None,
                };
                blocks.push((
                    executed_block.block().clone(),
                    executed_block.block().block_number(),
                    randomness,
                ));
                parent_id = executed_block.parent_id();
            } else if let Ok(Some(executed_block)) =
                // Block not in memory, try to get from database
                self.storage.consensus_db().get_block(retrieval_epoch, id)
            {
                // Get the quorum cert from database
                let qc = match self.storage.consensus_db().get_qc(retrieval_epoch, id) {
                    Ok(Some(qc)) => qc,
                    Ok(None) => {
                        info!(
                            "Cannot find quorum cert for block id {} in epoch {}",
                            id, retrieval_epoch
                        );
                        status = BlockRetrievalStatus::QuorumCertNotFound;
                        break;
                    }
                    Err(e) => {
                        error!(
                            "Error retrieving quorum cert for block id {} in epoch {}: {:?}",
                            id, retrieval_epoch, e
                        );
                        status = BlockRetrievalStatus::QuorumCertNotFound;
                        break;
                    }
                };
                parent_is_genesis_block = qc.vote_data().parent().id() != HashValue::zero() &&
                    qc.vote_data().parent().round() == 0;
                quorum_certs.push(qc);

                // Get randomness if available
                let randomness = match executed_block.block_number() {
                    Some(block_number) => {
                        self.storage.consensus_db().get_randomness(block_number).unwrap_or_else(
                            |e| {
                                warn!(
                                    "Failed to get randomness for block number {}: {:?}",
                                    block_number, e
                                );
                                None
                            },
                        )
                    }
                    None => {
                        warn!("Block {} has no block number", id);
                        None
                    }
                };
                blocks.push((executed_block.clone(), executed_block.block_number(), randomness));
                parent_id = executed_block.parent_id();
            } else {
                // Block not found in either memory or database
                info!("Cannot find the block id {}", id);
                status = BlockRetrievalStatus::NotEnoughBlocks;
                break;
            }

            // Check termination conditions:
            // 1. We've reached the target block ID (if specified)
            // 2. We've reached the last block (round == 0)
            if request.req.match_target_id(id) || parent_is_genesis_block {
                status = BlockRetrievalStatus::SucceededWithTarget;
                break;
            }

            // Move to the parent block for the next iteration
            id = parent_id;
        }

        // Step 3: Collect ledger infos for the range covered by the returned QCs.
        // Block retrieval walks from a block to its parents and returns each block's own QC.
        // The first returned block's QC usually commits its parent, not the first block itself,
        // so returning LIs up to the first block can make the consumer observe an epoch-change
        // LI before it has enough QCs to recover that epoch-change block.
        let block_numbers_by_id = blocks
            .iter()
            .filter_map(|(block, _, _)| block.block_number().map(|num| (block.id(), num)))
            .collect::<std::collections::HashMap<_, _>>();
        let committed_block_numbers = quorum_certs
            .iter()
            .filter_map(|qc| block_numbers_by_id.get(&qc.commit_info().id()).copied());
        let lower = committed_block_numbers.clone().min().unwrap_or(0);
        let upper = committed_block_numbers.max().map(|num| num + 1).unwrap_or(0);

        // Fetch ledger infos only for blocks that this response's QCs can commit.
        let mut ledger_infos = vec![];
        if upper != 0 {
            ledger_infos = self
                .storage
                .consensus_db()
                .ledger_db
                .metadata_db()
                .get_ledger_infos_by_range((lower, upper))
                .unwrap_or_else(|e| {
                    error!("Failed to get ledger infos by range ({}, {}): {}", lower, upper, e);
                    vec![]
                });
            // Filter ledger infos by retrieval_epoch
            ledger_infos.retain(|ledger_info| ledger_info.ledger_info().epoch() == retrieval_epoch);
            // Reverse to get them in ascending order
            ledger_infos.reverse();
        }

        // Step 4: Build and send the response
        info!("process block retrieval done. status={:?}, block size={}", status, blocks.len());
        let response =
            Box::new(BlockRetrievalResponse::new(status, blocks, quorum_certs, ledger_infos));
        let response_bytes =
            request.protocol.to_bytes(&ConsensusMsg::BlockRetrievalResponse(response))?;
        request
            .response_sender
            .send(Ok(response_bytes.into()))
            .map_err(|_| anyhow::anyhow!("Failed to send block retrieval response"))
    }
}

#[cfg(test)]
mod tests {
    use super::legacy_epoch_randomness_to_persist;
    use crate::consensusdb::ConsensusDB;
    use gaptos::aptos_temppath::TempPath;
    use std::path::PathBuf;

    #[test]
    fn ordered_fetch_rejects_wrong_anchor_epoch_and_committed_range() {
        use super::validate_ordered_ancestor;
        use aptos_consensus_types::{
            block::{Block, block_test_utils::{certificate_for_genesis, gen_test_certificate}},
            common::Payload,
            pipelined_block::PipelinedBlock,
        };
        use gaptos::aptos_types::validator_signer::ValidatorSigner;
        let signer = ValidatorSigner::random(None);
        let first = PipelinedBlock::new_ordered(Block::new_proposal(
            Payload::empty(false, true), 1, 1, certificate_for_genesis(), &signer, vec![],
        ).unwrap());
        let certificate = gen_test_certificate(
            &[signer.clone()], first.block_info(), first.quorum_cert().certified_block().clone(), None,
        );
        let second = Block::new_proposal(
            Payload::empty(false, true), 2, 2, certificate.clone(), &signer, vec![],
        ).unwrap();
        assert!(validate_ordered_ancestor(first.block(), &certificate, first.epoch(), 0).is_ok());
        assert!(validate_ordered_ancestor(&second, &certificate, first.epoch(), 0).is_err());
        assert!(validate_ordered_ancestor(first.block(), &certificate, first.epoch() + 1, 0).is_err());
        assert!(validate_ordered_ancestor(first.block(), &certificate, first.epoch(), first.round()).is_err());
    }

    #[test]
    fn legacy_epoch_suffix_randomness_does_not_overwrite_next_epoch() {
        let tmp_dir = TempPath::new();
        let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());
        let boundary = 10;
        db.put_randomness(&vec![(boundary + 1, b"next epoch".to_vec())]).unwrap();

        let old_boundary_randomness = b"old boundary";
        let old_suffix_randomness = b"old suffix";
        let to_persist = legacy_epoch_randomness_to_persist(
            [
                (Some(boundary), Some(&old_boundary_randomness[..])),
                (Some(boundary + 1), Some(&old_suffix_randomness[..])),
            ]
            .into_iter(),
            Some(boundary),
        );
        db.put_randomness(&to_persist).unwrap();

        assert_eq!(db.get_randomness(boundary).unwrap(), Some(old_boundary_randomness.to_vec()));
        assert_eq!(db.get_randomness(boundary + 1).unwrap(), Some(b"next epoch".to_vec()));
    }
}

/// BlockRetriever is used internally to retrieve blocks
pub struct BlockRetriever {
    network_id: NetworkId,
    network: Arc<NetworkSender>,
    preferred_peer: Author,
    available_peers: Vec<AccountAddress>,
    max_blocks_to_request: u64,
    pending_blocks: Arc<Mutex<PendingBlocks>>,
}

impl BlockRetriever {
    pub fn new(
        network_id: NetworkId,
        network: Arc<NetworkSender>,
        preferred_peer: Author,
        available_peers: Vec<AccountAddress>,
        max_blocks_to_request: u64,
        pending_blocks: Arc<Mutex<PendingBlocks>>,
    ) -> Self {
        Self {
            network_id,
            network,
            preferred_peer,
            available_peers,
            max_blocks_to_request,
            pending_blocks,
        }
    }

    async fn retrieve_block_for_id_chunk(
        &mut self,
        block_id: HashValue,
        target_block_id: HashValue,
        retrieve_batch_size: u64,
        mut peers: Vec<AccountAddress>,
        epoch: Option<u64>,
    ) -> anyhow::Result<BlockRetrievalResponse> {
        let mut failed_attempt = 0_u32;
        let mut cur_retry = 0;

        let num_retries = NUM_RETRIES;
        let request_num_peers = NUM_PEERS_PER_RETRY;
        let retry_interval = Duration::from_millis(RETRY_INTERVAL_MSEC);
        let rpc_timeout = Duration::from_millis(RPC_TIMEOUT_MSEC);

        monitor!("retrieve_block_for_id_chunk", {
            let mut interval = time::interval(retry_interval);
            let mut futures = FuturesUnordered::new();
            let request = if let Some(epoch) = epoch {
                BlockRetrievalRequest::new_with_epoch(
                    block_id,
                    retrieve_batch_size,
                    target_block_id,
                    epoch,
                )
            } else {
                BlockRetrievalRequest::new_with_target_block_id(
                    block_id,
                    retrieve_batch_size,
                    target_block_id,
                )
            };
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        // send batch request to a set of peers of size request_num_peers (or 1 for the first time)
                        let next_peers = if cur_retry < num_retries {
                            let first_atempt = cur_retry == 0;
                            cur_retry += 1;
                            self.pick_peers(
                                first_atempt,
                                &mut peers,
                                if first_atempt { 1 } else {request_num_peers}
                            )
                        } else {
                            Vec::new()
                        };

                        if next_peers.is_empty() && futures.is_empty() {
                            bail!("Couldn't fetch block")
                        }

                        for peer in next_peers {
                            info!(
                                LogSchema::new(LogEvent::RetrieveBlock).remote_peer(peer),
                                block_id = block_id,
                                "Fetching {} blocks, retry {}, failed attempts {}",
                                retrieve_batch_size,
                                cur_retry,
                                failed_attempt
                            );
                            let remote_peer = peer;
                            let future = self.network.request_block(
                                request.clone(),
                                PeerNetworkId::new(self.network_id, peer),
                                rpc_timeout,
                            );
                            futures.push(async move { (remote_peer, future.await) }.boxed());
                        }
                    }
                    Some((peer, response)) = futures.next() => {
                        match response {
                            Ok(result) => return Ok(result),
                            e => {
                                warn!(
                                    remote_peer = peer,
                                    block_id = block_id,
                                    "{:?}, Failed to fetch block",
                                    e,
                                );
                                failed_attempt += 1;
                            },
                        }
                    },
                }
            }
        })
    }

    /// Retrieve n blocks for given block_id from peers
    ///
    /// Returns Result with Vec that if succeeded. This method will
    /// continue until the quorum certificate members all fail to return the missing chain.
    ///
    /// The first attempt of block retrieval will always be sent to preferred_peer to allow the
    /// leader to drive quorum certificate creation The other peers from the quorum certificate
    /// will be randomly tried next.  If all members of the quorum certificate are exhausted, an
    /// error is returned
    async fn retrieve_block_for_id(
        &mut self,
        block_id: HashValue,
        target_block_id: HashValue,
        peers: Vec<AccountAddress>,
        num_blocks: u64,
        payload_manager: Arc<dyn TPayloadManager>,
        epoch: Option<u64>,
    ) -> anyhow::Result<(
        Vec<(Block, Option<u64>, Option<Vec<u8>>)>,
        Vec<QuorumCert>,
        Vec<LedgerInfoWithSignatures>,
    )> {
        info!("Retrieving blocks starting from {}, the total number is {}", block_id, num_blocks);
        let mut progress = 0;
        let mut last_block_id = block_id;
        let mut result_blocks = vec![];
        let mut ledger_infos = vec![];
        let mut quorum_certs = vec![];
        let mut retrieve_batch_size = self.max_blocks_to_request;
        if peers.is_empty() {
            bail!("Failed to fetch block {}: no peers available", block_id);
        }
        while progress < num_blocks {
            // in case this is the last retrieval
            retrieve_batch_size = min(retrieve_batch_size, num_blocks - progress);

            info!(
                "Retrieving chunk: {} blocks starting from {}, original start {}",
                retrieve_batch_size, last_block_id, block_id
            );

            let response = self
                .retrieve_block_for_id_chunk(
                    last_block_id,
                    target_block_id,
                    retrieve_batch_size,
                    peers.clone(),
                    epoch,
                )
                .await;
            match response {
                Ok(result) if matches!(result.status(), BlockRetrievalStatus::Succeeded) => {
                    // extend the result blocks
                    let batch = result.blocks().clone();
                    for (block, _, _) in batch.iter() {
                        if let Some(payload) = block.payload() {
                            payload_manager.prefetch_payload_data(payload, block.timestamp_usecs());
                        }
                    }
                    progress += batch.len() as u64;
                    last_block_id = batch.last().expect("Batch should not be empty").0.parent_id();
                    CUR_BLOCK_SYNC_BLOCK_SUM_GAUGE.with_label_values(&[]).add(batch.len() as i64);
                    result_blocks.extend(batch);
                    ledger_infos.extend(result.ledger_infos().clone());
                    quorum_certs.extend(result.quorum_certs().clone());
                }
                Ok(result)
                    if matches!(result.status(), BlockRetrievalStatus::SucceededWithTarget) =>
                {
                    // if we found the target, end the loop
                    let batch = result.blocks().clone();
                    for (block, _, _) in batch.iter() {
                        if let Some(payload) = block.payload() {
                            payload_manager.prefetch_payload_data(payload, block.timestamp_usecs());
                        }
                    }
                    CUR_BLOCK_SYNC_BLOCK_SUM_GAUGE.with_label_values(&[]).add(batch.len() as i64);
                    result_blocks.extend(batch);
                    ledger_infos.extend(result.ledger_infos().clone());
                    quorum_certs.extend(result.quorum_certs().clone());
                    break;
                }
                _e => {
                    bail!(
                        "Failed to fetch block {}, for original start {}",
                        last_block_id,
                        block_id,
                    );
                }
            }
        }
        Ok((result_blocks, quorum_certs, ledger_infos))
    }

    /// Retrieves all blocks, quorum certificates, and ledger infos for a given epoch from peers.
    ///
    /// This function first attempts to retrieve a batch of blocks for the specified epoch using
    /// `retrieve_block_for_id_chunk`. If more blocks are needed, it continues to fetch the
    /// remaining chain using `retrieve_block_for_id`. For each block, it prefetches the payload
    /// data if present. The function accumulates all blocks, quorum certificates, and ledger
    /// infos into vectors and returns them as a tuple.
    ///
    /// # Arguments
    /// * `epoch` - The epoch to retrieve blocks for.
    /// * `target_block_id` - The target block id to stop retrieval.
    /// * `peers` - The list of peer addresses to fetch blocks from.
    /// * `payload_manager` - The payload manager used to prefetch payload data.
    ///
    /// # Returns
    /// * `Ok((blocks, quorum_certs, ledger_infos))` on success, containing all retrieved data.
    /// * `Err` if the retrieval fails at any step.
    async fn retrieve_block_by_epoch(
        &mut self,
        epoch: u64,
        target_block_id: HashValue,
        peers: Vec<AccountAddress>,
        payload_manager: Arc<dyn TPayloadManager>,
    ) -> anyhow::Result<(
        Vec<(Block, Option<u64>, Option<Vec<u8>>)>,
        Vec<QuorumCert>,
        Vec<LedgerInfoWithSignatures>,
    )> {
        let mut result_blocks = vec![];
        let mut ledger_infos = vec![];
        let mut quorum_certs = vec![];
        let response = self
            .retrieve_block_for_id_chunk(
                HashValue::zero(),
                target_block_id,
                self.max_blocks_to_request,
                peers.clone(),
                Some(epoch),
            )
            .await;
        match response {
            Ok(result) if matches!(result.status(), BlockRetrievalStatus::Succeeded) => {
                let batch = result.blocks().clone();
                for (block, _, _) in batch.iter() {
                    if let Some(payload) = block.payload() {
                        payload_manager.prefetch_payload_data(payload, block.timestamp_usecs());
                    }
                }
                let last_block_id = batch.last().expect("Batch should not be empty").0.parent_id();
                result_blocks.extend(batch);
                ledger_infos.extend(result.ledger_infos().clone());
                quorum_certs.extend(result.quorum_certs().clone());
                let (mut other_blocks, mut other_quorum_certs, mut other_ledger_infos) = self
                    .retrieve_block_for_id(
                        last_block_id,
                        target_block_id,
                        peers,
                        u64::MAX,
                        payload_manager,
                        Some(epoch),
                    )
                    .await?;

                result_blocks.append(&mut other_blocks);
                ledger_infos.append(&mut other_ledger_infos);
                quorum_certs.append(&mut other_quorum_certs);
            }
            Ok(result) if matches!(result.status(), BlockRetrievalStatus::SucceededWithTarget) => {
                // if we found the target, end the loop
                let batch = result.blocks().clone();
                for (block, _, _) in batch.iter() {
                    if let Some(payload) = block.payload() {
                        payload_manager.prefetch_payload_data(payload, block.timestamp_usecs());
                    }
                }
                result_blocks.extend(batch);
                ledger_infos.extend(result.ledger_infos().clone());
                quorum_certs.extend(result.quorum_certs().clone());
            }
            e => {
                bail!("Failed to fetch epoch {} {:?}", epoch, e);
            }
        }
        Ok((result_blocks, quorum_certs, ledger_infos))
    }

    /// Retrieve chain of n blocks for given QC
    async fn retrieve_blocks_in_range(
        &mut self,
        initial_block_id: HashValue,
        num_blocks: u64,
        target_block_id: HashValue,
        peers: Vec<AccountAddress>,
        payload_manager: Arc<dyn TPayloadManager>,
    ) -> anyhow::Result<(
        Vec<(Block, Option<u64>, Option<Vec<u8>>)>,
        Vec<QuorumCert>,
        Vec<LedgerInfoWithSignatures>,
    )> {
        BLOCKS_FETCHED_FROM_NETWORK_IN_BLOCK_RETRIEVER.inc_by(num_blocks);
        self.retrieve_block_for_id(
            initial_block_id,
            target_block_id,
            peers,
            num_blocks,
            payload_manager,
            None,
        )
        .await
    }

    fn pick_peer(&self, first_atempt: bool, peers: &mut Vec<AccountAddress>) -> AccountAddress {
        assert!(!peers.is_empty(), "pick_peer on empty peer list");

        if first_atempt {
            // remove preferred_peer if its in list of peers
            // (strictly speaking it is not required to be there)
            for i in 0..peers.len() {
                if peers[i] == self.preferred_peer {
                    peers.remove(i);
                    break;
                }
            }
            return self.preferred_peer;
        }

        let peer_idx = thread_rng().gen_range(0, peers.len());
        peers.remove(peer_idx)
    }

    fn pick_peers(
        &self,
        first_atempt: bool,
        peers: &mut Vec<AccountAddress>,
        request_num_peers: usize,
    ) -> Vec<AccountAddress> {
        let mut result = Vec::new();
        while !peers.is_empty() && result.len() < request_num_peers {
            result.push(self.pick_peer(first_atempt && result.is_empty(), peers));
        }
        result
    }
}
