use crate::timefmt::TimestampExt;
mod amounts;
pub mod matching;
pub mod payment_request;
pub mod pricing;
mod queries;
mod types;

use crate::timefmt::Duration;
use sqlx::SqlitePool;
use uuid::Uuid;

mod direct_fee;
pub(crate) use direct_fee::direct_fee_zats;

pub use amounts::{zatoshis_to_zec, zec_to_zatoshis};
pub use queries::{get_invoice, get_invoice_by_memo, get_invoice_status, get_pending_invoices};
pub use types::{CreateInvoiceRequest, CreateInvoiceResponse, FeeConfig, Invoice, InvoiceStatus};

fn generate_memo_code() -> String {
    let bytes: [u8; 4] = rand::random();
    format!("CP-{}", hex::encode(bytes).to_uppercase())
}

pub async fn create_invoice(
    pool: &SqlitePool,
    merchant_id: &str,
    merchant_ufvk: &str,
    req: &CreateInvoiceRequest,
    rates: &crate::invoices::pricing::ZecRates,
    expiry_minutes: i64,
    fee_config: Option<&FeeConfig>,
) -> anyhow::Result<CreateInvoiceResponse> {
    let id = Uuid::new_v4().to_string();
    let memo_code = generate_memo_code();
    let currency = req.currency.as_deref().unwrap_or("EUR");
    let amount = req.amount;

    let zec_rate = rates
        .rate_for_currency(currency)
        .ok_or_else(|| anyhow::anyhow!("Unsupported currency: {}", currency))?;

    if zec_rate <= 0.0 {
        anyhow::bail!("No exchange rate available for {}", currency);
    }

    let price_zec = amount / zec_rate;
    let price_eur = if currency == "EUR" {
        amount
    } else {
        price_zec * rates.zec_eur
    };
    let price_usd = if currency == "USD" {
        amount
    } else {
        price_zec * rates.zec_usd
    };

    let expires_at = (crate::timefmt::now() + Duration::minutes(expiry_minutes))
        .format_z();
    let created_at = crate::timefmt::now().format_z();

    let div_index = crate::merchants::next_diversifier_index(pool, merchant_id).await?;
    let derived = crate::addresses::derive_invoice_address(merchant_ufvk, div_index)?;
    let payment_address = &derived.ua_string;

    let price_zatoshis = zec_to_zatoshis(price_zec)?;
    // The trigger snapshots fees at insert. Keep the invoice private to this
    // transaction until its URI has been built from that same policy.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    if let Some(price_id) = req.price_id.as_deref() {
        // Atomic capacity guard: prevent sold-out race windows for capped tiers.
        // This is a single guarded insert: if no row is inserted, the tier is sold out.
        let result = sqlx::query(
            "INSERT INTO invoices (
                id, merchant_id, memo_code, product_id, product_name, size,
                price_eur, price_usd, currency, price_zec, zec_rate_at_creation,
                amount, price_id,
                payment_address, zcash_uri,
                refund_address, status, expires_at, created_at,
                diversifier_index, orchard_receiver_hex, price_zatoshis
             )
             SELECT
                ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?,
                ?, ?,
                ?, ?,
                ?, 'pending', ?, ?, ?, ?, ?
             WHERE (
                SELECT COUNT(*) FROM invoices i
                WHERE i.price_id = ?
                  AND i.status NOT IN ('expired', 'draft')
             ) < (
                SELECT COALESCE(p.max_quantity, 9223372036854775807)
                FROM prices p
                WHERE p.id = ?
             )",
        )
        .bind(&id)
        .bind(merchant_id)
        .bind(&memo_code)
        .bind(&req.product_id)
        .bind(&req.product_name)
        .bind(&req.size)
        .bind(price_eur)
        .bind(price_usd)
        .bind(currency)
        .bind(price_zec)
        .bind(zec_rate)
        .bind(amount)
        .bind(price_id)
        .bind(payment_address)
        .bind("")
        .bind(&req.refund_address)
        .bind(&expires_at)
        .bind(&created_at)
        .bind(div_index as i64)
        .bind(&derived.orchard_receiver_hex)
        .bind(price_zatoshis)
        .bind(price_id)
        .bind(price_id)
        .execute(&mut *tx)
        .await?;

        if result.rows_affected() == 0 {
            anyhow::bail!("Sold out");
        }
    } else {
        sqlx::query(
            "INSERT INTO invoices (id, merchant_id, memo_code, product_id, product_name, size,
             price_eur, price_usd, currency, price_zec, zec_rate_at_creation,
             amount, price_id,
             payment_address, zcash_uri,
             refund_address, status, expires_at, created_at,
             diversifier_index, orchard_receiver_hex, price_zatoshis)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(merchant_id)
        .bind(&memo_code)
        .bind(&req.product_id)
        .bind(&req.product_name)
        .bind(&req.size)
        .bind(price_eur)
        .bind(price_usd)
        .bind(currency)
        .bind(price_zec)
        .bind(zec_rate)
        .bind(amount)
        .bind(&req.price_id)
        .bind(payment_address)
        .bind("")
        .bind(&req.refund_address)
        .bind(&expires_at)
        .bind(&created_at)
        .bind(div_index as i64)
        .bind(&derived.orchard_receiver_hex)
        .bind(price_zatoshis)
        .execute(&mut *tx)
        .await?;
    }

    let bps = direct_fee::snapshot(&mut tx, &id, fee_config).await?;
    let zcash_uri = direct_fee::payment_uri(
        payment_address, &memo_code, &id, price_zatoshis, fee_config, bps,
    );
    sqlx::query("UPDATE invoices SET zcash_uri=? WHERE id=?")
        .bind(&zcash_uri)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    tracing::info!(
        invoice_id = %id,
        currency = %currency,
        diversifier_index = div_index,
        "Invoice created with unique address"
    );
    tracing::debug!(
        invoice_id = %id,
        memo = %memo_code,
        amount = %amount,
        "Invoice details"
    );

    Ok(CreateInvoiceResponse {
        checkout_token: crate::crosschain::security::token(pool, &id).await?,
        invoice_id: id,
        memo_code,
        amount,
        currency: currency.to_string(),
        price_eur,
        price_usd,
        price_zec,
        zec_rate: zec_rate,
        price_id: req.price_id.clone(),
        payment_address: payment_address.to_string(),
        zcash_uri,
        expires_at,
    })
}

/// Returns true if the status actually changed (used to gate webhook dispatch).
pub async fn mark_detected(
    pool: &SqlitePool,
    invoice_id: &str,
    txid: &str,
    received_zatoshis: i64,
) -> anyhow::Result<bool> {
    let now = crate::timefmt::now().format_z();
    let new_expires = (crate::timefmt::now() + Duration::minutes(30))
        .format_z();
    let result = sqlx::query(
        "UPDATE invoices SET status = 'detected', detected_txid = ?, detected_at = ?, received_zatoshis = ?, expires_at = ?
         WHERE id = ? AND status IN ('pending', 'underpaid')
         AND (exact_payment=0 OR ? >= price_zatoshis)"
    )
    .bind(txid)
    .bind(&now)
    .bind(received_zatoshis)
    .bind(&new_expires)
    .bind(invoice_id)
    .bind(received_zatoshis)
    .execute(pool)
    .await?;

    let changed = result.rows_affected() > 0;
    if changed {
        tracing::info!(invoice_id, txid, received_zatoshis, "Payment detected");
    }
    Ok(changed)
}

/// Returns true if the status actually changed (used to gate webhook dispatch).
/// Snapshots the ZEC/fiat rate at confirmation time for accounting.
pub async fn mark_confirmed(
    pool: &SqlitePool,
    invoice_id: &str,
    confirmed_rate: Option<f64>,
    confirmed_fiat_amount: Option<f64>,
) -> anyhow::Result<bool> {
    let now = crate::timefmt::now().format_z();
    let result = sqlx::query(
        "UPDATE invoices SET status = 'confirmed', confirmed_at = ?,
         confirmed_rate = ?, confirmed_fiat_amount = ?
         WHERE id = ? AND status = 'detected' AND (exact_payment=0 OR received_zatoshis >= price_zatoshis)",
    )
    .bind(&now)
    .bind(confirmed_rate)
    .bind(confirmed_fiat_amount)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    let changed = result.rows_affected() > 0;
    if changed {
        tracing::info!(invoice_id, "Payment confirmed");
    }
    Ok(changed)
}

pub async fn mark_refunded(
    pool: &SqlitePool,
    invoice_id: &str,
    refund_txid: Option<&str>,
) -> anyhow::Result<()> {
    let now = crate::timefmt::now().format_z();
    sqlx::query(
        "UPDATE invoices SET status = 'refunded', refunded_at = ?, refund_txid = ?
         WHERE id = ? AND status = 'confirmed'",
    )
    .bind(&now)
    .bind(refund_txid)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    tracing::info!(invoice_id, "Invoice marked as refunded");
    Ok(())
}

pub async fn mark_expired(pool: &SqlitePool, invoice_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE invoices SET status = 'expired'
         WHERE id = ? AND status = 'pending'",
    )
    .bind(invoice_id)
    .execute(pool)
    .await?;

    tracing::info!(invoice_id, "Invoice cancelled/expired");
    Ok(())
}

/// Expire unpaid invoices whose deadline is before `through`, the time up to which the
/// scanner has looked for payments.
pub async fn expire_old_invoices(
    pool: &SqlitePool,
    through: crate::timefmt::OffsetDateTime,
) -> anyhow::Result<u64> {
    let result = sqlx::query(
        "UPDATE invoices SET status = 'expired'
         WHERE status IN ('pending', 'underpaid') AND expires_at < ?",
    )
    .bind(through.format_z())
    .execute(pool)
    .await?;

    let count = result.rows_affected();
    if count > 0 {
        tracing::info!(count, "Expired old invoices");
    }
    Ok(count)
}

/// Whether a payment that may have been sent as early as `sent_at` reached an open invoice
/// before its deadline. Reads the current deadline: an earlier part payment extends it.
pub async fn accepts_payment_sent_at(
    pool: &SqlitePool,
    invoice_id: &str,
    sent_at: crate::timefmt::OffsetDateTime,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT status NOT IN ('pending', 'underpaid') OR expires_at >= ? FROM invoices WHERE id = ?",
    )
    .bind(sent_at.format_z())
    .bind(invoice_id)
    .fetch_one(pool)
    .await?)
}

pub async fn mark_underpaid(
    pool: &SqlitePool,
    invoice_id: &str,
    received_zatoshis: i64,
    txid: &str,
) -> anyhow::Result<()> {
    let now = crate::timefmt::now().format_z();
    let new_expires = (crate::timefmt::now() + Duration::minutes(10))
        .format_z();
    sqlx::query(
        "UPDATE invoices SET status = 'underpaid', received_zatoshis = ?, detected_txid = ?,
         detected_at = ?, expires_at = ?
         WHERE id = ? AND status = 'pending'",
    )
    .bind(received_zatoshis)
    .bind(txid)
    .bind(&now)
    .bind(&new_expires)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    tracing::info!(invoice_id, received_zatoshis, "Invoice marked as underpaid");
    Ok(())
}

/// Record a payment against an invoice, idempotent on (invoice_id, txid).
/// If this txid was already recorded for this invoice, the INSERT is ignored
/// and the existing total is returned unchanged — preventing double-counting
/// after scanner restarts or seen_txids eviction.
/// `sent_at` is the earliest the transaction may have been sent.
/// Returns the new total received_zatoshis.
pub async fn record_payment(
    pool: &SqlitePool,
    invoice_id: &str,
    txid: &str,
    zatoshis: i64,
    sent_at: crate::timefmt::OffsetDateTime,
) -> anyhow::Result<i64> {
    if !crate::crosschain::security::accepts_payment(pool, invoice_id, txid, sent_at).await? {
        return Ok(sqlx::query_scalar("SELECT received_zatoshis FROM invoices WHERE id=?").bind(invoice_id).fetch_one(pool).await?);
    }
    let result = sqlx::query(
        "INSERT OR IGNORE INTO invoice_payments (invoice_id, txid, zatoshis) VALUES (?, ?, ?)",
    )
    .bind(invoice_id)
    .bind(txid)
    .bind(zatoshis)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        tracing::debug!(invoice_id, txid, "Payment txid already recorded, skipping");
    } else {
        tracing::info!(invoice_id, txid, zatoshis, "Payment recorded");
    }

    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(zatoshis), 0) FROM invoice_payments WHERE invoice_id = ?",
    )
    .bind(invoice_id)
    .fetch_one(pool)
    .await?;

    // Only a new payment buys more time. The same transaction is seen repeatedly
    // (WebSocket, mempool polling, block scan).
    let new_expires = (result.rows_affected() > 0)
        .then(|| (crate::timefmt::now() + Duration::minutes(10)).format_z());
    sqlx::query(
        "UPDATE invoices SET received_zatoshis = ?, expires_at = COALESCE(?, expires_at)
         WHERE id = ? AND status IN ('pending', 'underpaid')",
    )
    .bind(total)
    .bind(new_expires)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    Ok(total)
}

pub async fn update_refund_address(
    pool: &SqlitePool,
    invoice_id: &str,
    address: &str,
) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE invoices SET refund_address = ?
         WHERE id = ? AND status IN ('pending', 'underpaid', 'expired')
         AND (refund_address IS NULL OR refund_address = '')",
    )
    .bind(address)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// Create a draft invoice for a subscription renewal. No ZEC conversion yet;
/// the customer will finalize it (lock ZEC rate) when they open the payment page.
pub async fn create_draft_invoice(
    pool: &SqlitePool,
    merchant_id: &str,
    merchant_ufvk: &str,
    subscription_id: &str,
    product_name: Option<&str>,
    amount: f64,
    currency: &str,
    price_id: Option<&str>,
    expires_at: &str,
    fee_config: Option<&FeeConfig>,
) -> anyhow::Result<Invoice> {
    let id = Uuid::new_v4().to_string();
    let memo_code = generate_memo_code();
    let created_at = crate::timefmt::now().format_z();

    let div_index = crate::merchants::next_diversifier_index(pool, merchant_id).await?;
    let derived = crate::addresses::derive_invoice_address(merchant_ufvk, div_index)?;
    let payment_address = &derived.ua_string;

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    sqlx::query(
        "INSERT INTO invoices (id, merchant_id, memo_code, product_name,
         price_eur, price_usd, currency, price_zec, zec_rate_at_creation,
         amount, price_id, subscription_id,
         payment_address, zcash_uri,
         refund_address, status, expires_at, created_at,
         diversifier_index, orchard_receiver_hex, price_zatoshis)
         VALUES (?, ?, ?, ?, 0.0, 0.0, ?, 0.0, 0.0, ?, ?, ?, ?, '', NULL, 'draft', ?, ?, ?, ?, 0)",
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(&memo_code)
    .bind(product_name)
    .bind(currency)
    .bind(amount)
    .bind(price_id)
    .bind(subscription_id)
    .bind(payment_address)
    .bind(expires_at)
    .bind(&created_at)
    .bind(div_index as i64)
    .bind(&derived.orchard_receiver_hex)
    .execute(&mut *tx)
    .await?;
    direct_fee::snapshot(&mut tx, &id, fee_config).await?;
    tx.commit().await?;

    tracing::info!(
        invoice_id = %id,
        subscription_id,
        currency,
        amount,
        "Draft invoice created for subscription"
    );

    get_invoice(pool, &id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Draft invoice not found after insert"))
}

/// Finalize a draft (or re-finalize an expired) invoice: lock ZEC rate, start 15-min timer.
pub async fn finalize_invoice(
    pool: &SqlitePool,
    invoice_id: &str,
    rates: &crate::invoices::pricing::ZecRates,
    fee_config: Option<&FeeConfig>,
) -> anyhow::Result<Invoice> {
    let invoice = get_invoice(pool, invoice_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Invoice not found"))?;

    if invoice.status != "draft" && invoice.status != "expired" {
        anyhow::bail!(
            "Invoice must be in draft or expired status to finalize (current: {})",
            invoice.status
        );
    }

    if invoice.exact_payment {
        anyhow::bail!("Cross-chain payment already started. Create a new invoice instead of changing its amount.");
    }

    // In-flight payment guard: prevent re-finalization if payment already detected
    if invoice.received_zatoshis > 0 || invoice.detected_txid.is_some() {
        anyhow::bail!("Payment already detected for this invoice, awaiting confirmation");
    }

    // Period guard for subscription invoices
    if let Some(ref sub_id) = invoice.subscription_id {
        let sub = crate::subscriptions::get_subscription(pool, sub_id).await?;
        if let Some(s) = sub {
            let now = crate::timefmt::now().format_z();
            if now >= s.current_period_end {
                anyhow::bail!("Subscription billing period has ended");
            }
            if s.status != "active" || s.pause_at_period_end != 0 || s.cancel_at_period_end != 0
                || s.current_invoice_id.as_deref() != Some(invoice_id) {
                anyhow::bail!("Subscription is not eligible for renewal");
            }
        } else {
            anyhow::bail!("Subscription not found");
        }
    }

    let currency = invoice.currency.as_deref().unwrap_or("EUR");
    let amount = invoice.amount.unwrap_or(invoice.price_eur);

    let zec_rate = rates
        .rate_for_currency(currency)
        .ok_or_else(|| anyhow::anyhow!("Unsupported currency: {}", currency))?;

    if zec_rate <= 0.0 {
        anyhow::bail!("No exchange rate available for {}", currency);
    }

    let price_zec = amount / zec_rate;
    let price_eur = if currency == "EUR" {
        amount
    } else {
        price_zec * rates.zec_eur
    };
    let price_usd = if currency == "USD" {
        amount
    } else {
        price_zec * rates.zec_usd
    };
    let price_zatoshis = zec_to_zatoshis(price_zec)?;

    let expires_at = (crate::timefmt::now() + Duration::minutes(15))
        .format_z();

    let bps = if fee_config.is_some() {
        crate::referrals::service_bps(pool, invoice_id).await?
    } else {
        0
    };
    let zcash_uri = direct_fee::payment_uri(
        &invoice.payment_address, &invoice.memo_code, invoice_id, price_zatoshis, fee_config, bps,
    );

    let result = sqlx::query(
        "UPDATE invoices SET status = 'pending',
         price_zec = ?, price_eur = ?, price_usd = ?,
         zec_rate_at_creation = ?, price_zatoshis = ?,
         zcash_uri = ?, expires_at = ?
         WHERE id = ? AND status IN ('draft', 'expired') AND exact_payment=0 AND received_zatoshis=0 AND detected_txid IS NULL",
    )
    .bind(price_zec)
    .bind(price_eur)
    .bind(price_usd)
    .bind(zec_rate)
    .bind(price_zatoshis)
    .bind(&zcash_uri)
    .bind(&expires_at)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        anyhow::bail!("Invoice status changed concurrently, finalization aborted");
    }

    tracing::info!(
        invoice_id,
        price_zec,
        zec_rate,
        "Invoice finalized (ZEC rate locked)"
    );

    get_invoice(pool, invoice_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Invoice not found after finalization"))
}
