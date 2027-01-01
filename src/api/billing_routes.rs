use actix_web::web;
use sqlx::SqlitePool;

use super::auth;

pub async fn billing_summary(
    req: actix_web::HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<crate::config::Config>,
    gateway: web::Data<crate::crosschain::Gateway>,
) -> actix_web::HttpResponse {
    let merchant = match auth::require_session(&req, pool.get_ref()).await {
        Ok(merchant) => merchant,
        Err(response) => return response,
    };

    let referrals = if config.referrals_enabled {
        match crate::referrals::summary(&pool,&merchant.id,&config.encryption_key).await {
            Ok(v)=>v, Err(_)=>return actix_web::HttpResponse::InternalServerError().finish(),
        }
    } else {
        serde_json::Value::Null
    };
    let pending_fees: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deferred_payment_fees WHERE merchant_id=? AND state='verifying'")
        .bind(&merchant.id).fetch_one(pool.get_ref()).await.unwrap_or(0);
    let crosschain = match crate::crosschain::fees::merchant_summary(
        pool.get_ref(),
        &merchant.id,
        &config.encryption_key,
        gateway.collects_fees(),
    )
    .await
    {
        Ok(summary) => summary,
        Err(e) => {
            tracing::error!(error=%e, "Failed to load cross-chain billing");
            return actix_web::HttpResponse::InternalServerError()
                .json(serde_json::json!({"error":"Could not load billing"}));
        }
    };
    if !config.fee_enabled() {
        return actix_web::HttpResponse::Ok().json(serde_json::json!({
            "crosschain": crosschain,
            "referrals": referrals,
            "verifying_payment_fees": pending_fees,
            "fee_enabled": false,
            "fee_rate": 0.0,
            "billing_status": "active",
            "trust_tier": "standard",
        }));
    }

    match crate::billing::get_billing_summary(pool.get_ref(), &merchant.id, &config).await {
        Ok(summary) => actix_web::HttpResponse::Ok().json(serde_json::json!({
            "crosschain": crosschain,
            "referrals": referrals,
            "verifying_payment_fees": pending_fees,
            "fee_enabled": true,
            "fee_rate": summary.fee_rate,
            "trust_tier": summary.trust_tier,
            "billing_status": summary.billing_status,
            "current_cycle": summary.current_cycle,
            "total_fees_zec": summary.total_fees_zec,
            "auto_collected_zec": summary.auto_collected_zec,
            "outstanding_zec": summary.outstanding_zec,
            "min_settlement_zec": 0.05,
            "settlement_invoice_status": summary.settlement_invoice_status,
        })),
        Err(e) => {
            tracing::error!(error = %e, "Failed to get billing summary");
            actix_web::HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Internal error"
            }))
        }
    }
}

pub async fn billing_history(
    req: actix_web::HttpRequest,
    pool: web::Data<SqlitePool>,
) -> actix_web::HttpResponse {
    let merchant = match auth::require_session(&req, pool.get_ref()).await {
        Ok(merchant) => merchant,
        Err(response) => return response,
    };

    match crate::billing::get_billing_history(pool.get_ref(), &merchant.id).await {
        Ok(cycles) => actix_web::HttpResponse::Ok().json(cycles),
        Err(e) => {
            tracing::error!(error = %e, "Failed to get billing history");
            actix_web::HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Internal error"
            }))
        }
    }
}

pub async fn billing_settle(
    req: actix_web::HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<crate::config::Config>,
    price_service: web::Data<crate::invoices::pricing::PriceService>,
) -> actix_web::HttpResponse {
    let merchant = match auth::require_full_session(&req, pool.get_ref()).await {
        Ok(merchant) => merchant,
        Err(response) => return response,
    };

    let fee_address = match &config.fee_address {
        Some(addr) => addr.clone(),
        None => {
            return actix_web::HttpResponse::BadRequest().json(serde_json::json!({
                "error": "Billing not enabled"
            }));
        }
    };

    let rates = match price_service.get_rates().await {
        Ok(r) => r,
        Err(_) => crate::invoices::pricing::ZecRates {
            zec_eur: 0.0,
            zec_usd: 0.0,
            zec_brl: 0.0,
            zec_gbp: 0.0,
            zec_cad: 0.0,
            zec_jpy: 0.0,
            zec_mxn: 0.0,
            zec_ars: 0.0,
            zec_ngn: 0.0,
            zec_chf: 0.0,
            zec_inr: 0.0,
            updated_at: crate::timefmt::now(),
        },
    };

    match crate::billing::settle(
        pool.get_ref(),
        &merchant.id,
        &fee_address,
        rates.zec_eur,
        rates.zec_usd,
    )
    .await
    {
        Ok(Some((invoice_id, owed))) => {
            actix_web::HttpResponse::Created().json(serde_json::json!({
                "invoice_id": invoice_id,
                "outstanding_zec": crate::invoices::zatoshis_to_zec(owed),
                "message": "Settlement invoice created. Pay to restore full access.",
            }))
        }
        Ok(None) => actix_web::HttpResponse::Ok().json(serde_json::json!({
            "message": "No outstanding balance",
            "outstanding_zec": 0.0,
        })),
        Err(e) if e.is::<crate::billing::BillNeedsReview>() => {
            actix_web::HttpResponse::Conflict().json(serde_json::json!({ "error": e.to_string() }))
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to create settlement invoice");
            actix_web::HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Failed to create settlement invoice"
            }))
        }
    }
}

pub async fn delete_account(
    req: actix_web::HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<crate::config::Config>,
) -> actix_web::HttpResponse {
    let merchant = match auth::require_full_session(&req, pool.get_ref()).await {
        Ok(merchant) => merchant,
        Err(response) => return response,
    };

    if config.fee_enabled() {
        match crate::merchants::has_outstanding_balance(pool.get_ref(), &merchant.id).await {
            Ok(true) => {
                return actix_web::HttpResponse::Forbidden().json(serde_json::json!({
                    "error": "Cannot delete account with outstanding billing balance. Please settle your fees first."
                }));
            }
            Err(e) => {
                tracing::error!(error = %e, "Failed to check billing balance");
                return actix_web::HttpResponse::InternalServerError().json(serde_json::json!({
                    "error": "Internal error"
                }));
            }
            _ => {}
        }
    }

    match crate::merchants::delete_merchant(pool.get_ref(), &merchant.id).await {
        Ok(()) => actix_web::HttpResponse::Ok().json(serde_json::json!({
            "status": "deleted",
            "message": "Your account has been deleted. Minimal referral eligibility and earned commission records are retained."
        })),
        Err(e) if e.downcast_ref::<crate::referrals::guardrails::PendingAccountFees>().is_some() => {
            actix_web::HttpResponse::Conflict().json(serde_json::json!({"error":e.to_string()}))
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to delete merchant account");
            actix_web::HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Failed to delete account"
            }))
        }
    }
}
