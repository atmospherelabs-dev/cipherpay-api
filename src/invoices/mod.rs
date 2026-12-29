use crate::timefmt::TimestampExt;
mod amounts;
pub mod matching;
pub mod payment_request;
pub mod pricing;
mod queries;
mod types;

use base64::Engine;
use crate::timefmt::Duration;
use sqlx::SqlitePool;
use uuid::Uuid;

use amounts::MIN_FEE_ZEC;

pub use amounts::{format_zec, zatoshis_to_zec, zec_to_zatoshis};
pub use queries::{get_invoice, get_invoice_in, get_invoice_by_memo, get_invoice_status, get_pending_invoices, get_recently_closed_invoices};
pub use types::{CancelOutcome, CreateInvoiceRequest, CreateInvoiceResponse, FeeConfig, Invoice, InvoiceOptions, InvoiceStatus};

fn generate_memo_code() -> String {
    let bytes: [u8; 4] = rand::random();
    format!("CP-{}", hex::encode(bytes).to_uppercase())
}

/// ZIP-321 request for the price and, when large enough, CipherPay's fee as a second output.
/// Amounts come from the zatoshis the scanner compares with, never from a float.
pub(crate) fn payment_uri(
    address: &str,
    price_zatoshis: i64,
    memo_code: &str,
    invoice_id: &str,
    fee_config: Option<&FeeConfig>,
) -> anyhow::Result<String> {
    let b64 = |memo: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(memo);
    let amount = format_zec(price_zatoshis);
    let memo = b64(memo_code);
    if let Some(fc) = fee_config {
        let fee = zatoshis_to_zec(price_zatoshis) * fc.fee_rate;
        if fee >= MIN_FEE_ZEC {
            return Ok(format!(
                "zcash:?address={address}&amount={amount}&memo={memo}&address.1={}&amount.1={}&memo.1={}",
                fc.fee_address,
                format_zec(zec_to_zatoshis(fee)?),
                b64(&format!("FEE-{invoice_id}")),
            ));
        }
    }
    Ok(format!("zcash:{address}?amount={amount}&memo={memo}"))
}

/// The invoice an earlier request with this key created. Fails if that request asked for
/// something else.
pub async fn find_idempotent(
    pool: &SqlitePool,
    merchant_id: &str,
    req: &CreateInvoiceRequest,
    options: &InvoiceOptions,
) -> anyhow::Result<Option<CreateInvoiceResponse>> {
    let Some(key) = &options.idempotency_key else { return Ok(None) };
    let found: Option<(String, String)> = sqlx::query_as(
        "SELECT id, idempotency_hash FROM invoices WHERE merchant_id = ? AND idempotency_key = ?",
    )
    .bind(merchant_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some((id, hash)) = found else { return Ok(None) };
    if hash != request_hash(req)? {
        return Err(IdempotencyConflict.into());
    }
    let inv = get_invoice(pool, &id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Invoice not found"))?;
    Ok(Some(CreateInvoiceResponse {
        checkout_token: crate::crosschain::security::token(pool, &id).await?,
        invoice_id: inv.id,
        memo_code: inv.memo_code,
        amount: inv.amount.unwrap_or(inv.price_eur),
        currency: inv.currency.unwrap_or_else(|| "EUR".into()),
        price_eur: inv.price_eur,
        price_usd: inv.price_usd.unwrap_or(0.0),
        price_zec: inv.price_zec,
        zec_rate: inv.zec_rate_at_creation,
        price_id: inv.price_id,
        payment_address: inv.payment_address,
        zcash_uri: inv.zcash_uri,
        seconds_left: crate::timefmt::seconds_until(&inv.expires_at),
        expires_at: inv.expires_at,
        status: inv.status,
        reference: inv.external_reference,
    }))
}

fn request_hash(req: &CreateInvoiceRequest) -> anyhow::Result<String> {
    use sha2::Digest;
    Ok(hex::encode(sha2::Sha256::digest(serde_json::to_vec(req)?)))
}

/// The key was already used for a different request.
#[derive(Debug)]
pub struct IdempotencyConflict;
impl std::fmt::Display for IdempotencyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Idempotency-Key was already used for a different request")
    }
}
impl std::error::Error for IdempotencyConflict {}

#[derive(Debug)]
pub struct AmountTooSmall;
impl std::fmt::Display for AmountTooSmall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("amount is too small to be paid in ZEC")
    }
}
impl std::error::Error for AmountTooSmall {}

pub async fn create_invoice(
    pool: &SqlitePool,
    merchant_id: &str,
    merchant_ufvk: &str,
    req: &CreateInvoiceRequest,
    rates: &crate::invoices::pricing::ZecRates,
    expiry_minutes: i64,
    fee_config: Option<&FeeConfig>,
    options: &InvoiceOptions,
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
    let price_zec = zatoshis_to_zec(price_zatoshis);
    // One zatoshi is met by a payment of nothing once the tolerance is taken off.
    if options.register_id.is_some() && price_zatoshis < 2 {
        return Err(AmountTooSmall.into());
    }
    let idempotency_hash = options.idempotency_key.as_ref().map(|_| request_hash(req)).transpose()?;
    let zcash_uri = payment_uri(payment_address, price_zatoshis, &memo_code, &id, fee_config)?;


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
                diversifier_index, orchard_receiver_hex, price_zatoshis,
             external_reference, register_id, required_confirmations, idempotency_key, idempotency_hash
             )
             SELECT
                ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?,
                ?, ?,
                ?, ?,
                ?, 'pending', ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?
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
        .bind(&zcash_uri)
        .bind(&req.refund_address)
        .bind(&expires_at)
        .bind(&created_at)
        .bind(div_index as i64)
        .bind(&derived.orchard_receiver_hex)
        .bind(price_zatoshis)
        .bind(&req.reference)
        .bind(&options.register_id)
        .bind(options.required_confirmations)
        .bind(&options.idempotency_key)
        .bind(&idempotency_hash)
        .bind(price_id)
        .bind(price_id)
        .execute(pool)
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
             diversifier_index, orchard_receiver_hex, price_zatoshis,
             external_reference, register_id, required_confirmations, idempotency_key, idempotency_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        .bind(&zcash_uri)
        .bind(&req.refund_address)
        .bind(&expires_at)
        .bind(&created_at)
        .bind(div_index as i64)
        .bind(&derived.orchard_receiver_hex)
        .bind(price_zatoshis)
        .bind(&req.reference)
        .bind(&options.register_id)
        .bind(options.required_confirmations)
        .bind(&options.idempotency_key)
        .bind(&idempotency_hash)
        .execute(pool)
        .await?;
    }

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
        seconds_left: crate::timefmt::seconds_until(&expires_at),
        expires_at,
        status: "pending".into(),
        reference: req.reference.clone(),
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

/// Cancel an unpaid invoice for good. A payment recorded at the same moment wins: SQLite
/// runs one write at a time, and [`record_payment`] refuses closed invoices. An invoice
/// with a cross-chain attempt is refused too, since that payment can still arrive.
pub async fn cancel(pool: &SqlitePool, invoice_id: &str) -> anyhow::Result<CancelOutcome> {
    let result = sqlx::query(
        "UPDATE invoices SET status = 'expired', cancelled_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
         WHERE id = ? AND status = 'pending' AND received_zatoshis = 0 AND detected_txid IS NULL
           AND NOT EXISTS (SELECT 1 FROM invoice_payments p WHERE p.invoice_id = invoices.id)
           AND NOT EXISTS (SELECT 1 FROM crosschain_attempts c WHERE c.invoice_id = invoices.id)",
    )
    .bind(invoice_id)
    .execute(pool)
    .await?;
    if result.rows_affected() > 0 {
        tracing::info!(invoice_id, "Invoice cancelled");
        return Ok(CancelOutcome::Cancelled);
    }
    let cancelled: Option<bool> =
        sqlx::query_scalar("SELECT status = 'expired' AND cancelled_at IS NOT NULL FROM invoices WHERE id = ?")
            .bind(invoice_id)
            .fetch_optional(pool)
            .await?;
    Ok(if cancelled == Some(true) { CancelOutcome::Cancelled } else { CancelOutcome::NotOpen })
}

/// Record a mined payment that reached an invoice after it closed, or after its deadline.
/// It never reopens the invoice: the merchant is told, and returns the money or not.
/// Returns true the first time a transaction is recorded.
pub async fn record_late_payment(
    pool: &SqlitePool,
    invoice_id: &str,
    txid: &str,
    zatoshis: i64,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let added = sqlx::query(
        "INSERT OR IGNORE INTO late_payments (invoice_id, txid, zatoshis)
         SELECT ?1, ?2, ?3
         WHERE NOT EXISTS (SELECT 1 FROM invoice_payments WHERE invoice_id = ?1 AND txid = ?2)
           AND NOT EXISTS (SELECT 1 FROM crosschain_attempts WHERE invoice_id = ?1)",
    )
    .bind(invoice_id)
    .bind(txid)
    .bind(zatoshis)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if added {
        sqlx::query(
            "INSERT INTO webhook_deliveries (id, invoice_id, merchant_id, url, payload, status, attempts, next_retry_at, event_type)
             SELECT lower(hex(randomblob(16))), i.id, m.id, m.webhook_url,
                 json_object('event','late_payment','invoice_id',i.id,'txid',?2,
                     'timestamp',strftime('%Y-%m-%dT%H:%M:%SZ','now'),
                     'invoice_status',i.status,
                     'price_zec',i.price_zatoshis / 100000000.0,
                     'late_zec',?3 / 100000000.0),
                 'pending', 0, strftime('%Y-%m-%dT%H:%M:%SZ','now'), 'late_payment'
             FROM invoices i JOIN merchants m ON m.id = i.merchant_id
             WHERE i.id = ?1 AND m.webhook_url IS NOT NULL AND m.webhook_url != ''",
        )
        .bind(invoice_id)
        .bind(txid)
        .bind(zatoshis)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if added {
        tracing::warn!(invoice_id, "Payment arrived after the invoice closed");
        crate::webhooks::wake();
    }
    Ok(added)
}

/// Whether this transaction counts towards the invoice.
pub async fn is_credited(pool: &SqlitePool, invoice_id: &str, txid: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invoice_payments WHERE invoice_id = ? AND txid = ?)",
    )
    .bind(invoice_id)
    .bind(txid)
    .fetch_one(pool)
    .await?)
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
/// A closed invoice takes no payment, nor does a transaction already reported as late:
/// check [`is_credited`] after calling this.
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
        "INSERT OR IGNORE INTO invoice_payments (invoice_id, txid, zatoshis)
         SELECT id, ?1, ?2 FROM invoices WHERE id = ?3 AND status != 'expired'
           AND NOT EXISTS (SELECT 1 FROM late_payments WHERE invoice_id = ?3 AND txid = ?1)",
    )
    .bind(txid)
    .bind(zatoshis)
    .bind(invoice_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        tracing::debug!(invoice_id, txid, "Payment already recorded or invoice closed, skipping");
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

    let _ = fee_config; // fee will be applied at finalization when ZEC amount is known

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
    .execute(pool)
    .await?;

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

    if invoice.cancelled_at.is_some() {
        anyhow::bail!("Invoice was cancelled and cannot be reopened");
    }

    // The till has moved on to another way to pay.
    if invoice.register_id.is_some() {
        anyhow::bail!("Register invoices cannot be reopened");
    }

    if invoice.exact_payment {
        anyhow::bail!("Cross-chain payment already started. Create a new invoice instead of changing its amount.");
    }

    // In-flight payment guard: prevent re-finalization if payment already detected
    if invoice.received_zatoshis > 0 || invoice.late_zatoshis > 0 || invoice.detected_txid.is_some() {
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
    let price_zec = zatoshis_to_zec(price_zatoshis);

    let expires_at = (crate::timefmt::now() + Duration::minutes(15))
        .format_z();

    let zcash_uri = payment_uri(
        &invoice.payment_address,
        price_zatoshis,
        &invoice.memo_code,
        &invoice.id,
        fee_config,
    )?;

    let result = sqlx::query(
        "UPDATE invoices SET status = 'pending',
         price_zec = ?, price_eur = ?, price_usd = ?,
         zec_rate_at_creation = ?, price_zatoshis = ?,
         zcash_uri = ?, expires_at = ?
         WHERE id = ? AND status IN ('draft', 'expired') AND exact_payment=0 AND received_zatoshis=0 AND detected_txid IS NULL
         AND cancelled_at IS NULL AND NOT EXISTS (SELECT 1 FROM late_payments l WHERE l.invoice_id = invoices.id)",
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
