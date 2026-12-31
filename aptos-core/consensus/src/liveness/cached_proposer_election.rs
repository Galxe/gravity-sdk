// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

use super::proposer_election::{ProposerElection, ProposerElectionCacheKey};
use aptos_consensus_types::common::{Author, Round};
use gaptos::{
    aptos_consensus::counters::PROPOSER_ELECTION_DURATION, aptos_infallible::Mutex,
    aptos_logger::prelude::info,
};
use std::collections::BTreeMap;

// Wrapper around ProposerElection.
//
// Function get_valid_proposer can be expensive, and we want to make sure
// it is computed only once for a given round.
pub struct CachedProposerElection {
    epoch: u64,
    proposer_election: Box<dyn ProposerElection + Send + Sync>,
    // We use BTreeMap since we want a fixed window of cached elements
    // to look back (and caller knows how big of a window it needs).
    // LRU cache wouldn't work as well, as access order of the elements
    // would define eviction, and could lead to evicting still needed elements.
    recent_elections: Mutex<BTreeMap<ProposerElectionCacheKey, (Author, f64)>>,
    window: usize,
}

impl CachedProposerElection {
    pub fn new(
        epoch: u64,
        proposer_election: Box<dyn ProposerElection + Send + Sync>,
        window: usize,
    ) -> Self {
        Self { epoch, proposer_election, recent_elections: Mutex::new(BTreeMap::new()), window }
    }

    pub fn get_or_compute_entry(&self, round: Round) -> anyhow::Result<(Author, f64)> {
        let compute = |key| {
            let _timer = PROPOSER_ELECTION_DURATION.start_timer();
            let result = self.proposer_election.compute_election(key)?;
            info!("ProposerElection for epoch {} and round {}: {:?}", self.epoch, round, result);
            Ok::<_, anyhow::Error>(result)
        };
        let Some(cache_key) = self.proposer_election.cache_key(round) else {
            return compute(ProposerElectionCacheKey::new(round));
        };
        let mut recent_elections = self.recent_elections.lock();

        if round > self.window as u64 {
            *recent_elections = recent_elections
                .split_off(&ProposerElectionCacheKey::new(round - self.window as u64));
        }

        if let Some(result) = recent_elections.get(&cache_key) {
            return Ok(*result);
        }
        let result = compute(cache_key)?;
        recent_elections.insert(cache_key, result);
        Ok(result)
    }
}

impl ProposerElection for CachedProposerElection {
    fn get_valid_proposer(&self, round: Round) -> anyhow::Result<Author> {
        Ok(self.get_or_compute_entry(round)?.0)
    }

    fn get_voting_power_participation_ratio(&self, round: Round) -> f64 {
        self.get_or_compute_entry(round).map_or(1.0, |(_, ratio)| ratio)
    }
}
