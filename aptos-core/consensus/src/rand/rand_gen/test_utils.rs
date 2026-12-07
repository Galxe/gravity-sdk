// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

use crate::{
    pipeline::buffer_manager::OrderedBlocks,
    rand::rand_gen::types::{MockShare, RandConfig, RandShare},
};
use aptos_consensus_types::{
    block::Block,
    block_data::{BlockData, BlockType},
    common::{Author, Round},
    pipelined_block::PipelinedBlock,
    quorum_cert::QuorumCert,
};
use aptos_executor_types::StateComputeResult;
use gaptos::{
    aptos_crypto::{bls12381, HashValue, Uniform},
    aptos_dkg::{
        pvss::{traits::Transcript, Player, WeightedConfig},
        weighted_vuf::traits::WeightedVUF,
    },
    aptos_types::{
        aggregate_signature::AggregateSignature,
        dkg::{real_dkg::maybe_dk_from_bls_sk, DKGSessionMetadata, DKGTrait, DefaultDKG},
        ledger_info::{LedgerInfo, LedgerInfoWithSignatures},
        on_chain_config::OnChainRandomnessConfig,
        randomness::{RandKeys, RandMetadata, WvufPP, WVUF},
        validator_signer::ValidatorSigner,
        validator_verifier::{
            ValidatorConsensusInfo, ValidatorConsensusInfoMoveStruct, ValidatorVerifier,
        },
    },
};
use rand::thread_rng;
use std::{str::FromStr, sync::Arc};

/// Captures important data items across the whole DKG-WVUF flow.
pub(super) struct TestContext {
    pub authors: Vec<Author>,
    pub dealer_epoch: u64,
    pub target_epoch: u64,
    pub rand_config: RandConfig,
    pub signer: Arc<ValidatorSigner>,
    pub verifier: Arc<ValidatorVerifier>,
}

impl TestContext {
    pub fn new(weights: Vec<u64>, my_index: usize) -> Self {
        let dealer_epoch = 0;
        let target_epoch = 1;
        let num_validators = weights.len();
        let mut rng = thread_rng();
        let authors: Vec<_> =
            (0..num_validators).map(|i| Author::from_str(&format!("{:x}", i)).unwrap()).collect();
        let private_keys: Vec<bls12381::PrivateKey> =
            (0..num_validators).map(|_| bls12381::PrivateKey::generate_for_testing()).collect();
        let public_keys: Vec<bls12381::PublicKey> =
            private_keys.iter().map(bls12381::PublicKey::from).collect();
        let dkg_decrypt_keys: Vec<<DefaultDKG as DKGTrait>::NewValidatorDecryptKey> =
            private_keys.iter().map(|sk| maybe_dk_from_bls_sk(sk).unwrap()).collect();
        let consensus_infos: Vec<ValidatorConsensusInfo> = (0..num_validators)
            .map(|idx| {
                ValidatorConsensusInfo::new(authors[idx], public_keys[idx].clone(), weights[idx])
            })
            .collect();
        let consensus_info_move_structs = consensus_infos
            .clone()
            .into_iter()
            .map(ValidatorConsensusInfoMoveStruct::from)
            .collect::<Vec<_>>();
        let verifier = Arc::new(ValidatorVerifier::new(consensus_infos.clone()));
        let signer = Arc::new(ValidatorSigner::new(
            authors[my_index],
            private_keys[my_index].clone().into(),
        ));
        let dkg_session_metadata = DKGSessionMetadata {
            dealer_epoch: 999,
            randomness_config: OnChainRandomnessConfig::default_enabled().into(),
            dealer_validator_set: consensus_info_move_structs.clone(),
            target_validator_set: consensus_info_move_structs.clone(),
        };
        let dkg_pub_params = DefaultDKG::new_public_params(&dkg_session_metadata, 0);
        let input_secret = <DefaultDKG as DKGTrait>::InputSecret::generate_for_testing();
        let transcript = DefaultDKG::generate_transcript(
            &mut rng,
            &dkg_pub_params,
            &input_secret,
            0,
            &private_keys[0],
        );
        let (sk, pk) = DefaultDKG::decrypt_secret_share_from_transcript(
            &dkg_pub_params,
            &transcript,
            my_index as u64,
            &dkg_decrypt_keys[my_index],
        )
        .unwrap();

        let pk_shares = (0..num_validators)
            .map(|id| {
                transcript
                    .main
                    .get_public_key_share(&dkg_pub_params.pvss_config.wconfig, &Player { id })
            })
            .collect::<Vec<_>>();
        let vuf_pub_params = WvufPP::from(&dkg_pub_params.pvss_config.pp);

        let (ask, apk) = WVUF::augment_key_pair(&vuf_pub_params, sk.main, pk.main, &mut rng);

        let rand_keys = RandKeys::new(ask, apk, pk_shares, num_validators);
        let weights: Vec<usize> = weights.into_iter().map(|x| x as usize).collect();
        let half_total_weights = weights.clone().into_iter().sum::<usize>() / 2;
        let weighted_config = WeightedConfig::new(half_total_weights, weights).unwrap();
        let rand_config = RandConfig::new(
            authors[my_index],
            target_epoch,
            verifier.clone(),
            vuf_pub_params,
            rand_keys,
            weighted_config,
        );

        Self { authors, dealer_epoch, target_epoch, rand_config, signer, verifier }
    }
}

pub fn create_ordered_blocks(rounds: Vec<Round>) -> OrderedBlocks {
    let blocks = rounds
        .into_iter()
        .map(|round| {
            PipelinedBlock::new(
                Block::new_for_testing(
                    HashValue::random(),
                    BlockData::new_for_testing(
                        1,
                        round,
                        1,
                        QuorumCert::dummy(),
                        BlockType::Genesis,
                    ),
                    None,
                ),
                vec![],
                StateComputeResult::new_dummy(),
            )
        })
        .collect();
    OrderedBlocks {
        generation: 0,
        committed_round: 0,
        ordered_blocks: blocks,
        ordered_proof: LedgerInfoWithSignatures::new(
            LedgerInfo::mock_genesis(None),
            AggregateSignature::empty(),
        ),
        callback: Box::new(move |_, _| {}),
    }
}

pub(super) fn create_share_for_round(
    epoch: u64,
    round: Round,
    author: Author,
) -> RandShare<MockShare> {
    RandShare::<MockShare>::new(author, RandMetadata { epoch, round }, MockShare)
}

pub(super) fn create_share(metadata: RandMetadata, author: Author) -> RandShare<MockShare> {
    RandShare::<MockShare>::new(author, metadata, MockShare)
}
