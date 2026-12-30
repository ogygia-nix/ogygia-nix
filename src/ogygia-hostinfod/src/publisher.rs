//! Publishes the host's versions to etcd.

use std::time::Duration;

use anyhow::Result;
use etcd_client::Client;
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::info;
use tracing::warn;

use crate::Versions;

/// How long to wait before retrying a failed publish.
const RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Write every version in `target` that differs from `remote`, which is kept
/// to what etcd is known to hold.
async fn write_versions(
    client: &mut Client,
    key_prefix: &str,
    target: &Versions,
    remote: &mut Versions,
) -> Result<()> {
    for (state_name, revision) in target {
        if remote.get(state_name) == Some(revision) {
            continue;
        }
        let key = format!("{key_prefix}/{state_name}");
        info!("Updating etcd key {} = {}", key, revision);
        // A put that fails may still have been applied.
        remote.remove(state_name);
        client.put(key, revision.as_str(), None).await?;
        remote.insert(state_name, revision.clone());
    }
    Ok(())
}

/// Keep etcd matching `target`, until its sender is dropped.
pub async fn publish(
    mut client: Client,
    key_prefix: String,
    mut target: watch::Receiver<Versions>,
) {
    // What etcd is known to hold; nothing until this process has written it.
    let mut remote = Versions::new();

    loop {
        let wanted = target.borrow_and_update().clone();
        let changed = match write_versions(&mut client, &key_prefix, &wanted, &mut remote).await {
            Ok(()) => target.changed().await,
            Err(e) => {
                warn!("Failed to update etcd: {}", e);
                timeout(RETRY_INTERVAL, target.changed())
                    .await
                    .unwrap_or(Ok(()))
            }
        };
        if changed.is_err() {
            return;
        }
    }
}
