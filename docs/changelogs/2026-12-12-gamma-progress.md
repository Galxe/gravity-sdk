# Coordinate Oracle persistence with JWK consensus on v1.10

This candidate keeps the release branch quorum checks. Gravity Reth and the SDK
resolve a single Gravity Aptos API revision. Startup validates the installation
configuration and checks recovered code at the persisted execution checkpoint.

In a commit batch the highest required persistence height covers all earlier
notifiers and Oracle deliveries. A timeout or closed persistence channel leaves
the affected sources paused. Recovery reads the snapshot after replay, retries
a failed read once and allows a later recovery pass even without new blocks.
Each JWK manager applies the current generation before signing.

## Verification

E2E Required: yes. Exercise the component fixture with two sources and three
signers, cached observations while the other source is pending, read failure
and restart. Use an isolated four-validator cluster for dual-source governance,
delayed finality, callback continuation and the installation boundary. Record
the exact commits, binary digest and receipts with the candidate.

## Rollout

Publish the matching Aptos and Reth commits before resolving SDK dependencies
outside the prepared cache. Keep public fork activation, gas limits and
mainnet migration independent of this change.
