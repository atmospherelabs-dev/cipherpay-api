use futures::future::join_all;
use serde::Deserialize;

use super::decrypt::{CheckedTransaction, TxError};

const BATCH_SIZE: usize = 20;

#[derive(Debug, Deserialize)]
struct MempoolResponse {
    /// Transactions in the mempool. The explorer lists at most 50 of them.
    count: Option<usize>,
    transactions: Vec<MempoolTx>,
}

#[derive(Debug, Deserialize)]
struct MempoolTx {
    txid: String,
}

/// Fetches current mempool transaction IDs from ZecBlock API, and whether they are all of them.
pub async fn fetch_mempool_txids(
    http: &reqwest::Client,
    api_url: &str,
) -> anyhow::Result<(Vec<String>, bool)> {
    let resp: MempoolResponse = super::api::get(http, api_url, "mempool").await?;

    let complete = resp.count == Some(resp.transactions.len());
    Ok((resp.transactions.into_iter().map(|tx| tx.txid).collect(), complete))
}

#[derive(Debug, thiserror::Error)]
pub enum FetchTxError {
    /// The explorer did not return a transaction.
    #[error("{0}")]
    Transport(anyhow::Error),
    /// The explorer returned bytes that are not the requested transaction.
    #[error(transparent)]
    InvalidTx(#[from] TxError),
}

/// Fetches a transaction from ZecBlock API and checks that its bytes match `txid`.
pub async fn fetch_raw_tx(
    http: &reqwest::Client,
    api_url: &str,
    txid: &str,
) -> Result<CheckedTransaction, FetchTxError> {
    let resp: serde_json::Value = super::api::get(http, api_url, &format!("transactions/{txid}/raw"))
        .await
        .map_err(FetchTxError::Transport)?;
    let raw_hex = resp["hex"].as_str().ok_or_else(|| {
        FetchTxError::Transport(anyhow::anyhow!("No hex field in raw tx response"))
    })?;
    Ok(CheckedTransaction::parse(txid, raw_hex)?)
}

/// Fetches multiple transactions concurrently, in batches. Returns one result per txid.
pub async fn fetch_raw_txs_batch(
    http: &reqwest::Client,
    api_url: &str,
    txids: &[String],
) -> Vec<(String, Result<CheckedTransaction, FetchTxError>)> {
    let mut results = Vec::with_capacity(txids.len());
    for chunk in txids.chunks(BATCH_SIZE) {
        let fetches = chunk
            .iter()
            .map(|txid| async move { (txid.clone(), fetch_raw_tx(http, api_url, txid).await) });
        results.extend(join_all(fetches).await);
    }
    results
}

#[cfg(test)]
mod replay {
    /// Reads recent blocks from a live explorer and checks every transaction in them.
    /// Read-only. Run before a release that changes transaction parsing:
    /// `REPLAY_API_URL=https://api.zecblock.com cargo test replay_recent_blocks -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a live explorer"]
    async fn replay_recent_blocks() {
        let api = std::env::var("REPLAY_API_URL").expect("REPLAY_API_URL");
        let count: u64 = std::env::var("REPLAY_BLOCKS").map_or(200, |n| n.parse().unwrap());
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap();
        let tip = crate::scanner::blocks::get_chain_height(&http, &api).await.unwrap();
        let start = tip + 1 - count;
        let mut txids = Vec::new();
        for from in (start..=tip).step_by(20) {
            let to = (from + 19).min(tip);
            for block in crate::scanner::blocks::fetch_blocks(&http, &api, from, to).await.unwrap() {
                assert!(!block.txids.is_empty());
                txids.extend(block.txids);
            }
        }
        let mut failures = Vec::new();
        // Eight a second stays under the public API's limit of 600 requests a minute.
        for chunk in txids.chunks(8) {
            let next = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
            let fetches = chunk.iter().map(|txid| super::fetch_raw_tx(&http, &api, txid));
            for (txid, result) in chunk.iter().zip(futures::future::join_all(fetches).await) {
                if let Err(e) = result {
                    failures.push(format!("{txid}: {e}"));
                }
            }
            tokio::time::sleep_until(next).await;
        }
        println!("blocks {start}..={tip}: {} transactions, {} failures", txids.len(), failures.len());
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
