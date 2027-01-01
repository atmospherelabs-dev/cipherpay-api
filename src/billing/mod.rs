use crate::timefmt::TimestampExt;
mod fee_ledger;
mod status;
mod types;

use crate::timefmt::Duration;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::config::Config;

pub use fee_ledger::{create_fee_entry, credit_unapplied_receipts, get_effective_fee_rate, record_direct_receipt};
pub use status::get_merchant_billing_status;
pub use types::{BillingCycle, BillingSummary, MIN_SETTLEMENT_ZATOSHIS};

/// Build a FeeConfig using the merchant's effective rate (per-merchant override or global default).
pub async fn fee_config_for_merchant(
    pool: &SqlitePool,
    merchant_id: &str,
    config: &Config,
) -> Option<crate::invoices::FeeConfig> {
    if !config.fee_enabled() {
        return None;
    }
    let fee_address = config.fee_address.as_ref()?;
    let rate = get_effective_fee_rate(pool, merchant_id, config)
        .await
        .unwrap_or(config.fee_rate);
    Some(crate::invoices::FeeConfig {
        fee_address: fee_address.clone(),
        fee_rate: rate,
    })
}

pub async fn get_billing_summary(
    pool: &SqlitePool,
    merchant_id: &str,
    config: &Config,
) -> anyhow::Result<BillingSummary> {
    let (trust_tier, billing_status): (String, String) = sqlx::query_as(
        "SELECT COALESCE(trust_tier, 'new'), COALESCE(billing_status, 'active')
         FROM merchants WHERE id = ?",
    )
    .bind(merchant_id)
    .fetch_one(pool)
    .await?;

    let current_cycle = cycle_to_pay(pool, merchant_id).await?;

    let (total_fees, auto_collected, outstanding) = match &current_cycle {
        Some(c) => (c.total_fees_zec, c.auto_collected_zec, c.outstanding_zec),
        None => (0.0, 0.0, 0.0),
    };
    let (total_fees_zatoshis, auto_collected_zatoshis, outstanding_zatoshis) = match &current_cycle
    {
        Some(c) => (
            c.total_fees_zatoshis,
            c.auto_collected_zatoshis,
            c.outstanding_zatoshis,
        ),
        None => (0, 0, 0),
    };

    let settlement_invoice_status: Option<String> = match &current_cycle {
        Some(c) if c.settlement_invoice_id.is_some() => {
            sqlx::query_scalar("SELECT status FROM invoices WHERE id = ?")
                .bind(c.settlement_invoice_id.as_ref().unwrap())
                .fetch_optional(pool)
                .await?
        }
        _ => None,
    };

    let effective_fee_rate = get_effective_fee_rate(pool, merchant_id, config).await?;

    Ok(BillingSummary {
        fee_rate: effective_fee_rate,
        trust_tier,
        billing_status,
        current_cycle,
        total_fees_zec: total_fees,
        auto_collected_zec: auto_collected,
        outstanding_zec: outstanding,
        total_fees_zatoshis,
        auto_collected_zatoshis,
        outstanding_zatoshis,
        settlement_invoice_status,
    })
}

/// The oldest unpaid bill, or the open cycle when every bill is paid. Closing a cycle opens
/// an empty one, which must not hide the bill.
async fn cycle_to_pay(
    db: impl sqlx::SqliteExecutor<'_>,
    merchant_id: &str,
) -> anyhow::Result<Option<BillingCycle>> {
    Ok(sqlx::query_as(
        "SELECT * FROM billing_cycles
         WHERE merchant_id = ? AND status IN ('open', 'invoiced', 'past_due', 'suspended')
         ORDER BY status = 'open', period_start LIMIT 1",
    )
    .bind(merchant_id)
    .fetch_optional(db)
    .await?)
}

/// The merchant's status follows their worst unpaid bill.
async fn refresh_billing_status(
    db: impl sqlx::SqliteExecutor<'_>,
    merchant_id: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE merchants SET billing_status = COALESCE(
            (SELECT status FROM billing_cycles
             WHERE merchant_id = merchants.id AND status IN ('past_due', 'suspended')
             ORDER BY status = 'suspended' DESC LIMIT 1), 'active')
         WHERE id = ?",
    )
    .bind(merchant_id)
    .execute(db)
    .await?;
    Ok(())
}

fn grace_days(trust_tier: &str) -> i64 {
    if trust_tier == "trusted" { 14 } else { 7 }
}

/// Money reached this bill's invoice after it expired, or only part of it did. Another
/// invoice would charge the merchant twice, so a person has to look at it.
#[derive(Debug, thiserror::Error)]
#[error("A payment for this bill arrived late or incomplete. Please contact support.")]
pub struct BillNeedsReview;

/// The invoice that pays what the merchant owes, and the amount owed. Returns the bill's
/// current invoice while it can be paid. `None` when nothing is owed.
pub async fn settle(
    pool: &SqlitePool,
    merchant_id: &str,
    fee_address: &str,
    zec_eur_rate: f64,
    zec_usd_rate: f64,
) -> anyhow::Result<Option<(String, i64)>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(cycle) = cycle_to_pay(&mut *tx, merchant_id).await? else { return Ok(None) };
    if cycle.outstanding_zatoshis <= 0 {
        return Ok(None);
    }
    if let Some(id) = cycle.settlement_invoice_id {
        let (status, received): (String, bool) = sqlx::query_as(
            "SELECT status, received_zatoshis > 0
                OR EXISTS (SELECT 1 FROM late_payments l WHERE l.invoice_id = invoices.id)
             FROM invoices WHERE id = ?",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        if status != "expired" {
            return Ok(Some((id, cycle.outstanding_zatoshis)));
        }
        if received {
            return Err(BillNeedsReview.into());
        }
    }
    let id = create_settlement_invoice(
        &mut *tx,
        merchant_id,
        cycle.outstanding_zatoshis,
        fee_address,
        zec_eur_rate,
        zec_usd_rate,
    )
    .await?;
    let tier: String =
        sqlx::query_scalar("SELECT COALESCE(trust_tier, 'new') FROM merchants WHERE id = ?")
            .bind(merchant_id)
            .fetch_one(&mut *tx)
            .await?;
    let grace_until = (crate::timefmt::now() + Duration::days(grace_days(&tier))).format_z();
    // An overdue bill stays overdue, with its own deadline, until it is paid.
    sqlx::query(
        "UPDATE billing_cycles SET settlement_invoice_id = ?,
            grace_until = CASE WHEN status = 'open' THEN ? ELSE grace_until END,
            status = CASE WHEN status = 'open' THEN 'invoiced' ELSE status END
         WHERE id = ?",
    )
    .bind(&id)
    .bind(&grace_until)
    .bind(&cycle.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((id, cycle.outstanding_zatoshis)))
}

pub async fn get_billing_history(
    pool: &SqlitePool,
    merchant_id: &str,
) -> anyhow::Result<Vec<BillingCycle>> {
    let cycles = sqlx::query_as::<_, BillingCycle>(
        "SELECT * FROM billing_cycles WHERE merchant_id = ?
         ORDER BY period_start DESC LIMIT 24",
    )
    .bind(merchant_id)
    .fetch_all(pool)
    .await?;

    Ok(cycles)
}

pub async fn ensure_billing_cycle(
    pool: &SqlitePool,
    merchant_id: &str,
    config: &Config,
) -> anyhow::Result<()> {
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM billing_cycles WHERE merchant_id = ? AND status = 'open' LIMIT 1",
    )
    .bind(merchant_id)
    .fetch_optional(pool)
    .await?;

    if existing.is_some() {
        return Ok(());
    }

    let (trust_tier,): (String,) =
        sqlx::query_as("SELECT COALESCE(trust_tier, 'new') FROM merchants WHERE id = ?")
            .bind(merchant_id)
            .fetch_one(pool)
            .await?;

    let cycle_days = match trust_tier.as_str() {
        "new" => config.billing_cycle_days_new,
        _ => config.billing_cycle_days_standard,
    };

    let now = crate::timefmt::now();
    let id = Uuid::new_v4().to_string();
    let period_start = now.format_z();
    let period_end = (now + Duration::days(cycle_days))
        .format_z();

    let carried: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(outstanding_zatoshis), 0) FROM billing_cycles
         WHERE merchant_id = ? AND status = 'carried_over'",
    )
    .bind(merchant_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let carried_zec = crate::invoices::zatoshis_to_zec(carried);

    sqlx::query(
        "INSERT INTO billing_cycles (
            id, merchant_id, period_start, period_end,
            total_fees_zec, auto_collected_zec, outstanding_zec,
            total_fees_zatoshis, auto_collected_zatoshis, outstanding_zatoshis,
            status
         )
         VALUES (?, ?, ?, ?, ?, 0.0, ?, ?, 0, ?, 'open')",
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(&period_start)
    .bind(&period_end)
    .bind(carried_zec)
    .bind(carried_zec)
    .bind(carried)
    .bind(carried)
    .execute(pool)
    .await?;

    if carried > 0 {
        sqlx::query(
            "UPDATE billing_cycles SET outstanding_zec = 0.0, outstanding_zatoshis = 0
             WHERE merchant_id = ? AND status = 'carried_over' AND outstanding_zatoshis > 0",
        )
        .bind(merchant_id)
        .execute(pool)
        .await?;
        tracing::info!(
            merchant_id,
            carried,
            "Carried over outstanding fees to new cycle"
        );
    }

    sqlx::query(
        "UPDATE merchants SET billing_started_at = COALESCE(billing_started_at, ?) WHERE id = ?",
    )
    .bind(&period_start)
    .bind(merchant_id)
    .execute(pool)
    .await?;

    tracing::info!(merchant_id, cycle_days, "Billing cycle created");
    Ok(())
}

async fn create_settlement_invoice(
    db: impl sqlx::SqliteExecutor<'_>,
    merchant_id: &str,
    outstanding_zatoshis: i64,
    fee_address: &str,
    zec_eur_rate: f64,
    zec_usd_rate: f64,
) -> anyhow::Result<String> {
    let id = Uuid::new_v4().to_string();
    let memo_code = format!("SETTLE-{}", &Uuid::new_v4().to_string()[..8].to_uppercase());
    let now = crate::timefmt::now();
    // The amount is fixed in ZEC, so the bill stays payable after its due date.
    let expires_at = (now + Duration::days(365))
        .format_z();
    let created_at = now.format_z();

    let outstanding_zec = crate::invoices::zatoshis_to_zec(outstanding_zatoshis);
    let price_eur = outstanding_zec * zec_eur_rate;
    let price_usd = outstanding_zec * zec_usd_rate;
    let price_zatoshis = outstanding_zatoshis;

    let memo_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        memo_code.as_bytes(),
    );
    let zcash_uri = format!(
        "zcash:{}?amount={:.8}&memo={}",
        fee_address, outstanding_zec, memo_b64
    );

    sqlx::query(
        "INSERT INTO invoices (id, merchant_id, memo_code, product_name, price_eur, price_usd, currency, price_zec,
         zec_rate_at_creation, payment_address, zcash_uri, status, expires_at, created_at, price_zatoshis, exact_payment)
         VALUES (?, ?, ?, 'Fee Settlement', ?, ?, 'EUR', ?, ?, ?, ?, 'pending', ?, ?, ?, 1)"
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(&memo_code)
    .bind(price_eur)
    .bind(price_usd)
    .bind(outstanding_zec)
    .bind(zec_eur_rate)
    .bind(fee_address)
    .bind(&zcash_uri)
    .bind(&expires_at)
    .bind(&created_at)
    .bind(price_zatoshis)
    .execute(db)
    .await?;

    tracing::info!(merchant_id, outstanding_zec, price_eur, invoice_id = %id, "Settlement invoice created");
    Ok(id)
}

/// Runs billing cycle processing: close expired cycles, enforce, upgrade tiers, send notifications.
pub async fn process_billing_cycles(
    pool: &SqlitePool,
    config: &Config,
    zec_eur: f64,
    zec_usd: f64,
) -> anyhow::Result<()> {
    if !config.fee_enabled() {
        return Ok(());
    }

    let now_str = crate::timefmt::now().format_z();
    let enc_key = &config.encryption_key;

    // 1. Close expired open cycles
    let expired_cycles = sqlx::query_as::<_, BillingCycle>(
        "SELECT * FROM billing_cycles WHERE status = 'open' AND period_end < ?",
    )
    .bind(&now_str)
    .fetch_all(pool)
    .await?;

    for cycle in &expired_cycles {
        if cycle.outstanding_zatoshis <= 0 {
            sqlx::query("UPDATE billing_cycles SET status = 'paid' WHERE id = ?")
                .bind(&cycle.id)
                .execute(pool)
                .await?;
            tracing::info!(merchant_id = %cycle.merchant_id, "Billing cycle closed (fully collected)");
        } else if cycle.outstanding_zatoshis < MIN_SETTLEMENT_ZATOSHIS {
            sqlx::query("UPDATE billing_cycles SET status = 'carried_over' WHERE id = ?")
                .bind(&cycle.id)
                .execute(pool)
                .await?;
            tracing::info!(
                merchant_id = %cycle.merchant_id,
                outstanding = cycle.outstanding_zec,
                "Billing cycle closed (below minimum, carrying over to next cycle)"
            );
        } else if let Some(fee_addr) = &config.fee_address {
            let grace_days = grace_days(&get_trust_tier(pool, &cycle.merchant_id).await?);
            let grace_until = (crate::timefmt::now() + Duration::days(grace_days))
                .format_z();

            let settlement_id = create_settlement_invoice(
                pool,
                &cycle.merchant_id,
                cycle.outstanding_zatoshis,
                fee_addr,
                zec_eur,
                zec_usd,
            )
            .await?;

            sqlx::query(
                "UPDATE billing_cycles SET status = 'invoiced', settlement_invoice_id = ?, grace_until = ?
                 WHERE id = ?"
            )
            .bind(&settlement_id)
            .bind(&grace_until)
            .bind(&cycle.id)
            .execute(pool)
            .await?;

            tracing::info!(
                merchant_id = %cycle.merchant_id,
                outstanding = cycle.outstanding_zec,
                grace_until = %grace_until,
                "Settlement invoice generated"
            );

            if let Some(email) =
                crate::email::get_merchant_email(pool, &cycle.merchant_id, enc_key).await
            {
                let _ = crate::email::send_settlement_invoice_email(
                    pool,
                    config,
                    &email,
                    &cycle.merchant_id,
                    &cycle.id,
                    cycle.outstanding_zec,
                    &grace_until,
                    grace_days,
                )
                .await;
            }
        }

        ensure_billing_cycle(pool, &cycle.merchant_id, config).await?;
    }

    // 1b. Grace period reminders (3 days before grace expires)
    let reminder_threshold = (crate::timefmt::now() + Duration::days(3))
        .format_z();
    let invoiced_cycles = sqlx::query_as::<_, BillingCycle>(
        "SELECT * FROM billing_cycles WHERE status = 'invoiced' AND grace_until <= ? AND grace_until > ?",
    )
    .bind(&reminder_threshold)
    .bind(&now_str)
    .fetch_all(pool)
    .await?;

    for cycle in &invoiced_cycles {
        if let Some(ref grace_until) = cycle.grace_until {
            if let Some(email) =
                crate::email::get_merchant_email(pool, &cycle.merchant_id, enc_key).await
            {
                let days_left = {
                    let grace_dt =
                        crate::timefmt::parse_z(grace_until);
                    match grace_dt {
                        Ok(dt) => (dt - crate::timefmt::now()).whole_days().max(1),
                        Err(_) => 3,
                    }
                };
                let _ = crate::email::send_billing_reminder_email(
                    pool,
                    config,
                    &email,
                    &cycle.merchant_id,
                    &cycle.id,
                    cycle.outstanding_zec,
                    grace_until,
                    days_left,
                )
                .await;
            }
        }
    }

    // 2. Enforce past due, unless the payment is already on its way
    let overdue_cycles = sqlx::query_as::<_, BillingCycle>(
        "SELECT * FROM billing_cycles WHERE status = 'invoiced' AND grace_until < ?
         AND NOT EXISTS (SELECT 1 FROM invoices i WHERE i.id = settlement_invoice_id
             AND (i.status = 'confirmed'
                 OR (i.status = 'detected' AND i.detected_at > strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-7 days'))
                 OR (i.status = 'underpaid' AND outstanding_zatoshis < ?)))",
    )
    .bind(&now_str)
    .bind(MIN_SETTLEMENT_ZATOSHIS)
    .fetch_all(pool)
    .await?;

    for cycle in &overdue_cycles {
        if cycle.outstanding_zatoshis < MIN_SETTLEMENT_ZATOSHIS {
            sqlx::query("UPDATE billing_cycles SET status = 'carried_over' WHERE id = ?")
                .bind(&cycle.id)
                .execute(pool)
                .await?;
            // The amount moves to another bill: paying this invoice would no longer count.
            sqlx::query("UPDATE invoices SET status = 'expired' WHERE id = ? AND status = 'pending'")
                .bind(&cycle.settlement_invoice_id)
                .execute(pool)
                .await?;
            refresh_billing_status(pool, &cycle.merchant_id).await?;
            tracing::info!(merchant_id = %cycle.merchant_id, outstanding = cycle.outstanding_zec, "Overdue cycle below minimum — carrying over");
            continue;
        }
        sqlx::query("UPDATE billing_cycles SET status = 'past_due' WHERE id = ?")
            .bind(&cycle.id)
            .execute(pool)
            .await?;
        refresh_billing_status(pool, &cycle.merchant_id).await?;
        tracing::warn!(merchant_id = %cycle.merchant_id, outstanding = cycle.outstanding_zec, "Merchant billing past due");

        if let Some(email) =
            crate::email::get_merchant_email(pool, &cycle.merchant_id, enc_key).await
        {
            let _ = crate::email::send_past_due_email(
                pool,
                config,
                &email,
                &cycle.merchant_id,
                &cycle.id,
                cycle.outstanding_zec,
            )
            .await;
        }
    }

    // 3. Enforce suspension (7 days after past_due for new, 14 for standard/trusted)
    let past_due_cycles =
        sqlx::query_as::<_, BillingCycle>(
            "SELECT * FROM billing_cycles WHERE status = 'past_due'
             AND NOT EXISTS (SELECT 1 FROM invoices i WHERE i.id = settlement_invoice_id
                 AND (i.status = 'confirmed'
                     OR (i.status = 'detected' AND i.detected_at > strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-7 days'))))",
        )
        .fetch_all(pool)
        .await?;

    for cycle in &past_due_cycles {
        let suspend_days: i64 = match get_trust_tier(pool, &cycle.merchant_id).await?.as_str() {
            "new" => 7,
            "trusted" => 30,
            _ => 14,
        };

        if let Some(grace_until) = &cycle.grace_until {
            if let Ok(grace_dt) =
                crate::timefmt::parse_z(grace_until)
            {
                let suspend_at = grace_dt + Duration::days(suspend_days);
                if crate::timefmt::now() > suspend_at {
                    sqlx::query("UPDATE billing_cycles SET status = 'suspended' WHERE id = ?")
                        .bind(&cycle.id)
                        .execute(pool)
                        .await?;
                    sqlx::query("UPDATE merchants SET billing_status = 'suspended' WHERE id = ?")
                        .bind(&cycle.merchant_id)
                        .execute(pool)
                        .await?;
                    tracing::warn!(merchant_id = %cycle.merchant_id, "Merchant suspended for non-payment");

                    if let Some(email) =
                        crate::email::get_merchant_email(pool, &cycle.merchant_id, enc_key).await
                    {
                        let _ = crate::email::send_suspended_email(
                            pool,
                            config,
                            &email,
                            &cycle.merchant_id,
                            &cycle.id,
                            cycle.outstanding_zec,
                        )
                        .await;
                    }
                }
            }
        }
    }

    // 4. Expire referral fee discounts
    let expiring_merchants: Vec<(String, Option<f64>)> = sqlx::query_as(
        "SELECT id, fee_rate FROM merchants WHERE fee_discount_until IS NOT NULL AND fee_discount_until < ?",
    )
    .bind(&now_str)
    .fetch_all(pool)
    .await?;

    for (merchant_id, _old_rate) in &expiring_merchants {
        sqlx::query("UPDATE merchants SET fee_rate = NULL, fee_discount_until = NULL WHERE id = ?")
            .bind(merchant_id)
            .execute(pool)
            .await?;
        tracing::info!(
            merchant_id,
            "Fee discount expired, reverted to standard rate"
        );

        if let Some(email) = crate::email::get_merchant_email(pool, merchant_id, enc_key).await {
            let _ = crate::email::send_discount_expired_email(
                pool,
                config,
                &email,
                merchant_id,
                config.fee_rate,
            )
            .await;
        }
    }

    // 4b. Warn merchants whose discount expires in 7 days
    let warning_threshold = (crate::timefmt::now() + Duration::days(7))
        .format_z();
    let warning_merchants: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, fee_discount_until FROM merchants
         WHERE fee_discount_until IS NOT NULL AND fee_discount_until > ? AND fee_discount_until <= ?",
    )
    .bind(&now_str)
    .bind(&warning_threshold)
    .fetch_all(pool)
    .await?;

    for (merchant_id, discount_until) in &warning_merchants {
        if let Some(ref until) = discount_until {
            if let Some(email) = crate::email::get_merchant_email(pool, merchant_id, enc_key).await
            {
                let _ = crate::email::send_discount_expiry_warning_email(
                    pool,
                    config,
                    &email,
                    merchant_id,
                    config.fee_rate,
                    until,
                )
                .await;
            }
        }
    }

    // 5. Upgrade trust tiers: 3+ consecutive paid on time
    let merchants_for_upgrade: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, COALESCE(trust_tier, 'new') FROM merchants WHERE trust_tier != 'trusted'",
    )
    .fetch_all(pool)
    .await?;

    for (merchant_id, current_tier) in &merchants_for_upgrade {
        let paid_count: i32 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM (
                SELECT status
                FROM billing_cycles
                WHERE merchant_id = ?
                ORDER BY period_end DESC
                LIMIT 3
             ) recent_cycles
             WHERE status IN ('paid', 'carried_over')",
        )
        .bind(merchant_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0);

        let late_count: i32 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM billing_cycles
             WHERE merchant_id = ? AND status IN ('past_due', 'suspended')
             AND period_end > datetime('now', '-90 days')",
        )
        .bind(merchant_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0);

        if late_count == 0 && paid_count >= 3 {
            let new_tier = match current_tier.as_str() {
                "new" => "standard",
                "standard" => "trusted",
                _ => continue,
            };
            sqlx::query("UPDATE merchants SET trust_tier = ? WHERE id = ?")
                .bind(new_tier)
                .bind(merchant_id)
                .execute(pool)
                .await?;
            tracing::info!(merchant_id, new_tier, "Merchant trust tier upgraded");
        }
    }

    Ok(())
}

/// Check if a settlement invoice was paid and restore merchant access.
pub async fn check_settlement_payments(pool: &SqlitePool, config: &Config) -> anyhow::Result<()> {
    crate::referrals::reconcile(pool).await?;
    let settled = sqlx::query_as::<_, BillingCycle>(
        "SELECT bc.* FROM billing_cycles bc
         JOIN invoices i ON i.id = bc.settlement_invoice_id
         WHERE bc.status IN ('invoiced', 'past_due', 'suspended')
         AND i.status = 'confirmed' AND i.received_zatoshis>=i.price_zatoshis",
    )
    .fetch_all(pool)
    .await?;

    let enc_key = &config.encryption_key;

    for cycle in &settled {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let claimed=sqlx::query("UPDATE billing_cycles SET status='paid',outstanding_zec=0.0,outstanding_zatoshis=0 WHERE id=? AND status IN ('invoiced','past_due','suspended')")
            .bind(&cycle.id).execute(&mut *tx).await?.rows_affected();
        if claimed == 0 {
            continue;
        }
        let settlement = cycle
            .settlement_invoice_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Missing settlement"))?;
        let mut budget: i64 = sqlx::query_scalar(
            "SELECT MIN(received_zatoshis,price_zatoshis) FROM invoices WHERE id=?",
        )
        .bind(settlement)
        .fetch_one(&mut *tx)
        .await?;
        let entries: Vec<(String,i64)>=sqlx::query_as("SELECT f.invoice_id,f.fee_amount_zatoshis-f.collected_zatoshis FROM fee_ledger f JOIN billing_cycles b ON b.id=f.billing_cycle_id
            WHERE f.merchant_id=? AND (b.id=? OR b.status='carried_over') AND f.fee_amount_zatoshis>f.collected_zatoshis ORDER BY f.created_at,f.invoice_id")
            .bind(&cycle.merchant_id).bind(&cycle.id).fetch_all(&mut *tx).await?;
        for (invoice, remaining) in entries {
            let units = remaining.min(budget);
            if units <= 0 {
                break;
            }
            budget -= units;
            sqlx::query("INSERT INTO direct_fee_receipts(invoice_id,txid,units) VALUES (?,?,?)")
                .bind(&invoice)
                .bind(format!("settlement:{settlement}"))
                .bind(units)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE fee_ledger SET collected_zatoshis=collected_zatoshis+? WHERE invoice_id=?",
            )
            .bind(units)
            .bind(&invoice)
            .execute(&mut *tx)
            .await?;
        }
        refresh_billing_status(&mut *tx, &cycle.merchant_id).await?;
        tx.commit().await?;
        crate::referrals::reconcile(pool).await?;

        tracing::info!(merchant_id = %cycle.merchant_id, "Settlement paid, merchant restored");

        if let Some(email) =
            crate::email::get_merchant_email(pool, &cycle.merchant_id, enc_key).await
        {
            let _ = crate::email::send_payment_confirmed_email(
                pool,
                config,
                &email,
                &cycle.merchant_id,
                &cycle.id,
            )
            .await;
        }
    }

    Ok(())
}

async fn get_trust_tier(pool: &SqlitePool, merchant_id: &str) -> anyhow::Result<String> {
    let tier: String =
        sqlx::query_scalar("SELECT COALESCE(trust_tier, 'new') FROM merchants WHERE id = ?")
            .bind(merchant_id)
            .fetch_one(pool)
            .await?;
    Ok(tier)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    const PAST: &str = "2026-01-01T00:00:00Z";

    async fn shop() -> (SqlitePool, Config) {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        let mut config = crate::scanner::test_config(String::new());
        config.fee_address = Some("u1fees".into());
        config.fee_ufvk = Some("uview1fees".into());
        config.fee_rate = 0.01;
        (pool, config)
    }

    async fn cycle(pool: &SqlitePool, id: &str, status: &str, start: &str, owed: i64) {
        sqlx::query(
            "INSERT INTO billing_cycles (id, merchant_id, period_start, period_end, status, grace_until,
                 total_fees_zatoshis, outstanding_zatoshis, total_fees_zec, outstanding_zec)
             VALUES (?1, 'm', ?2, ?2, ?3, ?4, ?5, ?5, ?5 / 1e8, ?5 / 1e8)",
        )
        .bind(id).bind(start).bind(status).bind(PAST).bind(owed)
        .execute(pool).await.unwrap();
    }

    async fn run(pool: &SqlitePool, sql: &'static str) {
        sqlx::query(sql).execute(pool).await.unwrap();
    }

    async fn text(pool: &SqlitePool, sql: &'static str) -> String {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    async fn pay(pool: &SqlitePool, config: &Config, invoice: &str) {
        sqlx::query("UPDATE invoices SET status='confirmed', received_zatoshis=price_zatoshis WHERE id=?")
            .bind(invoice).execute(pool).await.unwrap();
        check_settlement_payments(pool, config).await.unwrap();
    }

    async fn settle_now(pool: &SqlitePool) -> anyhow::Result<Option<(String, i64)>> {
        settle(pool, "m", "u1fees", 900.0, 1000.0).await
    }

    const STATUS: &str = "SELECT billing_status FROM merchants WHERE id='m'";

    #[tokio::test]
    async fn an_unpaid_bill_stays_visible_and_payable_until_it_restores_the_account() {
        let (pool, config) = shop().await;
        cycle(&pool, "bill", "open", PAST, 6_000_000).await;
        process_billing_cycles(&pool, &config, 900.0, 1000.0).await.unwrap();

        // Closing it opened an empty cycle, which must not hide it.
        let shown = get_billing_summary(&pool, "m", &config).await.unwrap();
        assert_eq!(shown.outstanding_zatoshis, 6_000_000);
        assert_eq!(shown.settlement_invoice_status.as_deref(), Some("pending"));
        let (first, owed) = settle_now(&pool).await.unwrap().unwrap();
        assert_eq!(owed, 6_000_000);
        assert_eq!(settle_now(&pool).await.unwrap().unwrap().0, first);

        run(&pool, "UPDATE billing_cycles SET grace_until='2026-01-02T00:00:00Z' WHERE id='bill'").await;
        process_billing_cycles(&pool, &config, 900.0, 1000.0).await.unwrap();
        assert_eq!(text(&pool, STATUS).await, "suspended");
        assert_eq!(get_billing_summary(&pool, "m", &config).await.unwrap().outstanding_zatoshis, 6_000_000);

        // Bills made before this fix expired after a week.
        run(&pool, "UPDATE invoices SET status='expired'").await;
        let (second, _) = settle_now(&pool).await.unwrap().unwrap();
        assert_ne!(second, first);
        assert_eq!(text(&pool, STATUS).await, "suspended");
        pay(&pool, &config, &second).await;
        assert_eq!(text(&pool, STATUS).await, "active");
        assert_eq!(get_billing_summary(&pool, "m", &config).await.unwrap().outstanding_zatoshis, 0);
        assert!(settle_now(&pool).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn paying_one_of_two_overdue_bills_does_not_restore_the_account() {
        let (pool, config) = shop().await;
        cycle(&pool, "new", "past_due", "2026-02-01T00:00:00Z", 7_000_000).await;
        cycle(&pool, "old", "past_due", PAST, 6_000_000).await;
        run(&pool, "UPDATE merchants SET billing_status='past_due'").await;
        let (old, owed) = settle_now(&pool).await.unwrap().unwrap();
        assert_eq!(owed, 6_000_000);
        pay(&pool, &config, &old).await;
        assert_eq!(text(&pool, STATUS).await, "past_due");
        let (new, owed) = settle_now(&pool).await.unwrap().unwrap();
        assert_eq!(owed, 7_000_000);
        pay(&pool, &config, &new).await;
        assert_eq!(text(&pool, STATUS).await, "active");
    }

    #[tokio::test]
    async fn a_small_balance_can_be_paid_to_close_the_account() {
        let (pool, config) = shop().await;
        crate::repair_tests::invoice(&pool, "sale", "m").await;
        cycle(&pool, "small", "open", PAST, 0).await;
        create_fee_entry(&pool, "sale", "m", 0.01, 0.01).await.unwrap();
        assert!(crate::merchants::delete_merchant(&pool, "m").await.is_err());
        let (bill, owed) = settle_now(&pool).await.unwrap().unwrap();
        assert_eq!(owed, 1_000_000);
        pay(&pool, &config, &bill).await;
        assert!(!crate::merchants::has_outstanding_balance(&pool, "m").await.unwrap());
        crate::merchants::delete_merchant(&pool, "m").await.unwrap();
    }

    #[tokio::test]
    async fn a_payment_on_its_way_stops_the_deadline_but_a_partial_one_does_not() {
        for (status, expected) in [("detected", "active"), ("underpaid", "suspended")] {
            let (pool, config) = shop().await;
            cycle(&pool, "bill", "open", PAST, 6_000_000).await;
            settle_now(&pool).await.unwrap();
            run(&pool, "UPDATE billing_cycles SET grace_until='2026-01-02T00:00:00Z'").await;
            sqlx::query("UPDATE invoices SET status=?, received_zatoshis=1, detected_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')")
                .bind(status).execute(&pool).await.unwrap();
            process_billing_cycles(&pool, &config, 900.0, 1000.0).await.unwrap();
            assert_eq!(text(&pool, STATUS).await, expected);
        }
    }

    #[tokio::test]
    async fn a_bill_paid_too_late_is_not_charged_twice() {
        let (pool, _) = shop().await;
        cycle(&pool, "bill", "open", PAST, 6_000_000).await;
        let (bill, _) = settle_now(&pool).await.unwrap().unwrap();
        run(&pool, "UPDATE invoices SET status='expired'").await;
        sqlx::query("INSERT INTO late_payments (invoice_id, txid, zatoshis) VALUES (?, 'tx', 6000000)")
            .bind(&bill).execute(&pool).await.unwrap();
        assert!(settle_now(&pool).await.unwrap_err().is::<BillNeedsReview>());
    }
}
