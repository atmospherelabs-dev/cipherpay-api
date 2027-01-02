//! Decoy API keys: keys that belong to no merchant, so any use of one is worth an alert.
//!
//! Only their SHA-256 hashes are configured (`DECOY_API_KEY_HASHES`). A request that
//! presents a decoy continues as a request with an unknown key, so each route gives
//! its ordinary answer. The alert goes to `ALERT_WEBHOOK`, in the form
//! `scripts/healthcheck.sh` uses, from a separate task.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::header::{HeaderValue, AUTHORIZATION};
use actix_web::middleware::Next;
use actix_web::{web, Error};
use subtle::ConstantTimeEq;

use crate::config::Config;
use crate::timefmt::TimestampExt;

/// At most one alert per decoy key in this period.
const ALERT_INTERVAL: Duration = Duration::from_secs(15 * 60);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(10);

struct Decoy {
    hash: String,
    last_alert: Mutex<Option<Instant>>,
}

/// Shared by all workers, so the alert limit holds for the whole process.
#[derive(Clone)]
pub struct DecoyKeys {
    decoys: Arc<Vec<Decoy>>,
    webhook: Option<String>,
    http: reqwest::Client,
}

impl DecoyKeys {
    pub fn new(config: &Config, http: reqwest::Client) -> Self {
        let mut decoys = Vec::new();
        for (index, hash) in config.decoy_api_key_hashes.iter().enumerate() {
            if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                decoys.push(Decoy {
                    hash: hash.to_ascii_lowercase(),
                    last_alert: Mutex::new(None),
                });
            } else {
                // Never print the value: it could be a key pasted by mistake.
                tracing::error!(
                    entry = index + 1,
                    "DECOY_API_KEY_HASHES entry ignored: not a SHA-256 hex hash"
                );
            }
        }
        if !decoys.is_empty() && config.alert_webhook.is_none() {
            tracing::warn!("DECOY_API_KEY_HASHES is set without ALERT_WEBHOOK: uses are only logged");
        }
        Self {
            decoys: Arc::new(decoys),
            webhook: config.alert_webhook.clone(),
            http,
        }
    }

    /// Position of the decoy this key matches. Compares against every hash.
    fn find(&self, key: &str) -> Option<usize> {
        let hash = crate::merchants::hash_key(key);
        let mut found = None;
        for (index, decoy) in self.decoys.iter().enumerate() {
            if bool::from(decoy.hash.as_bytes().ct_eq(hash.as_bytes())) {
                found = Some(index);
            }
        }
        found
    }

    fn alert_due(&self, index: usize) -> bool {
        let mut last = self.decoys[index]
            .last_alert
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|at| at.elapsed() < ALERT_INTERVAL) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    fn alert(&self, index: usize, route: String, source: Option<IpAddr>) {
        // The source address goes in the alert only, not in the log.
        tracing::warn!(decoy = index + 1, route = %route, "Decoy API key presented");
        let Some(webhook) = self.webhook.clone() else { return };
        let message = format!(
            "CipherPay decoy API key #{} was used. Time: {}. Route: {route}. Source: {}. Further uses are not reported for {} minutes.",
            index + 1,
            crate::timefmt::now().format_z(),
            source.map_or_else(|| "unknown".to_string(), |ip| ip.to_string()),
            ALERT_INTERVAL.as_secs() / 60,
        );
        let http = self.http.clone();
        tokio::spawn(async move {
            for attempt in 1..=SEND_ATTEMPTS {
                match send(&http, &webhook, &message).await {
                    Ok(()) => return,
                    Err(error) => tracing::error!(attempt, %error, "Decoy key alert not sent"),
                }
                if attempt < SEND_ATTEMPTS {
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        });
    }
}

/// `ALERT_WEBHOOK` is a URL prefix that the encoded message completes.
async fn send(http: &reqwest::Client, webhook: &str, message: &str) -> Result<(), reqwest::Error> {
    let text: String = url::form_urlencoded::byte_serialize(message.as_bytes()).collect();
    http.get(format!("{webhook}{}", text.replace('+', "%20")))
        .timeout(SEND_TIMEOUT)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map(|_| ())
        // The URL can hold a bot token.
        .map_err(reqwest::Error::without_url)
}

/// App-wide middleware. Does nothing when no decoy is configured.
pub async fn watch(
    decoys: web::ThinData<DecoyKeys>,
    mut req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, Error> {
    if !decoys.0.decoys.is_empty() {
        check(&decoys.0, &mut req);
    }
    next.call(req).await
}

fn check(decoys: &DecoyKeys, req: &mut ServiceRequest) {
    let Some(header) = req.headers().get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return;
    };
    let Some(key) = header.split_whitespace().last() else { return };
    let Some(index) = decoys.find(key) else { return };

    // Even if a decoy hash were also stored for a merchant, it must open nothing:
    // with one more character, the key the routes see is an unknown one.
    let unknown = HeaderValue::from_str(&format!("{}x", header.trim_end()));
    match unknown {
        Ok(value) => req.headers_mut().insert(AUTHORIZATION, value),
        Err(_) => req.headers_mut().remove(AUTHORIZATION),
    };

    if decoys.alert_due(index) {
        // The pattern, not the path: paths can hold invoice or session ids.
        let pattern = req.match_pattern().unwrap_or_else(|| "(no such route)".into());
        let route = format!("{} {pattern}", req.method());
        decoys.alert(index, route, crate::api::client_ip::client_ip(req.request()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, middleware::from_fn, test, App};
    use sqlx::SqlitePool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    const DECOY: &str = "cpay_sk_decoy0000000000000000000000000000000000000000000000000000000";
    const WRONG: &str = "cpay_sk_wrong0000000000000000000000000000000000000000000000000000000";
    const SOURCE: &str = "203.0.113.9";

    async fn setup(hashes: Vec<String>, webhook: Option<String>) -> (SqlitePool, Config) {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "shop").await;
        let mut config = Config::from_env().unwrap();
        config.encryption_key = "11".repeat(32);
        config.decoy_api_key_hashes = hashes;
        config.alert_webhook = webhook;
        (pool, config)
    }

    /// A webhook that answers `status` and reports each request line.
    async fn webhook(status: u16) -> (String, mpsc::UnboundedReceiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/send?text=", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_string();
                let _ = tx.send(line);
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (url, rx)
    }

    async fn next_alert(rx: &mut mpsc::UnboundedReceiver<String>) -> Option<String> {
        tokio::time::timeout(Duration::from_millis(500), rx.recv()).await.ok().flatten()
    }

    type Answer = (StatusCode, Vec<(String, String)>, Vec<u8>);

    /// Sends the requests, in order, to one app with the real routes.
    async fn answers(pool: &SqlitePool, config: &Config, calls: &[(&str, &str, String)]) -> Vec<Answer> {
        let http = reqwest::Client::new();
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(pool.clone()))
                .app_data(web::Data::new(config.clone()))
                .app_data(web::Data::new(http.clone()))
                .app_data(web::Data::new(crate::invoices::pricing::PriceService::new("http://127.0.0.1:1", 300)))
                .app_data(web::ThinData(DecoyKeys::new(config, http)))
                .configure(crate::api::configure)
                .wrap(from_fn(watch)),
        )
        .await;
        let mut out = Vec::new();
        for (method, uri, authorization) in calls {
            let mut req = test::TestRequest::default()
                .method(method.parse().unwrap())
                .uri(uri)
                .peer_addr("127.0.0.1:40000".parse().unwrap())
                .insert_header(("x-forwarded-for", SOURCE))
                .insert_header(("authorization", authorization.as_str()));
            if *method == "POST" {
                req = req.set_json(serde_json::json!({
                    "txid": "a".repeat(64), "expected_amount_zec": 1.0,
                    "token": "cps_x", "amount_zatoshis": 1, "resource": "/r", "request_id": "1",
                }));
            }
            let response = test::call_service(&app, req.to_request()).await;
            let status = response.status();
            let mut headers: Vec<_> = response
                .headers()
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
                .collect();
            headers.sort();
            out.push((status, headers, test::read_body(response).await.to_vec()));
        }
        out
    }

    fn hash(key: &str) -> String {
        crate::merchants::hash_key(key)
    }

    #[actix_web::test]
    async fn decoy_gets_the_ordinary_invalid_key_answer() {
        let (pool, config) = setup(vec![hash(DECOY)], None).await;
        for (method, uri) in [
            ("GET", "/api/invoices"),
            ("GET", "/api/merchants/me/keys"),
            ("POST", "/api/x402/verify"),
            ("POST", "/api/sessions/validate"),
            ("GET", "/api/no-such-route"),
        ] {
            for scheme in ["Bearer ", "", "bearer "] {
                let got = answers(
                    &pool,
                    &config,
                    &[
                        (method, uri, format!("{scheme}{DECOY}")),
                        (method, uri, format!("{scheme}{WRONG}")),
                    ],
                )
                .await;
                assert_eq!(got[0], got[1], "{method} {uri} {scheme:?}");
                let expected = if uri == "/api/no-such-route" { 404 } else { 401 };
                assert_eq!(got[0].0.as_u16(), expected, "{method} {uri} {scheme:?}");
            }
        }
    }

    #[actix_web::test]
    async fn decoy_opens_nothing_even_if_a_merchant_holds_its_hash() {
        let (pool, mut config) = setup(vec![], None).await;
        sqlx::query("UPDATE merchants SET api_key_hash = ? WHERE id = 'shop'")
            .bind(hash(DECOY))
            .execute(&pool)
            .await
            .unwrap();
        let call = [("GET", "/api/invoices", format!("Bearer {DECOY}"))];
        // Unset: the key is an ordinary merchant key.
        assert_eq!(answers(&pool, &config, &call).await[0].0, StatusCode::OK);
        config.decoy_api_key_hashes = vec![hash(DECOY)];
        assert_eq!(answers(&pool, &config, &call).await[0].0, StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn one_alert_per_interval_without_the_key_or_the_path() {
        let (url, mut alerts) = webhook(200).await;
        let (pool, config) = setup(vec![hash(WRONG), hash(DECOY).to_uppercase()], Some(url)).await;
        let call = ("GET", "/api/merchants/me/invoices/inv-private", format!("Bearer {DECOY}"));
        answers(&pool, &config, &[call.clone(), call.clone(), call]).await;

        let alert = next_alert(&mut alerts).await.expect("one alert");
        assert!(alert.starts_with("GET /send?text=CipherPay%20decoy%20API%20key%20%232%20was%20used."), "{alert}");
        assert!(alert.contains("GET%20%2Fapi%2Fmerchants%2Fme%2Finvoices%2F%7Bid%7D"), "{alert}");
        assert!(alert.contains(SOURCE), "{alert}");
        assert!(alert.contains(&crate::timefmt::now().format_z()[..10]), "{alert}");
        for secret in [DECOY, &DECOY[8..], &hash(DECOY), "inv-private"] {
            assert!(!alert.contains(secret), "{alert}");
        }
        assert_eq!(next_alert(&mut alerts).await, None);
    }

    #[actix_web::test]
    async fn alert_is_due_again_after_the_interval() {
        let (_pool, config) = setup(vec![hash(DECOY)], None).await;
        let decoys = DecoyKeys::new(&config, reqwest::Client::new());
        assert!(decoys.alert_due(0));
        assert!(!decoys.alert_due(0));
        *decoys.decoys[0].last_alert.lock().unwrap() = Instant::now().checked_sub(ALERT_INTERVAL);
        assert!(decoys.alert_due(0));
    }

    #[actix_web::test]
    async fn wrong_keys_and_unset_hashes_do_not_alert() {
        let (url, mut alerts) = webhook(200).await;
        let (pool, mut config) = setup(vec![hash(DECOY)], Some(url)).await;
        let calls = [
            ("GET", "/api/invoices", format!("Bearer {WRONG}")),
            ("GET", "/api/invoices", String::new()),
        ];
        answers(&pool, &config, &calls).await;
        assert_eq!(next_alert(&mut alerts).await, None);

        config.decoy_api_key_hashes = vec![];
        let got = answers(&pool, &config, &[("GET", "/api/invoices", format!("Bearer {DECOY}"))]).await;
        assert_eq!(got[0].0, StatusCode::UNAUTHORIZED);
        assert_eq!(next_alert(&mut alerts).await, None);
    }

    #[actix_web::test]
    async fn failed_alert_does_not_change_the_answer() {
        let (failing, mut alerts) = webhook(500).await;
        let calls = [
            ("GET", "/api/invoices", format!("Bearer {DECOY}")),
            ("GET", "/api/invoices", format!("Bearer {WRONG}")),
        ];
        for url in [failing, "http://127.0.0.1:1/?text=".into(), "not a url".into()] {
            let (pool, config) = setup(vec![hash(DECOY)], Some(url)).await;
            let got = answers(&pool, &config, &calls).await;
            assert_eq!(got[0], got[1]);
        }
        assert!(next_alert(&mut alerts).await.is_some());
    }

    #[actix_web::test]
    async fn send_errors_hide_the_webhook_url() {
        let (url, _alerts) = webhook(500).await;
        for url in [url.replace("/send", "/botSECRET/send"), "http://127.0.0.1:1/botSECRET?text=".into()] {
            let error = send(&reqwest::Client::new(), &url, "x").await.unwrap_err();
            assert!(!format!("{error} {error:?}").contains("SECRET"), "{error:?}");
        }
    }

    #[actix_web::test]
    async fn malformed_hashes_are_ignored() {
        let (_pool, config) = setup(vec![DECOY.into(), "abc".into(), hash(DECOY)], None).await;
        let decoys = DecoyKeys::new(&config, reqwest::Client::new());
        assert_eq!(decoys.decoys.len(), 1);
        assert_eq!(decoys.find(DECOY), Some(0));
    }
}
