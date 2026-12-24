use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::config::Config;
use crate::invoices;
use crate::invoices::matching;

#[derive(Clone, Copy)]
pub(super) enum MempoolSource {
    Polling,
    WebSocket,
}

type InvoiceTotals = HashMap<String, (invoices::Invoice, i64)>;
pub(super) type CampaignTotals = HashMap<String, (crate::payment_links::CampaignAddress, i64)>;

pub(super) fn collect_mempool_invoice_totals(
    txid: &str,
    raw_hex: &str,
    cached_keys: &[(String, super::decrypt::CachedKeys)],
    invoice_index: &matching::InvoiceIndex<'_>,
    source: MempoolSource,
) -> anyhow::Result<InvoiceTotals> {
    super::decrypt::validate_raw_transaction(raw_hex)?;
    let mut invoice_totals = HashMap::new();

    for (merchant_id, keys) in cached_keys {
        match super::decrypt::try_decrypt_with_keys(raw_hex, keys) {
            Ok(outputs) => {
                for output in &outputs {
                    let recipient_hex = hex::encode(output.recipient_raw);
                    match source {
                        MempoolSource::Polling => tracing::debug!(txid, "Decrypted mempool output"),
                        MempoolSource::WebSocket => {
                            tracing::debug!(txid = %txid, "[WS] Decrypted mempool output");
                        }
                    }
                    if let Some(invoice) =
                        invoice_index.find(merchant_id, &recipient_hex, &output.memo)
                    {
                        let entry = invoice_totals
                            .entry(invoice.id.clone())
                            .or_insert((invoice.clone(), 0));
                        entry.1 += output.amount_zatoshis as i64;
                    }
                }
            }
            Err(_) => {}
        }
    }

    Ok(invoice_totals)
}

/// Tiny payments are ignored so they cannot keep an invoice alive, unless they complete
/// it: the remainder checkout asks for can be smaller than the dust floor.
pub(super) async fn is_dust(
    pool: &SqlitePool,
    invoice: &invoices::Invoice,
    txid: &str,
    tx_total: i64,
) -> anyhow::Result<bool> {
    let dust_min = std::cmp::max(
        (invoice.price_zatoshis as f64 * super::decrypt::DUST_THRESHOLD_FRACTION) as i64,
        super::decrypt::DUST_THRESHOLD_MIN_ZATOSHIS,
    );
    if tx_total >= dust_min || tx_total >= invoice.price_zatoshis {
        return Ok(false);
    }
    let received: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(zatoshis), 0) FROM invoice_payments WHERE invoice_id = ? AND txid != ?",
    )
    .bind(&invoice.id)
    .bind(txid)
    .fetch_one(pool)
    .await?;
    Ok(received + tx_total < invoice.minimum_payment_zatoshis())
}

/// `sent_at` is the earliest the transaction may have been sent; `None` skips the deadline
/// check for deliveries that were already verified.
/// Returns list of invoice IDs that were newly marked as detected (for fee scanning).
pub(super) async fn apply_mempool_invoice_totals(
    pool: &SqlitePool,
    http: &reqwest::Client,
    config: &Config,
    txid: &str,
    sent_at: Option<crate::timefmt::OffsetDateTime>,
    invoice_totals: &InvoiceTotals,
) -> anyhow::Result<Vec<String>> {
    let mut newly_detected = Vec::new();
    let price_time = sent_at.unwrap_or_else(crate::timefmt::now);

    for (invoice_id, (invoice, tx_total)) in invoice_totals {
        if !crate::crosschain::security::accepts_payment(pool, invoice_id, txid, price_time).await? { continue; }
        if is_dust(pool, invoice, txid, *tx_total).await? {
            tracing::debug!(invoice_id, tx_total, "Ignoring dust payment");
            continue;
        }
        if let Some(sent_at) = sent_at {
            if !invoices::accepts_payment_sent_at(pool, invoice_id, sent_at).await? {
                tracing::debug!(invoice_id, "Ignoring payment sent after expiry");
                continue;
            }
        }

        let new_received = invoices::record_payment(pool, invoice_id, txid, *tx_total, price_time).await?;

        let min = invoice.minimum_payment_zatoshis();

        if new_received >= min {
            let changed = invoices::mark_detected(pool, invoice_id, txid, new_received).await?;
            if changed {
                super::metrics::global().record_payment_detected();
                newly_detected.push(invoice_id.clone());
                let overpaid = new_received > invoice.price_zatoshis + 1000;
                super::spawn_payment_webhook(
                    pool,
                    http,
                    invoice_id,
                    "detected",
                    txid,
                    invoice.price_zatoshis,
                    new_received,
                    overpaid,
                    &config.encryption_key,
                );
            }
        } else if invoice.status == "pending" {
            invoices::mark_underpaid(pool, invoice_id, new_received, txid).await?;
            super::spawn_payment_webhook(
                pool,
                http,
                invoice_id,
                "underpaid",
                txid,
                invoice.price_zatoshis,
                new_received,
                false,
                &config.encryption_key,
            );
        }
    }

    Ok(newly_detected)
}

/// Attribute direct (off-invoice) donations found in a mined block to their campaign.
/// Mempool sightings are not counted: they may never be mined. An error leaves the block
/// checkpoint in place, so the donation is retried rather than lost.
pub(super) async fn apply_campaign_totals(
    pool: &SqlitePool,
    txid: &str,
    campaign_totals: &CampaignTotals,
    price_service: &crate::invoices::pricing::PriceService,
) -> anyhow::Result<()> {
    for (link_id, (campaign, zat_total)) in campaign_totals {
        if *zat_total <= 0 {
            continue;
        }
        let r = price_service.get_rates().await?;
        let rate = match campaign.currency.as_str() {
            "USD" => r.zec_usd,
            "GBP" => r.zec_gbp,
            "CAD" => r.zec_cad,
            "BRL" => r.zec_brl,
            _ => r.zec_eur,
        };
        let cents = (*zat_total as f64 / 100_000_000.0 * rate * 100.0) as i64;
        if crate::payment_links::record_campaign_donation(
            pool,
            link_id,
            txid,
            *zat_total,
            cents,
            &campaign.currency,
        )
        .await?
        {
            tracing::info!(link_id, "Direct donation attributed to campaign");
        }
    }
    Ok(())
}
