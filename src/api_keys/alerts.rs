//! Alerts for API keys that should no longer, or never, be in use.
//!
//! `KEY_ALERT_HASHES` lists SHA-256 hashes of retired or unassigned keys. A request
//! that presents one continues as a request with an unknown key, so each route gives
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

use crate::api::client_ip::{client_bucket, client_ip};
use crate::config::Config;
use crate::timefmt::TimestampExt;

/// In this period, one alert per key and address, and at most `MAX_ALERTS` per key.
const ALERT_INTERVAL: Duration = Duration::from_secs(15 * 60);
const MAX_ALERTS: usize = 5;
/// Longest header value quoted in an alert.
const MAX_VALUE: usize = 200;
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(10);

struct ListedKey {
    hash: String,
    recent: Mutex<Vec<(Instant, IpAddr)>>,
}

/// Shared by all workers, so the alert limit holds for the whole process.
#[derive(Clone)]
pub struct KeyAlerts {
    keys: Arc<Vec<ListedKey>>,
    webhook: Option<String>,
    http: reqwest::Client,
}

impl KeyAlerts {
    pub fn new(config: &Config, http: reqwest::Client) -> Self {
        let mut keys = Vec::new();
        for (index, hash) in config.key_alert_hashes.iter().enumerate() {
            if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                keys.push(ListedKey {
                    hash: hash.to_ascii_lowercase(),
                    recent: Mutex::new(Vec::new()),
                });
            } else {
                // Never print the value: it could be a key pasted by mistake.
                tracing::error!(
                    entry = index + 1,
                    "KEY_ALERT_HASHES entry ignored: not a SHA-256 hex hash"
                );
            }
        }
        if !keys.is_empty() && config.alert_webhook.is_none() {
            tracing::warn!("KEY_ALERT_HASHES is set without ALERT_WEBHOOK: uses are only logged");
        }
        Self {
            keys: Arc::new(keys),
            webhook: config.alert_webhook.clone(),
            http,
        }
    }

    /// Position of the listed key that matches. Compares against every hash.
    fn find(&self, key: &str) -> Option<usize> {
        let hash = crate::merchants::hash_key(key);
        let mut found = None;
        for (index, listed) in self.keys.iter().enumerate() {
            if bool::from(listed.hash.as_bytes().ct_eq(hash.as_bytes())) {
                found = Some(index);
            }
        }
        found
    }

    fn alert_due(&self, index: usize, source: IpAddr) -> bool {
        let mut recent = self.keys[index]
            .recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        recent.retain(|(at, _)| at.elapsed() < ALERT_INTERVAL);
        if recent.len() >= MAX_ALERTS || recent.iter().any(|(_, ip)| *ip == source) {
            return false;
        }
        recent.push((Instant::now(), source));
        true
    }

    fn alert(&self, index: usize, route: String, details: String) {
        // Request details go in the alert only, not in the log.
        tracing::warn!(entry = index + 1, route = %route, "Listed API key presented");
        let Some(webhook) = self.webhook.clone() else { return };
        let message = format!(
            "CipherPay: listed API key #{} was used.\nTime: {}\nRoute: {route}\n{details}",
            index + 1,
            crate::timefmt::now().format_z(),
        );
        let http = self.http.clone();
        tokio::spawn(async move {
            for attempt in 1..=SEND_ATTEMPTS {
                match send(&http, &webhook, &message).await {
                    Ok(()) => return,
                    Err(error) => tracing::error!(attempt, %error, "Key alert not sent"),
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

/// App-wide middleware. Does nothing when no key is listed.
pub async fn watch(
    alerts: web::ThinData<KeyAlerts>,
    mut req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, Error> {
    if !alerts.0.keys.is_empty() {
        check(&alerts.0, &mut req);
    }
    next.call(req).await
}

fn check(alerts: &KeyAlerts, req: &mut ServiceRequest) {
    let Some(header) = req.headers().get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return;
    };
    let Some(key) = header.split_whitespace().last() else { return };
    let Some(index) = alerts.find(key) else { return };

    if alerts.alert_due(index, client_bucket(req.request())) {
        // The pattern, not the path: paths can hold invoice or session ids.
        let pattern = req.match_pattern().unwrap_or_else(|| "(no such route)".into());
        let route = format!("{} {pattern}", req.method());
        alerts.alert(index, route, details(req, key));
    }

    // Even if a listed hash were also stored for a merchant, it must open nothing:
    // with one more character, the key the routes see is an unknown one.
    let unknown = HeaderValue::from_str(&format!("{}x", header.trim_end()));
    match unknown {
        Ok(value) => req.headers_mut().insert(AUTHORIZATION, value),
        Err(_) => req.headers_mut().remove(AUTHORIZATION),
    };
}

/// What the request says about its sender. Header values are the sender's own claims.
fn details(req: &ServiceRequest, key: &str) -> String {
    let source = client_ip(req.request()).map_or_else(|| "unknown".to_string(), |ip| ip.to_string());
    let mut lines = vec![format!("Source: {source}")];
    for name in ["user-agent", "host", "accept-language", "origin", "referer"] {
        if let Some(value) = req.headers().get(name) {
            let value: String = String::from_utf8_lossy(value.as_bytes())
                .replace(key, "[key]")
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_VALUE)
                .collect();
            lines.push(format!("{name}: {value}"));
        }
    }
    // Which headers a client sends helps tell tools apart. Names only: values can be secrets.
    let mut names: Vec<&str> = req.headers().keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    let names: String = names.join(", ").replace(key, "[key]").chars().take(2 * MAX_VALUE).collect();
    lines.push(format!("Headers sent: {names}"));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, middleware::from_fn, test, App};
    use sqlx::SqlitePool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    const LISTED: &str = "cpay_sk_listed000000000000000000000000000000000000000000000000000000";
    const WRONG: &str = "cpay_sk_wrong0000000000000000000000000000000000000000000000000000000";
    const SOURCE: &str = "203.0.113.9";

    async fn setup(hashes: Vec<String>, webhook: Option<String>) -> (SqlitePool, Config) {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "shop").await;
        let mut config = Config::from_env().unwrap();
        config.encryption_key = "11".repeat(32);
        config.key_alert_hashes = hashes;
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
                .app_data(web::ThinData(KeyAlerts::new(config, http)))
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
                .insert_header(("user-agent", format!("tool/1.0 {LISTED}")))
                .insert_header(("cookie", "a=private-cookie"))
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
    async fn listed_gets_the_ordinary_invalid_key_answer() {
        let (pool, config) = setup(vec![hash(LISTED)], None).await;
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
                        (method, uri, format!("{scheme}{LISTED}")),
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
    async fn listed_opens_nothing_even_if_a_merchant_holds_its_hash() {
        let (pool, mut config) = setup(vec![], None).await;
        sqlx::query("UPDATE merchants SET api_key_hash = ? WHERE id = 'shop'")
            .bind(hash(LISTED))
            .execute(&pool)
            .await
            .unwrap();
        let call = [("GET", "/api/invoices", format!("Bearer {LISTED}"))];
        // Unset: the key is an ordinary merchant key.
        assert_eq!(answers(&pool, &config, &call).await[0].0, StatusCode::OK);
        config.key_alert_hashes = vec![hash(LISTED)];
        assert_eq!(answers(&pool, &config, &call).await[0].0, StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn one_alert_per_interval_without_the_key_or_the_path() {
        let (url, mut alerts) = webhook(200).await;
        let (pool, config) = setup(vec![hash(WRONG), hash(LISTED).to_uppercase()], Some(url)).await;
        let call = ("GET", "/api/merchants/me/invoices/inv-private", format!("Bearer {LISTED}"));
        answers(&pool, &config, &[call.clone(), call.clone(), call]).await;

        let alert = next_alert(&mut alerts).await.expect("one alert");
        assert!(alert.starts_with("GET /send?text=CipherPay%3A%20listed%20API%20key%20%232%20was%20used."), "{alert}");
        assert!(alert.contains("GET%20%2Fapi%2Fmerchants%2Fme%2Finvoices%2F%7Bid%7D"), "{alert}");
        assert!(alert.contains(SOURCE), "{alert}");
        assert!(alert.contains("user-agent%3A%20tool%2F1.0%20%5Bkey%5D%0A"), "{alert}");
        assert!(alert.contains("Headers%20sent%3A%20authorization%2C%20cookie%2C%20user-agent"), "{alert}");
        assert!(alert.contains(&crate::timefmt::now().format_z()[..10]), "{alert}");
        for secret in [LISTED, &LISTED[8..], &hash(LISTED), "inv-private", "private-cookie"] {
            assert!(!alert.contains(secret), "{alert}");
        }
        assert_eq!(next_alert(&mut alerts).await, None);
    }

    #[actix_web::test]
    async fn alerts_are_limited_per_address_and_per_key() {
        let (_pool, config) = setup(vec![hash(LISTED)], None).await;
        let alerts = KeyAlerts::new(&config, reqwest::Client::new());
        let ip = |n: u8| IpAddr::from([203, 0, 113, n]);
        for n in 0..MAX_ALERTS as u8 {
            assert!(alerts.alert_due(0, ip(n)));
            assert!(!alerts.alert_due(0, ip(n)));
        }
        assert!(!alerts.alert_due(0, ip(99)));
        for entry in alerts.keys[0].recent.lock().unwrap().iter_mut() {
            entry.0 = Instant::now().checked_sub(ALERT_INTERVAL).unwrap();
        }
        assert!(alerts.alert_due(0, ip(0)));
    }

    #[actix_web::test]
    async fn wrong_keys_and_unset_hashes_do_not_alert() {
        let (url, mut alerts) = webhook(200).await;
        let (pool, mut config) = setup(vec![hash(LISTED)], Some(url)).await;
        let calls = [
            ("GET", "/api/invoices", format!("Bearer {WRONG}")),
            ("GET", "/api/invoices", String::new()),
        ];
        answers(&pool, &config, &calls).await;
        assert_eq!(next_alert(&mut alerts).await, None);

        config.key_alert_hashes = vec![];
        let got = answers(&pool, &config, &[("GET", "/api/invoices", format!("Bearer {LISTED}"))]).await;
        assert_eq!(got[0].0, StatusCode::UNAUTHORIZED);
        assert_eq!(next_alert(&mut alerts).await, None);
    }

    #[actix_web::test]
    async fn failed_alert_does_not_change_the_answer() {
        let (failing, mut alerts) = webhook(500).await;
        let calls = [
            ("GET", "/api/invoices", format!("Bearer {LISTED}")),
            ("GET", "/api/invoices", format!("Bearer {WRONG}")),
        ];
        for url in [failing, "http://127.0.0.1:1/?text=".into(), "not a url".into()] {
            let (pool, config) = setup(vec![hash(LISTED)], Some(url)).await;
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
        let (_pool, config) = setup(vec![LISTED.into(), "abc".into(), hash(LISTED)], None).await;
        let keys = KeyAlerts::new(&config, reqwest::Client::new());
        assert_eq!(keys.keys.len(), 1);
        assert_eq!(keys.find(LISTED), Some(0));
    }
}
