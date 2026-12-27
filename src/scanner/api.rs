use serde::de::DeserializeOwned;
use serde::Deserialize;

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
    meta: serde_json::Value,
}

/// Explorer configuration is a host URL; tolerate an explicit /v1 base too.
pub(super) fn base_url(api_url: &str) -> &str {
    api_url.trim_end_matches('/').trim_end_matches("/v1")
}

pub(super) async fn get<T: DeserializeOwned>(
    http: &reqwest::Client,
    api_url: &str,
    path: &str,
) -> anyhow::Result<T> {
    let url = format!("{}/v1/{}", base_url(api_url), path);
    let envelope: Envelope<T> = http
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    anyhow::ensure!(envelope.meta.is_object(), "Invalid ZecBlock v1 metadata");
    Ok(envelope.data)
}

#[cfg(test)]
mod tests {
    use crate::scanner::{blocks, mempool};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TXID: &str = "98ccf227cfa19e8ad89312500bf724090997443e6ae0656e33b2d5cec99bb608";
    const TX: &str = include_str!("fixtures/nu7_testnet/activation_v6_coinbase_4465026.hex");

    async fn fixture(responses: Vec<(String, u16, serde_json::Value)>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for (path, status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0; 1024];
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let correct_path = String::from_utf8_lossy(&request)
                    .starts_with(&format!("GET {path} HTTP/1.1\r\n"));
                let status = if correct_path { status } else { 400 };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        base
    }

    fn envelope(data: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"data": data, "meta": {"network": "testnet"}})
    }

    #[tokio::test]
    async fn scanner_reads_v1_paths_and_envelopes() {
        let base = fixture(vec![
            (
                "/v1/mempool".into(),
                200,
                envelope(serde_json::json!({"count": 1, "transactions": [{"txid": TXID}]})),
            ),
            (
                format!("/v1/transactions/{TXID}/raw"),
                200,
                envelope(serde_json::json!({"hex": TX.trim()})),
            ),
            (
                "/v1/network/blockchain-info".into(),
                200,
                envelope(serde_json::json!({"blocks": 100})),
            ),
            (
                "/v1/blocks/100".into(),
                200,
                envelope(
                    serde_json::json!({"timestamp": "1790662825", "transactions": [{"txid": TXID}]}),
                ),
            ),
            (
                format!("/v1/transactions/{TXID}"),
                200,
                envelope(serde_json::json!({"blockHeight": "100", "confirmations": 1})),
            ),
            (
                format!("/v1/transactions/{TXID}"),
                200,
                envelope(serde_json::json!({"blockHeight": "100", "confirmations": 0})),
            ),
            (
                format!("/v1/transactions/{TXID}/raw"),
                200,
                envelope(serde_json::json!({"hex": TX.trim()})),
            ),
        ])
        .await;
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        assert_eq!(
            mempool::fetch_mempool_txids(&http, &base).await.unwrap(),
            (vec![TXID.to_string()], true)
        );
        assert_eq!(
            mempool::fetch_raw_tx(&http, &format!("{base}/v1/"), TXID)
                .await
                .unwrap()
                .txid(),
            TXID
        );
        assert_eq!(blocks::get_chain_height(&http, &base).await.unwrap(), 100);
        assert_eq!(
            blocks::fetch_blocks(&http, &base, 100, 100).await.unwrap(),
            vec![blocks::Block {
                time: crate::timefmt::OffsetDateTime::from_unix_timestamp(1_790_662_825).ok(),
                txids: vec![TXID.into()],
            }]
        );
        assert!(blocks::check_tx_confirmed(&http, &base, TXID)
            .await
            .unwrap());
        assert!(!blocks::check_tx_confirmed(&http, &base, TXID)
            .await
            .unwrap());
        let batch = mempool::fetch_raw_txs_batch(&http, &base, &[TXID.into()]).await;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].1.as_ref().unwrap().txid(), TXID);
    }

    #[tokio::test]
    async fn errors_and_malformed_payloads_cannot_look_like_empty_mempools() {
        let base = fixture(vec![
            (
                "/v1/mempool".into(),
                401,
                envelope(serde_json::json!({"transactions": []})),
            ),
            (
                "/v1/mempool".into(),
                429,
                serde_json::json!({"title": "Too many requests"}),
            ),
            ("/v1/mempool".into(), 200, serde_json::json!({"transactions": []})),
            ("/v1/mempool".into(), 200, envelope(serde_json::json!({}))),
            (
                "/v1/mempool".into(),
                200,
                serde_json::json!({"data": {"transactions": []}, "meta": null}),
            ),
            (
                "/v1/mempool".into(),
                200,
                envelope(serde_json::json!({"transactions": []})),
            ),
        ])
        .await;
        let http = reqwest::Client::new();
        for _ in 0..5 {
            assert!(mempool::fetch_mempool_txids(&http, &base).await.is_err());
        }
        assert!(mempool::fetch_mempool_txids(&http, &base)
            .await
            .unwrap()
            .0
            .is_empty());
    }
}
