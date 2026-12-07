// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

use crate::{
    pipeline::{
        execution_wait_phase::ExecutionWaitRequest,
        pipeline_phase::{CountedRequest, StatelessPipeline},
    },
    state_replication::StateComputer,
};
use aptos_consensus_types::pipelined_block::PipelinedBlock;
use aptos_executor_types::ExecutorError;
use async_trait::async_trait;
use futures::TryFutureExt;
use gaptos::{
    aptos_crypto::HashValue,
    aptos_logger::{debug, info},
};
use std::{
    fmt::{Debug, Display, Formatter},
    sync::Arc,
};

/// [ This class is used when consensus.decoupled = true ]
/// ExecutionSchedulePhase is a singleton that receives ordered blocks from
/// the buffer manager and send them to the ExecutionPipeline.

pub struct ExecutionRequest {
    pub ordered_blocks: Vec<PipelinedBlock>,
    // Pass down a CountedRequest to the ExecutionPipeline stages in order to guarantee the
    // executor doesn't get reset with pending tasks stuck in the pipeline.
    pub lifetime_guard: CountedRequest<()>,
}

impl Debug for ExecutionRequest {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "{}", self)
    }
}

impl Display for ExecutionRequest {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "ExecutionScheduleRequest({:?})", self.ordered_blocks)
    }
}

pub struct ExecutionSchedulePhase {
    execution_proxy: Arc<dyn StateComputer>,
}

impl ExecutionSchedulePhase {
    pub fn new(execution_proxy: Arc<dyn StateComputer>) -> Self {
        Self { execution_proxy }
    }
}

#[async_trait]
impl StatelessPipeline for ExecutionSchedulePhase {
    type Request = ExecutionRequest;
    type Response = ExecutionWaitRequest;

    const NAME: &'static str = "execution_schedule";

    async fn process(&self, req: ExecutionRequest) -> ExecutionWaitRequest {
        let ExecutionRequest { ordered_blocks, lifetime_guard } = req;

        let block_id = match ordered_blocks.last() {
            Some(block) => block.id(),
            None => {
                return ExecutionWaitRequest {
                    block_id: HashValue::zero(),
                    fut: Box::pin(async { Err(aptos_executor_types::ExecutorError::EmptyBlocks) }),
                }
            }
        };

        // Call schedule_compute() for each block here (not in the fut being returned) to
        // make sure they are scheduled in order.
        let mut futs = vec![];
        for b in &ordered_blocks {
            let fut = self
                .execution_proxy
                .schedule_compute(
                    b.block(),
                    b.parent_id(),
                    b.randomness().cloned(),
                    lifetime_guard.spawn(()),
                )
                .await;
            futs.push(fut)
        }

        // In the future being returned, wait for the compute results in order.
        let fut = tokio::task::spawn(async move {
            // A queued or dropped JoinHandle does not stop this task. Keep the
            // batch counted until its compute futures finish, even when a
            // StateComputer does not retain the per-block guards it receives.
            let _lifetime_guard = lifetime_guard;
            let mut results = vec![];
            let mut first_error = None;
            for (block, fut) in itertools::zip_eq(ordered_blocks, futs) {
                debug!("try to receive compute result for block {}", block.id());
                // Every future was already scheduled. An earlier error must
                // not release the batch guard while later work is still live.
                match fut.await {
                    Ok(result) => {
                        if first_error.is_none() {
                            results.push(block.set_execution_result(result));
                        }
                    },
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    },
                }
            }
            match first_error {
                Some(error) => Err(error),
                None => Ok(results),
            }
        })
        .map_err(ExecutorError::internal_err)
        .and_then(|res| async { res });
        ExecutionWaitRequest { block_id, fut: Box::pin(fut) }
    }
}

#[cfg(test)]
mod task_lifetime_tests {
    use super::*;
    use crate::{
        error::StateSyncError,
        payload_manager::TPayloadManager,
        rand::rand_gen::test_utils::create_ordered_blocks,
        state_computer::StateComputeResultFut,
        state_replication::StateComputerCommitCallBackType,
        transaction_deduper::TransactionDeduper,
        transaction_shuffler::TransactionShuffler,
    };
    use aptos_consensus_types::{block::Block, pipeline_execution_result::PipelineExecutionResult};
    use aptos_executor_types::{ExecutorResult, StateComputeResult};
    use gaptos::aptos_types::{
        block_executor::config::BlockExecutorConfigFromOnchain,
        epoch_state::EpochState,
        ledger_info::LedgerInfoWithSignatures,
        randomness::Randomness,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use tokio::{sync::Notify, time::Duration};

    struct BlockingCompute {
        started: Arc<Notify>,
        release: Arc<Notify>,
        finished: Arc<AtomicBool>,
        fail_first: bool,
    }

    #[async_trait]
    impl StateComputer for BlockingCompute {
        async fn schedule_compute(
            &self,
            block: &Block,
            _parent_block_id: HashValue,
            _randomness: Option<Randomness>,
            _lifetime_guard: CountedRequest<()>,
        ) -> StateComputeResultFut {
            // Deliberately drop the per-block guard, as the production SDK
            // ExecutionProxy does. The phase must independently count its task.
            if self.fail_first && block.round() == 1 {
                return Box::pin(async {
                    Err(ExecutorError::internal_err("first block failed"))
                });
            }
            let started = self.started.clone();
            let release = self.release.clone();
            let finished = self.finished.clone();
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                finished.store(true, Ordering::SeqCst);
                Ok(PipelineExecutionResult::new(
                    vec![],
                    StateComputeResult::new_dummy(),
                    Duration::ZERO,
                    Box::pin(async { Ok(()) }),
                ))
            })
        }

        async fn commit(
            &self,
            _blocks: &[Arc<PipelinedBlock>],
            _proof: LedgerInfoWithSignatures,
            _callback: StateComputerCommitCallBackType,
        ) -> ExecutorResult<()> {
            unreachable!("this test only schedules execution")
        }

        async fn sync_to(&self, _target: LedgerInfoWithSignatures) -> Result<(), StateSyncError> {
            unreachable!("this test only schedules execution")
        }

        fn new_epoch(
            &self,
            _: &EpochState,
            _: Arc<dyn TPayloadManager>,
            _: Arc<dyn TransactionShuffler>,
            _: BlockExecutorConfigFromOnchain,
            _: Arc<dyn TransactionDeduper>,
            _: bool,
        ) {
            unreachable!("this test only schedules execution")
        }

        fn end_epoch(&self) {
            unreachable!("this test only schedules execution")
        }
    }

    #[tokio::test]
    async fn background_compute_stays_counted_without_polling_its_response() {
        for drop_response in [false, true] {
            let ongoing_tasks = Arc::new(AtomicU64::new(0));
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let finished = Arc::new(AtomicBool::new(false));
            let phase = ExecutionSchedulePhase::new(Arc::new(BlockingCompute {
                started: started.clone(),
                release: release.clone(),
                finished: finished.clone(),
                fail_first: false,
            }));
            let response = phase.process(ExecutionRequest {
                ordered_blocks: create_ordered_blocks(vec![1]).ordered_blocks,
                lifetime_guard: CountedRequest::new((), ongoing_tasks.clone()),
            }).await;
            let mut unpolled_response = Some(response);
            if drop_response {
                drop(unpolled_response.take());
            }
            tokio::time::timeout(Duration::from_secs(1), started.notified()).await.unwrap();

            // This is the quiescence condition required before reset can ACK.
            // Neither leaving the response queued nor dropping it is completion.
            assert!(!finished.load(Ordering::SeqCst));
            assert!(ongoing_tasks.load(Ordering::SeqCst) > 0);
            release.notify_one();
            tokio::time::timeout(Duration::from_secs(1), async {
                while ongoing_tasks.load(Ordering::SeqCst) > 0 {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            assert!(finished.load(Ordering::SeqCst));
            drop(unpolled_response);
        }
    }

    #[tokio::test]
    async fn first_compute_error_waits_for_remaining_scheduled_work() {
        let ongoing_tasks = Arc::new(AtomicU64::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let phase = ExecutionSchedulePhase::new(Arc::new(BlockingCompute {
            started: started.clone(),
            release: release.clone(),
            finished: finished.clone(),
            fail_first: true,
        }));
        let mut response = phase.process(ExecutionRequest {
            ordered_blocks: create_ordered_blocks(vec![1, 2]).ordered_blocks,
            lifetime_guard: CountedRequest::new((), ongoing_tasks.clone()),
        }).await;
        // Round 1 fails immediately. Round 2 must still run to completion before
        // the response can return that error or reset can observe quiescence.
        tokio::time::timeout(Duration::from_secs(1), started.notified()).await.unwrap();
        assert!(!finished.load(Ordering::SeqCst));
        assert!(ongoing_tasks.load(Ordering::SeqCst) > 0);
        assert!(futures::poll!(response.fut.as_mut()).is_pending());
        release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(1), response.fut).await.unwrap();
        assert!(matches!(result, Err(ExecutorError::InternalError { error }) if error == "first block failed"));
        assert!(finished.load(Ordering::SeqCst));
        assert_eq!(ongoing_tasks.load(Ordering::SeqCst), 0);
    }
}
