//! Endpoints for tills in other point-of-sale systems. See [`crate::registers`].

use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::config::Config;
use crate::invoices::pricing::{PriceService, ZecRates};
use crate::invoices::{self, CancelOutcome, CreateInvoiceRequest, Invoice, InvoiceOptions};
use crate::registers::{self, Register};
use crate::validation;

fn internal_error() -> HttpResponse {
    HttpResponse::InternalServerError().json(serde_json::json!({ "error": "Internal error" }))
}

fn not_found() -> HttpResponse {
    HttpResponse::NotFound().json(serde_json::json!({ "error": "Invoice not found" }))
}

fn bad_request(message: &str) -> HttpResponse {
    HttpResponse::BadRequest().json(serde_json::json!({ "error": message }))
}

#[derive(Debug, Deserialize)]
pub struct CreateRegisterRequest {
    pub label: String,
    pub currency: String,
    /// Confirmations before a sale counts as paid. Defaults to the server's setting.
    pub confirmations: Option<i64>,
}

/// POST /api/merchants/me/registers — returns the register token once.
pub async fn create(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    body: web::Json<CreateRegisterRequest>,
) -> HttpResponse {
    let merchant = match super::auth::require_full_or_session(&req, &pool).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let label = body.label.trim();
    if label.is_empty() {
        return bad_request("label is required");
    }
    if let Err(e) = validation::validate_length("label", label, 100) {
        return HttpResponse::BadRequest().json(e.to_json());
    }
    if !ZecRates::supports(&body.currency) {
        return bad_request("currency is not supported");
    }
    let confirmations = body.confirmations.unwrap_or(config.invoice_confirmations as i64);
    if !registers::CONFIRMATIONS.contains(&confirmations) {
        return bad_request("confirmations must be from 1 to 10");
    }
    match registers::create(&pool, &merchant.id, label, &body.currency, confirmations).await {
        Ok(Some((register, token))) => {
            let mut value = serde_json::json!(register);
            value["token"] = token.into();
            HttpResponse::Created()
                .insert_header(("Cache-Control", "no-store"))
                .json(value)
        }
        Ok(None) => HttpResponse::Conflict().json(serde_json::json!({
            "error": "Too many registers. Remove one that is no longer used."
        })),
        Err(e) => {
            tracing::error!(error = %e, "Failed to create register");
            internal_error()
        }
    }
}

/// GET /api/merchants/me/registers
pub async fn list(req: HttpRequest, pool: web::Data<SqlitePool>) -> HttpResponse {
    let merchant = match super::auth::require_full_or_session(&req, &pool).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match registers::list(&pool, &merchant.id).await {
        Ok(registers) => HttpResponse::Ok().json(serde_json::json!({ "registers": registers })),
        Err(e) => {
            tracing::error!(error = %e, "Failed to list registers");
            internal_error()
        }
    }
}

/// DELETE /api/merchants/me/registers/{id}
pub async fn revoke(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    path: web::Path<String>,
) -> HttpResponse {
    let merchant = match super::auth::require_full_or_session(&req, &pool).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match registers::revoke(&pool, &merchant.id, &path).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({ "status": "revoked" })),
        Ok(false) => {
            HttpResponse::NotFound().json(serde_json::json!({ "error": "Register not found" }))
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to revoke register");
            internal_error()
        }
    }
}

async fn authenticate(req: &HttpRequest, pool: &SqlitePool) -> Result<Register, HttpResponse> {
    let token = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .trim();
    match registers::authenticate(pool, token).await {
        Ok(Some(register)) => Ok(register),
        Ok(None) => Err(HttpResponse::Unauthorized()
            .json(serde_json::json!({ "error": "Invalid register token" }))),
        Err(e) => {
            tracing::error!(error = %e, "Failed to authenticate register");
            Err(internal_error())
        }
    }
}

/// GET /api/register — what the till needs to know about itself.
pub async fn info(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
) -> HttpResponse {
    let register = match authenticate(&req, &pool).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    match crate::merchants::get_merchant_by_id(&pool, &register.merchant_id, &config.encryption_key)
        .await
    {
        Ok(Some(merchant)) => HttpResponse::Ok().json(serde_json::json!({
            "id": register.id,
            "label": register.label,
            "merchant_name": merchant.name,
            "currency": register.currency,
            "confirmations": register.confirmations,
            "network": if config.is_testnet() { "zcash:testnet" } else { "zcash:mainnet" },
        })),
        Ok(None) => not_found(),
        Err(e) => {
            tracing::error!(error = %e, "Failed to load register merchant");
            internal_error()
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RegisterInvoiceRequest {
    /// In the register's currency.
    pub amount: f64,
    /// The sale number in the point-of-sale system.
    pub reference: Option<String>,
}

fn invoice_json(inv: &Invoice) -> serde_json::Value {
    serde_json::json!({
        "invoice_id": inv.id,
        "status": inv.status,
        "cancelled": inv.cancelled_at.is_some(),
        "amount": inv.amount,
        "currency": inv.currency,
        "reference": inv.external_reference,
        "price_zatoshis": inv.price_zatoshis,
        "received_zatoshis": inv.received_zatoshis,
        "late_zatoshis": inv.late_zatoshis,
        "payment_address": inv.payment_address,
        "memo_code": inv.memo_code,
        "zcash_uri": inv.zcash_uri,
        "txid": inv.detected_txid,
        "expires_at": inv.expires_at,
        "seconds_left": crate::timefmt::seconds_until(&inv.expires_at),
    })
}

/// POST /api/register/invoices — requires an `Idempotency-Key` header, so that a till that
/// lost the answer gets the same invoice again instead of a second one.
pub async fn create_invoice(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    price_service: web::Data<PriceService>,
    body: web::Json<RegisterInvoiceRequest>,
) -> HttpResponse {
    let register = match authenticate(&req, &pool).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if body.amount <= 0.0 {
        return bad_request("amount must be more than zero");
    }
    let key = match super::invoices::idempotency_key(&req) {
        Ok(Some(key)) => key,
        Ok(None) => return bad_request("Idempotency-Key header is required"),
        Err(r) => return r,
    };
    let merchant = match crate::merchants::get_merchant_by_id(
        &pool,
        &register.merchant_id,
        &config.encryption_key,
    )
    .await
    {
        Ok(Some(m)) => m,
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "Failed to load register merchant");
            return internal_error();
        }
    };
    let request = CreateInvoiceRequest {
        // Shown to anyone who has the invoice id, so the sale number stays out of it.
        product_name: Some(register.label.clone()),
        amount: body.amount,
        currency: Some(register.currency.clone()),
        reference: body.reference.clone(),
        ..Default::default()
    };
    let options = InvoiceOptions {
        // Two registers may number their sales alike.
        idempotency_key: Some(format!("{}:{key}", register.id)),
        register_id: Some(register.id.clone()),
        required_confirmations: Some(register.confirmations),
    };
    let created = super::invoices::create_for(
        &pool,
        &config,
        &price_service,
        &merchant,
        &request,
        &options,
    )
    .await;
    let (id, replayed) = match created {
        Ok((resp, replayed)) => (resp.invoice_id, replayed),
        Err(r) => return r,
    };
    registers::touch(&pool, &register.id).await;
    match own_invoice(&pool, &register, &id).await {
        Ok(inv) if replayed => HttpResponse::Ok()
            .insert_header(("Idempotency-Replayed", "true"))
            .json(invoice_json(&inv)),
        Ok(inv) => HttpResponse::Created().json(invoice_json(&inv)),
        Err(r) => r,
    }
}

async fn own_invoice(
    pool: &SqlitePool,
    register: &Register,
    id: &str,
) -> Result<Invoice, HttpResponse> {
    match invoices::get_invoice(pool, id).await {
        Ok(Some(inv)) if inv.register_id.as_deref() == Some(&register.id) => Ok(inv),
        Ok(_) => Err(not_found()),
        Err(e) => {
            tracing::error!(error = %e, "Failed to load register invoice");
            Err(internal_error())
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SaleQuery {
    pub reference: String,
}

/// GET /api/register/invoices?reference= — the invoices this register made for one sale, newest
/// first. A till that was reloaded finds out here whether the sale was already paid.
pub async fn list_invoices(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    query: web::Query<SaleQuery>,
) -> HttpResponse {
    let register = match authenticate(&req, &pool).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let ids = match registers::sale_invoices(&pool, &register.id, &query.reference).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::error!(error = %e, "Failed to list register invoices");
            return internal_error();
        }
    };
    let mut invoices = Vec::with_capacity(ids.len());
    for id in ids {
        match own_invoice(&pool, &register, &id).await {
            Ok(inv) => invoices.push(invoice_json(&inv)),
            Err(r) => return r,
        }
    }
    HttpResponse::Ok().json(serde_json::json!({ "invoices": invoices }))
}

/// GET /api/register/invoices/{id}
pub async fn get_invoice(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    path: web::Path<String>,
) -> HttpResponse {
    let register = match authenticate(&req, &pool).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    match own_invoice(&pool, &register, &path).await {
        Ok(inv) => HttpResponse::Ok().json(invoice_json(&inv)),
        Err(r) => r,
    }
}

/// POST /api/register/invoices/{id}/cancel — 409 with the invoice when a payment arrived first.
pub async fn cancel_invoice(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    path: web::Path<String>,
) -> HttpResponse {
    let register = match authenticate(&req, &pool).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(r) = own_invoice(&pool, &register, &path).await {
        return r;
    }
    let outcome = match invoices::cancel(&pool, &path).await {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::error!(error = %e, "Failed to cancel register invoice");
            return internal_error();
        }
    };
    match (outcome, own_invoice(&pool, &register, &path).await) {
        (_, Err(r)) => r,
        (CancelOutcome::Cancelled, Ok(inv)) => HttpResponse::Ok().json(invoice_json(&inv)),
        (CancelOutcome::NotOpen, Ok(inv)) => HttpResponse::Conflict().json(invoice_json(&inv)),
    }
}
