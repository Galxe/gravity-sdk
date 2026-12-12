//! The SDK owns persistence and retry policy. JWK managers only observe
//! committed values and never need a handle to execution storage.
use anyhow::Result;
use gaptos::{
    api_types::on_chain_config::oracle_state::OracleSourceState,
    aptos_jwk_consensus::jwk_manager::oracle_recovery,
};
use std::{future::Future, pin::Pin, sync::OnceLock, time::Duration};

type Snapshot = (u64, Vec<OracleSourceState>);
type Read = Pin<Box<dyn Future<Output = Result<Snapshot>> + Send>>;
static READER: OnceLock<Box<dyn Fn(Option<u64>) -> Read + Send + Sync>> = OnceLock::new();

pub fn install_reader(reader: impl Fn(Option<u64>) -> Read + Send + Sync + 'static) {
    assert!(READER.set(Box::new(reader)).is_ok(), "Oracle reader already installed");
    oracle_recovery::enable();
}

pub async fn finish(generation: u64, target: Option<u64>) -> Result<()> {
    let reader = READER.get().expect("recovery requires an installed reader");
    let (checkpoint, sources) = match reader(target).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(?error, ?target, "Retrying Oracle recovery snapshot");
            tokio::time::sleep(Duration::from_millis(250)).await;
            reader(target).await?
        }
    };
    anyhow::ensure!(target.map_or(true, |n| checkpoint >= n), "Oracle checkpoint behind target");
    tracing::info!(
        generation,
        checkpoint,
        source_count = sources.len(),
        "Oracle recovery snapshot read"
    );
    oracle_recovery::publish_snapshot(
        generation,
        checkpoint,
        sources.into_iter().map(|s| ((s.source_type, s.source_id), s.latest_nonce)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn failed_read_does_not_permanently_disable_recovery() {
        let count = AtomicUsize::new(0);
        install_reader(move |target| {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                anyhow::ensure!(attempt >= 3, "transient read error");
                Ok((target.unwrap(), vec![]))
            })
        });
        let first = oracle_recovery::begin(false).unwrap();
        assert!(finish(first, Some(41)).await.is_err());
        let retry = oracle_recovery::begin(false).unwrap();
        finish(retry, Some(42)).await.unwrap();
        assert!(oracle_recovery::begin(false).is_none());
    }
}
