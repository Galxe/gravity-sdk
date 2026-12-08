# fix: recover pending consensus delivery and gate DKG rounding by session

## 1. Background and Current State

Issue: https://github.com/Galxe/gravity-audit/issues/1102. Source analysis and the five reviewed comments are recorded at https://www.feishu.cn/docx/LwgNdiRCSoe898xtsX9cNfQQnZf.

Implementation bases fetched on 2026-12-07: SDK main `f266e0ad`, gaptos aptos-node `a64f8adc274bf2681df796766ef9a5b195fee44b`. Dedicated worktrees preserve the user's existing changes. The original cause of node1's historical processing stall remains unproven.

At the implementation base, validators did not actively request SyncInfo. Ordered-root advancement conflates ordering and downstream delivery; duplicate queued batches panic; unavailable execution channels report success. Existing recovery can import unproved auxiliary retrieval data. Reset ACK waits are not bounded end to end. DKG reconstructs old transcript parameters using the currently compiled rounding algorithm.

## 2. Problem Model and End-to-End Behavior

- B1: a restarted validator actively acquires verified certificates and original pending blocks, reconstructs metadata and shares, and resumes commit without restarting healthy peers.
- B2: delivery of the same certified blocks is idempotent before queue, share-generation and execution side effects; overlapping batches preserve the original chain.
- B3: delivery failure remains retryable even with the same QC and ordered root equal to HOC. Reset discards old delivery progress and reconstructs from durable commit.
- B4: DKG algorithm selection uses the persisted session's start block timestamp under a chain-consistent hardfork, preserving legacy session interpretation. No production activation value is selected in this change.
- F1: untrusted auxiliary ledger info, block numbers and random bytes cannot become trusted pending-path recovery inputs.
- F2: missing/closed channels and reset ACK timeout produce errors, not false success; a failed reset cannot authorize a second writable pipeline.
- F3: duplicate or conflicting block identities are distinguished; stale pipeline generations cannot enqueue work into a new generation.

P0 requires old real 4/4 DKG fixtures for single-node and simultaneous/staggered two-node restart, preserved DB/safety, unchanged peer processes, original block commit and five-minute continued progress. Initial root-cause proof and full same-PID recovery of an uncooperative task require additional evidence and demonstrable task isolation; they cannot be claimed from queue tests.

## 3. Research, Findings, and Architecture Decision

- D1: reuse the existing `ConsensusHardforks` / `ForkCondition::Timestamp` framework, initialized by SDK from its chain spec. Add an independent DKG fork; query `session.start_time_us`, not wall clock/current epoch. No contract/ABI/session-layout change.
- D2: keep the legacy DKG algorithm unchanged; use the documented conservative rounding path only after the new fork. The fix targets slow (main) randomness; SDK continues to return no runtime fast configuration. Validate actual secrecy/reconstruction behavior independently.
- D3: pending same-epoch synchronization fetches the certified chain and uses normal share reconstruction, rather than importing peer execution metadata.
- D4: replay derives pending work from commit root and certified ordering; receivers deduplicate per-block before side effects. Serialize reset and new delivery, and use pipeline generations for queued work.
- D5: bound reset waits and require successful quiescence before reusing the pipeline. Timeout is failure, never evidence that old tasks stopped.

The alternatives rejected are global replacement of rounding, changing existing t=4 to t=3, importing unproved random bytes, reducing duplicate handling to ignoring assert, and treating timeout/abort as safe task isolation. Current source and local interfaces determine these fixes; no external API upgrade is involved.

## 4. Implementation Design

SDK owns validator sync scheduling, trusted pending-path retrieval, BlockStore reconciliation, execution delivery/reset, receiver deduplication, chain-spec registration and test orchestration. Gaptos owns the DKG hardfork identifier, legacy/new rounding selection and network elapsed-time underflow fix.

Keep `TExecutionClient::finalize_order` source contract stable. Missing/closed execution channel returns an executor error; callers propagate it. Delivery coordination uses an async lock. A replay may resend uncommitted certified blocks even after ordered-root advancement; RandManager and BufferManager validate block identity and trim only previously accepted prefixes before creating metadata, callbacks or execution requests.

Reset serializes with new delivery. Messages carry pipeline generation; each receiver invalidates its generation-local dedup state only on a coordinated reset. ACK outcome distinguishes success from failure; timeout leaves delivery unavailable until safely recovered/restarted. No production activation timestamp is inferred. Mainnet's authoritative chain-spec override leaves the new fork disabled.

### Serial Implementation Checklist

- [x] Establish SDK/gaptos branches, code evidence and local dependency wiring.
- [x] Implement session-timestamp hardfork, legacy-compatible conservative DKG path and independent tests.
- [x] Register SDK chain-spec fork and default-disabled production behavior.
- [x] Implement bounded validator active synchronization and authenticated pending-path retrieval.
- [x] Implement replayable BlockStore delivery and error propagation.
- [x] Implement receiver identity deduplication, generation handling and safe bounded reset.
- [x] Add focused integration/fault-injection coverage and isolated real-validator recovery harness.
- [x] Run focused package/build checks, review final diffs and execute feasible required E2E.
- [x] Reconcile evidence and remaining work; do not claim unexecuted acceptance passed.

## 5. Verification and E2E Design

Focused SDK commands use `RUSTFLAGS="--cfg tokio_unstable" cargo test --manifest-path aptos-core/consensus/Cargo.toml --lib <filter>` because the graph contains two aptos-consensus packages. Cover queued duplicates, overlaps/conflicts, failed delivery followed by same-QC retry, reset before consumption, stale generation, downstream channel loss and failed ACK.

Gaptos tests cover legacy transcript/weights, the incident stake vector, subset secrecy/liveness, slow reconstruction with V2 metadata and with no fast transcript, fork timestamp boundary and disabled/default behavior. Existing fast transcript tests are compatibility coverage; fast randomness is not enabled or separately optimized. Chain-spec tests cover missing config and authoritative mainnet overrides.

E2E Required: yes. Four real validators/RandManager, old t=4, original pending block, single and two-node restart with healthy peer PID preservation and common committed hash checks. The runner now checks the configured node PID and exact executable before signaling; uncertain ownership prevents cleanup. The new suite uses dedicated local ports and storage. The existing DummyExecutionClient recovery test cannot substitute for this acceptance.

No make lint-fix target is defined; do not invent a substitute lint target. No tools are installed or upgraded implicitly. Verification of deployment behavior requires actual execution results, not static script inspection.

## 6. Human Decisions and Interaction

The user requested applying the reviewed report to latest SDK main / gaptos aptos-node. They explicitly directed reuse of SDK's existing hardfork framework after clarification that contract modifications are not mandatory. Previous requirements prioritize single-node restart recovery before automatic recovery, and comments add the dual-node, compatibility, validation and receiver-idempotency requirements. No production activation timestamp or deployment is authorized.

The user subsequently limited the rounding fix to slow randomness, which is the
only runtime path enabled by the SDK. V2 DKG metadata may still include a fast
transcript; changing that metadata or introducing independent slow/fast weight
calculations is not needed for this fix. Shared rounded weights can affect both
transcript configurations after activation, so this does not promise identical
fast numeric parameters if fast randomness is enabled in a future change.

## 7. Outcome and Evidence

SDK and gaptos product changes are implemented in the isolated branches. No production timestamp or deployment is included. The changes are published as linked review PRs at the user’s request.

- Gaptos: hardfork tests 8/8, real DKG tests 14/14, inbound queue delay tests 3/3, DKG runtime tests 2/2. Four transcript recovery tests were rerun after strengthening V2 main-path reconstruction. Legacy transcripts are generated by the unchanged legacy implementation, not a separately built historical release.
- Slow-scope follow-up on 2026-12-08: gaptos real DKG tests passed 15/15 after adding no-fast metadata recovery and three-validator slow reconstruction. The V2 test also reconstructs using only slow shares. This follow-up changes only tests and documentation; SDK/reth runtime code, dependency pins and the earlier E2E evidence are unchanged.
- SDK: 20 focused consensus tests passed, covering authenticated pending recovery, same-QC replay, receiver identity deduplication, real WVUF shares, generation/reset safety, old-response draining, task lifetime and DAG epoch handling. A further real PipelinedBlock regression passed 1/1: repeated delivery and stamped clones retain the first insertion timestamp, fixing the sender-side panic discovered during live replay.
- All 61 gravity_node tests passed, including 10 DKG timestamp/configuration cases. Final gravity_node and gravity_cli binaries compiled successfully against the modified gaptos sources with api/failpoints.
- E2E runner ownership tests passed 7/7. The final four-validator run passed all six pytest items (three recovery scenarios and three evidence tests) in 18m28s. The runner stopped all four task-owned nodes after completion.

| Local recovery scenario | Original pending target committed after first restart request | Same-epoch observation |
| --- | --- | --- |
| Only node1, repeated twice | 13.857s / 13.882s | 301.699s |
| node1 + node2, simultaneous | 23.169s | 301.733s |
| node1 + node2, staggered | 25.455s | 301.658s |

All scenarios retained the real legacy t=4, n=4, weights [1,1,1,1] session. The original pending consensus block identities committed on every node; common execution hashes and nonzero randomness agreed throughout observation. Healthy peer PIDs remained unchanged. Databases, safety storage and identity were retained. Standalone SyncInfo broadcasts were suppressed, and fresh active SyncInfo responses were required after restart. Sanitized results are saved in `docs/test-results/2026-12-07-validator-ordered-recovery.json`. Every local node used the updated binary; these results do not establish mixed-version rollout acceptance.

The fixture forwards api/failpoints to the matching aptos-config sanitizer feature, explicitly pays sufficient transaction fees, enables the INFO logs used as evidence, retries the CL-to-EL config visibility window, and waits for a committed LI in the tested epoch before fault injection. Node validation is retained. A broad earlier test filter selected three existing DAG broadcast-receiver tests containing unchanged `todo!()` placeholders; the precise new-test filter passed.

Additional reset review fixed queued old phase responses after task quiescence. The execution aggregation task owns the batch lifetime guard and waits for all already-scheduled futures even after an earlier error; dropping an unpolled response cannot make reset mistake running work for quiescence. DAG adapters capture their bootstrap generation and use a virtual-genesis committed floor on epoch change. Failed state sync keeps an active pipeline unavailable; successful end-epoch shutdown permits subsequent durable-state sync.

Initial joint validation used a temporary local Git snapshot (`eb3fa2651c35812eb1546cca7e4236455a5aecf4`) to unify SDK and reth API-types identity. Publication pins gaptos `23cf634398724477ae06fbf815bdd0b2555e3c3b` and reth `b27db8c77ba9f5e6cdd991cabbca153c11539657`; no temporary patch config is required. Gaptos product sources match the tested snapshot byte for byte. The reth companion changes only Cargo.toml/Cargo.lock from the previously tested reth revision. The final Cargo.lock matches the tested graph after normalizing those Git source identities, and locked/offline full metadata validation confirms exactly one shared api-types package. The validation binaries were built from the earlier source-equivalent local snapshot; a full rebuild under the published Git source IDs is not claimed.

Review dependencies: https://github.com/Galxe/gravity-aptos/pull/83 then https://github.com/Galxe/gravity-reth/pull/471 then this SDK change. If merge strategy replaces these pinned commit IDs, update both manifests and the lockfile together and revalidate the graph.

## 8. Remaining Work

Review and merge the linked changes in dependency order; production activation scheduling; historical node1 root-cause evidence. The local four-validator fixture uses the updated binary on every node while preserving healthy peer PIDs across faults; it does not substitute for mixed-version acceptance with three historical peer binaries. That mixed-version rollout check remains outstanding. Full same-PID recovery of uncooperative tasks must not be represented as complete without a proven isolation mechanism and fault-injection evidence.
