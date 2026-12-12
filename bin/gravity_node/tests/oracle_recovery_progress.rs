use block_buffer_manager::oracle_progress;
use futures::channel::oneshot;
use futures_util::future::AbortHandle;
use gaptos::{
    api_types::{
        on_chain_config::{jwks::JWKStruct, oracle_state::OracleSourceState},
        relayer::{PollResult, Relayer, GLOBAL_RELAYER},
        ExecError,
    },
    aptos_channels::{aptos_channel, message_queues::QueueStyle},
    aptos_crypto::{
        bls12381::{PrivateKey, PublicKey},
        Uniform,
    },
    aptos_jwk_consensus::{
        jwk_manager::{
            oracle_recovery::{self, PersistedOracleDelta},
            JWKManager,
        },
        network::{IncomingRpcRequest, RpcResponseSender},
        types::{JWKConsensusMsg, ObservedUpdateRequest},
        update_certifier::TUpdateCertifier,
    },
    aptos_types::{
        account_address::AccountAddress,
        epoch_state::EpochState,
        jwks::{
            AllProvidersJWKs, Issuer, OIDCProvider, ObservedJWKsUpdated, ProviderJWKs,
            QuorumCertifiedUpdate, SupportedOIDCProviders,
        },
        validator_verifier::{ValidatorConsensusInfo, ValidatorVerifier},
    },
    aptos_validator_transaction_pool::VTxnPoolState,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Write,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

const SOURCE_IDS: [u64; 2] = [1234, 2345];

fn issuer(id: u64) -> Issuer {
    format!("gravity://0/{id}/events").into_bytes()
}

#[derive(Default)]
struct RecordedProposals(Mutex<Vec<ProviderJWKs>>);

impl TUpdateCertifier for RecordedProposals {
    fn start_produce(
        &self,
        _epoch: Arc<EpochState>,
        proposal: ProviderJWKs,
        _updates: aptos_channel::Sender<Issuer, QuorumCertifiedUpdate>,
    ) -> AbortHandle {
        self.0.lock().unwrap().push(proposal);
        AbortHandle::new_pair().0
    }
}

struct Reply(Option<oneshot::Sender<anyhow::Result<JWKConsensusMsg>>>);

impl RpcResponseSender for Reply {
    fn send(&mut self, response: anyhow::Result<JWKConsensusMsg>) {
        self.0.take().unwrap().send(response).unwrap();
    }
}

#[derive(Default)]
struct Fixtures {
    cached: Mutex<[Option<u128>; 2]>,
    polls: [AtomicUsize; 2],
}

#[async_trait::async_trait]
impl Relayer for Fixtures {
    async fn add_uri(&self, _: &str, _: &str) -> Result<(), ExecError> {
        Ok(())
    }

    async fn get_last_state(&self, uri: &str) -> Result<PollResult, ExecError> {
        let index = SOURCE_IDS.iter().position(|id| issuer(*id) == uri.as_bytes()).unwrap();
        let nonce = self.cached.lock().unwrap()[index];
        self.polls[index].fetch_add(1, Ordering::SeqCst);
        Ok(PollResult {
            jwk_structs: vec![JWKStruct { type_name: "event".into(), data: vec![index as u8] }],
            max_block_number: 50,
            nonce,
            updated: nonce.is_some(),
        })
    }
}

fn snapshot(nonces: [u128; 2]) -> Vec<OracleSourceState> {
    SOURCE_IDS
        .into_iter()
        .zip(nonces)
        .map(|(source_id, latest_nonce)| OracleSourceState {
            source_type: 0,
            source_id,
            latest_nonce,
            latest_position: 0,
        })
        .collect()
}

fn persist_fixture(path: &PathBuf, height: u64, nonces: [u128; 2]) {
    let mut file = File::create(path).unwrap();
    file.write_all(&serde_json::to_vec(&(height, nonces)).unwrap()).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn two_sources_continue_across_coalescing_and_a_fresh_process() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("durable-execution-fixture.json");
    for phase in ["initial", "restart"] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "two_source_child_fixture", "--nocapture"])
            .env("ORACLE_PROGRESS_FIXTURE_PHASE", phase)
            .env("ORACLE_PROGRESS_FIXTURE_PATH", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}\n{}",
            phase,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn two_source_child_fixture() {
    let Ok(phase) = std::env::var("ORACLE_PROGRESS_FIXTURE_PHASE") else { return };
    let path = PathBuf::from(std::env::var_os("ORACLE_PROGRESS_FIXTURE_PATH").unwrap());
    if phase == "initial" {
        persist_fixture(&path, 40, [10, 20]);
    }
    let (checkpoint, mut nonces): (u64, [u128; 2]) =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let saved = path.clone();
    let count = reads.clone();
    oracle_progress::install_reader(move |_| {
        let saved = saved.clone();
        let count = count.clone();
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            let (height, nonces) = serde_json::from_slice(&std::fs::read(saved)?)?;
            Ok((height, snapshot(nonces)))
        })
    });
    let generation = oracle_recovery::begin(false).unwrap();
    oracle_progress::finish(generation, None).await.unwrap();

    let fixture = Arc::new(Fixtures::default());
    assert!(GLOBAL_RELAYER.set(fixture.clone()).is_ok());
    let keys: Vec<_> = (0..4).map(|_| Arc::new(PrivateKey::generate_for_testing())).collect();
    let epoch = Arc::new(EpochState::new(
        2,
        ValidatorVerifier::new(
            keys.iter()
                .enumerate()
                .map(|(i, key)| {
                    ValidatorConsensusInfo::new(
                        AccountAddress::new([i as u8; 32]),
                        PublicKey::from(key.as_ref()),
                        1,
                    )
                })
                .collect(),
        ),
    ));
    let mut processes = Vec::new();
    for (i, key) in keys.iter().take(3).enumerate() {
        let proposals = Arc::new(RecordedProposals::default());
        let manager = JWKManager::new(
            key.clone(),
            AccountAddress::new([i as u8; 32]),
            epoch.clone(),
            proposals.clone(),
            VTxnPoolState::default(),
        );
        let providers = SupportedOIDCProviders {
            providers: SOURCE_IDS
                .into_iter()
                .map(|id| OIDCProvider {
                    name: issuer(id),
                    config_url: issuer(id),
                    onchain_nonce: None,
                })
                .collect(),
        };
        let (event_tx, event_rx) = aptos_channel::new(QueueStyle::KLAST, 1, None);
        let (rpc_tx, rpc_rx) = aptos_channel::new(QueueStyle::FIFO, 1, None);
        let (close_tx, close_rx) = oneshot::channel();
        let worker = tokio::spawn(manager.run(Some(providers), None, event_rx, rpc_rx, close_rx));
        processes.push((proposals, event_tx, rpc_tx, close_tx, worker));
    }

    // The current-thread runtime cannot consume any of these notifications while
    // both sources alternate. Only the last legacy event survives each queue.
    for (offset, index) in [0, 1, 0, 1].into_iter().enumerate() {
        let height = checkpoint + offset as u64 + 1;
        nonces[index] += 1;
        let delta = PersistedOracleDelta {
            block: height,
            source: (0, SOURCE_IDS[index]),
            nonce: nonces[index],
        };
        oracle_recovery::mark_live_commit_pending(&[delta]);
        assert!(oracle_recovery::publish_live_commit(height - 1, &[delta]).is_err());
        if phase == "restart" && offset == 3 {
            // Hold B's last persistence acknowledgement. The relayer returns
            // the same cached observation on every poll, with no new input.
            *fixture.cached.lock().unwrap() = nonces.map(|nonce| Some(nonce + 1));
            tokio::time::timeout(Duration::from_secs(24), async {
                while fixture.polls[1].load(Ordering::SeqCst) < processes.len() ||
                    processes.iter().any(|(p, ..)| p.0.lock().unwrap().is_empty())
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("A must keep signing while B waits");
            for (p, ..) in &processes {
                assert!(p.0.lock().unwrap().iter().all(|v| v.issuer == issuer(SOURCE_IDS[0])));
            }
        }
        persist_fixture(&path, height, nonces);
        oracle_recovery::publish_live_commit(height, &[delta]).unwrap();
        for (_, event_tx, _, _, _) in &processes {
            event_tx
                .push(
                    (),
                    ObservedJWKsUpdated {
                        epoch: 2,
                        jwks: AllProvidersJWKs {
                            entries: vec![ProviderJWKs {
                                issuer: issuer(SOURCE_IDS[index]),
                                version: nonces[index] as u64,
                                jwks: vec![],
                            }],
                        },
                    },
                )
                .unwrap();
        }
    }
    if phase == "initial" {
        *fixture.cached.lock().unwrap() = nonces.map(|nonce| Some(nonce + 1));
    }
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if processes.iter().all(|(p, _, _, _, _)| {
                SOURCE_IDS
                    .iter()
                    .all(|id| p.0.lock().unwrap().iter().any(|v| v.issuer == issuer(*id)))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for (index, id) in SOURCE_IDS.into_iter().enumerate() {
        let votes: Vec<_> = processes
            .iter()
            .map(|(p, _, _, _, _)| {
                p.0.lock().unwrap().iter().find(|p| p.issuer == issuer(id)).unwrap().clone()
            })
            .collect();
        assert!(votes.iter().all(|vote| vote == &votes[0]));
        assert_eq!(u128::from(votes[0].version), nonces[index] + 1);
        let mut signatures = BTreeMap::new();
        let requester = AccountAddress::new([3; 32]);
        for (i, (_, _, rpc_tx, _, _)) in processes.iter().enumerate() {
            let expected_author = AccountAddress::new([i as u8; 32]);
            let (tx, rx) = oneshot::channel();
            rpc_tx
                .push(
                    requester,
                    (
                        requester,
                        IncomingRpcRequest {
                            msg: JWKConsensusMsg::ObservationRequest(ObservedUpdateRequest {
                                epoch: epoch.epoch,
                                issuer: issuer(id),
                            }),
                            sender: requester,
                            response_sender: Box::new(Reply(Some(tx))),
                        },
                    ),
                )
                .unwrap();
            let response =
                tokio::time::timeout(Duration::from_secs(2), rx).await.unwrap().unwrap().unwrap();
            let JWKConsensusMsg::ObservationResponse(response) = response else {
                panic!("expected a signed observation response");
            };
            assert_eq!(response.epoch, epoch.epoch);
            assert_eq!(response.update.author, expected_author);
            assert_eq!(response.update.observed, votes[0]);
            epoch.verifier.verify(expected_author, &votes[0], &response.update.signature).unwrap();
            assert!(signatures.insert(expected_author, response.update.signature).is_none());
            assert_eq!(epoch.verifier.check_voting_power(signatures.keys(), true).is_ok(), i == 2,);
        }
        let multi_sig = epoch.verifier.aggregate_signatures(signatures.iter()).unwrap();
        epoch.verifier.verify_multi_signatures(&votes[0], &multi_sig).unwrap();
        println!("{phase}: source {id}, proposal {}, 3 verified quorum votes", votes[0].version);
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1, "signing and normal commits must only read memory");
    for (_, _, _, close, worker) in processes {
        let (tx, rx) = oneshot::channel();
        close.send(tx).unwrap();
        rx.await.unwrap();
        worker.await.unwrap();
    }
}
