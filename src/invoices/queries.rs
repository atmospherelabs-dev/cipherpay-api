use sqlx::SqlitePool;

use super::{Invoice, InvoiceStatus};

pub async fn get_invoice(pool: &SqlitePool, id: &str) -> anyhow::Result<Option<Invoice>> {
    get_invoice_in(pool, id).await
}

/// [`get_invoice`] inside a transaction, for reads that must agree with each other.
pub async fn get_invoice_in(
    db: impl sqlx::SqliteExecutor<'_>,
    id: &str,
) -> anyhow::Result<Option<Invoice>> {
    let row = sqlx::query_as::<_, Invoice>(
        "SELECT i.id, i.merchant_id, i.memo_code, i.product_id, i.product_name, i.size,
         i.price_eur, i.price_usd, i.currency, i.price_zec, i.zec_rate_at_creation,
         i.amount, i.price_id,
         COALESCE(NULLIF(i.payment_address, ''), m.payment_address) AS payment_address,
         i.zcash_uri,
         NULLIF(m.name, '') AS merchant_name,
         i.refund_address, i.status, i.detected_txid, i.detected_at,
         i.confirmed_at, i.refunded_at, i.refund_txid, i.expires_at, i.purge_after, i.created_at,
         i.orchard_receiver_hex, i.diversifier_index,
         i.exact_payment, i.price_zatoshis, i.received_zatoshis,
         i.subscription_id,
         i.payment_link_id, i.is_donation, i.campaign_counted,
         i.confirmed_rate, i.confirmed_fiat_amount,
         i.cancelled_at, i.external_reference, i.register_id, i.required_confirmations,
         (SELECT COALESCE(SUM(l.zatoshis), 0) FROM late_payments l WHERE l.invoice_id = i.id) AS late_zatoshis
         FROM invoices i
         LEFT JOIN merchants m ON m.id = i.merchant_id
         WHERE i.id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;

    Ok(row)
}

/// Look up an invoice by its memo code (e.g. CP-C6CDB775)
pub async fn get_invoice_by_memo(
    pool: &SqlitePool,
    memo_code: &str,
) -> anyhow::Result<Option<Invoice>> {
    let row = sqlx::query_as::<_, Invoice>(
        "SELECT i.id, i.merchant_id, i.memo_code, i.product_id, i.product_name, i.size,
         i.price_eur, i.price_usd, i.currency, i.price_zec, i.zec_rate_at_creation,
         i.amount, i.price_id,
         COALESCE(NULLIF(i.payment_address, ''), m.payment_address) AS payment_address,
         i.zcash_uri,
         NULLIF(m.name, '') AS merchant_name,
         i.refund_address, i.status, i.detected_txid, i.detected_at,
         i.confirmed_at, i.refunded_at, i.refund_txid, i.expires_at, i.purge_after, i.created_at,
         i.orchard_receiver_hex, i.diversifier_index,
         i.exact_payment, i.price_zatoshis, i.received_zatoshis,
         i.subscription_id,
         i.payment_link_id, i.is_donation, i.campaign_counted,
         i.confirmed_rate, i.confirmed_fiat_amount,
         i.cancelled_at, i.external_reference, i.register_id, i.required_confirmations,
         (SELECT COALESCE(SUM(l.zatoshis), 0) FROM late_payments l WHERE l.invoice_id = i.id) AS late_zatoshis
         FROM invoices i
         LEFT JOIN merchants m ON m.id = i.merchant_id
         WHERE i.memo_code = ?",
    )
    .bind(memo_code)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

pub async fn get_invoice_status(
    pool: &SqlitePool,
    id: &str,
) -> anyhow::Result<Option<InvoiceStatus>> {
    let row = sqlx::query_as::<_, InvoiceStatus>(
        "SELECT id, status, detected_txid, received_zatoshis, price_zatoshis FROM invoices WHERE id = ?"
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

/// Invoices the scanner still has to act on. An open invoice stays listed past `expires_at`
/// until `expire_old_invoices` closes it, so a payment made while the scanner was behind is
/// still found; `accepts_payment_sent_at` turns late payments away. A detected payment has already been sent,
/// so its confirmation is awaited past `expires_at`; the 7 day limit only stops polling
/// for transactions that were never mined.
pub async fn get_pending_invoices(pool: &SqlitePool) -> anyhow::Result<Vec<Invoice>> {
    let rows = sqlx::query_as::<_, Invoice>(
        "SELECT id, merchant_id, memo_code, product_id, product_name, size,
         price_eur, price_usd, currency, price_zec, zec_rate_at_creation,
         amount, price_id,
         payment_address, zcash_uri,
         NULL AS merchant_name,
         refund_address, status, detected_txid, detected_at,
         confirmed_at, NULL AS refunded_at, NULL AS refund_txid, expires_at, purge_after, created_at,
         orchard_receiver_hex, diversifier_index,
         exact_payment, price_zatoshis, received_zatoshis,
         subscription_id,
         payment_link_id, is_donation, campaign_counted,
         confirmed_rate, confirmed_fiat_amount, required_confirmations
         FROM invoices
         WHERE status IN ('pending', 'underpaid')
            OR (status = 'detected'
                AND COALESCE(detected_at, created_at) > strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-7 days'))"
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Invoices that closed unpaid with a deadline after `since`. A payment to one is still the
/// customer's money, so the block scanner looks for it and records it with [`super::record_late_payment`].
/// Cross-chain payments have their own recovery.
pub async fn get_recently_closed_invoices(
    pool: &SqlitePool,
    since: crate::timefmt::OffsetDateTime,
) -> anyhow::Result<Vec<Invoice>> {
    Ok(sqlx::query_as::<_, Invoice>(
        "SELECT id, merchant_id, memo_code, product_id, product_name, size,
         price_eur, price_usd, currency, price_zec, zec_rate_at_creation,
         amount, price_id,
         payment_address, zcash_uri,
         NULL AS merchant_name,
         refund_address, status, detected_txid, detected_at,
         confirmed_at, NULL AS refunded_at, NULL AS refund_txid, expires_at, purge_after, created_at,
         orchard_receiver_hex, diversifier_index,
         exact_payment, price_zatoshis, received_zatoshis,
         subscription_id,
         payment_link_id, is_donation, campaign_counted,
         confirmed_rate, confirmed_fiat_amount, cancelled_at
         FROM invoices
         WHERE status = 'expired'
           AND expires_at > ?
           AND price_zatoshis > 0
           AND NOT EXISTS (SELECT 1 FROM crosschain_attempts c WHERE c.invoice_id = invoices.id)",
    )
    .bind(crate::timefmt::TimestampExt::format_z(since))
    .fetch_all(pool)
    .await?)
}
