# DKG rounding activation

`genesis.json` can specify `config.dkgRoundingTime` as an unsigned integer Unix
timestamp in **seconds**. The node converts it to microseconds using checked
multiplication and registers `ConsensusDkgRounding` with an inclusive timestamp
condition. Omitting it leaves the fork disabled (`Never`). Invalid types and
values that overflow the microsecond representation fail startup; they do not
silently select legacy rules or clamp to a different activation time.

The comparison uses the DKG session's persisted **`start_time_us`**, originating
from the block timestamp that created the session. It does not use the node's
wall clock, its current execution epoch, or the timestamp of a later recovery
block. A session created before activation retains the legacy rounding rules
even when its transcript is read after the fork or after a node restart. New
sessions whose creation block timestamp reaches the activation time use the
new rules. All participants must use the same schedule for session generation,
verification, aggregation and recovery.

The fix targets slow (main) randomness. The SDK currently returns `None` for
the runtime fast randomness configuration in `epoch_manager.rs`; this fork does
not enable fast randomness or add a separate fast-path algorithm. V2 DKG
metadata can still contain a fast transcript. Slow and fast transcript
configurations share rounded validator weights, so activating the new rounding
can change both configurations' numeric weights. Existing fast transcript tests
are compatibility coverage, not fast-path activation or rollout acceptance.
The required recovery behavior uses only slow shares, including when the
session metadata is V2.

For an isolated test chain, an activation time of 42 seconds is represented by:

```json
{
  "config": {
    "chainId": 1337,
    "dkgRoundingTime": 42
  }
}
```

This is only the relevant fragment of a genesis configuration. Sessions with
`start_time_us < 42_000_000` retain legacy rules; sessions at or after that value
select the new rules. An explicit zero is allowed for an isolated fixture that
needs new rules from its first session. Keep this field absent for fixtures
proving recovery of an old four-of-four session.

No production activation is set by this change. Gravity mainnet (chain ID
127001) is controlled by the binary's hardcoded fork override table. Its
`dkg_rounding_time` is `None`, so the parser removes any operator-provided
`dkgRoundingTime` before validating and constructing the consensus fork
configuration, and reports the override at startup. Changing the genesis file
cannot activate this fork on mainnet. Other chain IDs currently pass the field
through the existing genesis parser; a testnet or other production-network
activation still requires network-wide coordination and compatible binaries on
every participating validator.

The activation time must be settled before creating affected sessions and kept
unchanged on subsequent restarts. Changing a previously used schedule can cause
the same stored transcript to be interpreted with a different weight
configuration. Deploy compatible software before activation, retain legacy
session handling, and verify real old-transcript recovery before rollout.
