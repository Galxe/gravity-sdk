# Publish durable Oracle progress to JWK consensus

The execution commit loop extracts Oracle deliveries from committed blocks.
After the corresponding checkpoint is persisted, it publishes each source's
progress to JWK consensus. Recovery captures a single snapshot after the replay
checkpoint persists. Signing resumes when the JWK manager applies the snapshot.

The two-source component test alternates deliveries, coalesces legacy
notifications, starts a fresh process from durable state, and collects actual
signed votes from three validators for each source.
