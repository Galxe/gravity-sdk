// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

//! Receiver-side identity tracking for replayable ordered delivery.

use anyhow::{ensure, Result};
use aptos_consensus_types::{common::Round, pipelined_block::PipelinedBlock};
use gaptos::aptos_crypto::HashValue;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct OrderedDeliveryTracker {
    generation: u64,
    committed_round: Round,
    accepted: BTreeMap<Round, (u64, HashValue)>,
}

impl OrderedDeliveryTracker {
    pub fn reset(&mut self, generation: u64, committed_round: Round) {
        self.generation = generation;
        self.committed_round = committed_round;
        self.accepted.clear();
    }

    /// Validate the entire batch before recording anything. Only an already
    /// accepted prefix may be trimmed: dropping an interior block would change
    /// the certified execution path and its commit callback.
    /// The caller must supply an authenticated, same-epoch path from BlockStore.
    pub fn accept(
        &mut self,
        generation: u64,
        committed_round: Round,
        blocks: &mut Vec<PipelinedBlock>,
    ) -> Result<()> {
        ensure!(generation == self.generation, "stale ordered delivery generation");
        let floor = self.committed_round.max(committed_round);
        let mut first_new = blocks.len();
        let mut previous = None;
        for (index, block) in blocks.iter().enumerate() {
            if let Some((epoch, round)) = previous {
                ensure!(block.epoch() == epoch && block.round() > round, "unordered delivery");
            }
            previous = Some((block.epoch(), block.round()));
            if block.round() <= floor {
                ensure!(first_new == blocks.len(), "committed block inside new delivery");
                continue;
            }
            if let Some(identity) = self.accepted.get(&block.round()) {
                ensure!(*identity == (block.epoch(), block.id()), "conflicting ordered block");
                ensure!(first_new == blocks.len(), "non-prefix overlap in ordered delivery");
            } else if first_new == blocks.len() {
                first_new = index;
            }
        }
        self.committed_round = floor;
        self.accepted.retain(|round, _| *round > floor);
        blocks.drain(..first_new);
        for block in blocks.iter() {
            self.accepted.insert(block.round(), (block.epoch(), block.id()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rand::rand_gen::test_utils::create_ordered_blocks;

    #[test]
    fn duplicate_and_rebatched_prefix_only_deliver_new_blocks() {
        let original = create_ordered_blocks(vec![1, 2, 3, 4]).ordered_blocks;
        let mut tracker = OrderedDeliveryTracker::default();
        let mut first = original[..2].to_vec();
        tracker.accept(0, 0, &mut first).unwrap();
        let mut duplicate = first.clone();
        tracker.accept(0, 0, &mut duplicate).unwrap();
        assert!(duplicate.is_empty());
        let mut overlap = original[1..].to_vec();
        tracker.accept(0, 0, &mut overlap).unwrap();
        assert_eq!(overlap.iter().map(|b| b.round()).collect::<Vec<_>>(), vec![3, 4]);
    }

    #[test]
    fn reset_replays_uncommitted_blocks_and_rejects_old_generation() {
        let original = create_ordered_blocks(vec![1, 2, 3]).ordered_blocks;
        let mut tracker = OrderedDeliveryTracker::default();
        tracker.accept(0, 0, &mut original.clone()).unwrap();
        tracker.reset(1, 1);
        assert!(tracker.accept(0, 0, &mut original.clone()).is_err());
        let mut replay = original.clone();
        tracker.accept(1, 1, &mut replay).unwrap();
        assert_eq!(replay.iter().map(|b| b.round()).collect::<Vec<_>>(), vec![2, 3]);
        let mut committed = original;
        tracker.accept(1, 3, &mut committed).unwrap();
        assert!(committed.is_empty());
        assert!(tracker.accepted.is_empty());
    }

    #[test]
    fn invalid_overlap_is_atomic() {
        let original = create_ordered_blocks(vec![1, 2, 3]).ordered_blocks;
        let mut tracker = OrderedDeliveryTracker::default();
        tracker.accept(0, 0, &mut original[2..].to_vec()).unwrap();
        assert!(tracker.accept(0, 0, &mut original.clone()).is_err());
        assert_eq!(tracker.accepted.len(), 1);
        let mut prefix = original[..2].to_vec();
        tracker.accept(0, 0, &mut prefix).unwrap();
        assert_eq!(prefix.len(), 2);
    }

    #[test]
    fn conflicting_identity_rejects_whole_batch() {
        let original = create_ordered_blocks(vec![1, 2]).ordered_blocks;
        let mut tracker = OrderedDeliveryTracker::default();
        tracker.accept(0, 0, &mut original.clone()).unwrap();
        let mut conflict = create_ordered_blocks(vec![2, 3]).ordered_blocks;
        assert!(tracker.accept(0, 0, &mut conflict).is_err());
        assert_eq!(conflict.len(), 2);
        assert_eq!(tracker.accepted.len(), 2);
        assert_eq!(tracker.accepted.get(&2), Some(&(original[1].epoch(), original[1].id())));
    }
}
