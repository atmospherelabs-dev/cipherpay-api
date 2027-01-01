//! Registers: tills in other point-of-sale systems that take CipherPay payments.
//!
//! A register token (`cpay_reg_...`) sits on shop devices and in point-of-sale
//! settings, so it can only create, read and cancel the invoices of its own register.
//! It is not an API key: every other endpoint rejects it, because no key table holds it.

use serde::Serialize;
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::merchants::hash_key;

pub const TOKEN_PREFIX: &str = "cpay_reg_";
/// Block confirmations a register may wait for before a sale counts as paid.
pub const CONFIRMATIONS: std::ops::RangeInclusive<i64> = 1..=10;
/// Active registers per merchant.
pub const MAX_ACTIVE: i64 = 100;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Register {
    pub id: String,
    #[serde(skip_serializing)]
    pub merchant_id: String,
    pub label: String,
    pub token_prefix: String,
    pub currency: String,
    pub confirmations: i64,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

const COLUMNS: &str =
    "id, merchant_id, label, token_prefix, currency, confirmations, created_at, last_used_at";

pub async fn migrate(pool: &SqlitePool) -> anyhow::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::raw_sql(
        "CREATE TABLE registers (
            id TEXT PRIMARY KEY,
            merchant_id TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
            token_hash TEXT NOT NULL UNIQUE,
            token_prefix TEXT NOT NULL,
            label TEXT NOT NULL,
            currency TEXT NOT NULL,
            confirmations INTEGER NOT NULL CHECK (confirmations BETWEEN 1 AND 10),
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
            last_used_at TEXT,
            revoked_at TEXT);
         CREATE INDEX idx_registers_merchant ON registers(merchant_id);
         ALTER TABLE invoices ADD COLUMN cancelled_at TEXT;
         ALTER TABLE invoices ADD COLUMN external_reference TEXT;
         ALTER TABLE invoices ADD COLUMN register_id TEXT;
         ALTER TABLE invoices ADD COLUMN required_confirmations INTEGER;
         ALTER TABLE invoices ADD COLUMN idempotency_key TEXT;
         ALTER TABLE invoices ADD COLUMN idempotency_hash TEXT;
         CREATE UNIQUE INDEX idx_invoices_idempotency
            ON invoices(merchant_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
         CREATE INDEX idx_invoices_register
            ON invoices(register_id, external_reference) WHERE register_id IS NOT NULL;
         CREATE INDEX idx_invoices_closed ON invoices(expires_at) WHERE status = 'expired';
         CREATE TABLE late_payments (
            invoice_id TEXT NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
            txid TEXT NOT NULL,
            zatoshis INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
            PRIMARY KEY (invoice_id, txid));",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Create a register. Returns it with its token, which is not stored and cannot be read again.
/// `None` when the merchant already has [`MAX_ACTIVE`] registers.
pub async fn create(
    pool: &SqlitePool,
    merchant_id: &str,
    label: &str,
    currency: &str,
    confirmations: i64,
) -> anyhow::Result<Option<(Register, String)>> {
    let bytes: [u8; 32] = rand::random();
    let token = format!("{TOKEN_PREFIX}{}", hex::encode(bytes));
    let id = format!("reg_{}", Uuid::new_v4().simple());
    let added = sqlx::query(
        "INSERT INTO registers (id, merchant_id, token_hash, token_prefix, label, currency, confirmations)
         SELECT ?, ?, ?, ?, ?, ?, ?
         WHERE (SELECT COUNT(*) FROM registers WHERE merchant_id = ? AND revoked_at IS NULL) < ?",
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(hash_key(&token))
    .bind(&token[..TOKEN_PREFIX.len() + 8])
    .bind(label)
    .bind(currency)
    .bind(confirmations)
    .bind(merchant_id)
    .bind(MAX_ACTIVE)
    .execute(pool)
    .await?;
    if added.rows_affected() == 0 {
        return Ok(None);
    }
    let register = sqlx::query_as::<_, Register>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM registers WHERE id = ?"
    )))
    .bind(&id)
    .fetch_one(pool)
    .await?;
    tracing::info!(merchant_id, register_id = %id, "Register created");
    Ok(Some((register, token)))
}

pub async fn list(pool: &SqlitePool, merchant_id: &str) -> anyhow::Result<Vec<Register>> {
    Ok(sqlx::query_as::<_, Register>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM registers WHERE merchant_id = ? AND revoked_at IS NULL
         ORDER BY created_at DESC, id"
    )))
    .bind(merchant_id)
    .fetch_all(pool)
    .await?)
}

/// Returns false if the merchant has no such active register.
pub async fn revoke(pool: &SqlitePool, merchant_id: &str, id: &str) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE registers SET revoked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE id = ? AND merchant_id = ? AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(merchant_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn authenticate(pool: &SqlitePool, token: &str) -> anyhow::Result<Option<Register>> {
    if !token.starts_with(TOKEN_PREFIX) {
        return Ok(None);
    }
    Ok(sqlx::query_as::<_, Register>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM registers WHERE token_hash = ? AND revoked_at IS NULL"
    )))
    .bind(hash_key(token))
    .fetch_optional(pool)
    .await?)
}

/// The invoices a register made for one sale of its point-of-sale system, newest first.
pub async fn sale_invoices(pool: &SqlitePool, id: &str, reference: &str) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM invoices WHERE register_id = ? AND external_reference = ?
         ORDER BY created_at DESC, rowid DESC LIMIT 50",
    )
    .bind(id)
    .bind(reference)
    .fetch_all(pool)
    .await?)
}

pub async fn touch(pool: &SqlitePool, id: &str) {
    let _ = sqlx::query(
        "UPDATE registers SET last_used_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?",
    )
    .bind(id)
    .execute(pool)
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invoices::pricing::PriceService;
    use actix_web::{test, web, App};
    use serde_json::{json, Value};

    async fn shop() -> SqlitePool {
        let pool = crate::repair_tests::pool().await;
        for id in ["m", "other"] {
            crate::repair_tests::merchant(&pool, id).await;
        }
        sqlx::query("UPDATE merchants SET name = 'Cafe', ufvk = ? WHERE id = 'm'")
            .bind(crate::scanner::decrypt::tests::payment_to_test_merchant().1)
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    macro_rules! app {
        ($pool:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new($pool.clone()))
                    .app_data(web::Data::new(crate::scanner::test_config("http://127.0.0.1:9".into())))
                    .app_data(web::Data::new(PriceService::fixed(50.0)))
                    .app_data(web::Data::new(reqwest::Client::new()))
                    .configure(crate::api::configure),
            )
            .await
        };
    }

    macro_rules! call {
        ($app:expr, $method:ident $path:expr, $token:expr, $key:expr, $body:expr) => {{
            let mut req = test::TestRequest::$method()
                .uri($path)
                .peer_addr("127.0.0.1:1".parse().unwrap())
                .insert_header(("Authorization", format!("Bearer {}", $token)));
            let key: Option<&str> = $key;
            if let Some(key) = key {
                req = req.insert_header(("Idempotency-Key", key));
            }
            let resp = test::call_service(&$app, req.set_json($body).to_request()).await;
            let status = resp.status().as_u16();
            let body = test::read_body(resp).await;
            (status, serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null))
        }};
    }

    async fn invoices(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM invoices").fetch_one(pool).await.unwrap()
    }

    #[actix_web::test]
    async fn a_till_gets_one_invoice_per_sale_and_only_its_own() {
        let pool = shop().await;
        let app = app!(pool);
        let (till, token) = create(&pool, "m", "Till 1", "USD", 1).await.unwrap().unwrap();
        let (_, second) = create(&pool, "m", "Till 2", "USD", 1).await.unwrap().unwrap();
        let sale = json!({ "amount": 12.34, "reference": "S-1" });

        assert_eq!(call!(app, post "/api/register/invoices", token, None, &sale).0, 400);
        let (status, first) = call!(app, post "/api/register/invoices", token, Some("k"), &sale);
        assert_eq!(status, 201);
        assert_eq!(first["price_zatoshis"], 24_680_000);
        assert!(first["zcash_uri"].as_str().unwrap().contains("amount=0.24680000&"));
        assert_eq!(first["reference"], "S-1");
        // The invoice id is in the QR code; the sale number must not be readable with it.
        let public = format!("/api/invoices/{}", first["invoice_id"].as_str().unwrap());
        assert!(!call!(app, get & public, "", None, &json!({})).1.to_string().contains("S-1"));
        for amount in [0.0, -1.0, 0.0000001] {
            let (status, _) = call!(app, post "/api/register/invoices", token, Some("tiny"), &json!({ "amount": amount }));
            assert_eq!(status, 400, "{amount}");
        }
        assert!(first.get("checkout_token").is_none());

        // A lost answer, then the same key for another amount.
        let (status, again) = call!(app, post "/api/register/invoices", token, Some("k"), &sale);
        assert_eq!((status, &again["invoice_id"]), (200, &first["invoice_id"]));
        let other = json!({ "amount": 99, "reference": "S-1" });
        assert_eq!(call!(app, post "/api/register/invoices", token, Some("k"), &other).0, 409);
        assert_eq!(invoices(&pool).await, 1);
        // Another till may use the same number.
        assert_eq!(call!(app, post "/api/register/invoices", second, Some("k"), &sale).0, 201);

        let id = first["invoice_id"].as_str().unwrap();
        let path = format!("/api/register/invoices/{id}");
        let cancel = format!("{path}/cancel");
        assert_eq!(call!(app, get & path, token, None, &json!({})).0, 200);
        assert_eq!(call!(app, get & path, second, None, &json!({})).0, 404);
        assert_eq!(call!(app, post & cancel, second, None, &json!({})).0, 404);

        // A second attempt for the sale: both are found again, but not those of the other till.
        let (_, retry) = call!(app, post "/api/register/invoices", token, Some("k-1"), &sale);
        let made = |answer: Value| {
            let list = answer["invoices"].as_array().unwrap().clone();
            list.iter().map(|i| i["invoice_id"].clone()).collect::<Vec<_>>()
        };
        let list = "/api/register/invoices?reference=S-1";
        let (status, found) = call!(app, get list, token, None, &json!({}));
        assert_eq!((status, made(found)), (200, vec![retry["invoice_id"].clone(), first["invoice_id"].clone()]));
        assert_eq!(made(call!(app, get list, second, None, &json!({})).1).len(), 1);
        assert_eq!(made(call!(app, get "/api/register/invoices?reference=S-2", token, None, &json!({})).1).len(), 0);
        assert_eq!(call!(app, get list, "nope", None, &json!({})).0, 401);

        for _ in 0..2 {
            let (status, body) = call!(app, post & cancel, token, None, &json!({}));
            assert_eq!((status, &body["cancelled"]), (200, &json!(true)));
        }
        // Anyone may ask to reopen an expired invoice, but not a cancelled one.
        let reopen = format!("/api/invoices/{id}/finalize");
        assert_eq!(call!(app, post & reopen, "", None, &json!({})).0, 409);

        assert!(!revoke(&pool, "other", &till.id).await.unwrap());
        assert!(revoke(&pool, "m", &till.id).await.unwrap());
        assert_eq!(call!(app, get "/api/register", token, None, &json!({})).0, 401);
    }

    #[actix_web::test]
    async fn a_register_token_opens_nothing_else() {
        let pool = shop().await;
        let app = app!(pool);
        let (_, token) = create(&pool, "m", "Till", "EUR", 3).await.unwrap().unwrap();
        for path in ["/api/invoices", "/api/merchants/me", "/api/merchants/me/registers", "/api/merchants/me/keys", "/api/products"] {
            assert_eq!(call!(app, get path, token, None, &json!({})).0, 401, "{path}");
        }
        // Creating with a real key works, so the refusal is about the token.
        let key = crate::api_keys::create_key(&pool, "m", crate::api_keys::KeyType::Full, "k").await.unwrap();
        assert_eq!(call!(app, get "/api/merchants/me/registers", key.key, None, &json!({})).0, 200);
        let restricted = crate::api_keys::create_key(&pool, "m", crate::api_keys::KeyType::Restricted, "r").await.unwrap();
        assert_eq!(call!(app, get "/api/merchants/me/registers", restricted.key, None, &json!({})).0, 403);
    }

    #[actix_web::test]
    async fn a_paid_sale_cannot_be_cancelled_and_reports_why() {
        let pool = shop().await;
        let app = app!(pool);
        let (_, token) = create(&pool, "m", "Till", "USD", 1).await.unwrap().unwrap();
        let (_, inv) = call!(app, post "/api/register/invoices", token, Some("k"), &json!({ "amount": 5 }));
        let id = inv["invoice_id"].as_str().unwrap();
        crate::invoices::mark_detected(&pool, id, "tx", 10_000_000).await.unwrap();
        let (status, body) = call!(app, post & format!("/api/register/invoices/{id}/cancel"), token, None, &json!({}));
        assert_eq!((status, &body["status"]), (409, &json!("detected")));

        // One that timed out stays closed as well: the sale was settled another way.
        let (_, inv) = call!(app, post "/api/register/invoices", token, Some("k2"), &json!({ "amount": 5 }));
        let id = inv["invoice_id"].as_str().unwrap();
        sqlx::query("UPDATE invoices SET status = 'expired' WHERE id = ?").bind(id).execute(&pool).await.unwrap();
        assert_eq!(call!(app, post & format!("/api/invoices/{id}/finalize"), "", None, &json!({})).0, 409);
    }

    #[actix_web::test]
    async fn api_keys_and_pos_sessions_cancel_but_restricted_keys_do_not() {
        let pool = shop().await;
        let app = app!(pool);
        let full = crate::api_keys::create_key(&pool, "m", crate::api_keys::KeyType::Full, "f").await.unwrap().key;
        let restricted = crate::api_keys::create_key(&pool, "m", crate::api_keys::KeyType::Restricted, "r").await.unwrap().key;
        let foreign = crate::api_keys::create_key(&pool, "other", crate::api_keys::KeyType::Full, "f").await.unwrap().key;
        let (status, inv) = call!(app, post "/api/invoices", full, Some("a"), &json!({ "amount": 5, "currency": "USD", "reference": "W-7" }));
        assert_eq!((status, &inv["reference"]), (201, &json!("W-7")));
        let cancel = format!("/api/invoices/{}/cancel", inv["invoice_id"].as_str().unwrap());
        // The same key from another credential does not hand over the checkout token.
        let (status, own) = call!(app, post "/api/invoices", restricted, Some("a"), &json!({ "amount": 5, "currency": "USD", "reference": "W-7" }));
        assert_eq!(status, 201);
        assert_ne!(own["checkout_token"], inv["checkout_token"]);
        assert_eq!(call!(app, post & cancel, restricted, None, &json!({})).0, 403);
        assert_eq!(call!(app, post & cancel, foreign, None, &json!({})).0, 404);

        sqlx::query("INSERT INTO sessions (id, merchant_id, expires_at, pos_scoped) VALUES ('pin', 'm', '2099-01-01T00:00:00Z', 1)")
            .execute(&pool).await.unwrap();
        let cookie = crate::api::auth::build_pos_cookie("pin", &crate::scanner::test_config(String::new()), false);
        let req = test::TestRequest::post().uri(&cancel).peer_addr("127.0.0.1:1".parse().unwrap()).cookie(cookie).to_request();
        assert_eq!(test::call_service(&app, req).await.status(), 200);
        assert_eq!(call!(app, post & cancel, full, None, &json!({})).0, 200);
    }

    #[tokio::test]
    async fn a_large_invoice_asks_the_buyer_to_pay_only_the_merchant() {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        let ufvk = crate::scanner::decrypt::tests::payment_to_test_merchant().1;
        let rates = PriceService::fixed(50.0).get_rates().await.unwrap();
        let req = crate::invoices::CreateInvoiceRequest { amount: 500.0, ..Default::default() };
        let made = crate::invoices::create_invoice(&pool, "m", &ufvk, &req, &rates, 30, &Default::default()).await.unwrap();
        let single = |uri: &str| {
            let paid = crate::invoices::payment_request::parse_uri(uri).unwrap();
            assert_eq!(paid, [(made.payment_address.clone(), 1_000_000_000, made.memo_code.clone())]);
            assert!(uri.starts_with(&format!("zcash:{}?", made.payment_address)));
        };
        single(&made.zcash_uri);

        sqlx::query("UPDATE invoices SET status='expired'").execute(&pool).await.unwrap();
        let reopened = crate::invoices::finalize_invoice(&pool, &made.invoice_id, &rates).await.unwrap();
        single(&reopened.zcash_uri);
    }

    #[tokio::test]
    async fn the_same_request_twice_at_once_makes_one_invoice() {
        let path = std::env::temp_dir().join(format!("cipherpay-idem-{}.db", Uuid::new_v4()));
        let pool = crate::db::create_pool(&format!("sqlite:{}", path.display())).await.unwrap();
        crate::repair_tests::merchant(&pool, "m").await;
        let ufvk = crate::scanner::decrypt::tests::payment_to_test_merchant().1;
        let rates = PriceService::fixed(50.0).get_rates().await.unwrap();
        let req = crate::invoices::CreateInvoiceRequest { amount: 5.0, ..Default::default() };
        let options = crate::invoices::InvoiceOptions { idempotency_key: Some("k".into()), ..Default::default() };
        let make = || crate::invoices::create_invoice(&pool, "m", &ufvk, &req, &rates, 30, &options);
        let (a, b, c) = tokio::join!(make(), make(), make());
        assert_eq!([a.is_ok(), b.is_ok(), c.is_ok()].iter().filter(|ok| **ok).count(), 1);
        assert_eq!(invoices(&pool).await, 1);
        assert!(crate::invoices::find_idempotent(&pool, "m", &req, &options).await.unwrap().is_some());
        pool.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
