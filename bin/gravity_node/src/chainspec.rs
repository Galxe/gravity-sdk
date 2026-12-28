//! Gravity chain-spec parser with per-chain hardcoded hardfork overrides.
//!
//! When the binary is the authoritative source of hardfork timestamps for a
//! given chain id, the override table is applied to the [`alloy_genesis::Genesis`]
//! value BEFORE `From<Genesis> for ChainSpec` runs in greth. This guarantees:
//!
//! - The constructed [`ChainSpec`] (and its derived `genesis_header`, `fork_id`, `fork_filter`)
//!   reflects the binary's authoritative values from the moment the `Arc<ChainSpec>` is built — no
//!   post-construction mutation, no `Arc::get_mut`, no `OnceLock` timing pain.
//! - The CL side (main.rs `consensus_hardforks_from_genesis_extra_fields`) reads `alphaTime` from
//!   the **same** mutated `extra_fields`, so EL and CL see one consistent view from a single source
//!   of truth.
//!
//! For named chains (`mainnet` / `sepolia` / `holesky` / `hoodi` / `dev`)
//! we delegate to upstream [`EthereumChainSpecParser`] unchanged — those
//! cached LazyLock statics are not gravity-owned chains.
//!
//! # Override semantics
//!
//! Each gated fork has one of two states:
//!
//! * `Some(ts)` → write the timestamp into the corresponding genesis field, overriding whatever the
//!   operator supplied.
//! * `None`     → remove the operator-supplied value if present; the fork will not activate.
//!
//! # Bypass risk
//!
//! Override runs inside [`GravityChainSpecParser::parse`], which means any
//! code path that constructs a [`ChainSpec`] for a gravity chain id WITHOUT
//! going through this parser silently skips the override. Concretely this
//! includes:
//!
//! - `greth::reth_chainspec::ChainSpecBuilder` and direct struct-literal construction in tests /
//!   fixtures inside greth.
//! - A future CLI command that bypasses [`crate::cli::Cli`].
//! - Anywhere in this binary that calls `From<Genesis> for ChainSpec` directly on a hand-built
//!   `Genesis` for a gravity chain id.
//!
//! Today the only production funnel for gravity mainnet and Longevity testnet
//! (`--chain $GENESIS_PATH`) goes through this parser, so the practical
//! risk is zero. The tripwire test
//! [`tests::chainspec_builder_mainnet_does_not_match_gravity_chain_id`]
//! guards the most likely accidental case.
//!
//! # Invariant: no runtime inputs
//!
//! This parser reads ONLY the CLI `--chain` string and the compile-time
//! [`HARDCODED`] table. Do NOT introduce reads from environment variables,
//! RPC, config files, or any other runtime input — the whole point is that
//! two nodes built from the same commit on the same chain id compute
//! identical fork conditions. To re-time a fork, ship a new binary; there
//! is no in-place override path by design.

use crate::fork_times::*;
use alloy_genesis::Genesis;
use greth::{
    reth::chainspec::EthereumChainSpecParser,
    reth_chainspec::{ChainSpec, LONGEVITY_TESTNET_CHAIN_ID},
    reth_cli::chainspec::{parse_genesis, ChainSpecParser},
};
use std::{fmt, sync::Arc};

/// Gravity mainnet chain id.
pub const GRAVITY_MAINNET_CHAIN_ID: u64 = 127_001;

/// Per-chain hardcoded override. Each field gates one fork.
///
/// `alpha_time` is written into `genesis.config.extra_fields["alphaTime"]`,
/// which is the same key the CL side reads. So a single
/// `alpha_time: Some(ts)` entry pins **both** EL and CL Alpha to
/// the same authoritative timestamp.
///
/// `beta_time` is written into `extra_fields["betaTime"]` (EL-only Gravity
/// hardfork). `osaka_time` maps to the typed `ChainConfig.osaka_time` field.
struct GravityForkOverrides {
    /// Maps to `genesis.config.prague_time` (typed field on `ChainConfig`).
    prague_time: Option<u64>,
    /// Maps to `genesis.config.osaka_time` (typed field on `ChainConfig`).
    osaka_time: Option<u64>,
    /// Maps to `genesis.config.extra_fields["alphaTime"]`. EL reads this in
    /// `From<Genesis>`; the CL side reads the same key in main.rs's
    /// `consensus_hardforks_from_genesis_extra_fields`.
    alpha_time: Option<u64>,
    /// Maps to `genesis.config.extra_fields["betaTime"]`. EL reads this in
    /// `From<Genesis>` for `GravityHardfork::Beta`. Fail-closed if unset.
    beta_time: Option<u64>,
    /// Maps to `genesis.config.extra_fields["gammaTime"]`. Reth applies Gamma
    /// at block start except on Longevity, which retains its block-end migration.
    gamma_time: Option<u64>,
    /// Maps to `genesis.config.extra_fields["testnetOwnerFixTime"]`. greth
    /// additionally requires the Longevity testnet chain id.
    testnet_owner_fix_time: Option<u64>,
    /// Maps to `genesis.config.extra_fields["testnetOwnerFixV2Time"]`. greth
    /// additionally requires the Longevity testnet chain id.
    testnet_owner_fix_v2_time: Option<u64>,
    /// Reth schedules TestnetPostGamma from `oracleTaskInstallTime`. The
    /// separate `oracleTaskInstall` object must be supplied in testnet
    /// genesis and is validated by Reth at full node startup.
    testnet_post_gamma_time: Option<u64>,
}

impl GravityForkOverrides {
    /// Gravity forks keyed by the genesis `extra_fields` name greth reads,
    /// in the order their override events are reported.
    fn extra_field_forks(&self) -> [(&'static str, Option<u64>); 6] {
        [
            ("alphaTime", self.alpha_time),
            ("betaTime", self.beta_time),
            ("gammaTime", self.gamma_time),
            ("testnetOwnerFixTime", self.testnet_owner_fix_time),
            ("testnetOwnerFixV2Time", self.testnet_owner_fix_v2_time),
            ("oracleTaskInstallTime", self.testnet_post_gamma_time),
        ]
    }
}

/// Chain ids the binary owns. Listed entries are authoritative for the
/// forks they enumerate; operator-supplied values are discarded.
///
/// Adding or modifying an entry on a shipped chain id is a consensus
/// change. The PR doing so must reference the onchain governance or
/// coordination record that authorised the timestamp.
const HARDCODED: &[(u64, GravityForkOverrides)] = &[
    (
        GRAVITY_MAINNET_CHAIN_ID,
        GravityForkOverrides {
            prague_time: Some(GRAVITY_MAINNET_PRAGUE_TIME),
            osaka_time: Some(GRAVITY_MAINNET_BETA_OSAKA_TIME),
            alpha_time: Some(GRAVITY_MAINNET_ALPHA_TIME),
            beta_time: Some(GRAVITY_MAINNET_BETA_OSAKA_TIME),
            gamma_time: Some(GRAVITY_MAINNET_GAMMA_TIME),
            testnet_owner_fix_time: None,
            testnet_owner_fix_v2_time: None,
            testnet_post_gamma_time: None,
        },
    ),
    (
        LONGEVITY_TESTNET_CHAIN_ID,
        GravityForkOverrides {
            prague_time: Some(LONGEVITY_TESTNET_PRAGUE_TIME),
            osaka_time: Some(LONGEVITY_TESTNET_BETA_OSAKA_TIME),
            alpha_time: Some(LONGEVITY_TESTNET_ALPHA_TIME),
            beta_time: Some(LONGEVITY_TESTNET_BETA_OSAKA_TIME),
            gamma_time: Some(LONGEVITY_TESTNET_GAMMA_TIME),
            testnet_owner_fix_time: Some(LONGEVITY_TESTNET_OWNER_FIX_TIME),
            testnet_owner_fix_v2_time: Some(LONGEVITY_TESTNET_OWNER_FIX_V2_TIME),
            testnet_post_gamma_time: Some(LONGEVITY_TESTNET_POST_GAMMA_TIME),
        },
    ),
];

/// [`ChainSpecParser`] that wraps [`EthereumChainSpecParser`] and applies
/// the hardcoded override on the file / inline-JSON fallthrough path
/// BEFORE `From<Genesis>` runs.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct GravityChainSpecParser;

impl ChainSpecParser for GravityChainSpecParser {
    type ChainSpec = ChainSpec;
    // Inherit named-chain list from upstream so `--chain dev` etc. still
    // resolve through the cached LazyLock statics. None of these are
    // gravity-owned chain ids, so delegation is safe.
    const SUPPORTED_CHAINS: &'static [&'static str] = EthereumChainSpecParser::SUPPORTED_CHAINS;

    fn parse(s: &str) -> eyre::Result<Arc<Self::ChainSpec>> {
        // Named-chain fast path: delegate.
        if Self::SUPPORTED_CHAINS.contains(&s) {
            return EthereumChainSpecParser::parse(s);
        }
        // Fallthrough: file path or inline JSON. Parse, mutate, then
        // hand the mutated Genesis to `From<Genesis> for ChainSpec`.
        let mut g = parse_genesis(s)?;
        let events = apply_overrides(&mut g);
        // `tracing` is not yet initialized — `clap` calls us inside
        // `Cli::parse()`, before `main()` reaches `cli.run()` which
        // installs the subscriber. Use `eprintln!` so operators see the
        // diff in stderr (production `start.sh` redirects stderr into
        // `${LOG_DIR}/debug.log`). A silent override masks root causes
        // like a genesis regen that drops a hardfork field.
        for ev in &events {
            eprintln!("{ev}");
        }
        Ok(Arc::new(g.into()))
    }
}

/// A fork whose effective condition was changed by the override relative
/// to what the operator supplied in genesis. Emitted to stderr by
/// [`GravityChainSpecParser::parse`] so a `genesis != binary` mismatch is
/// visible at startup rather than silently papered over.
///
/// The fields are intentionally raw `Option<u64>` (genesis-supplied vs.
/// binary-forced) so the message can be grepped programmatically.
#[derive(Debug, PartialEq, Eq)]
struct OverrideEvent {
    chain_id: u64,
    fork: &'static str,
    genesis: Option<u64>,
    forced: Option<u64>,
}

impl fmt::Display for OverrideEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn opt(v: Option<u64>) -> String {
            v.map(|t| t.to_string()).unwrap_or_else(|| "<unset>".to_string())
        }
        write!(
            f,
            "WARN [GravityChainSpecParser] chainId {}: binary forces {} = {}; \
             genesis says {}. Update genesis to match if this is unexpected.",
            self.chain_id,
            self.fork,
            opt(self.forced),
            opt(self.genesis),
        )
    }
}

/// Apply the hardcoded schedule for `g.config.chain_id` (if listed) in
/// place. Returns a list of forks whose condition was actually changed by
/// the override (i.e. genesis disagreed with the binary). Caller decides
/// how to surface these — `parse()` writes them to stderr. No-op (and
/// empty events vec) if the chain id is not in [`HARDCODED`].
fn apply_overrides(g: &mut Genesis) -> Vec<OverrideEvent> {
    let mut events = Vec::new();
    let Some((_, ov)) = HARDCODED.iter().find(|(id, _)| *id == g.config.chain_id) else {
        return events;
    };
    let chain_id = g.config.chain_id;

    // Typed `ChainConfig` fields. `Some` overwrites, `None` clears.
    if g.config.prague_time != ov.prague_time {
        events.push(OverrideEvent {
            chain_id,
            fork: "prague_time",
            genesis: g.config.prague_time,
            forced: ov.prague_time,
        });
        g.config.prague_time = ov.prague_time;
    }
    if g.config.osaka_time != ov.osaka_time {
        events.push(OverrideEvent {
            chain_id,
            fork: "osaka_time",
            genesis: g.config.osaka_time,
            forced: ov.osaka_time,
        });
        g.config.osaka_time = ov.osaka_time;
    }

    // Gravity hardforks live in `extra_fields`. `OtherFields` derefs to
    // `BTreeMap<String, serde_json::Value>`, so we can `insert` / `remove`
    // directly.
    for (key, forced) in ov.extra_field_forks() {
        let genesis = g.config.extra_fields.get(key).and_then(|v| v.as_u64());
        if genesis == forced {
            continue;
        }
        events.push(OverrideEvent { chain_id, fork: key, genesis, forced });
        match forced {
            Some(t) => {
                g.config.extra_fields.insert(key.to_string(), serde_json::Value::from(t));
            }
            None => {
                g.config.extra_fields.remove(key);
            }
        }
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use greth::{
        reth_chainspec::{
            ChainSpecBuilder, EthereumHardfork, EthereumHardforks, ForkCondition, GravityHardfork,
        },
        reth_evm_ethereum::hardfork::testnet_post_gamma::validate_startup_config,
    };

    /// A chain id outside [`HARDCODED`] (the e2e cluster chain id), used to
    /// prove genesis values pass through untouched.
    const UNLISTED_CHAIN_ID: u64 = 1337;

    /// Optional hardfork fields for synthetic genesis JSON used by tests.
    #[derive(Clone, Copy, Default)]
    struct ForkInputs {
        prague: Option<u64>,
        osaka: Option<u64>,
        alpha: Option<u64>,
        beta: Option<u64>,
        gamma: Option<u64>,
        owner_fix: Option<u64>,
        owner_fix_v2: Option<u64>,
        post_gamma: Option<u64>,
    }

    fn opt_field(name: &str, value: Option<u64>) -> String {
        match value {
            Some(t) => format!(r#","{name}":{t}"#),
            None => String::new(),
        }
    }

    fn genesis_json(chain_id: u64, forks: ForkInputs) -> String {
        let prague = opt_field("pragueTime", forks.prague);
        let osaka = opt_field("osakaTime", forks.osaka);
        let alpha = opt_field("alphaTime", forks.alpha);
        let beta = opt_field("betaTime", forks.beta);
        let gamma = opt_field("gammaTime", forks.gamma);
        let owner_fix = opt_field("testnetOwnerFixTime", forks.owner_fix);
        let owner_fix_v2 = opt_field("testnetOwnerFixV2Time", forks.owner_fix_v2);
        let post_gamma = opt_field("oracleTaskInstallTime", forks.post_gamma);
        format!(
            r#"{{"config":{{"chainId":{chain_id},"homesteadBlock":0,"eip150Block":0,"eip155Block":0,"eip158Block":0,"byzantiumBlock":0,"constantinopleBlock":0,"petersburgBlock":0,"istanbulBlock":0,"berlinBlock":0,"londonBlock":0,"terminalTotalDifficulty":0,"terminalTotalDifficultyPassed":true,"shanghaiTime":0,"cancunTime":0{prague}{osaka}{alpha}{beta}{gamma}{owner_fix}{owner_fix_v2}{post_gamma}}},"nonce":"0x0","timestamp":"0x0","extraData":"0x","gasLimit":"0x4c4b40","difficulty":"0x0","mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000","coinbase":"0x0000000000000000000000000000000000000000","alloc":{{}},"number":"0x0","gasUsed":"0x0","parentHash":"0x0000000000000000000000000000000000000000000000000000000000000000"}}"#
        )
    }

    fn build_via_parser(chain_id: u64, forks: ForkInputs) -> Arc<ChainSpec> {
        let s = genesis_json(chain_id, forks);
        GravityChainSpecParser::parse(&s).expect("parse should succeed")
    }

    fn mainnet_overrides() -> &'static GravityForkOverrides {
        HARDCODED
            .iter()
            .find(|(id, _)| *id == GRAVITY_MAINNET_CHAIN_ID)
            .map(|(_, ov)| ov)
            .expect("mainnet must be in HARDCODED")
    }

    fn table_prague_timestamp() -> u64 {
        mainnet_overrides().prague_time.expect("mainnet must have a Some(ts) Prague entry")
    }

    fn table_osaka_timestamp() -> u64 {
        mainnet_overrides().osaka_time.expect("mainnet must have a Some(ts) Osaka entry")
    }

    fn table_alpha_timestamp() -> u64 {
        mainnet_overrides().alpha_time.expect("mainnet must have a Some(ts) Alpha entry")
    }

    fn table_beta_timestamp() -> u64 {
        mainnet_overrides().beta_time.expect("mainnet must have a Some(ts) Beta entry")
    }

    /// Genesis that already matches every mainnet table entry — silent apply.
    fn matching_mainnet_forks() -> ForkInputs {
        ForkInputs {
            prague: Some(table_prague_timestamp()),
            osaka: Some(table_osaka_timestamp()),
            alpha: Some(table_alpha_timestamp()),
            beta: Some(table_beta_timestamp()),
            gamma: Some(1_799_118_000), // 2027-01-05 03:00 UTC
            ..Default::default()
        }
    }

    /// Longevity testnet schedule, mapped fork-by-fork without going through
    /// [`HARDCODED`], so a constant wired to the wrong fork in the table
    /// fails the schedule assertions. Check the planned fork against its
    /// coordinated timestamp independently of the production constant.
    fn expected_testnet_forks() -> ForkInputs {
        ForkInputs {
            prague: Some(LONGEVITY_TESTNET_PRAGUE_TIME),
            osaka: Some(LONGEVITY_TESTNET_BETA_OSAKA_TIME),
            alpha: Some(LONGEVITY_TESTNET_ALPHA_TIME),
            beta: Some(LONGEVITY_TESTNET_BETA_OSAKA_TIME),
            gamma: Some(LONGEVITY_TESTNET_GAMMA_TIME),
            owner_fix: Some(LONGEVITY_TESTNET_OWNER_FIX_TIME),
            owner_fix_v2: Some(LONGEVITY_TESTNET_OWNER_FIX_V2_TIME),
            post_gamma: Some(1_797_951_600),
        }
    }

    // ---------- Trait wiring ----------

    /// All named chains still resolve via the inherited delegation.
    #[test]
    fn parse_known_chains_delegates_to_upstream() {
        for &chain in GravityChainSpecParser::SUPPORTED_CHAINS {
            assert!(
                GravityChainSpecParser::parse(chain).is_ok(),
                "Failed to parse named chain `{chain}`",
            );
        }
    }

    // ---------- Ethereum-side: Prague override ----------

    #[test]
    fn mainnet_overrides_prague_when_genesis_supplies_a_different_value() {
        let table_ts = table_prague_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { prague: Some(100), ..matching_mainnet_forks() },
        );
        assert_eq!(
            cs.hardforks.fork(EthereumHardfork::Prague),
            ForkCondition::Timestamp(table_ts),
            "binary value must win over genesis",
        );
        assert!(!cs.is_prague_active_at_timestamp(100));
        assert!(!cs.is_prague_active_at_timestamp(table_ts - 1));
        assert!(cs.is_prague_active_at_timestamp(table_ts));
    }

    #[test]
    fn mainnet_overrides_prague_when_genesis_omits_it() {
        let table_ts = table_prague_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { prague: None, ..matching_mainnet_forks() },
        );
        assert_eq!(cs.hardforks.fork(EthereumHardfork::Prague), ForkCondition::Timestamp(table_ts),);
        assert!(!cs.is_prague_active_at_timestamp(table_ts - 1));
        assert!(cs.is_prague_active_at_timestamp(table_ts));
    }

    #[test]
    fn non_mainnet_chain_id_passes_prague_through() {
        // Chain id not in the table, so genesis wins.
        let cs = build_via_parser(
            UNLISTED_CHAIN_ID,
            ForkInputs { prague: Some(100), ..Default::default() },
        );
        assert_eq!(cs.hardforks.fork(EthereumHardfork::Prague), ForkCondition::Timestamp(100),);
        assert!(cs.is_prague_active_at_timestamp(100));
        assert!(!cs.is_prague_active_at_timestamp(99));
    }

    #[test]
    fn mainnet_does_not_touch_shanghai_or_cancun() {
        let cs = build_via_parser(GRAVITY_MAINNET_CHAIN_ID, ForkInputs::default());
        assert!(cs.is_shanghai_active_at_timestamp(0));
        assert!(cs.is_cancun_active_at_timestamp(0));
    }

    // ---------- Ethereum-side: Osaka override ----------

    #[test]
    fn mainnet_overrides_osaka_when_genesis_supplies_a_different_value() {
        let table_ts = table_osaka_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { osaka: Some(100), ..matching_mainnet_forks() },
        );
        assert_eq!(
            cs.hardforks.fork(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(table_ts),
            "binary value must win over genesis",
        );
        assert!(!cs.is_osaka_active_at_timestamp(100));
        assert!(!cs.is_osaka_active_at_timestamp(table_ts - 1));
        assert!(cs.is_osaka_active_at_timestamp(table_ts));
    }

    #[test]
    fn mainnet_overrides_osaka_when_genesis_omits_it() {
        let table_ts = table_osaka_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { osaka: None, ..matching_mainnet_forks() },
        );
        assert_eq!(cs.hardforks.fork(EthereumHardfork::Osaka), ForkCondition::Timestamp(table_ts),);
        assert!(!cs.is_osaka_active_at_timestamp(table_ts - 1));
        assert!(cs.is_osaka_active_at_timestamp(table_ts));
    }

    #[test]
    fn non_mainnet_chain_id_passes_osaka_through() {
        let cs = build_via_parser(
            UNLISTED_CHAIN_ID,
            ForkInputs { osaka: Some(100), ..Default::default() },
        );
        assert_eq!(cs.hardforks.fork(EthereumHardfork::Osaka), ForkCondition::Timestamp(100),);
        assert!(cs.is_osaka_active_at_timestamp(100));
        assert!(!cs.is_osaka_active_at_timestamp(99));
    }

    // ---------- Gravity-side (extra_fields): Alpha override ----------

    #[test]
    fn mainnet_overrides_alpha_when_genesis_supplies_a_different_value() {
        let table_ts = table_alpha_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { alpha: Some(100), ..matching_mainnet_forks() },
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("alphaTime").and_then(|v| v.as_u64()),
            Some(table_ts),
            "binary value must win over genesis",
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Alpha),
            ForkCondition::Timestamp(table_ts),
        );
        assert!(!cs.gravity_hardforks.is_fork_active_at_timestamp(GravityHardfork::Alpha, 100));
        assert!(!cs
            .gravity_hardforks
            .is_fork_active_at_timestamp(GravityHardfork::Alpha, table_ts - 1));
        assert!(cs.gravity_hardforks.is_fork_active_at_timestamp(GravityHardfork::Alpha, table_ts));
    }

    #[test]
    fn mainnet_overrides_alpha_when_genesis_omits_it() {
        let table_ts = table_alpha_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { alpha: None, ..matching_mainnet_forks() },
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("alphaTime").and_then(|v| v.as_u64()),
            Some(table_ts),
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Alpha),
            ForkCondition::Timestamp(table_ts),
        );
    }

    #[test]
    fn non_mainnet_chain_id_passes_alpha_through() {
        // Not in the table, so the operator's alphaTime survives in
        // extra_fields, and the CL side will pick it up at startup.
        let cs = build_via_parser(
            UNLISTED_CHAIN_ID,
            ForkInputs { alpha: Some(100), ..Default::default() },
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("alphaTime").and_then(|v| v.as_u64()),
            Some(100),
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Alpha),
            ForkCondition::Timestamp(100),
        );
    }

    // ---------- Gravity-side (extra_fields): Beta override ----------

    #[test]
    fn mainnet_overrides_beta_when_genesis_supplies_a_different_value() {
        let table_ts = table_beta_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { beta: Some(100), ..matching_mainnet_forks() },
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("betaTime").and_then(|v| v.as_u64()),
            Some(table_ts),
            "binary value must win over genesis",
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Beta),
            ForkCondition::Timestamp(table_ts),
        );
        assert!(!cs.gravity_hardforks.is_fork_active_at_timestamp(GravityHardfork::Beta, 100));
        assert!(!cs
            .gravity_hardforks
            .is_fork_active_at_timestamp(GravityHardfork::Beta, table_ts - 1));
        assert!(cs.gravity_hardforks.is_fork_active_at_timestamp(GravityHardfork::Beta, table_ts));
    }

    #[test]
    fn mainnet_overrides_beta_when_genesis_omits_it() {
        let table_ts = table_beta_timestamp();
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { beta: None, ..matching_mainnet_forks() },
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("betaTime").and_then(|v| v.as_u64()),
            Some(table_ts),
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Beta),
            ForkCondition::Timestamp(table_ts),
        );
    }

    #[test]
    fn non_mainnet_chain_id_passes_beta_through() {
        let cs = build_via_parser(
            UNLISTED_CHAIN_ID,
            ForkInputs { beta: Some(100), ..Default::default() },
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("betaTime").and_then(|v| v.as_u64()),
            Some(100),
        );
        assert_eq!(cs.gravity_hardforks.fork(GravityHardfork::Beta), ForkCondition::Timestamp(100),);
    }

    // ---------- Unified-view invariant ----------

    /// D-1 explicitly DOES mutate `chain_spec.genesis` (unlike #369's
    /// EL-local property). This is intentional: it gives EL and CL one
    /// consistent view. Asserting both directions makes the contract
    /// explicit.
    #[test]
    fn post_override_genesis_reflects_the_table() {
        let cs = build_via_parser(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs {
                prague: Some(100),
                osaka: Some(200),
                alpha: Some(50),
                beta: Some(60),
                ..Default::default()
            },
        );
        assert_eq!(
            cs.genesis().config.prague_time,
            Some(table_prague_timestamp()),
            "preserved Genesis must reflect the table (Prague)",
        );
        assert_eq!(
            cs.genesis().config.osaka_time,
            Some(table_osaka_timestamp()),
            "preserved Genesis must reflect the table (Osaka)",
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("alphaTime").and_then(|v| v.as_u64()),
            Some(table_alpha_timestamp()),
            "preserved Genesis must reflect the table (alphaTime)",
        );
        assert_eq!(
            cs.genesis().config.extra_fields.get("betaTime").and_then(|v| v.as_u64()),
            Some(table_beta_timestamp()),
            "preserved Genesis must reflect the table (betaTime)",
        );
        assert_eq!(
            cs.hardforks.fork(EthereumHardfork::Prague),
            ForkCondition::Timestamp(table_prague_timestamp()),
        );
        assert_eq!(
            cs.hardforks.fork(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(table_osaka_timestamp()),
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Alpha),
            ForkCondition::Timestamp(table_alpha_timestamp()),
        );
        assert_eq!(
            cs.gravity_hardforks.fork(GravityHardfork::Beta),
            ForkCondition::Timestamp(table_beta_timestamp()),
        );
    }

    // ---------- Idempotency ----------

    #[test]
    fn parse_is_idempotent_on_mainnet() {
        let s = genesis_json(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs {
                prague: Some(100),
                osaka: Some(200),
                alpha: Some(50),
                beta: Some(60),
                ..Default::default()
            },
        );
        let a = GravityChainSpecParser::parse(&s).expect("parse a");
        let b = GravityChainSpecParser::parse(&s).expect("parse b");
        assert_eq!(a.hardforks, b.hardforks);
        assert_eq!(a.genesis_hash(), b.genesis_hash());
    }

    // ---------- Bypass tripwire ----------

    /// `ChainSpecBuilder` bypasses `GravityChainSpecParser`. Today this is
    /// safe because upstream `MAINNET` has chain id 1, not 127001. If a
    /// future change ever makes this assertion false, the bypass becomes a
    /// real bug and this test fails loud.
    #[test]
    fn chainspec_builder_mainnet_does_not_match_gravity_chain_id() {
        assert_ne!(ChainSpecBuilder::mainnet().build().chain.id(), GRAVITY_MAINNET_CHAIN_ID,);
    }

    // ---------- Governance pin ----------

    /// Consensus-affecting pin: this is the gravity-mainnet Prague
    /// activation timestamp, sourced from the deployed mainnet genesis
    /// (`gravity-mainet-gitops/genesis.json` → `config.pragueTime`).
    /// Changing this value requires onchain governance / network-wide
    /// coordination — this test exists specifically to catch a casual edit.
    #[test]
    fn gravity_mainnet_prague_timestamp_pinned_to_governance_value() {
        assert_eq!(table_prague_timestamp(), 1_782_709_200);
    }

    /// Consensus-affecting pin: 2026-07-27 13:00:00 Beijing (UTC+08:00),
    /// equivalent to 2026-07-27 05:00:00 UTC. Changing this value requires
    /// network-wide coordination.
    #[test]
    fn gravity_mainnet_alpha_timestamp_pinned_to_coordinated_value() {
        assert_eq!(table_alpha_timestamp(), 1_785_128_400);
    }

    /// Consensus-affecting pin: 2026-08-18 02:00:00 UTC. Beta and Osaka share
    /// this wall-clock. Changing either value requires network-wide coordination.
    #[test]
    fn gravity_mainnet_beta_osaka_timestamp_pinned_to_coordinated_value() {
        assert_eq!(table_beta_timestamp(), 1_787_018_400);
        assert_eq!(table_osaka_timestamp(), 1_787_018_400);
        assert_eq!(table_beta_timestamp(), table_osaka_timestamp());
        assert_eq!(GRAVITY_MAINNET_BETA_OSAKA_TIME, 1_787_018_400);
    }

    // ---------- Mismatch-warning event emission ----------

    /// Parse the JSON helper directly to a `Genesis` (without running the
    /// override) so tests can call `apply_overrides` themselves and assert
    /// on the returned events.
    fn parse_genesis_only(chain_id: u64, forks: ForkInputs) -> Genesis {
        let s = genesis_json(chain_id, forks);
        serde_json::from_str(&s).expect("valid genesis json")
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_prague_differs() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { prague: Some(100), ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "prague_time");
        assert_eq!(events[0].genesis, Some(100));
        assert_eq!(events[0].forced, Some(table_prague_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_omits_prague() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { prague: None, ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "prague_time");
        assert_eq!(events[0].genesis, None);
        assert_eq!(events[0].forced, Some(table_prague_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_osaka_differs() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { osaka: Some(100), ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "osaka_time");
        assert_eq!(events[0].genesis, Some(100));
        assert_eq!(events[0].forced, Some(table_osaka_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_omits_osaka() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { osaka: None, ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "osaka_time");
        assert_eq!(events[0].genesis, None);
        assert_eq!(events[0].forced, Some(table_osaka_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_supplies_alpha() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { alpha: Some(100), ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "alphaTime");
        assert_eq!(events[0].genesis, Some(100));
        assert_eq!(events[0].forced, Some(table_alpha_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_omits_alpha() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { alpha: None, ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        // Prague/Osaka/Beta already match. A deployed genesis without
        // alphaTime must visibly report the timestamp forced by this binary.
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "alphaTime");
        assert_eq!(events[0].genesis, None);
        assert_eq!(events[0].forced, Some(table_alpha_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_supplies_beta() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { beta: Some(100), ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "betaTime");
        assert_eq!(events[0].genesis, Some(100));
        assert_eq!(events[0].forced, Some(table_beta_timestamp()));
    }

    #[test]
    fn apply_overrides_emits_event_when_genesis_omits_beta() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs { beta: None, ..matching_mainnet_forks() },
        );
        let events = apply_overrides(&mut g);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fork, "betaTime");
        assert_eq!(events[0].genesis, None);
        assert_eq!(events[0].forced, Some(table_beta_timestamp()));
    }

    /// All gated forks disagree → all events fire, in apply order.
    #[test]
    fn apply_overrides_emits_all_events_when_all_disagree() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs {
                prague: Some(42),
                osaka: Some(43),
                alpha: Some(99),
                beta: Some(100),
                gamma: Some(101),
                owner_fix: Some(102),
                owner_fix_v2: Some(103),
                post_gamma: Some(104),
            },
        );
        let forks: Vec<_> = apply_overrides(&mut g).iter().map(|ev| ev.fork).collect();
        assert_eq!(
            forks,
            [
                "prague_time",
                "osaka_time",
                "alphaTime",
                "betaTime",
                "gammaTime",
                "testnetOwnerFixTime",
                "testnetOwnerFixV2Time",
                "oracleTaskInstallTime",
            ],
        );
    }

    /// Genesis already matches the binary on every gated fork → silent.
    #[test]
    fn apply_overrides_is_silent_when_genesis_already_matches_table() {
        let mut g = parse_genesis_only(GRAVITY_MAINNET_CHAIN_ID, matching_mainnet_forks());
        let events = apply_overrides(&mut g);
        assert!(events.is_empty(), "no events when genesis agrees with the table");
    }

    /// Chain id not in `HARDCODED` → entirely no-op, no events even if
    /// genesis sets values that would mismatch the gravity-mainnet table.
    #[test]
    fn apply_overrides_is_silent_for_chain_id_not_in_table() {
        let mut g = parse_genesis_only(
            UNLISTED_CHAIN_ID,
            ForkInputs {
                prague: Some(100),
                osaka: Some(200),
                alpha: Some(50),
                beta: Some(60),
                gamma: Some(70),
                owner_fix: Some(80),
                owner_fix_v2: Some(90),
                post_gamma: Some(100),
            },
        );
        let events = apply_overrides(&mut g);
        assert!(events.is_empty(), "no events for chain id outside HARDCODED");
    }

    /// The stderr line is grep-friendly: stable prefix, raw values, and
    /// `<unset>` token for `None`. Tested so future formatting changes
    /// have to consciously update operator-facing strings.
    #[test]
    fn override_event_display_is_grep_friendly() {
        let ev = OverrideEvent {
            chain_id: GRAVITY_MAINNET_CHAIN_ID,
            fork: "prague_time",
            genesis: None,
            forced: Some(1_782_709_200),
        };
        let s = format!("{ev}");
        assert!(s.starts_with("WARN [GravityChainSpecParser]"), "got: {s}");
        assert!(s.contains("chainId 127001"), "got: {s}");
        assert!(s.contains("prague_time"), "got: {s}");
        assert!(s.contains("1782709200"), "got: {s}");
        assert!(s.contains("<unset>"), "got: {s}");
    }

    // ---------- Full schedule ----------

    fn condition(ts: Option<u64>) -> ForkCondition {
        ts.map_or(ForkCondition::Never, ForkCondition::Timestamp)
    }

    /// Asserts every fork the table gates; `None` means never scheduled.
    fn assert_schedule(cs: &ChainSpec, want: ForkInputs) {
        assert_eq!(cs.hardforks.fork(EthereumHardfork::Prague), condition(want.prague), "Prague");
        assert_eq!(cs.hardforks.fork(EthereumHardfork::Osaka), condition(want.osaka), "Osaka");
        let gravity = &cs.gravity_hardforks;
        assert_eq!(gravity.fork(GravityHardfork::Alpha), condition(want.alpha), "Alpha");
        assert_eq!(gravity.fork(GravityHardfork::Beta), condition(want.beta), "Beta");
        assert_eq!(gravity.fork(GravityHardfork::Gamma), condition(want.gamma), "Gamma");
        assert_eq!(
            gravity.fork(GravityHardfork::TestnetOwnerFix),
            condition(want.owner_fix),
            "TestnetOwnerFix",
        );
        assert_eq!(
            gravity.fork(GravityHardfork::TestnetOwnerFixV2),
            condition(want.owner_fix_v2),
            "TestnetOwnerFixV2",
        );
        assert_eq!(
            gravity.fork(GravityHardfork::TestnetPostGamma),
            condition(want.post_gamma),
            "TestnetPostGamma",
        );
    }

    // ---------- Longevity testnet ----------

    #[test]
    fn testnet_schedule_is_forced_when_genesis_omits_every_fork() {
        let cs = build_via_parser(LONGEVITY_TESTNET_CHAIN_ID, ForkInputs::default());
        assert_schedule(&cs, expected_testnet_forks());
        // Scheduling the fork must not let an unconfigured node skip the installation.
        assert!(validate_startup_config(cs.as_ref()).is_err());
    }

    #[test]
    fn testnet_post_gamma_uses_the_scheduled_boundary_and_preserves_install_inputs() {
        const T: u64 = 1_797_951_600; // 2026-12-22 15:00 UTC
        let mut genesis: serde_json::Value =
            serde_json::from_str(&genesis_json(LONGEVITY_TESTNET_CHAIN_ID, ForkInputs::default()))
                .unwrap();
        // Exercise the timestamp shipped with v1.10.2.
        const PREVIOUS_T: u64 = 1_797_822_000;
        genesis["config"]["oracleTaskInstallTime"] = serde_json::json!(PREVIOUS_T);
        // Synthetic source and bridge with the matching Reth Receiver runtime hash.
        genesis["config"]["oracleTaskInstall"] = serde_json::json!({
            "sourceId": "0x7b",
            "taskName": format!("0x{}", "01".repeat(32)),
            "taskConfig": "0x616263",
            "receiverCodeHash": "0xf32234260f5bd14c39e65d2f1e09053a97c8a176c15766c858fcb60516ece2e3",
            "trustedBridge": "0x0000000000000000000000000000000000001234",
        });

        let cs = GravityChainSpecParser::parse(&genesis.to_string()).unwrap();
        let fork = cs.gravity_hardforks.fork(GravityHardfork::TestnetPostGamma);
        assert!(!fork.active_at_timestamp(PREVIOUS_T));
        // The superseded December 22 03:00 UTC schedule must also stay inactive.
        assert!(!fork.active_at_timestamp(1_797_908_400));
        assert!(!fork.active_at_timestamp(T - 1));
        assert!(fork.transitions_at_timestamp(T, T - 1));
        assert!(fork.transitions_at_timestamp(T + 1, T - 1));
        assert!(!fork.transitions_at_timestamp(T + 1, T));
        validate_startup_config(cs.as_ref()).unwrap();
        assert_eq!(cs.genesis().config.extra_fields["oracleTaskInstallTime"], T);
        assert_eq!(
            cs.genesis().config.extra_fields.get("oracleTaskInstall"),
            Some(&genesis["config"]["oracleTaskInstall"]),
        );
    }

    #[test]
    fn testnet_overrides_a_genesis_value_that_disagrees() {
        let genesis = ForkInputs { owner_fix_v2: Some(1), ..expected_testnet_forks() };
        let mut g = parse_genesis_only(LONGEVITY_TESTNET_CHAIN_ID, genesis);
        let events = apply_overrides(&mut g);
        assert_eq!(
            events,
            [OverrideEvent {
                chain_id: LONGEVITY_TESTNET_CHAIN_ID,
                fork: "testnetOwnerFixV2Time",
                genesis: Some(1),
                forced: Some(LONGEVITY_TESTNET_OWNER_FIX_V2_TIME),
            }],
        );
        assert_schedule(&ChainSpec::from(g), expected_testnet_forks());
    }

    #[test]
    fn testnet_genesis_matching_the_table_is_silent() {
        let mut g = parse_genesis_only(LONGEVITY_TESTNET_CHAIN_ID, expected_testnet_forks());
        assert!(apply_overrides(&mut g).is_empty());
    }

    /// The shipped testnet genesis may omit fork keys (the binary supplies
    /// them), but must never carry a value that contradicts the binary.
    #[test]
    fn repository_testnet_genesis_never_contradicts_table() {
        let mut g: Genesis =
            serde_json::from_str(include_str!("../../../genesis/testnet/genesis.json"))
                .expect("valid testnet genesis");
        assert_eq!(g.config.chain_id, LONGEVITY_TESTNET_CHAIN_ID);
        for ev in apply_overrides(&mut g) {
            assert_eq!(ev.genesis, None, "repository genesis contradicts the binary: {ev}");
        }
        assert_schedule(&ChainSpec::from(g), expected_testnet_forks());
    }

    /// Consensus-affecting pin: each value is the timestamp of the first
    /// Longevity block that crossed the fork. Changing any of them makes the
    /// binary diverge from the live chain on replay.
    #[test]
    fn gravity_testnet_timestamps_pinned_to_onchain_activations() {
        let (_, ov) = HARDCODED
            .iter()
            .find(|(id, _)| *id == LONGEVITY_TESTNET_CHAIN_ID)
            .expect("testnet must be in HARDCODED");
        assert_eq!(ov.prague_time, Some(1_780_909_442));
        assert_eq!(ov.osaka_time, Some(1_785_812_400));
        assert_eq!(ov.alpha_time, Some(1_783_328_400));
        assert_eq!(ov.beta_time, Some(1_785_812_400));
        assert_eq!(ov.gamma_time, Some(1_787_108_400));
        assert_eq!(ov.testnet_owner_fix_time, Some(1_788_490_800));
        assert_eq!(ov.testnet_owner_fix_v2_time, Some(1_788_948_000));
    }

    // ---------- Mainnet: Gamma and testnet-only keys ----------

    #[test]
    fn mainnet_gamma_uses_the_scheduled_boundary_with_old_or_conflicting_genesis() {
        let original = include_str!("../../../genesis/mainnet/genesis.json");
        let mut conflicting: serde_json::Value = serde_json::from_str(original).unwrap();
        conflicting["config"]["gammaTime"] = serde_json::json!(1);
        let old = GravityChainSpecParser::parse(original).unwrap();
        let stale = GravityChainSpecParser::parse(&conflicting.to_string()).unwrap();
        assert_eq!(old.genesis_hash(), stale.genesis_hash());

        let expected = matching_mainnet_forks();
        let t = expected.gamma.unwrap();
        for cs in [old, stale] {
            assert_schedule(&cs, expected);
            assert_eq!(cs.genesis().config.extra_fields["gammaTime"], t);
            let fork = cs.gravity_hardforks.fork(GravityHardfork::Gamma);
            assert!(!fork.active_at_timestamp(t - 1));
            assert!(fork.transitions_at_timestamp(t, t - 1));
            assert!(fork.transitions_at_timestamp(t + 1, t - 1));
            assert!(!fork.transitions_at_timestamp(t + 1, t));
        }
    }

    #[test]
    fn mainnet_removes_testnet_only_keys() {
        let mut g = parse_genesis_only(
            GRAVITY_MAINNET_CHAIN_ID,
            ForkInputs {
                owner_fix: Some(2),
                owner_fix_v2: Some(3),
                post_gamma: Some(4),
                ..matching_mainnet_forks()
            },
        );
        let forks: Vec<_> = apply_overrides(&mut g).iter().map(|ev| ev.fork).collect();
        let keys = ["testnetOwnerFixTime", "testnetOwnerFixV2Time", "oracleTaskInstallTime"];
        assert_eq!(forks, keys);
        for key in keys {
            assert!(!g.config.extra_fields.contains_key(key), "{key} must be removed");
        }
        assert_schedule(&ChainSpec::from(g), matching_mainnet_forks());
    }
}
