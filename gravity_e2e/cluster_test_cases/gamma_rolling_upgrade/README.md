# Gamma Rolling Binary Upgrade E2E

This manual suite checks the Gamma rollout on chain 1337.

1. Start four equal-power validators on a pre-Gamma `gravity_node`.
2. Replace `node1` through `node4` one at a time while the latest block timestamp
   remains below `gammaTime`.
3. After every replacement, require RPC recovery, block catch-up, continued
   block production, a common canonical checkpoint, and exact running-binary
   hashes for the mixed old/new cluster.
4. Require all four validators to run the new binary before activation.
5. At the first crossing of `gammaTime`, verify the exact NativeOracle and OracleTaskConfig
   pre/post codehashes on all replicas while balance, nonce, and storage root
   remain unchanged.
6. Restart one upgraded validator after activation and require it to replay and
   rejoin the same canonical chain.

The suite uses a 30-minute epoch and requires at least ten minutes of epoch
headroom before every stop/start. It also asserts the rollout, activation, and
post-fork restart all stay in one epoch. Epoch-transition restart recovery is a
separate safety property and must not obscure the Gamma rolling result.

An old binary must never remain in the validator set at activation: it does not
apply the same block-start migration and would diverge from upgraded validators.

## Prepare Binaries

Build the baseline with the current SDK release pin and the candidate with
[gravity-reth #474](https://github.com/Galxe/gravity-reth/pull/474). The
candidate must switch to the callback-safe NativeOracle and Gamma
OracleTaskConfig before Metadata. Keep the binaries at separate paths.
Limit Rust parallelism on memory-constrained hosts:

```bash
export CARGO_BUILD_JOBS=2
export CARGO_INCREMENTAL=0
export MALLOC_ARENA_MAX=2

RUSTFLAGS='--cfg tokio_unstable' \
  cargo build -j2 --profile quick-release -p gravity_node
```

## Run

```bash
export GRAVITY_OLD_BINARY=/stable/path/old/gravity_node
export GRAVITY_NEW_BINARY=/stable/path/new/gravity_node

./gravity_e2e/run_test.sh \
  gamma_rolling_upgrade \
  --force-init \
  --log-cli-level=INFO
```

By default the hook schedules `gammaTime` 900 seconds ahead. A manual run may
override that delay, provided there is enough headroom for all four replacements:

```bash
GAMMA_ROLLING_ACTIVATION_DELAY_SECONDS=1200 \
GAMMA_ROLLING_MIN_SECONDS_PER_NODE=180 \
  ./gravity_e2e/run_test.sh \
    gamma_rolling_upgrade \
    --force-init \
    --log-cli-level=INFO
```

`GAMMA_ROLLING_BLOCK_TIMEOUT_SECONDS` defaults to 900 seconds and bounds
each catch-up or activation wait. Increase it for slower CI workers rather than
shortening the activation delay until the four replacements lose safe headroom.

The ignored `artifacts/gamma_rolling_upgrade_summary.json` records every
binary replacement, canonical checkpoint, activation snapshot, storage guard,
and post-fork restart. The suite deploys an empty relayer mapping and makes no
external data-provider request.
