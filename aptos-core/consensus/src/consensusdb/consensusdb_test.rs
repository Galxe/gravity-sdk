// Copyright © Aptos Foundation
// Parts of the project are originally copyright © Meta Platforms, Inc.
// SPDX-License-Identifier: Apache-2.0

use self::schema::dag::NodeSchema;
use super::*;
use crate::dag::{CertifiedNode, Extensions, Node, Vote};
use aptos_consensus_types::{
    block::block_test_utils::certificate_for_genesis,
    common::{Author, Payload},
};
use gaptos::{
    aptos_crypto::bls12381::Signature,
    aptos_temppath::TempPath,
    aptos_types::{
        aggregate_signature::AggregateSignature,
        block_info::{BlockInfo, EpochBlockInfo},
        epoch_state::EpochState,
        ledger_info::{LedgerInfo, LedgerInfoWithSignatures},
        validator_verifier::ValidatorVerifier,
    },
};
use std::{collections::HashMap, hash::Hash};

#[test]
fn test_put_get() {
    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());

    let block = Block::make_genesis_block();
    let blocks = vec![block];

    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 0);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 0);

    let qcs = vec![certificate_for_genesis()];
    db.save_blocks_and_quorum_certificates(blocks.clone(), qcs.clone()).unwrap();

    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 1);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 1);

    let tc = vec![0u8, 1, 2];
    db.save_highest_2chain_timeout_certificate(tc.clone()).unwrap();

    let vote = vec![2u8, 1, 0];
    db.save_vote(vote.clone()).unwrap();

    // let (vote_1, tc_1, blocks_1, qc_1) = db.get_data().unwrap();
    // assert_eq!(blocks, blocks_1);
    // assert_eq!(qcs, qc_1);
    // assert_eq!(Some(tc), tc_1);
    // assert_eq!(Some(vote), vote_1);

    // db.delete_highest_2chain_timeout_certificate().unwrap();
    // db.delete_last_vote_msg().unwrap();
    // assert!(db
    //     .get_highest_2chain_timeout_certificate()
    //     .unwrap()
    //     .is_none());
    // assert!(db.get_last_vote().unwrap().is_none());
}

#[test]
fn test_delete_block_and_qc() {
    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());

    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 0);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 0);

    let blocks = vec![Block::make_genesis_block()];
    let block_id = blocks[0].id();
    let epoch = blocks[0].epoch();

    let qcs = vec![certificate_for_genesis()];
    let qc_id = qcs[0].certified_block().id();

    db.save_blocks_and_quorum_certificates(blocks, qcs).unwrap();
    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 1);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 1);

    // Start to delete
    db.delete_blocks_and_quorum_certificates(vec![(epoch, block_id), (epoch, qc_id)]).unwrap();
    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 0);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 0);
}

fn test_dag_type<S: Schema<Key = K>, K: Eq + Hash>(key: S::Key, value: S::Value, db: &ConsensusDB) {
    db.put::<S>(&key, &value).unwrap();
    let mut from_db: HashMap<K, S::Value> = db.get_all::<S>().unwrap().into_iter().collect();
    assert_eq!(from_db.len(), 1);
    let value_from_db = from_db.remove(&key).unwrap();
    assert_eq!(value, value_from_db);
    db.delete::<S>(vec![key]).unwrap();
    assert_eq!(db.get_all::<S>().unwrap().len(), 0);
}

#[test]
fn test_dag() {
    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());

    let node = Node::new(
        1,
        1,
        Author::random(),
        123,
        vec![],
        Payload::empty(false, true),
        vec![],
        Extensions::empty(),
    );
    test_dag_type::<NodeSchema, <NodeSchema as Schema>::Key>((), node.clone(), &db);

    let certified_node = CertifiedNode::new(node.clone(), AggregateSignature::empty());
    test_dag_type::<CertifiedNodeSchema, <CertifiedNodeSchema as Schema>::Key>(
        certified_node.digest(),
        certified_node,
        &db,
    );

    let vote = Vote::new(node.metadata().clone(), Signature::dummy_signature());
    test_dag_type::<DagVoteSchema, <DagVoteSchema as Schema>::Key>(node.id(), vote, &db);
}

#[test]
fn test_unwind_to_block() {
    use aptos_consensus_types::{
        block::block_test_utils::placeholder_certificate_for_block, common::Payload,
    };

    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());

    let epoch = 1u64;
    let genesis = Block::make_genesis_block();
    let genesis_qc = certificate_for_genesis();

    // Save genesis block and its block_number mapping
    db.save_blocks_and_quorum_certificates(vec![genesis.clone()], vec![genesis_qc.clone()])
        .unwrap();
    db.save_block_numbers(vec![(epoch, 0, genesis.id())]).unwrap();

    // Create 5 blocks (block_number 1..=5) in epoch 1
    let signer = gaptos::aptos_types::validator_signer::ValidatorSigner::random(None);
    let mut parent_qc = genesis_qc;
    let mut blocks = Vec::new();
    let mut qcs = Vec::new();
    let mut block_numbers = Vec::new();

    for i in 1..=5u64 {
        let block = Block::new_proposal(
            Payload::empty(false, true),
            i,
            gaptos::aptos_infallible::duration_since_epoch().as_micros() as u64,
            parent_qc.clone(),
            &signer,
            Vec::new(),
        )
        .unwrap();
        block.set_block_number(i);
        block_numbers.push((epoch, i, block.id()));

        let qc = placeholder_certificate_for_block(
            &[signer.clone()],
            block.id(),
            i,
            if i == 1 { genesis.id() } else { blocks.last().map(|b: &Block| b.id()).unwrap() },
            i - 1,
        );

        blocks.push(block);
        qcs.push(qc.clone());
        parent_qc = qc;
    }

    db.save_blocks_and_quorum_certificates(blocks.clone(), qcs.clone()).unwrap();
    db.save_block_numbers(block_numbers).unwrap();

    // Save randomness for blocks 1..=5
    let randomness: Vec<(u64, Vec<u8>)> = (1..=5).map(|i| (i, vec![i as u8; 32])).collect();
    db.put_randomness(&randomness).unwrap();

    // Save vote and timeout cert
    db.save_vote(vec![1, 2, 3]).unwrap();
    db.save_highest_2chain_timeout_certificate(vec![4, 5, 6]).unwrap();

    // Verify initial state: genesis + 5 = 6 blocks
    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 6);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 6);

    // === Unwind to block 3 ===
    db.unwind_to_block(3).unwrap();

    // Blocks: genesis + 1,2,3 = 4 remaining
    assert_eq!(db.get_all::<BlockSchema>().unwrap().len(), 4);
    assert_eq!(db.get_all::<QCSchema>().unwrap().len(), 4);

    // BlockNumbers: 0,1,2,3 remaining; 4,5 deleted
    let bns: Vec<u64> =
        db.get_all::<BlockNumberSchema>().unwrap().into_iter().map(|(_, v)| v).collect();
    for i in 0..=3 {
        assert!(bns.contains(&i), "block_number {} should remain", i);
    }
    for i in 4..=5 {
        assert!(!bns.contains(&i), "block_number {} should be deleted", i);
    }

    // Randomness: 1,2,3 remain; 4,5 deleted
    for i in 1..=3 {
        assert!(db.get_randomness(i).unwrap().is_some());
    }
    for i in 4..=5 {
        assert!(db.get_randomness(i).unwrap().is_none());
    }

    // Vote and timeout cert cleared
    assert!(db.get_last_vote().unwrap().is_none());
    assert!(db.get_highest_2chain_timeout_certificate().unwrap().is_none());
}

#[test]
fn test_reputation_anchor_uses_lagged_commit_and_epoch_boundary() {
    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());
    let old_hash = HashValue::random();
    let boundary_hash = HashValue::random();
    let round_10_hash = HashValue::random();
    let round_30_hash = HashValue::random();

    let old_info = BlockInfo::new(1, 40, HashValue::random(), HashValue::random(), 0, 900, None);
    let old_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(old_info, HashValue::zero(), old_hash, 90),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&90, &old_li).unwrap();

    let boundary_info = EpochBlockInfo {
        block_id: HashValue::random(),
        block_number: 100,
        epoch_start_round: 50,
        epoch_start_timestamp_usecs: 1_000,
        block_hash: boundary_hash,
    };
    let epoch_end_info = BlockInfo::new_with_epoch_block_info(
        1,
        50,
        HashValue::random(),
        HashValue::random(),
        0,
        1_100,
        Some(EpochState::new(2, ValidatorVerifier::new(vec![]))),
        Some(boundary_info),
    );
    let epoch_end_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(
            epoch_end_info,
            HashValue::zero(),
            HashValue::random(),
            105,
        ),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&100, &epoch_end_li).unwrap();

    for (block_number, round, timestamp, block_hash) in
        [(110, 10, 1_100, round_10_hash), (120, 30, 1_300, round_30_hash)]
    {
        let info =
            BlockInfo::new(2, round, HashValue::random(), HashValue::random(), 0, timestamp, None);
        let li = LedgerInfoWithSignatures::new(
            LedgerInfo::new_with_block_info(info, HashValue::zero(), block_hash, block_number),
            AggregateSignature::empty(),
        );
        db.put::<LedgerInfoSchema>(&block_number, &li).unwrap();
    }

    // Legacy epoch-ending ledger infos did not carry EpochBlockInfo. Their post-state already
    // belongs to the next epoch and must not be selected for the epoch they end.
    let legacy_epoch_end_info = BlockInfo::new(
        2,
        50,
        HashValue::random(),
        HashValue::random(),
        0,
        1_500,
        Some(EpochState::new(3, ValidatorVerifier::new(vec![]))),
    );
    let legacy_epoch_end_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(
            legacy_epoch_end_info,
            HashValue::zero(),
            HashValue::random(),
            130,
        ),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&130, &legacy_epoch_end_li).unwrap();

    assert_eq!(
        db.get_reputation_anchor(2, 5).unwrap(),
        Some(CommittedBlockAnchor {
            block_number: 100,
            timestamp_usecs: 1_000,
            block_hash: boundary_hash,
        })
    );
    assert_eq!(db.get_reputation_anchor(2, 20).unwrap().unwrap().block_number, 110);
    assert_eq!(db.get_reputation_anchor(2, 40).unwrap().unwrap().block_number, 120);
    assert_eq!(
        db.get_reputation_anchor(1, 60).unwrap(),
        Some(CommittedBlockAnchor { block_number: 90, timestamp_usecs: 900, block_hash: old_hash })
    );
}

#[test]
fn reputation_anchor_is_independent_of_commit_batching() {
    use aptos_consensus_types::block::block_test_utils::gen_test_certificate;
    use gaptos::aptos_types::validator_signer::ValidatorSigner;

    let signer = ValidatorSigner::random([1; 32]);
    let mut parent = BlockInfo::new(2, 0, HashValue::random(), HashValue::zero(), 0, 0, None);
    let mut blocks = vec![];
    for round in [1, 3, 6, 7] {
        let qc =
            gen_test_certificate(std::slice::from_ref(&signer), parent, BlockInfo::empty(), None);
        let block = Block::new_proposal(
            Payload::empty(false, true),
            round,
            round * 1_000_000 + 123,
            qc,
            &signer,
            vec![],
        )
        .unwrap();
        parent = block.gen_block_info(HashValue::zero(), 0, None);
        blocks.push(block);
    }
    let hash = |height: u64| HashValue::new([height as u8; 32]);
    let dense_dir = TempPath::new();
    let sparse_dir = TempPath::new();
    let dense = ConsensusDB::new(&dense_dir, &PathBuf::new());
    let sparse = ConsensusDB::new(&sparse_dir, &PathBuf::new());
    for (i, block) in blocks.iter().enumerate() {
        let height = 11 + i as u64;
        let li = LedgerInfoWithSignatures::new(
            LedgerInfo::new_with_block_info(
                block.gen_block_info(HashValue::zero(), 0, None),
                HashValue::zero(),
                hash(height),
                height,
            ),
            AggregateSignature::empty(),
        );
        dense.put::<LedgerInfoSchema>(&height, &li).unwrap();
        if i == 0 || i == 3 {
            sparse.put::<LedgerInfoSchema>(&height, &li).unwrap();
        }
        sparse.save_block_numbers(vec![(2, height, block.id())]).unwrap();
    }
    sparse.save_blocks_and_quorum_certificates(blocks.clone(), vec![]).unwrap();

    // Before activation the same history yields different seeds.
    let config = |activation_epoch| CommittedAnchorConfig {
        activation_epoch,
        block_hash: Box::new(move |height, upper, expected| {
            assert_eq!((upper, expected), (14, hash(14)));
            Ok(hash(height))
        }),
    };
    let sparse = sparse.with_committed_anchors(config(3));
    assert_eq!(sparse.get_reputation_anchor(2, 4).unwrap().unwrap().block_number, 11);
    assert_eq!(dense.get_reputation_anchor(2, 4).unwrap().unwrap().block_number, 12);

    let sparse = sparse.with_committed_anchors(config(2));
    let dense = dense.with_committed_anchors(CommittedAnchorConfig {
        activation_epoch: 2,
        block_hash: Box::new(|_, _, _| panic!("adjacent heights need no execution read")),
    });
    for target in 1..=9 {
        assert_eq!(
            sparse.get_reputation_anchor(2, target).unwrap(),
            dense.get_reputation_anchor(2, target).unwrap(),
            "round {target}"
        );
    }

    // A suffix proof can close a batch. The boundary block proves its parents
    // for epoch 2, but only epoch 3 can use the boundary post-state itself.
    let end = BlockInfo::new_with_epoch_block_info(
        2,
        9,
        HashValue::random(),
        HashValue::zero(),
        0,
        9_000_000,
        Some(EpochState::new(3, ValidatorVerifier::new(vec![]))),
        Some(EpochBlockInfo {
            block_id: blocks[3].id(),
            block_number: 14,
            epoch_start_round: 7,
            epoch_start_timestamp_usecs: blocks[3].timestamp_usecs(),
            block_hash: hash(14),
        }),
    );
    let suffix = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(end, HashValue::zero(), hash(16), 16),
        AggregateSignature::empty(),
    );
    sparse.put::<LedgerInfoSchema>(&14, &suffix).unwrap();
    assert_eq!(sparse.get_reputation_anchor(2, 9).unwrap().unwrap().block_number, 13);
    assert_eq!(sparse.get_reputation_anchor(3, 0).unwrap().unwrap().block_hash, hash(14));

    // Never silently select the older LI on missing execution or consensus data.
    let sparse = sparse.with_committed_anchors(CommittedAnchorConfig {
        activation_epoch: 2,
        block_hash: Box::new(|_, _, _| anyhow::bail!("execution view unavailable")),
    });
    assert!(sparse.get_reputation_anchor(2, 4).is_err());
    let sparse = sparse.with_committed_anchors(config(2));
    sparse.put::<BlockNumberSchema>(&(2, blocks[1].id()), &13).unwrap();
    assert!(sparse.get_reputation_anchor(2, 4).is_err());
    sparse.delete::<BlockSchema>(vec![(2, blocks[2].id())]).unwrap();
    assert!(sparse.get_reputation_anchor(2, 4).is_err());
    assert_eq!(sparse.get_reputation_anchor(2, 1).unwrap().unwrap().block_number, 11);
}

#[test]
fn test_get_block_hash_uses_epoch_boundary_hash() {
    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());
    let boundary_block_number = 100;
    let boundary_hash = HashValue::new([0x11; 32]);
    let suffix_hash = HashValue::new([0x22; 32]);
    let normal_hash = HashValue::new([0x33; 32]);

    // A nonblocking epoch-change LI is stored at the boundary block number, while its
    // outer block number and hash may describe a later locally persisted suffix block.
    let boundary_info = EpochBlockInfo {
        block_id: HashValue::random(),
        block_number: boundary_block_number,
        epoch_start_round: 50,
        epoch_start_timestamp_usecs: 1_000,
        block_hash: boundary_hash,
    };
    let epoch_end_info = BlockInfo::new_with_epoch_block_info(
        1,
        50,
        HashValue::random(),
        HashValue::random(),
        0,
        1_100,
        Some(EpochState::new(2, ValidatorVerifier::new(vec![]))),
        Some(boundary_info),
    );
    let epoch_end_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(epoch_end_info, HashValue::zero(), suffix_hash, 105),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&boundary_block_number, &epoch_end_li).unwrap();
    assert_eq!(
        db.ledger_db.metadata_db().get_block_hash(boundary_block_number),
        Some(boundary_hash)
    );

    let normal_info =
        BlockInfo::new(2, 10, HashValue::random(), HashValue::random(), 0, 1_200, None);
    let normal_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(normal_info, HashValue::zero(), normal_hash, 110),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&110, &normal_li).unwrap();
    assert_eq!(db.ledger_db.metadata_db().get_block_hash(110), Some(normal_hash));
}

#[test]
fn test_reputation_anchor_skips_epoch_boundary_without_epoch_block_info() {
    let tmp_dir = TempPath::new();
    let db = ConsensusDB::new(&tmp_dir, &PathBuf::new());
    let boundary_li_hash = HashValue::random();
    let committed_hash = HashValue::random();

    let legacy_boundary_info = BlockInfo::new(
        1,
        50,
        HashValue::random(),
        HashValue::random(),
        0,
        1_100,
        Some(EpochState::new(2, ValidatorVerifier::new(vec![]))),
    );
    let legacy_boundary_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(
            legacy_boundary_info,
            HashValue::zero(),
            boundary_li_hash,
            105,
        ),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&105, &legacy_boundary_li).unwrap();

    assert_eq!(db.get_reputation_anchor(2, 5).unwrap(), None);

    let committed_info =
        BlockInfo::new(2, 10, HashValue::random(), HashValue::random(), 0, 1_200, None);
    let committed_li = LedgerInfoWithSignatures::new(
        LedgerInfo::new_with_block_info(committed_info, HashValue::zero(), committed_hash, 110),
        AggregateSignature::empty(),
    );
    db.put::<LedgerInfoSchema>(&110, &committed_li).unwrap();

    assert_eq!(
        db.get_reputation_anchor(2, 20).unwrap(),
        Some(CommittedBlockAnchor {
            block_number: 110,
            timestamp_usecs: 1_200,
            block_hash: committed_hash,
        })
    );
}
