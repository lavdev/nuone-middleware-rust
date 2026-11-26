use std::path::PathBuf;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use crate::application::ports::transaction::TransactionGuard;

const MAX_DENYLIST_BYTES: u64 = 1024 * 1024;

pub struct FileTransactionGuard(pub PathBuf);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Denylist {
    events_not_allowed: Vec<String>,
}

#[async_trait]
impl TransactionGuard for FileTransactionGuard {
    async fn is_blocked(&self, transaction: &str) -> bool {
        // Read on use so replacing, fixing or deleting the file takes effect
        // without a process restart. An unavailable or malformed list fails closed.
        let Ok(file) = tokio::fs::File::open(&self.0).await else {
            return true;
        };
        let mut contents = Vec::new();
        if file
            .take(MAX_DENYLIST_BYTES + 1)
            .read_to_end(&mut contents)
            .await
            .is_err()
            || contents.len() as u64 > MAX_DENYLIST_BYTES
        {
            return true;
        }
        let Ok(denylist) = serde_json::from_slice::<Denylist>(&contents) else {
            return true;
        };
        let normalized = transaction.to_lowercase();
        denylist
            .events_not_allowed
            .iter()
            .map(|token| token.trim().to_lowercase())
            .any(|token| !token.is_empty() && contains_token(&normalized, &token))
    }
}

fn contains_token(value: &str, token: &str) -> bool {
    value.char_indices().any(|(start, _)| {
        value[start..].strip_prefix(token).is_some_and(|after| {
            !value[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
                && !after.chars().next().is_some_and(char::is_alphanumeric)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reloads_the_denylist_and_fails_closed_when_it_disappears_or_is_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("blocked-events.json");
        let guard = FileTransactionGuard(path.clone());
        assert!(guard.is_blocked("PAYMENT").await);
        tokio::fs::write(&path, r#"{"eventsNotAllowed":["select"]}"#)
            .await
            .unwrap();
        assert!(guard.is_blocked("SeLeCt(money)").await);
        assert!(!guard.is_blocked("Selection").await);
        tokio::fs::write(&path, r#"{"eventsNotAllowed":["update"]}"#)
            .await
            .unwrap();
        assert!(!guard.is_blocked("SELECT").await);
        assert!(guard.is_blocked("cmd_UPDATE").await);
        tokio::fs::write(&path, "{}").await.unwrap();
        assert!(guard.is_blocked("PAYMENT").await);
    }
}
