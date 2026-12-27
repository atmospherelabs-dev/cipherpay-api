use actix_web::{web, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::config::Config;
use crate::merchants;
use crate::scanner::{blocks, decrypt, mempool};

const SLIPPAGE_TOLERANCE: f64 = 0.995;

/// Sent with a 502, never as "invalid payment", which would invite a second payment.
pub(crate) const UNUSABLE_TRANSACTION_DATA: &str =
    "The payment could not be checked because the explorer did not return usable transaction data. Retry later; do not send another payment.";

/// The transaction once it is confirmed, or `None` while it is unknown or unconfirmed.
/// An error means the explorer could not answer, which says nothing about the payment.
pub(crate) async fn fetch_confirmed_tx(
    http: &reqwest::Client,
    api_url: &str,
    txid: &str,
) -> anyhow::Result<Option<decrypt::CheckedTransaction>> {
    match blocks::check_tx_confirmed(http, api_url, txid).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    }
    // The explorer just called it confirmed, so even "not found" is its own fault here.
    Ok(Some(mempool::fetch_raw_tx(http, api_url, txid).await?))
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|e| e.status() == Some(reqwest::StatusCode::NOT_FOUND))
}

#[derive(Debug, Deserialize)]
pub struct VerifyRequest {
    pub txid: String,
    pub expected_amount_zec: f64,
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

fn default_protocol() -> String {
    "x402".to_string()
}

#[derive(Debug, Serialize)]
struct VerifyResponse {
    valid: bool,
    received_zec: f64,
    received_zatoshis: u64,
    previously_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

pub async fn verify(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    http_client: web::Data<reqwest::Client>,
    body: web::Json<VerifyRequest>,
) -> HttpResponse {
    let api_key = match extract_api_key(&req) {
        Some(k) => k,
        None => {
            return HttpResponse::Unauthorized().json(serde_json::json!({
                "error": "Missing or invalid Authorization header"
            }));
        }
    };

    let merchant = match merchants::authenticate(&pool, &api_key, &config.encryption_key).await {
        Ok(Some(m)) => m,
        Ok(None) => {
            return HttpResponse::Unauthorized().json(serde_json::json!({
                "error": "Invalid API key"
            }));
        }
        Err(e) => {
            tracing::error!(error = %e, "x402 auth error");
            return HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Internal error"
            }));
        }
    };

    if config.fee_enabled() {
        if let Ok(status) =
            crate::billing::get_merchant_billing_status(pool.get_ref(), &merchant.id).await
        {
            if merchant_billing_blocked(&status) {
                return HttpResponse::PaymentRequired().json(serde_json::json!({
                    "error": "Merchant account has outstanding fees",
                    "billing_status": status,
                }));
            }
        }
    }

    if body.txid.len() != 64 || !body.txid.chars().all(|c| c.is_ascii_hexdigit()) {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "error": "Invalid txid format — expected 64 hex characters"
        }));
    }

    let txid = body.txid.to_ascii_lowercase();

    if !body.expected_amount_zec.is_finite() || body.expected_amount_zec <= 0.0 {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "error": "expected_amount_zec must be positive"
        }));
    }

    let protocol = if body.protocol == "mpp" {
        "mpp"
    } else {
        "x402"
    };

    if let Some(received_zatoshis) =
        get_existing_verified(pool.get_ref(), &merchant.id, &txid, protocol).await
    {
        // Re-check amount against the current request to prevent replay across price tiers:
        // a $5 txid verified once must not pass as proof for a $500 resource.
        let expected_zatoshis = match zec_to_zatoshis(body.expected_amount_zec) {
            Some(amount) => amount,
            None => {
                return HttpResponse::BadRequest().json(serde_json::json!({
                    "error": "expected_amount_zec must be representable in zatoshis"
                }));
            }
        };
        let min_acceptable = expected_zatoshis;

        if received_zatoshis >= min_acceptable {
            return HttpResponse::Ok().json(VerifyResponse {
                valid: false,
                received_zec: received_zatoshis as f64 / 100_000_000.0,
                received_zatoshis,
                previously_verified: true,
                reason: Some("Payment already verified; use a new payment".to_string()),
            });
        } else {
            let reason = format!(
                "Previously verified amount insufficient: received {} ZEC, expected {} ZEC",
                received_zatoshis as f64 / 100_000_000.0,
                body.expected_amount_zec
            );
            return HttpResponse::Ok().json(VerifyResponse {
                valid: false,
                received_zec: received_zatoshis as f64 / 100_000_000.0,
                received_zatoshis,
                previously_verified: true,
                reason: Some(reason),
            });
        }
    }

    let previously_verified = false;

    let tx = match fetch_confirmed_tx(&http_client, &config.cipherscan_api_url, &txid).await {
        Ok(Some(tx)) => tx,
        Ok(None) => {
            return HttpResponse::Ok().json(VerifyResponse {
                valid: false,
                received_zec: 0.0,
                received_zatoshis: 0,
                previously_verified: false,
                reason: Some("Payment is not confirmed".to_string()),
            });
        }
        Err(e) => {
            tracing::warn!(txid = %txid, error = %e, "x402: explorer did not return usable transaction data");
            return HttpResponse::BadGateway().json(serde_json::json!({
                "error": UNUSABLE_TRANSACTION_DATA
            }));
        }
    };

    let outputs = decrypt::decrypt_all_outputs_ivk(&tx, &merchant.ufvk);

    if outputs.is_empty() {
        let resp = build_rejected(
            &pool,
            &merchant.id,
            &txid,
            0,
            previously_verified,
            "No outputs addressed to this merchant",
            protocol,
        )
        .await;
        return HttpResponse::Ok().json(resp);
    }

    let receiver = match crate::invoices::matching::orchard_receiver(&merchant.payment_address) {
        Some(r) => r,
        None => return HttpResponse::BadRequest().finish(),
    };
    let total_zatoshis: u64 = outputs
        .iter()
        .filter(|o| hex::encode(o.recipient_raw) == receiver)
        .map(|o| o.amount_zatoshis)
        .sum();
    let total_zec = total_zatoshis as f64 / 100_000_000.0;
    let expected_zatoshis = match zec_to_zatoshis(body.expected_amount_zec) {
        Some(amount) => amount,
        None => {
            return HttpResponse::BadRequest().json(serde_json::json!({
                "error": "expected_amount_zec must be representable in zatoshis"
            }));
        }
    };
    let min_acceptable = expected_zatoshis;

    if total_zatoshis >= min_acceptable {
        let consumed = match pool.acquire().await {
            Ok(mut conn) => {
                crate::sessions::consume_payment(&mut conn, &txid, "legacy-x402").await
            }
            Err(e) => Err(e.into()),
        };
        match consumed {
            Ok(true) => {}
            Ok(false) => {
                return HttpResponse::Conflict().json(problem_details(
                    409,
                    "payment-replayed",
                    "Payment Replayed",
                    "Transaction already consumed",
                ))
            }
            Err(_) => return HttpResponse::InternalServerError().finish(),
        }
        log_verification(
            &pool,
            &merchant.id,
            &txid,
            total_zatoshis,
            "verified",
            None,
            protocol,
        )
        .await;

        HttpResponse::Ok().json(VerifyResponse {
            valid: true,
            received_zec: total_zec,
            received_zatoshis: total_zatoshis,
            previously_verified,
            reason: None,
        })
    } else {
        let reason = format!(
            "Insufficient amount: received {} ZEC, expected {} ZEC",
            total_zec, body.expected_amount_zec
        );
        log_verification(
            &pool,
            &merchant.id,
            &txid,
            total_zatoshis,
            "rejected",
            Some(&reason),
            protocol,
        )
        .await;

        HttpResponse::Ok().json(VerifyResponse {
            valid: false,
            received_zec: total_zec,
            received_zatoshis: total_zatoshis,
            previously_verified,
            reason: Some(reason),
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct HistoryQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn history(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    query: web::Query<HistoryQuery>,
) -> HttpResponse {
    let merchant = match resolve_merchant(&req, &pool, &config).await {
        Some(m) => m,
        None => {
            return HttpResponse::Unauthorized().json(serde_json::json!({
                "error": "Not authenticated"
            }));
        }
    };

    let limit = query.limit.unwrap_or(50).min(200);
    let offset = query.offset.unwrap_or(0).max(0);

    let rows = sqlx::query_as::<_, (String, String, Option<i64>, Option<f64>, String, Option<String>, String, String)>(
        "SELECT id, txid, amount_zatoshis, amount_zec, status, reason, created_at, COALESCE(protocol, 'x402')
         FROM x402_verifications
         WHERE merchant_id = ?
         ORDER BY created_at DESC
         LIMIT ? OFFSET ?"
    )
    .bind(&merchant.id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool.get_ref())
    .await;

    match rows {
        Ok(rows) => {
            let items: Vec<_> = rows
                .into_iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.0,
                        "txid": r.1,
                        "amount_zatoshis": r.2,
                        "amount_zec": r.3,
                        "status": r.4,
                        "reason": r.5,
                        "created_at": r.6,
                        "protocol": r.7,
                    })
                })
                .collect();
            HttpResponse::Ok().json(serde_json::json!({ "verifications": items }))
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to fetch x402 history");
            HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Internal error"
            }))
        }
    }
}

/// Try session cookie first, then fall back to API key auth.
async fn resolve_merchant(
    req: &HttpRequest,
    pool: &SqlitePool,
    config: &Config,
) -> Option<merchants::Merchant> {
    if let Some(m) = super::auth::resolve_session(req, pool).await {
        return Some(m);
    }
    if let Some(key) = extract_api_key(req) {
        if let Ok(Some(m)) = merchants::authenticate(pool, &key, &config.encryption_key).await {
            return Some(m);
        }
    }
    None
}

fn extract_api_key(req: &HttpRequest) -> Option<String> {
    let header = req.headers().get("Authorization")?;
    let value = header.to_str().ok()?;
    let key = value.strip_prefix("Bearer ").unwrap_or(value).trim();
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

async fn build_rejected(
    pool: &SqlitePool,
    merchant_id: &str,
    txid: &str,
    zatoshis: u64,
    previously_verified: bool,
    reason: &str,
    protocol: &str,
) -> VerifyResponse {
    log_verification(
        pool,
        merchant_id,
        txid,
        zatoshis,
        "rejected",
        Some(reason),
        protocol,
    )
    .await;
    VerifyResponse {
        valid: false,
        received_zec: zatoshis as f64 / 100_000_000.0,
        received_zatoshis: zatoshis,
        previously_verified,
        reason: Some(reason.to_string()),
    }
}

async fn get_existing_verified(
    pool: &SqlitePool,
    merchant_id: &str,
    txid: &str,
    protocol: &str,
) -> Option<u64> {
    sqlx::query_scalar::<_, i64>(
        "SELECT amount_zatoshis FROM x402_verifications
         WHERE merchant_id = ? AND txid = ? COLLATE NOCASE AND protocol = ? AND status = 'verified'
         ORDER BY created_at DESC
         LIMIT 1",
    )
    .bind(merchant_id)
    .bind(txid)
    .bind(protocol)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .map(|amount| amount.max(0) as u64)
}

async fn log_verification(
    pool: &SqlitePool,
    merchant_id: &str,
    txid: &str,
    amount_zatoshis: u64,
    status: &str,
    reason: Option<&str>,
    protocol: &str,
) {
    let id = Uuid::new_v4().to_string();
    let amount_zec = amount_zatoshis as f64 / 100_000_000.0;
    let insert_sql = if status == "verified" {
        "INSERT OR IGNORE INTO x402_verifications (id, merchant_id, txid, amount_zatoshis, amount_zec, status, reason, protocol)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
    } else {
        "INSERT INTO x402_verifications (id, merchant_id, txid, amount_zatoshis, amount_zec, status, reason, protocol)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
    };

    let result = sqlx::query(insert_sql)
        .bind(&id)
        .bind(merchant_id)
        .bind(txid)
        .bind(amount_zatoshis as i64)
        .bind(amount_zec)
        .bind(status)
        .bind(reason)
        .bind(protocol)
        .execute(pool)
        .await;

    if let Err(e) = result {
        tracing::warn!(error = %e, "Failed to log x402 verification");
    }
}

fn merchant_billing_blocked(status: &str) -> bool {
    status == "past_due" || status == "suspended"
}

fn zec_to_zatoshis(amount_zec: f64) -> Option<u64> {
    if !amount_zec.is_finite() || amount_zec < 0.0 {
        return None;
    }

    let scaled = (amount_zec * 100_000_000.0).round();
    if scaled < 1.0 || scaled > 2_100_000_000_000_000.0 {
        return None;
    }

    Some(scaled as u64)
}

// ---------------------------------------------------------------------------
// x402 V2 spec-compliant facilitator endpoints
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Serialize)]
struct PaymentRequirementsV2 {
    scheme: Option<String>,
    network: Option<String>,
    amount: Option<String>,
    #[serde(rename = "payTo")]
    pay_to: Option<String>,
    #[serde(rename = "maxTimeoutSeconds")]
    max_timeout_seconds: Option<u64>,
    asset: Option<String>,
    extra: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ZcashPayload {
    txid: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct PaymentPayloadV2 {
    #[serde(rename = "x402Version")]
    x402_version: Option<u32>,
    resource: Option<serde_json::Value>,
    accepted: Option<serde_json::Value>,
    payload: Option<ZcashPayload>,
    extensions: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VerifyRequestV2 {
    #[serde(rename = "x402Version")]
    pub x402_version: Option<u32>,
    #[serde(rename = "paymentPayload")]
    pub payment_payload: PaymentPayloadV2,
    #[serde(rename = "paymentRequirements")]
    pub payment_requirements: PaymentRequirementsV2,
}

/// Optional session config sent alongside settle to auto-create a session.
#[derive(Debug, Deserialize, Serialize)]
struct SettleSessionConfig {
    #[serde(rename = "costPerRequest")]
    cost_per_request: Option<i64>,
    #[serde(rename = "refundAddress")]
    refund_address: Option<String>,
}

/// Extended settle request: standard x402 V2 fields + optional session bridge.
#[derive(Debug, Deserialize, Serialize)]
pub struct SettleRequestV2 {
    #[serde(rename = "x402Version")]
    pub x402_version: Option<u32>,
    #[serde(rename = "paymentPayload")]
    pub payment_payload: PaymentPayloadV2,
    #[serde(rename = "paymentRequirements")]
    pub payment_requirements: PaymentRequirementsV2,
    /// If present, auto-create a session after successful settlement.
    session: Option<SettleSessionConfig>,
    /// RFC Idempotency-Key — if repeated, returns cached response.
    #[serde(rename = "idempotencyKey")]
    idempotency_key: Option<String>,
}

#[derive(Debug, Serialize)]
struct VerifyResponseV2 {
    #[serde(rename = "isValid")]
    is_valid: bool,
    #[serde(rename = "invalidReason", skip_serializing_if = "Option::is_none")]
    invalid_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payer: Option<String>,
}

/// Session info returned when auto-session is created on settle.
#[derive(Debug, Serialize)]
struct SessionInfo {
    token: String,
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "balanceRemaining")]
    balance_remaining: i64,
    #[serde(rename = "costPerRequest")]
    cost_per_request: i64,
    #[serde(rename = "expiresAt")]
    expires_at: String,
}

#[derive(Debug, Serialize)]
struct SettleResponseV2 {
    success: bool,
    transaction: String,
    network: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    payer: Option<String>,
    #[serde(rename = "errorReason", skip_serializing_if = "Option::is_none")]
    error_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionInfo>,
}

// ---------------------------------------------------------------------------
// RFC 9457 Problem Details (https://www.rfc-editor.org/rfc/rfc9457)
// ---------------------------------------------------------------------------

fn problem_details(status: u16, error_type: &str, title: &str, detail: &str) -> serde_json::Value {
    serde_json::json!({
        "type": format!("https://cipherpay.app/errors/{}", error_type),
        "title": title,
        "status": status,
        "detail": detail,
    })
}

/// Extract and validate the common fields from a V2 request body.
/// Works for both VerifyRequestV2 and SettleRequestV2 via trait.
fn parse_v2_fields(
    payload: &PaymentPayloadV2,
    requirements: &PaymentRequirementsV2,
) -> Result<(String, u64, String), HttpResponse> {
    if payload.x402_version != Some(2)
        || requirements.scheme.as_deref() != Some("exact")
        || requirements.asset.as_deref() != Some("ZEC")
        || requirements.pay_to.as_deref().unwrap_or("").is_empty()
        || requirements.max_timeout_seconds.unwrap_or(0) == 0
    {
        return Err(HttpResponse::BadRequest().json(problem_details(
            400,
            "invalid-payment-requirements",
            "Invalid Payment Requirements",
            "Require V2 exact ZEC payment, payTo and positive timeout",
        )));
    }
    if let Some(accepted) = &payload.accepted {
        let expected = serde_json::to_value(requirements).unwrap_or_default();
        for field in ["scheme", "network", "amount", "payTo", "asset"] {
            if accepted.get(field) != expected.get(field) {
                return Err(HttpResponse::BadRequest().json(problem_details(
                    400,
                    "requirements-mismatch",
                    "Requirements Mismatch",
                    "Accepted payment differs from resource requirements",
                )));
            }
        }
    }
    let txid = payload
        .payload
        .as_ref()
        .and_then(|p| p.txid.as_deref())
        .unwrap_or("");

    if txid.len() != 64 || !txid.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(HttpResponse::BadRequest()
            .insert_header(("Content-Type", "application/problem+json"))
            .json(problem_details(
                400,
                "invalid-payload",
                "Invalid Payment Payload",
                "txid must be a 64-character hex string",
            )));
    }

    let amount_str = requirements.amount.as_deref().unwrap_or("0");

    let expected_zatoshis: u64 = amount_str.parse().map_err(|_| {
        HttpResponse::BadRequest()
            .insert_header(("Content-Type", "application/problem+json"))
            .json(problem_details(
                400,
                "invalid-payment-requirements",
                "Invalid Payment Requirements",
                "amount must be a valid integer string (zatoshis)",
            ))
    })?;

    if expected_zatoshis == 0 || expected_zatoshis > 2_100_000_000_000_000 {
        return Err(HttpResponse::BadRequest()
            .insert_header(("Content-Type", "application/problem+json"))
            .json(problem_details(
                400,
                "invalid-payment-requirements",
                "Invalid Payment Requirements",
                "amount must be greater than zero",
            )));
    }

    let network = requirements
        .network
        .as_deref()
        .unwrap_or("zcash:mainnet")
        .to_string();

    Ok((txid.to_ascii_lowercase(), expected_zatoshis, network))
}

fn parse_v2_request(body: &VerifyRequestV2) -> Result<(String, u64, String), HttpResponse> {
    parse_v2_fields(&body.payment_payload, &body.payment_requirements)
}

fn parse_settle_request(body: &SettleRequestV2) -> Result<(String, u64, String), HttpResponse> {
    parse_v2_fields(&body.payment_payload, &body.payment_requirements)
}

/// Core verification logic shared by verify_v2 and settle_v2.
async fn verify_core_v2(
    pool: &SqlitePool,
    config: &Config,
    http_client: &reqwest::Client,
    txid: &str,
    expected_zatoshis: u64,
    network: &str,
    pay_to: &str,
    api_key: &str,
) -> Result<(bool, Option<String>, u64), HttpResponse> {
    let merchant = match merchants::authenticate(pool, api_key, &config.encryption_key).await {
        Ok(Some(m)) => m,
        Ok(None) => {
            return Err(HttpResponse::Unauthorized()
                .insert_header(("Content-Type", "application/problem+json"))
                .json(problem_details(
                    401,
                    "unauthorized",
                    "Unauthorized",
                    "Invalid API key",
                )));
        }
        Err(e) => {
            tracing::error!(error = %e, "x402 v2 auth error");
            return Err(HttpResponse::InternalServerError()
                .insert_header(("Content-Type", "application/problem+json"))
                .json(problem_details(
                    500,
                    "internal-error",
                    "Internal Error",
                    "Unexpected verification error",
                )));
        }
    };

    let expected_network = if config.is_testnet() {
        "zcash:testnet"
    } else {
        "zcash:mainnet"
    };
    if network != expected_network || pay_to != merchant.payment_address {
        return Err(HttpResponse::BadRequest().json(problem_details(
            400,
            "requirements-mismatch",
            "Requirements Mismatch",
            "Network and payTo must match this merchant",
        )));
    }
    let receiver = crate::invoices::matching::orchard_receiver(pay_to).ok_or_else(|| {
        HttpResponse::BadRequest().json(problem_details(
            400,
            "invalid-pay-to",
            "Invalid Recipient",
            "Orchard receiver required",
        ))
    })?;
    if config.fee_enabled() {
        if let Ok(status) = crate::billing::get_merchant_billing_status(pool, &merchant.id).await {
            if merchant_billing_blocked(&status) {
                return Err(HttpResponse::PaymentRequired()
                    .insert_header(("Content-Type", "application/problem+json"))
                    .json(problem_details(
                        402,
                        "merchant-billing-blocked",
                        "Merchant Billing Blocked",
                        "Merchant account has outstanding fees",
                    )));
            }
        }
    }

    let protocol = "x402";
    let min_acceptable = expected_zatoshis;

    let tx = match fetch_confirmed_tx(http_client, &config.cipherscan_api_url, txid).await {
        Ok(Some(tx)) => tx,
        Ok(None) => return Ok((false, Some("payment_not_confirmed".to_string()), 0)),
        Err(e) => {
            tracing::warn!(txid = %txid, error = %e, "x402 v2: explorer did not return usable transaction data");
            return Err(HttpResponse::BadGateway()
                .insert_header(("Content-Type", "application/problem+json"))
                .json(problem_details(
                    502,
                    "transaction-data-unusable",
                    "Transaction Data Unusable",
                    UNUSABLE_TRANSACTION_DATA,
                )));
        }
    };

    let outputs = decrypt::decrypt_all_outputs_ivk(&tx, &merchant.ufvk);

    if outputs.is_empty() {
        log_verification(
            pool,
            &merchant.id,
            txid,
            0,
            "rejected",
            Some("No outputs addressed to this merchant"),
            protocol,
        )
        .await;
        return Ok((false, Some("invalid_payload".to_string()), 0));
    }

    let total_zatoshis: u64 = outputs
        .iter()
        .filter(|o| hex::encode(o.recipient_raw) == receiver)
        .map(|o| o.amount_zatoshis)
        .sum();

    if total_zatoshis >= min_acceptable {
        log_verification(
            pool,
            &merchant.id,
            txid,
            total_zatoshis,
            "verified",
            None,
            protocol,
        )
        .await;
        Ok((true, None, total_zatoshis))
    } else {
        log_verification(
            pool,
            &merchant.id,
            txid,
            total_zatoshis,
            "rejected",
            Some("Insufficient amount"),
            protocol,
        )
        .await;
        Ok((
            false,
            Some("insufficient_funds".to_string()),
            total_zatoshis,
        ))
    }
}

/// POST /api/x402/v2/verify — x402 V2 spec-compliant verify endpoint.
pub async fn verify_v2(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    http_client: web::Data<reqwest::Client>,
    body: web::Json<VerifyRequestV2>,
) -> HttpResponse {
    let api_key = match extract_api_key(&req) {
        Some(k) => k,
        None => {
            return HttpResponse::Unauthorized()
                .insert_header(("Content-Type", "application/problem+json"))
                .json(problem_details(
                    401,
                    "unauthorized",
                    "Unauthorized",
                    "Missing or invalid Authorization header",
                ));
        }
    };

    let (txid, expected_zatoshis, network) = match parse_v2_request(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    match verify_core_v2(
        pool.get_ref(),
        &config,
        &http_client,
        &txid,
        expected_zatoshis,
        &network,
        body.payment_requirements.pay_to.as_deref().unwrap_or(""),
        &api_key,
    )
    .await
    {
        Ok((is_valid, invalid_reason, _)) => HttpResponse::Ok().json(VerifyResponseV2 {
            is_valid,
            invalid_reason,
            payer: None,
        }),
        Err(resp) => resp,
    }
}

/// POST /api/x402/v2/settle — x402 V2 spec-compliant settle endpoint.
///
/// For Zcash, settlement is implicit (tx already on-chain), so this verifies
/// the transaction and records it. Supports:
/// - **Idempotency-Key** header for safe retries
/// - **Auto-session**: optional `session` field to create a session in one step
pub async fn settle_v2(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    http_client: web::Data<reqwest::Client>,
    body: web::Json<SettleRequestV2>,
) -> HttpResponse {
    let api_key = match extract_api_key(&req) {
        Some(k) => k,
        None => {
            return HttpResponse::Unauthorized()
                .insert_header(("Content-Type", "application/problem+json"))
                .json(problem_details(
                    401,
                    "unauthorized",
                    "Unauthorized",
                    "Missing or invalid Authorization header",
                ));
        }
    };

    let merchant =
        match merchants::authenticate(pool.get_ref(), &api_key, &config.encryption_key).await {
            Ok(Some(m)) => m,
            _ => {
                return HttpResponse::Unauthorized().json(problem_details(
                    401,
                    "unauthorized",
                    "Unauthorized",
                    "Invalid API key",
                ))
            }
        };
    let key = req
        .headers()
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| body.idempotency_key.clone());
    if key.as_ref().is_some_and(|k| k.is_empty() || k.len() > 128) {
        return HttpResponse::BadRequest().json(problem_details(
            400,
            "invalid-idempotency-key",
            "Invalid Key",
            "Use 1-128 characters",
        ));
    }
    let digest = hex::encode(Sha256::digest(
        serde_json::to_vec(&*body).unwrap_or_default(),
    ));
    if let Some(key) = &key {
        match cached_settlement(
            pool.get_ref(),
            &merchant.id,
            key,
            &digest,
            &config.encryption_key,
        )
        .await
        {
            Ok(Some(response)) => {
                return HttpResponse::Ok()
                    .insert_header(("Idempotency-Replayed", "true"))
                    .json(response)
            }
            Ok(None) => {}
            Err(_) => {
                return HttpResponse::Conflict().json(problem_details(
                    409,
                    "idempotency-conflict",
                    "Idempotency Conflict",
                    "Key belongs to another request or cannot be recovered",
                ))
            }
        }
    }
    // Checked before the payment is consumed, so the caller can retry with another address.
    let refund_address = body.session.as_ref().and_then(|s| s.refund_address.as_deref());
    if let Some(addr) = refund_address.filter(|a| !a.is_empty()) {
        if let Err(e) = crate::validation::validate_zcash_address("refundAddress", addr) {
            return HttpResponse::BadRequest().json(problem_details(
                400,
                "invalid-refund-address",
                "Invalid Refund Address",
                &e.message,
            ));
        }
    }
    let (txid, amount, network) = match parse_settle_request(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match verify_core_v2(
        pool.get_ref(),
        &config,
        &http_client,
        &txid,
        amount,
        &network,
        body.payment_requirements.pay_to.as_deref().unwrap_or(""),
        &api_key,
    )
    .await
    {
        Ok((true, _, total)) => {
            match commit_settlement(
                pool.get_ref(),
                &merchant.id,
                &txid,
                amount,
                total,
                &network,
                body.session.as_ref(),
                key.as_deref(),
                &digest,
                &config.encryption_key,
            )
            .await
            {
                Ok(Some(response)) => HttpResponse::Ok().json(response),
                Ok(None) => HttpResponse::Conflict().json(problem_details(
                    409,
                    "payment-replayed",
                    "Payment Replayed",
                    "This transaction has already been consumed",
                )),
                Err(e) => {
                    tracing::error!(error = %e, "Settlement commit failed");
                    HttpResponse::InternalServerError().finish()
                }
            }
        }
        Ok((false, reason, _)) => HttpResponse::Ok().json(SettleResponseV2 {
            success: false,
            transaction: String::new(),
            network,
            payer: None,
            error_reason: reason,
            amount: None,
            session: None,
        }),
        Err(r) => r,
    }
}

async fn cached_settlement(
    pool: &SqlitePool,
    merchant: &str,
    key: &str,
    digest: &str,
    encryption_key: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let row = sqlx::query_as::<_, (String, String)>("SELECT request_hash, response_json FROM x402_idempotency_v2 WHERE merchant_id = ? AND idempotency_key = ? AND created_at >= strftime('%Y-%m-%dT%H:%M:%SZ','now','-24 hours')")
        .bind(merchant).bind(key).fetch_optional(pool).await?;
    if let Some((hash, encrypted)) = row {
        anyhow::ensure!(hash == digest, "Idempotency request mismatch");
        return Ok(Some(serde_json::from_str(&crate::crypto::decrypt(
            &encrypted,
            encryption_key,
        )?)?));
    }
    Ok(None)
}

async fn commit_settlement(
    pool: &SqlitePool,
    merchant: &str,
    txid: &str,
    price: u64,
    total: u64,
    network: &str,
    session: Option<&SettleSessionConfig>,
    key: Option<&str>,
    digest: &str,
    encryption_key: &str,
) -> anyhow::Result<Option<SettleResponseV2>> {
    let mut tx = pool.begin().await?;
    if !crate::sessions::consume_payment(&mut tx, txid, "x402").await? {
        return Ok(None);
    }
    // Only the surplus funds a session; the current fulfilled request is already paid for.
    let remaining = total.saturating_sub(price) as i64;
    let session_info = if let Some(cfg) = session {
        let cost = cfg.cost_per_request.unwrap_or(1000);
        anyhow::ensure!(cost > 0, "Invalid session cost");
        if remaining >= cost {
            let s = crate::sessions::insert_session(
                &mut tx,
                merchant,
                txid,
                remaining,
                cfg.refund_address.as_deref(),
                Some(cost),
            )
            .await?;
            Some(SessionInfo {
                token: s.bearer_token,
                session_id: s.id,
                balance_remaining: s.balance_remaining,
                cost_per_request: s.cost_per_request,
                expires_at: s.expires_at,
            })
        } else {
            None
        }
    } else {
        None
    };
    let response = SettleResponseV2 {
        success: true,
        transaction: txid.to_string(),
        network: network.to_string(),
        payer: None,
        error_reason: None,
        amount: Some(total.to_string()),
        session: session_info,
    };
    if let Some(key) = key {
        let encrypted = crate::crypto::encrypt(&serde_json::to_string(&response)?, encryption_key)?;
        sqlx::query("DELETE FROM x402_idempotency_v2 WHERE merchant_id = ? AND idempotency_key = ? AND created_at < strftime('%Y-%m-%dT%H:%M:%SZ','now','-24 hours')")
            .bind(merchant).bind(key).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO x402_idempotency_v2 (merchant_id, idempotency_key, request_hash, response_json) VALUES (?, ?, ?, ?)")
            .bind(merchant).bind(key).bind(digest).bind(encrypted).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Some(response))
}

/// GET /api/x402/supported — x402 V2 spec-compliant discovery endpoint.
pub async fn supported(config: web::Data<Config>) -> HttpResponse {
    let network = if config.is_testnet() {
        "zcash:testnet"
    } else {
        "zcash:mainnet"
    };
    HttpResponse::Ok()
        .insert_header(("Access-Control-Allow-Origin", "*"))
        .insert_header(("Cache-Control", "public, max-age=3600"))
        .json(serde_json::json!({
            "kinds": [{
                "x402Version": 2,
                "scheme": "exact",
                "network": network,
            }],
            "extensions": [],
            "signers": {},
        }))
}

#[cfg(test)]
mod repair_tests {
    use super::*;

    #[tokio::test]
    async fn settle_refuses_a_sapling_refund_address_before_using_the_payment() {
        use actix_web::{test, App};
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "a").await;
        sqlx::query("UPDATE merchants SET api_key_hash = ?")
            .bind(merchants::hash_key("cpay_sk_test"))
            .execute(&pool)
            .await
            .unwrap();
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(pool.clone()))
                .app_data(web::Data::new(crate::scanner::test_config("http://127.0.0.1:9".into())))
                .app_data(web::Data::new(reqwest::Client::new()))
                .route("/settle", web::post().to(settle_v2)),
        )
        .await;
        use zcash_address::ToAddress;
        let sapling = zcash_address::ZcashAddress::from_sapling(
            zcash_protocol::consensus::NetworkType::Test,
            [7; 43],
        )
        .encode();
        let request = test::TestRequest::post()
            .uri("/settle")
            .insert_header(("Authorization", "Bearer cpay_sk_test"))
            .set_json(serde_json::json!({
                "paymentPayload": {"payload": {"txid": "11".repeat(32)}},
                "paymentRequirements": {"scheme": "exact", "network": "zcash:testnet", "amount": "1000"},
                "session": {"refundAddress": sapling},
            }))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), 400);
        let body: serde_json::Value = test::read_body_json(response).await;
        assert!(body.to_string().contains("can no longer receive ZEC"), "{body}");
        let used: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(used, 0);
    }
    #[tokio::test]
    async fn settlement_consumption_and_cache_are_tenant_bound() {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "a").await;
        crate::repair_tests::merchant(&pool, "b").await;
        let encryption_key = "11".repeat(32);
        let config = SettleSessionConfig {
            cost_per_request: Some(1000),
            refund_address: None,
        };
        let first = commit_settlement(
            &pool,
            "a",
            "tx",
            1000,
            5000,
            "zcash:mainnet",
            Some(&config),
            Some("key"),
            "digest",
            &encryption_key,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(first.session.unwrap().balance_remaining, 4000);
        assert!(commit_settlement(
            &pool,
            "a",
            "tx",
            1000,
            5000,
            "zcash:mainnet",
            None,
            None,
            "digest",
            &encryption_key
        )
        .await
        .unwrap()
        .is_none());
        assert!(
            cached_settlement(&pool, "b", "key", "digest", &encryption_key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            cached_settlement(&pool, "a", "key", "different-body", &encryption_key)
                .await
                .is_err()
        );
        assert!(
            cached_settlement(&pool, "a", "key", "digest", &encryption_key)
                .await
                .unwrap()
                .is_some()
        );
        let stored: String = sqlx::query_scalar("SELECT response_json FROM x402_idempotency_v2")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!stored.contains("cps_"));
        assert!(
            crate::sessions::create_session(&pool, "a", "tx", 5000, None)
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn failed_settlement_rolls_back_consumption() {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "a").await;
        // Invalid encryption config fails cache persistence; the payment must remain spendable.
        assert!(commit_settlement(
            &pool,
            "a",
            "tx",
            1000,
            1000,
            "zcash:mainnet",
            None,
            Some("key"),
            "digest",
            ""
        )
        .await
        .is_err());
        assert!(!crate::sessions::txid_already_used(&pool, "tx").await);
    }
    #[actix_web::test]
    async fn unauthenticated_settle_cannot_read_cached_credentials() {
        let pool = crate::repair_tests::pool().await;
        sqlx::query("INSERT INTO x402_idempotency_v2 VALUES ('a','known-key','hash','sensitive','2099-01-01T00:00:00Z')").execute(&pool).await.unwrap();
        let config = Config::from_env().unwrap();
        let app = actix_web::test::init_service(
            actix_web::App::new()
                .app_data(web::Data::new(pool))
                .app_data(web::Data::new(config))
                .app_data(web::Data::new(reqwest::Client::new()))
                .route("/settle", web::post().to(settle_v2)),
        )
        .await;
        let req=actix_web::test::TestRequest::post().uri("/settle").insert_header(("Authorization","Bearer invalid"))
            .insert_header(("Idempotency-Key","known-key"))
            .set_json(serde_json::json!({"x402Version":2,"paymentPayload":{"x402Version":2,"payload":{"txid":"a".repeat(64)}},"paymentRequirements":{"scheme":"exact","network":"zcash:mainnet","asset":"ZEC","amount":"1000","payTo":"address","maxTimeoutSeconds":300}})).to_request();
        let response = actix_web::test::call_service(&app, req).await;
        assert_eq!(response.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    /// Explorer that calls every transaction confirmed and serves the same bytes for all of them.
    async fn explorer(raw_hex: String) -> String {
        explorer_answering((200, confirmations(3)), (200, serde_json::json!({"data": {"hex": raw_hex}, "meta": {}}))).await
    }

    fn confirmations(count: u64) -> serde_json::Value {
        serde_json::json!({"data": {"confirmations": count}, "meta": {}})
    }

    /// Explorer that gives the same status and body for every transaction, and for its raw bytes.
    async fn explorer_answering(transaction: (u16, serde_json::Value), raw: (u16, serde_json::Value)) -> String {
        fn answer((status, body): &(u16, serde_json::Value)) -> HttpResponse {
            HttpResponse::build(actix_web::http::StatusCode::from_u16(*status).unwrap()).json(body)
        }
        let server = actix_web::HttpServer::new(move || {
            let (transaction, raw) = (transaction.clone(), raw.clone());
            actix_web::App::new()
                .route("/v1/transactions/{txid}/raw", web::get().to(move || {
                    let response = answer(&raw);
                    async move { response }
                }))
                .route("/v1/transactions/{txid}", web::get().to(move || {
                    let response = answer(&transaction);
                    async move { response }
                }))
        })
        .workers(1)
        .bind("127.0.0.1:0")
        .unwrap();
        let base = format!("http://{}", server.addrs()[0]);
        actix_web::rt::spawn(server.run());
        base
    }

    const PAID: u64 = 2_000_000;

    /// A merchant the test payment pays, with a session request for the same receiver.
    async fn paid_merchant() -> (SqlitePool, String) {
        let (_, ufvk, receiver) = crate::scanner::decrypt::tests::payment_to_test_merchant();
        let derived = crate::addresses::derive_invoice_address(&ufvk, 7).unwrap();
        assert_eq!(derived.orchard_receiver_hex, hex::encode(receiver));
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        sqlx::query("UPDATE merchants SET api_key_hash = ?, ufvk = ?, payment_address = ?")
            .bind(merchants::hash_key("cpay_sk_test"))
            .bind(&ufvk)
            .bind(&derived.ua_string)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO session_requests (id, merchant_id, deposit_address, diversifier_index, expires_at) VALUES ('sr', 'm', ?, 7, '2099-01-01T00:00:00Z')")
            .bind(&derived.ua_string)
            .execute(&pool)
            .await
            .unwrap();
        (pool, derived.ua_string)
    }

    async fn call(pool: &SqlitePool, api_url: &str, path: &str, txid: &str, pay_to: &str) -> (u16, serde_json::Value) {
        use actix_web::{test, App};
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(pool.clone()))
                .app_data(web::Data::new(crate::scanner::test_config(api_url.into())))
                .app_data(web::Data::new(reqwest::Client::new()))
                .route("/verify", web::post().to(verify))
                .route("/v2/verify", web::post().to(verify_v2))
                .route("/v2/settle", web::post().to(settle_v2))
                .route("/sessions/open", web::post().to(crate::api::sessions::open)),
        )
        .await;
        let body = match path {
            "/verify" => serde_json::json!({"txid": txid, "expected_amount_zec": 0.02}),
            "/sessions/open" => serde_json::json!({"txid": txid, "session_request_id": "sr"}),
            _ => serde_json::json!({
                "paymentPayload": {"x402Version": 2, "payload": {"txid": txid}},
                "paymentRequirements": {
                    "scheme": "exact", "network": "zcash:testnet", "asset": "ZEC",
                    "amount": PAID.to_string(), "payTo": pay_to, "maxTimeoutSeconds": 60,
                },
            }),
        };
        let request = test::TestRequest::post()
            .uri(path)
            .insert_header(("Authorization", "Bearer cpay_sk_test"))
            .set_json(body)
            .to_request();
        let response = test::call_service(&app, request).await;
        let status = response.status().as_u16();
        (status, test::read_body_json(response).await)
    }

    const ENDPOINTS: [&str; 4] = ["/verify", "/v2/verify", "/v2/settle", "/sessions/open"];

    /// A real txid that pays someone else, served with the bytes of a payment to this merchant.
    #[actix_web::test]
    async fn bytes_that_do_not_match_the_txid_are_not_a_payment() {
        let api = explorer(crate::scanner::decrypt::tests::payment_to_test_merchant().0).await;
        for path in ENDPOINTS {
            let (pool, pay_to) = paid_merchant().await;
            let (status, body) = call(&pool, &api, path, &"ab".repeat(32), &pay_to).await;
            assert_retryable(path, status, &body);
            assert_nothing_stored(&pool, path).await;
        }
    }

    fn assert_retryable(case: &str, status: u16, body: &serde_json::Value) {
        assert_eq!(status, 502, "{case}: {body}");
        assert!(body.to_string().contains("do not send another payment"), "{case}: {body}");
    }

    async fn assert_nothing_stored(pool: &SqlitePool, case: &str) {
        for table in ["payment_consumptions", "agent_sessions", "x402_verifications"] {
            let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(rows, 0, "{case}: {table}");
        }
    }

    /// The client has paid; the explorer just cannot say so right now.
    #[actix_web::test]
    async fn explorer_failures_are_retryable_and_not_a_rejected_payment() {
        let (raw_hex, ..) = crate::scanner::decrypt::tests::payment_to_test_merchant();
        let txid = crate::scanner::decrypt::tests::payment_txid();
        let good_raw = (200, serde_json::json!({"data": {"hex": raw_hex}, "meta": {}}));
        let error = |status: u16| (status, serde_json::json!({"title": "Error", "status": status}));
        let no_data = (200, serde_json::json!({"data": {}, "meta": {}}));

        // Nothing listens on a port that was just released.
        let unreachable = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let mut cases = vec![("unreachable".to_string(), unreachable)];
        for status in [429, 500, 503] {
            cases.push((format!("status {status}"), explorer_answering(error(status), good_raw.clone()).await));
        }
        for status in [404, 429, 500, 503] {
            let api = explorer_answering((200, confirmations(3)), error(status)).await;
            cases.push((format!("raw {status}"), api));
        }
        cases.push(("raw without hex".into(), explorer_answering((200, confirmations(3)), no_data).await));

        for path in ENDPOINTS {
            for (name, api) in &cases {
                let case = format!("{path}, {name}");
                let (pool, pay_to) = paid_merchant().await;
                let (status, body) = call(&pool, api, path, txid, &pay_to).await;
                assert_retryable(&case, status, &body);
                assert_nothing_stored(&pool, &case).await;
            }
            // The same payment is accepted once the explorer answers again.
            let (pool, pay_to) = paid_merchant().await;
            call(&pool, &cases[0].1, path, txid, &pay_to).await;
            let api = explorer_answering((200, confirmations(3)), good_raw.clone()).await;
            let (status, body) = call(&pool, &api, path, txid, &pay_to).await;
            let accepted = body["valid"] == true || body["isValid"] == true || body["success"] == true;
            assert!(accepted || status == 201, "{path}: {status} {body}");
        }
    }

    #[actix_web::test]
    async fn unknown_and_unconfirmed_payments_are_not_explorer_failures() {
        let not_found = (404, serde_json::json!({"title": "Resource Not Found", "status": 404}));
        let txid = crate::scanner::decrypt::tests::payment_txid();
        for (name, transaction) in [("unknown", not_found.clone()), ("unconfirmed", (200, confirmations(0)))] {
            let api = explorer_answering(transaction, not_found.clone()).await;
            for path in ENDPOINTS {
                let (pool, pay_to) = paid_merchant().await;
                let (status, body) = call(&pool, &api, path, txid, &pay_to).await;
                let expected = match path {
                    "/verify" => status == 200 && body["valid"] == false && body["reason"] == "Payment is not confirmed",
                    "/v2/verify" => status == 200 && body["isValid"] == false && body["invalidReason"] == "payment_not_confirmed",
                    "/v2/settle" => status == 200 && body["success"] == false && body["errorReason"] == "payment_not_confirmed",
                    _ => status == 409,
                };
                assert!(expected, "{path}, {name}: {status} {body}");
                assert_nothing_stored(&pool, path).await;
            }
        }
    }

    #[actix_web::test]
    async fn a_matching_payment_is_accepted_once_in_either_case() {
        let api = explorer(crate::scanner::decrypt::tests::payment_to_test_merchant().0).await;
        let txid = crate::scanner::decrypt::tests::payment_txid();
        for path in ENDPOINTS {
            let (pool, pay_to) = paid_merchant().await;
            let (status, body) = call(&pool, &api, path, &txid.to_uppercase(), &pay_to).await;
            let accepted = match path {
                "/verify" => body["valid"] == true && body["received_zatoshis"] == PAID,
                "/v2/verify" => body["isValid"] == true,
                "/v2/settle" => body["success"] == true && body["transaction"] == txid,
                _ => status == 201 && body["balance"] == PAID,
            };
            assert!(accepted, "{path}: {status} {body}");
            if path == "/v2/verify" {
                continue; // Read-only: it does not use the payment.
            }
            let (_, body) = call(&pool, &api, path, txid, &pay_to).await;
            assert!(
                body["valid"] != true && body["success"] != true && body["session_id"].is_null(),
                "{path}: used twice: {body}"
            );
        }
    }

    /// Earlier versions logged v1 txids as they were typed.
    #[tokio::test]
    async fn a_txid_logged_in_upper_case_still_counts_as_verified() {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        let txid = "ab".repeat(32);
        log_verification(&pool, "m", &txid.to_uppercase(), 5, "verified", None, "x402").await;
        assert_eq!(get_existing_verified(&pool, "m", &txid, "x402").await, Some(5));
    }
}
