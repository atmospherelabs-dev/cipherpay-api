//! Direct ZEC fees. A requested output is not proof of collection.
use super::FeeConfig;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sqlx::SqliteConnection;

const MIN_FEE_ZATS: i64 = 25_000;

/// Round once to the nearest zatoshi, then apply the documented waiver.
pub(crate) fn direct_fee_zats(price: i64, bps: u64) -> Option<i64> {
    if price <= 0 || bps > 1000 {
        return None;
    }
    let fee = i64::try_from((i128::from(price) * i128::from(bps) + 5000) / 10_000).ok()?;
    (fee >= MIN_FEE_ZATS).then_some(fee)
}

/// The insert trigger snapshots the merchant override and referral window.
/// For merchants without an override, use this instance's configured base
/// instead of the trigger's default. Only touch the just-created invoice.
pub(super) async fn snapshot(
    db: &mut SqliteConnection,
    id: &str,
    config: Option<&FeeConfig>,
) -> anyhow::Result<u64> {
    let Some(config) = config else { return Ok(0) };
    anyhow::ensure!(
        config.fee_rate.is_finite() && (0.0..=0.1).contains(&config.fee_rate),
        "Invalid direct payment fee rate"
    );
    let base_bps = (config.fee_rate * 10_000.0).round() as i64;
    if base_bps != 100 {
        sqlx::query(
            "UPDATE invoice_fee_policy SET service_bps = MIN(?, CASE WHEN EXISTS (
                SELECT 1 FROM merchant_referrals r JOIN invoices i ON i.merchant_id=r.merchant_id
                WHERE i.id=? AND r.discount_until>i.created_at
             ) THEN 50 ELSE 1000 END)
             WHERE invoice_id=? AND EXISTS (
                SELECT 1 FROM invoices i JOIN merchants m ON m.id=i.merchant_id
                WHERE i.id=? AND m.fee_rate IS NULL
             )",
        )
        .bind(base_bps)
        .bind(id)
        .bind(id)
        .bind(id)
        .execute(&mut *db)
        .await?;
    }
    let bps: i64 =
        sqlx::query_scalar("SELECT service_bps FROM invoice_fee_policy WHERE invoice_id=?")
            .bind(id)
            .fetch_one(db)
            .await?;
    Ok(bps.try_into()?)
}

fn decimal(zats: i64) -> String {
    format!("{}.{:08}", zats / 100_000_000, zats % 100_000_000)
}

pub(super) fn payment_uri(
    address: &str,
    memo: &str,
    id: &str,
    price: i64,
    config: Option<&FeeConfig>,
    bps: u64,
) -> String {
    let memo = URL_SAFE_NO_PAD.encode(memo);
    let amount = decimal(price);
    if let (Some(config), Some(fee)) = (config, direct_fee_zats(price, bps)) {
        let fee_memo = URL_SAFE_NO_PAD.encode(format!("FEE-{id}"));
        return format!(
            "zcash:?address={address}&amount={amount}&memo={memo}&address.1={}&amount.1={}&memo.1={fee_memo}",
            config.fee_address, decimal(fee)
        );
    }
    format!("zcash:{address}?amount={amount}&memo={memo}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        invoices::{self, pricing::ZecRates},
        repair_tests,
    };

    #[test]
    fn exact_cutoff_and_rounding() {
        for bps in [50, 100, 200] {
            for zats in [9_999, 10_000, 10_001, 15_000, 24_999, 25_000, 25_001] {
                let price = zats * 10_000 / bps;
                assert_eq!(
                    direct_fee_zats(price, bps as u64),
                    (zats >= 25_000).then_some(zats)
                );
            }
        }
        assert_eq!(direct_fee_zats(2_499_950, 100), Some(25_000));
        assert_eq!(direct_fee_zats(2_499_949, 100), None);
        assert_eq!(direct_fee_zats(i64::MAX, 0), None);
    }

    #[tokio::test]
    async fn stored_policy_matches_request_and_survives_relock() {
        let pool = repair_tests::pool().await;
        repair_tests::merchant(&pool, "seller").await;
        repair_tests::merchant(&pool, "partner").await;
        // Public synthetic mainnet fixture from the address derivation regression test.
        let view = "uivk1ewu2n4n4xgwxvem5krz36flunule40kyss82myn583hj9ypsrmt34yw3t5h6utkcx45w3tcharxck5fzurycymxp408wxh7f7u2snqdekm8d9au580fvm7yj9y3qsw7d4l9qsmsz98";
        let rates = ZecRates {
            zec_eur: 100.0,
            zec_usd: 100.0,
            zec_brl: 1.0,
            zec_gbp: 1.0,
            zec_cad: 1.0,
            zec_jpy: 1.0,
            zec_mxn: 1.0,
            zec_ars: 1.0,
            zec_ngn: 1.0,
            zec_chf: 1.0,
            zec_inr: 1.0,
            updated_at: crate::timefmt::now(),
        };
        let config = FeeConfig {
            fee_address: "u1platform".into(),
            fee_rate: 0.02,
        };
        for (price, override_rate, referred, expected) in [
            (1_500_000, Some(0.01), false, None),
            (2_500_000, Some(0.01), false, Some(25_000)),
            (2_500_000, None, false, Some(50_000)),
            (5_000_000, None, true, Some(25_000)),
        ] {
            sqlx::query("UPDATE merchants SET fee_rate=? WHERE id='seller'")
                .bind(override_rate)
                .execute(&pool)
                .await
                .unwrap();
            if referred {
                sqlx::query("INSERT INTO merchant_referrals(merchant_id,referrer_id) VALUES('seller','partner')").execute(&pool).await.unwrap();
            }
            let request = serde_json::from_value(
                serde_json::json!({"amount":price as f64/1e6,"currency":"EUR"}),
            )
            .unwrap();
            let response = invoices::create_invoice(
                &pool,
                "seller",
                view,
                &request,
                &rates,
                15,
                Some(&config),
            )
            .await
            .unwrap();
            let id = &response.invoice_id;
            let stored = invoices::get_invoice(&pool, id).await.unwrap().unwrap();
            assert_eq!(stored.price_zatoshis, price);
            assert_eq!(stored.zcash_uri, response.zcash_uri);
            let outputs = invoices::payment_request::outputs(
                &stored.zcash_uri,
                id,
                &stored.payment_address,
                &stored.memo_code,
                price,
            )
            .unwrap();
            assert_eq!(outputs.get(1).map(|o| o.amount_zatoshis), expected);
            let bps = crate::referrals::service_bps(&pool, id).await.unwrap();
            assert_eq!(direct_fee_zats(price, bps), expected);
            sqlx::query("UPDATE merchants SET fee_rate=0.03 WHERE id='seller'")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE invoices SET status='expired' WHERE id=?")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            let renewed = invoices::finalize_invoice(&pool, id, &rates, Some(&config))
                .await
                .unwrap();
            assert_eq!(stored.zcash_uri, renewed.zcash_uri);
            // Exercise the same ledger conversion as confirmation, including a retry.
            if let Some(zats) = direct_fee_zats(price, bps) {
                for _ in 0..2 {
                    crate::billing::create_fee_entry(
                        &pool,
                        id,
                        "seller",
                        invoices::zatoshis_to_zec(zats),
                        bps as f64 / 10_000.0,
                    )
                    .await
                    .unwrap();
                }
            }
            let recorded: Option<i64> = sqlx::query_scalar(
                "SELECT SUM(fee_amount_zatoshis) FROM fee_ledger WHERE invoice_id=?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(recorded, expected);
        }
    }
}
