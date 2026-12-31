// Copyright © Aptos Foundation
// Parts of the project are originally copyright © Meta Platforms, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    consensusdb::{
        schema::{epoch_by_block_number::EpochByBlockNumberSchema, ledger_info::LedgerInfoSchema},
        ConsensusDB,
    },
    epoch_manager::LivenessStorageData,
    error::DbError,
};
use anyhow::{format_err, Result};
use aptos_consensus_types::{
    block::Block, quorum_cert::QuorumCert, timeout_2chain::TwoChainTimeoutCertificate, vote::Vote,
    vote_data::VoteData, wrapped_ledger_info::WrappedLedgerInfo,
};
use async_trait::async_trait;
use block_buffer_manager::get_block_buffer_manager;
use gaptos::{
    aptos_crypto::{
        hash::{CryptoHash, ACCUMULATOR_PLACEHOLDER_HASH},
        HashValue,
    },
    aptos_logger::prelude::*,
    aptos_storage_interface::DbReader,
    aptos_types::{
        aggregate_signature::AggregateSignature,
        block_info::{BlockInfo, Round, GENESIS_ROUND},
        epoch_change::EpochChangeProof,
        ledger_info::{LedgerInfo, LedgerInfoWithSignatures},
        on_chain_config::ValidatorSet,
        proof::TransactionAccumulatorSummary,
        transaction::Version,
    },
};
use itertools::Itertools;
use std::{cmp::max, collections::HashSet, fmt::Debug, sync::Arc};

/// PersistentLivenessStorage is essential for maintaining liveness when a node crashes.
/// Specifically, upon a restart, a correct node will recover.  Even if all nodes crash, liveness is
/// guaranteed.
/// Blocks persisted are proposed but not yet committed.  The committed state is persisted
/// via StateComputer.
#[async_trait]
pub trait PersistentLivenessStorage: Send + Sync {
    /// Persist the blocks and quorum certs into storage atomically.
    fn save_tree(
        &self,
        blocks: Vec<Block>,
        quorum_certs: Vec<QuorumCert>,
        block_numbers: Vec<(u64, u64, HashValue)>,
    ) -> Result<()>;

    /// Delete the corresponding blocks and quorum certs atomically.
    fn prune_tree(&self, block_keys: Vec<(u64, HashValue)>) -> Result<()>;

    /// Persist consensus' state
    fn save_vote(&self, vote: &Vote) -> Result<()>;

    /// Construct data that can be recovered from ledger
    fn recover_from_ledger(&self) -> LedgerRecoveryData;

    /// Construct necessary data to start consensus.
    async fn start(&self, order_vote_enabled: bool, epoch: u64) -> LivenessStorageData;

    /// Persist the highest 2chain timeout certificate for improved liveness - proof for other
    /// replicas to jump to this round
    fn save_highest_2chain_timeout_cert(
        &self,
        highest_timeout_cert: &TwoChainTimeoutCertificate,
    ) -> Result<()>;

    /// Retrieve a epoch change proof for SafetyRules so it can instantiate its
    /// ValidatorVerifier.
    fn retrieve_epoch_change_proof(&self, version: u64) -> Result<EpochChangeProof>;

    /// Returns a handle of the aptosdb.
    fn aptos_db(&self) -> Arc<dyn DbReader>;

    // Returns a handle of the consensus db
    fn consensus_db(&self) -> Arc<ConsensusDB>;

    async fn latest_commit_block_number(&self) -> u64;
}

#[derive(Clone)]
pub struct RootInfo(pub Box<Block>, pub QuorumCert, pub WrappedLedgerInfo, pub WrappedLedgerInfo);

impl Debug for RootInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RootInfo: [block: {}, quorum_cert: {}, ordered_cert: {}, commit_cert: {}]",
            self.0, self.1, self.2, self.3
        )
    }
}

/// LedgerRecoveryData is a subset of RecoveryData that we can get solely from ledger info.
#[derive(Clone)]
pub struct LedgerRecoveryData {
    storage_ledger: LedgerInfoWithSignatures,
}

impl LedgerRecoveryData {
    pub fn new(storage_ledger: LedgerInfoWithSignatures) -> Self {
        LedgerRecoveryData { storage_ledger }
    }

    pub fn committed_round(&self) -> Round {
        self.storage_ledger.commit_info().round()
    }

    fn is_epoch_start_timestamp_only_mismatch(ordered: &BlockInfo, executed: &BlockInfo) -> bool {
        ordered.epoch() == executed.epoch() &&
            ordered.round() == GENESIS_ROUND &&
            executed.round() == GENESIS_ROUND &&
            ordered.id() == executed.id() &&
            ordered.executed_state_id() == executed.executed_state_id() &&
            ordered.version() == executed.version() &&
            ordered.next_epoch_state() == executed.next_epoch_state() &&
            ordered.epoch_block_info() == executed.epoch_block_info() &&
            ordered.timestamp_usecs() != executed.timestamp_usecs()
    }

    /// Finds the root (last committed block) and returns the root block, the QC to the root block
    /// and the ledger info for the root block, return an error if it can not be found.
    ///
    /// We guarantee that the block corresponding to the storage's latest ledger info always exists.
    pub fn find_root(
        &self,
        blocks: &mut Vec<Block>,
        quorum_certs: &mut Vec<QuorumCert>,
        order_vote_enabled: bool,
    ) -> Result<RootInfo> {
        info!("The last committed block id as recorded in storage: {}", self.storage_ledger);

        // We start from the block that storage's latest ledger info, if storage has end-epoch
        // LedgerInfo, we generate the virtual genesis block
        let (root_id, latest_ledger_info_sig) = if self.storage_ledger.ledger_info().ends_epoch() {
            let genesis =
                Block::make_genesis_block_from_ledger_info(self.storage_ledger.ledger_info());
            let genesis_qc = QuorumCert::certificate_for_genesis_from_ledger_info(
                self.storage_ledger.ledger_info(),
                genesis.id(),
            );
            let genesis_ledger_info = genesis_qc.ledger_info().clone();
            let genesis_id = genesis.id();
            blocks.push(genesis);
            quorum_certs.push(genesis_qc);
            (genesis_id, genesis_ledger_info)
        } else {
            (self.storage_ledger.ledger_info().consensus_block_id(), self.storage_ledger.clone())
        };

        // sort by (epoch, round) to guarantee the topological order of parent <- child
        blocks.sort_by_key(|b| (b.epoch(), b.round()));

        let root_idx = blocks
            .iter()
            .position(|block| block.id() == root_id)
            .ok_or_else(|| format_err!("unable to find root: {}", root_id))?;
        let root_block = blocks.remove(root_idx);
        let root_quorum_cert = quorum_certs
            .iter()
            .find(|qc| qc.certified_block().id() == root_block.id())
            .ok_or_else(|| format_err!("No QC found for root: {}", root_id))?
            .clone();

        let (root_ordered_cert, root_commit_cert) = if order_vote_enabled {
            // We are setting ordered_root same as commit_root. As every committed block is also
            // ordered, this is fine. As the block store inserts all the fetched blocks
            // and quorum certs and execute the blocks, the block store
            // updates highest_ordered_cert accordingly.
            let root_ordered_cert =
                WrappedLedgerInfo::new(VoteData::dummy(), latest_ledger_info_sig.clone());
            (root_ordered_cert.clone(), root_ordered_cert)
        } else if self.storage_ledger.ledger_info().ends_epoch() {
            // A persisted child QC may also commit this root. Its vote hash belongs
            // to the child and cannot stand in for the virtual genesis certificate.
            // Use the root QC here and keep the child QC for replay.
            let genesis_proof = root_quorum_cert.into_wrapped_ledger_info();
            (genesis_proof.clone(), genesis_proof)
        } else {
            let root_commit_qc = quorum_certs
                .iter()
                .find(|qc| qc.commit_info().id() == root_block.id())
                .ok_or_else(|| format_err!("No LI found for root: {}", root_id))?
                .clone();
            let root_ordered_cert = root_commit_qc.clone().into_wrapped_ledger_info();
            let root_commit_cert = match root_ordered_cert
                .create_merged_with_executed_state(latest_ledger_info_sig.clone())
            {
                Ok(root_commit_cert) => root_commit_cert,
                Err(error)
                    if Self::is_epoch_start_timestamp_only_mismatch(
                        root_ordered_cert.commit_info(),
                        latest_ledger_info_sig.ledger_info().commit_info(),
                    ) =>
                {
                    warn!(
                        error = ?error,
                        ordered_commit_info = ?root_ordered_cert.commit_info(),
                        executed_commit_info = ?latest_ledger_info_sig.ledger_info().commit_info(),
                        "Tolerating epoch-start root timestamp mismatch during recovery"
                    );
                    WrappedLedgerInfo::new(
                        root_commit_qc.vote_data().clone(),
                        latest_ledger_info_sig,
                    )
                }
                Err(error) => {
                    panic!(
                        "Inconsistent commit proof and evaluation decision, cannot commit block: {error:?}"
                    );
                }
            };
            (root_ordered_cert, root_commit_cert)
        };
        info!("Consensus root block is {}", root_block);

        Ok(RootInfo(Box::new(root_block), root_quorum_cert, root_ordered_cert, root_commit_cert))
    }
}

pub struct RootMetadata {
    pub accu_hash: HashValue,
    pub frozen_root_hashes: Vec<HashValue>,
    pub num_leaves: Version,
}

impl RootMetadata {
    pub fn version(&self) -> Version {
        max(self.num_leaves, 1) - 1
    }

    #[cfg(any(test, feature = "fuzzing"))]
    pub fn new_empty() -> Self {
        Self {
            accu_hash: *gaptos::aptos_crypto::hash::ACCUMULATOR_PLACEHOLDER_HASH,
            frozen_root_hashes: vec![],
            num_leaves: 0,
        }
    }
}

impl From<TransactionAccumulatorSummary> for RootMetadata {
    fn from(summary: TransactionAccumulatorSummary) -> Self {
        Self {
            accu_hash: summary.0.root_hash,
            frozen_root_hashes: summary.0.frozen_subtree_roots,
            num_leaves: summary.0.num_leaves,
        }
    }
}

/// The recovery data constructed from raw consensusdb data, it'll find the root value and
/// blocks that need cleanup or return error if the input data is inconsistent.
pub struct RecoveryData {
    // The last vote message sent by this validator.
    last_vote: Option<Vote>,
    root: RootInfo,
    // 1. the blocks guarantee the topological ordering - parent <- child.
    // 2. all blocks are children of the root.
    blocks: Vec<Block>,
    quorum_certs: Vec<QuorumCert>,
    blocks_to_prune: Option<Vec<HashValue>>,

    // Liveness data
    highest_2chain_timeout_certificate: Option<TwoChainTimeoutCertificate>,
}

impl RecoveryData {
    fn make_placeholder_commit_cert(root_block: &Block) -> WrappedLedgerInfo {
        let commit_info = root_block.gen_block_info(*ACCUMULATOR_PLACEHOLDER_HASH, 0, None);
        let vote_data = VoteData::new(commit_info.clone(), commit_info.clone());
        let li = LedgerInfo::new(commit_info, vote_data.hash());
        WrappedLedgerInfo::new(
            vote_data,
            LedgerInfoWithSignatures::new(li, AggregateSignature::empty()),
        )
    }

    pub fn find_root_by_block_number(
        execution_latest_block_num: u64,
        blocks: &mut Vec<Block>,
        quorum_certs: &mut Vec<QuorumCert>,
        order_vote_enabled: bool,
    ) -> Result<RootInfo> {
        // sort by (epoch, round) to guarantee the topological order of parent <- child
        blocks.sort_by_key(|b| (b.epoch(), b.round()));
        let root_idx = blocks
            .iter()
            .position(|block| match block.block_number() {
                Some(block_number) => block_number == execution_latest_block_num,
                None => false,
            })
            .ok_or_else(|| {
                format_err!("unable to find block_number: {}", execution_latest_block_num)
            })?;
        let root_block = blocks.remove(root_idx);
        let root_quorum_cert = quorum_certs
            .iter()
            .find(|qc| qc.certified_block().id() == root_block.id())
            .ok_or_else(|| format_err!("No QC found for root: {}", root_block.id()))?
            .clone();
        let (root_ordered_cert, root_commit_cert) = if order_vote_enabled {
            let root_ordered_cert =
                WrappedLedgerInfo::new(VoteData::dummy(), root_quorum_cert.ledger_info().clone());
            (root_ordered_cert.clone(), root_ordered_cert)
        } else {
            match quorum_certs.iter().find(|qc| qc.commit_info().id() == root_block.id()) {
                Some(qc) => {
                    let root_ordered_cert = qc.clone().into_wrapped_ledger_info();
                    let root_commit_cert = root_ordered_cert
                        .create_merged_with_executed_state(
                            root_ordered_cert.ledger_info().clone(),
                        )
                        .expect(
                            "Inconsistent commit proof and evaluation decision, cannot commit block",
                        );
                    (root_ordered_cert, root_commit_cert)
                }
                None => {
                    warn!(
                        "No explicit commit LI for root {} (block_number={}), \
                         constructing placeholder commit cert",
                        root_block.id(),
                        execution_latest_block_num,
                    );
                    let placeholder = Self::make_placeholder_commit_cert(&root_block);
                    (placeholder.clone(), placeholder)
                }
            }
        };
        info!("Consensus root block is {}", root_block);
        Ok(RootInfo(Box::new(root_block), root_quorum_cert, root_ordered_cert, root_commit_cert))
    }

    pub fn new(
        last_vote: Option<Vote>,
        ledger_recovery_data: LedgerRecoveryData,
        execution_latest_block_num: u64,
        mut blocks: Vec<Block>,
        mut quorum_certs: Vec<QuorumCert>,
        highest_2chain_timeout_cert: Option<TwoChainTimeoutCertificate>,
        order_vote_enabled: bool,
        has_root: bool,
    ) -> Result<Self> {
        info!("blocks in db: {:?}", blocks.len());
        info!("quorum certs in db: {:?}", quorum_certs.len());

        let root;
        if has_root {
            root = Self::find_root_by_block_number(
                execution_latest_block_num,
                &mut blocks,
                &mut quorum_certs,
                order_vote_enabled,
            )?;
        } else {
            root = ledger_recovery_data.find_root(
                &mut blocks,
                &mut quorum_certs,
                order_vote_enabled,
            )?;
        }
        let blocks_to_prune = Some(vec![]);
        let epoch = root.0.epoch();
        Ok(RecoveryData {
            last_vote: match last_vote {
                Some(v) if v.epoch() == epoch => Some(v),
                _ => None,
            },
            root,
            blocks,
            quorum_certs,
            blocks_to_prune,
            highest_2chain_timeout_certificate: match highest_2chain_timeout_cert {
                Some(tc) if tc.epoch() == epoch => Some(tc),
                _ => None,
            },
        })
    }

    pub fn root_block(&self) -> &Block {
        &self.root.0
    }

    pub fn last_vote(&self) -> Option<Vote> {
        self.last_vote.clone()
    }

    pub fn take(self) -> (RootInfo, Vec<Block>, Vec<QuorumCert>) {
        (self.root, self.blocks, self.quorum_certs)
    }

    pub fn take_blocks_to_prune(&mut self) -> Vec<HashValue> {
        self.blocks_to_prune.take().expect("blocks_to_prune already taken")
    }

    pub fn highest_2chain_timeout_certificate(&self) -> Option<TwoChainTimeoutCertificate> {
        self.highest_2chain_timeout_certificate.clone()
    }

    fn find_blocks_to_prune(
        root_id: HashValue,
        blocks: &mut Vec<Block>,
        quorum_certs: &mut Vec<QuorumCert>,
    ) -> Vec<HashValue> {
        // prune all the blocks that don't have root as ancestor
        let mut tree = HashSet::new();
        let mut to_remove = HashSet::new();
        tree.insert(root_id);
        // assume blocks are sorted by round already
        blocks.retain(|block| {
            if tree.contains(&block.parent_id()) {
                tree.insert(block.id());
                true
            } else {
                to_remove.insert(block.id());
                false
            }
        });
        quorum_certs.retain(|qc| {
            if tree.contains(&qc.certified_block().id()) {
                true
            } else {
                to_remove.insert(qc.certified_block().id());
                false
            }
        });
        to_remove.into_iter().collect()
    }
}

/// The proxy we use to persist data in db storage service via grpc.
pub struct StorageWriteProxy {
    db: Arc<ConsensusDB>,
    aptos_db: Arc<dyn DbReader>,
}

impl StorageWriteProxy {
    pub fn new(db: Arc<ConsensusDB>, aptos_db: Arc<dyn DbReader>) -> Self {
        // let db = Arc::new(ConsensusDB::new(config.storage.dir()));
        StorageWriteProxy { db, aptos_db }
    }
}

#[async_trait]
impl PersistentLivenessStorage for StorageWriteProxy {
    fn save_tree(
        &self,
        blocks: Vec<Block>,
        quorum_certs: Vec<QuorumCert>,
        block_numbers: Vec<(u64, u64, HashValue)>,
    ) -> Result<()> {
        self.db.save_blocks_and_quorum_certificates(blocks, quorum_certs)?;
        self.db.save_block_numbers(block_numbers)?;
        Ok(())
    }

    fn prune_tree(&self, block_keys: Vec<(u64, HashValue)>) -> Result<()> {
        panic!("Can't delete blocks");
        if !block_keys.is_empty() {
            // quorum certs that certified the block_ids will get removed
            self.db.delete_blocks_and_quorum_certificates(block_keys)?;
        }
        Ok(())
    }

    fn save_vote(&self, vote: &Vote) -> Result<()> {
        Ok(self.db.save_vote(bcs::to_bytes(vote)?)?)
    }

    fn recover_from_ledger(&self) -> LedgerRecoveryData {
        let latest_ledger_info =
            self.aptos_db.get_latest_ledger_info().expect("Failed to get latest ledger info.");
        LedgerRecoveryData::new(latest_ledger_info)
    }

    async fn start(&self, order_vote_enabled: bool, epoch: u64) -> LivenessStorageData {
        info!("Start consensus recovery.");
        let latest_block_number = self.latest_commit_block_number().await;
        info!("The execution_latest_block_number is {}, epoch is {}", latest_block_number, epoch);
        let raw_data =
            self.db.get_data(latest_block_number, epoch).expect("unable to recover consensus data");

        let last_vote = raw_data
            .0
            .map(|bytes| bcs::from_bytes(&bytes[..]).expect("unable to deserialize last vote"));

        let highest_2chain_timeout_cert = raw_data.1.map(|b| {
            bcs::from_bytes(&b).expect("unable to deserialize highest 2-chain timeout cert")
        });
        let blocks = raw_data.2;
        let quorum_certs: Vec<_> = raw_data.3;
        let blocks_repr: Vec<String> = blocks.iter().map(|b| format!("\n\t{}", b)).collect();
        info!("The following blocks were restored from ConsensusDB : {}", blocks_repr.concat());
        let qc_repr: Vec<String> = quorum_certs.iter().map(|qc| format!("\n\t{}", qc)).collect();
        info!("The following quorum certs were restored from ConsensusDB: {}", qc_repr.concat());

        // Check if latest_block_number is the last block number of the previous epoch
        let ledger_db_arc = self.db.ledger_db.metadata_db_arc();
        let is_last_block_of_prev_epoch =
            match (&*ledger_db_arc).get::<EpochByBlockNumberSchema>(&latest_block_number) {
                Ok(Some(epoch)) => {
                    info!("block_number {} is last block of epoch {}", latest_block_number, epoch);
                    true
                }
                Ok(None) => false,
                Err(_) => false,
            };

        // Recovery root must match the execution layer's committed height. If execution has not
        // committed any block yet, the ledger root must be genesis even if metadata DB has newer
        // LI.
        let latest_ledger_info = if latest_block_number == 0 {
            LedgerInfoWithSignatures::genesis(
                *ACCUMULATOR_PLACEHOLDER_HASH,
                self.db.validator_set(),
            )
        } else if is_last_block_of_prev_epoch {
            // If it's the last block of previous epoch, get ledger_info from LedgerInfoSchema
            match (&*ledger_db_arc).get::<LedgerInfoSchema>(&latest_block_number) {
                Ok(Some(ledger_info)) => {
                    debug!(
                        "Using ledger_info from LedgerInfoSchema for block {}",
                        latest_block_number
                    );
                    ledger_info
                }
                Ok(None) => {
                    warn!(
                        "LedgerInfo not found in LedgerInfoSchema for block {}, falling back to aptos_db",
                        latest_block_number
                    );
                    self.aptos_db.get_latest_ledger_info().unwrap()
                }
                Err(e) => {
                    warn!(
                        "Failed to read LedgerInfoSchema for block {}: {:?}, falling back to aptos_db",
                        latest_block_number, e
                    );
                    self.aptos_db.get_latest_ledger_info().unwrap()
                }
            }
        } else {
            // Use original method
            self.aptos_db.get_latest_ledger_info().unwrap()
        };
        info!(
            "is_last_block_of_prev_epoch: {}, latest_ledger_info: {:?}, has_root: {}",
            is_last_block_of_prev_epoch, latest_ledger_info, raw_data.4
        );

        let ledger_recovery_data = LedgerRecoveryData::new(latest_ledger_info);
        match RecoveryData::new(
            last_vote,
            ledger_recovery_data,
            latest_block_number,
            blocks,
            quorum_certs,
            highest_2chain_timeout_cert,
            order_vote_enabled,
            raw_data.4,
        ) {
            Ok(initial_data) => {
                // TODO(gravity_lightman)
                // (self as &dyn PersistentLivenessStorage)
                //     .prune_tree(initial_data.take_blocks_to_prune())
                //     .expect("unable to prune dangling blocks during restart");
                if initial_data.last_vote.is_none() {
                    self.db.delete_last_vote_msg().expect("unable to cleanup last vote");
                }
                if initial_data.highest_2chain_timeout_certificate.is_none() {
                    self.db
                        .delete_highest_2chain_timeout_certificate()
                        .expect("unable to cleanup highest 2-chain timeout cert");
                }
                debug!(
                    "Starting up the consensus state machine with recovery data - [last_vote {}], [highest timeout certificate: {}]",
                    initial_data.last_vote.as_ref().map_or("None".to_string(), |v| v.to_string()),
                    initial_data.highest_2chain_timeout_certificate().as_ref().map_or("None".to_string(), |v| v.to_string()),
                );

                LivenessStorageData::FullRecoveryData(initial_data)
            }
            Err(e) => {
                error!(error = ?e, "Failed to construct recovery data");
                panic!(""); // TODO(gravity_lightman)
                            // LivenessStorageData::PartialRecoveryData(ledger_recovery_data)
            }
        }
    }

    fn save_highest_2chain_timeout_cert(
        &self,
        highest_timeout_cert: &TwoChainTimeoutCertificate,
    ) -> Result<()> {
        Ok(self.db.save_highest_2chain_timeout_certificate(bcs::to_bytes(highest_timeout_cert)?)?)
    }

    fn retrieve_epoch_change_proof(&self, version: u64) -> Result<EpochChangeProof> {
        let (_, proofs) =
            self.aptos_db.get_state_proof(version).map_err(DbError::from)?.into_inner();
        Ok(proofs)
    }

    fn aptos_db(&self) -> Arc<dyn DbReader> {
        self.aptos_db.clone()
    }

    fn consensus_db(&self) -> Arc<ConsensusDB> {
        self.db.clone()
    }

    async fn latest_commit_block_number(&self) -> u64 {
        get_block_buffer_manager().latest_commit_block_number().await
    }
}

#[cfg(test)]
mod epoch_root_tests {
    use super::*;
    use aptos_consensus_types::block::block_test_utils::gen_test_certificate;
    use gaptos::aptos_types::validator_verifier::random_validator_verifier;

    #[test]
    fn recovery_uses_epoch_root_certificate_even_when_a_child_commits_the_root() {
        let ledger = LedgerInfo::mock_genesis(None);
        let genesis = Block::make_genesis_block_from_ledger_info(&ledger);
        let canonical = QuorumCert::certificate_for_genesis_from_ledger_info(&ledger, genesis.id());
        let root = canonical.certified_block().clone();
        let (signers, verifier) = random_validator_verifier(1, None, false);
        let child = gen_test_certificate(
            &signers,
            BlockInfo::random_with_epoch(root.epoch(), 1),
            root.clone(),
            Some(root.clone()),
        );
        let recovery = LedgerRecoveryData::new(LedgerInfoWithSignatures::new(
            ledger,
            AggregateSignature::empty(),
        ));
        for order_vote in [false, true] {
            let mut certs = vec![child.clone()];
            let result = recovery.find_root(&mut vec![], &mut certs, order_vote).unwrap();
            assert_eq!(result.0.id(), genesis.id());
            assert_eq!(result.1.certified_block(), &root);
            for proof in [result.2, result.3] {
                assert_eq!(proof.commit_info(), &root);
                proof.verify(&verifier).unwrap();
            }
            assert!(certs.iter().any(|qc| qc.certified_block() == child.certified_block()));
        }
    }

    #[test]
    fn epoch_recovery_sync_info_preserves_child_and_timeout_quorum() {
        use aptos_consensus_types::{
            sync_info::SyncInfo,
            timeout_2chain::{TwoChainTimeout, TwoChainTimeoutWithPartialSignatures},
        };
        let ledger = LedgerInfo::mock_genesis(None);
        let genesis = Block::make_genesis_block_from_ledger_info(&ledger);
        let canonical = QuorumCert::certificate_for_genesis_from_ledger_info(&ledger, genesis.id());
        let root = canonical.certified_block().clone();
        let (signers, verifier) = random_validator_verifier(4, None, false);
        let proposed = BlockInfo::new(
            root.epoch(),
            1,
            HashValue::random(),
            root.executed_state_id(),
            root.version(),
            root.timestamp_usecs() + 1,
            None,
        );
        let child = gen_test_certificate(&signers[..3], proposed, root.clone(), Some(root.clone()));
        child.verify(&verifier).unwrap();
        let timeout = TwoChainTimeout::new(root.epoch(), 2, child.clone());
        let mut partial = TwoChainTimeoutWithPartialSignatures::new(timeout.clone());
        for signer in &signers[..3] {
            partial.add(signer.author(), timeout.clone(), timeout.sign(signer).unwrap());
        }
        let tc = partial.aggregate_signatures(&verifier).unwrap();
        tc.verify(&verifier).unwrap();
        let recovery = LedgerRecoveryData::new(LedgerInfoWithSignatures::new(
            ledger,
            AggregateSignature::empty(),
        ));
        let mut certs = vec![child.clone()];
        let root_info = recovery.find_root(&mut vec![], &mut certs, false).unwrap();
        // A valid child QC still cannot serve as the ordering proof for round zero.
        let wrong = SyncInfo::new_decoupled(
            child.clone(),
            child.into_wrapped_ledger_info(),
            root_info.3.clone(),
            Some(tc.clone()),
        );
        assert!(wrong.verify(&verifier).is_err());

        let sync = SyncInfo::new_decoupled(child, root_info.2, root_info.3, Some(tc));
        assert_eq!(sync.highest_certified_round(), 1);
        assert_eq!(sync.highest_timeout_round(), 2);
        assert_eq!(sync.highest_ordered_round(), 0);
        assert_eq!(sync.highest_commit_round(), 0);
        sync.verify(&verifier).unwrap();
    }
}
