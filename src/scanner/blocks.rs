use crate::timefmt::OffsetDateTime;
use serde::Deserialize;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[derive(Debug, Deserialize)]
struct BlockchainInfoResponse {
    blocks: Option<u64>,
    headers: Option<u64>,
}

/// Simple circuit breaker for ZecBlock API resilience.
/// Opens after `FAILURE_THRESHOLD` consecutive failures, stays open for
/// `COOLDOWN_SECS`, then transitions to half-open (allows one probe request).
pub struct CircuitBreaker {
    consecutive_failures: AtomicU32,
    opened_at_epoch_secs: AtomicU64,
}

const FAILURE_THRESHOLD: u32 = 5;
const COOLDOWN_SECS: u64 = 30;

impl CircuitBreaker {
    pub fn new() -> Self {
        Self {
            consecutive_failures: AtomicU32::new(0),
            opened_at_epoch_secs: AtomicU64::new(0),
        }
    }

    pub fn is_open(&self) -> bool {
        let failures = self.consecutive_failures.load(Ordering::Relaxed);
        if failures < FAILURE_THRESHOLD {
            return false;
        }
        let opened = self.opened_at_epoch_secs.load(Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now - opened < COOLDOWN_SECS
    }

    pub fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
    }

    pub fn record_failure(&self) {
        let prev = self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
        if prev + 1 >= FAILURE_THRESHOLD {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            self.opened_at_epoch_secs.store(now, Ordering::Relaxed);
            tracing::warn!(
                failures = prev + 1,
                cooldown_secs = COOLDOWN_SECS,
                "ZecBlock circuit breaker OPEN"
            );
        }
    }
}

/// Gets the current chain tip height from ZecBlock API.
pub async fn get_chain_height(http: &reqwest::Client, api_url: &str) -> anyhow::Result<u64> {
    let resp: BlockchainInfoResponse =
        super::api::get(http, api_url, "network/blockchain-info").await?;

    resp.blocks
        .or(resp.headers)
        .ok_or_else(|| anyhow::anyhow!("No block height in response"))
}

const BLOCK_FETCH_RETRIES: u32 = 3;
const BLOCK_FETCH_BASE_DELAY_MS: u64 = 1000;

#[derive(Debug, PartialEq)]
pub struct Block {
    /// The block's own timestamp, when the API reports one.
    pub time: Option<OffsetDateTime>,
    pub txids: Vec<String>,
}

fn block_time(resp: &serde_json::Value) -> Option<OffsetDateTime> {
    let value = &resp["timestamp"];
    let secs = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))?;
    OffsetDateTime::from_unix_timestamp(secs).ok()
}

/// Fetches a single block with retry + exponential backoff.
pub async fn fetch_block(
    http: &reqwest::Client,
    api_url: &str,
    height: u64,
) -> anyhow::Result<Block> {
    let path = format!("blocks/{height}");
    let mut last_err = None;

    for attempt in 0..BLOCK_FETCH_RETRIES {
        if attempt > 0 {
            let delay = BLOCK_FETCH_BASE_DELAY_MS * (1 << (attempt - 1));
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }

        let resp = match super::api::get::<serde_json::Value>(http, api_url, &path).await {
            Ok(resp) => resp,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };

        match extract_block_txids(&resp, height) {
            Ok(txids) => {
                return Ok(Block {
                    time: block_time(&resp),
                    txids,
                })
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Block {} fetch failed after retries", height)))
}

fn extract_block_txids(resp: &serde_json::Value, height: u64) -> anyhow::Result<Vec<String>> {
    let mut txids = Vec::new();
    if let Some(txs) = resp["transactions"].as_array() {
        for tx in txs {
            if let Some(txid) = tx["txid"].as_str() {
                txids.push(txid.to_string());
            }
        }
    } else if let Some(txs) = resp["tx"].as_array() {
        for tx in txs {
            if let Some(txid) = tx.as_str() {
                txids.push(txid.to_string());
            }
        }
    } else {
        return Err(anyhow::anyhow!(
            "Block {} response missing transaction list",
            height
        ));
    }
    // Every block above genesis has at least a coinbase transaction
    if txids.is_empty() && height > 0 {
        return Err(anyhow::anyhow!(
            "Block {} returned empty transaction list (expected at least coinbase)",
            height
        ));
    }
    Ok(txids)
}

const BLOCK_FETCH_BATCH_SIZE: usize = 10;

/// Fetches a range of blocks, in height order, in parallel batches.
/// Individual block failures are isolated — other blocks in the batch still
/// get processed. Returns an error only if ANY block failed (so the caller
/// knows not to advance last_height past the failed block).
pub async fn fetch_blocks(
    http: &reqwest::Client,
    api_url: &str,
    start_height: u64,
    end_height: u64,
) -> anyhow::Result<Vec<Block>> {
    let heights: Vec<u64> = (start_height..=end_height).collect();
    let mut blocks = Vec::new();
    let mut first_failed_height: Option<u64> = None;
    let mut last_error: Option<anyhow::Error> = None;

    for chunk in heights.chunks(BLOCK_FETCH_BATCH_SIZE) {
        let futures: Vec<_> = chunk
            .iter()
            .map(|&h| async move { (h, fetch_block(http, api_url, h).await) })
            .collect();
        let results = futures::future::join_all(futures).await;
        for (h, result) in results {
            match result {
                Ok(block) => blocks.push(block),
                Err(e) => {
                    tracing::error!(height = h, error = %e, "Block fetch failed after retries");
                    if first_failed_height.is_none() {
                        first_failed_height = Some(h);
                    }
                    last_error = Some(e);
                }
            }
        }
    }

    if let Some(e) = last_error {
        return Err(e);
    }

    Ok(blocks)
}

/// Checks if a transaction has been confirmed (included in a block).
pub async fn check_tx_confirmed(
    http: &reqwest::Client,
    api_url: &str,
    txid: &str,
) -> anyhow::Result<bool> {
    check_tx_confirmations(http, api_url, txid, 1).await
}

/// Checks if a transaction has at least `required` confirmations.
pub async fn check_tx_confirmations(
    http: &reqwest::Client,
    api_url: &str,
    txid: &str,
    required: u64,
) -> anyhow::Result<bool> {
    let resp: serde_json::Value =
        super::api::get(http, api_url, &format!("transactions/{txid}")).await?;
    Ok(transaction_confirmed(&resp, required))
}

fn transaction_confirmed(resp: &serde_json::Value, required: u64) -> bool {
    if let Some(confirmations) = resp.get("confirmations") {
        return confirmations.as_u64().is_some_and(|c| c >= required);
    }
    // A height alone proves one confirmation, not more.
    required <= 1 && resp["block_height"]
        .as_u64()
        .or_else(|| resp["blockHeight"].as_u64())
        .is_some_and(|h| h > 0)
}

#[cfg(test)]
mod tests {
    use super::{block_time, extract_block_txids, transaction_confirmed};

    #[test]
    fn block_time_reads_text_and_numeric_seconds() {
        for value in [serde_json::json!("1790662825"), serde_json::json!(1790662825)] {
            let time = block_time(&serde_json::json!({ "timestamp": value })).unwrap();
            assert_eq!(time.unix_timestamp(), 1_790_662_825);
        }
        assert_eq!(block_time(&serde_json::json!({})), None);
    }

    #[test]
    fn reorged_and_unconfirmed_transactions_do_not_count() {
        assert!(!transaction_confirmed(
            &serde_json::json!({"block_height":100,"confirmations":0}),
            1
        ));
        assert!(!transaction_confirmed(
            &serde_json::json!({"block_height":100,"confirmations":-1}),
            1
        ));
        assert!(!transaction_confirmed(
            &serde_json::json!({"block_height":0}),
            1
        ));
        assert!(transaction_confirmed(
            &serde_json::json!({"block_height":100,"confirmations":2}),
            1
        ));
    }

    #[test]
    fn extracts_txids_from_transactions_shape() {
        let resp = serde_json::json!({
            "transactions": [
                {"txid": "abc"},
                {"txid": "def"}
            ]
        });

        let txids = extract_block_txids(&resp, 100).unwrap();
        assert_eq!(txids, vec!["abc".to_string(), "def".to_string()]);
    }

    #[test]
    fn errors_when_transaction_list_missing() {
        let resp = serde_json::json!({
            "height": 100
        });

        let err = extract_block_txids(&resp, 100).unwrap_err();
        assert!(err.to_string().contains("missing transaction list"));
    }

    #[test]
    fn errors_when_transaction_list_empty() {
        let resp = serde_json::json!({
            "transactions": []
        });

        let err = extract_block_txids(&resp, 100).unwrap_err();
        assert!(err.to_string().contains("empty transaction list"));
    }

    #[test]
    fn allows_empty_genesis_block() {
        let resp = serde_json::json!({
            "transactions": []
        });

        let txids = extract_block_txids(&resp, 0).unwrap();
        assert!(txids.is_empty());
    }

    #[test]
    fn required_depth_is_respected() {
        let at = |c: i64| serde_json::json!({"block_height": 100, "confirmations": c});
        assert!(!transaction_confirmed(&at(2), 3));
        assert!(transaction_confirmed(&at(3), 3));
        let height_only = serde_json::json!({"block_height": 100});
        assert!(transaction_confirmed(&height_only, 1));
        assert!(!transaction_confirmed(&height_only, 3));
    }
}
