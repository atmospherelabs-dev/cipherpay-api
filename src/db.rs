mod bootstrap;
mod data_migrations;
mod maintenance;
mod scanner_state;
mod schema_tracking;

use bootstrap::apply_inline_schema_migration;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::str::FromStr;

pub use data_migrations::{
    migrate_blind_index_to_hmac, migrate_encrypt_recovery_emails, migrate_encrypt_ufvks,
    migrate_encrypt_webhook_secrets, migrate_ufvk_to_uivk,
};
pub use maintenance::run_data_purge;
pub use scanner_state::{get_scanner_state, set_scanner_state};
use schema_tracking::ensure_migration_tracking_table;
pub use schema_tracking::run_tracked_migration;

/// Data migrations that run at every startup when ENCRYPTION_KEY is set, in
/// order. Each is recorded in `schema_migrations` once applied.
pub const TRACKED_DATA_MIGRATIONS: [&str; 6] = [
    "data_encrypt_ufvks_v2026_04_07",
    "data_ufvk_to_uivk_v2026_04_07",
    "data_encrypt_webhook_secrets_v2026_04_07",
    "data_encrypt_recovery_emails_v2026_04_07",
    "data_blind_index_to_hmac_v2026_04_07",
    "data_blind_index_fix_key_decode_v2026_06_12",
];

/// Run the startup data migrations. Without ENCRYPTION_KEY (testnet) the
/// legacy migrations run untracked, as before.
pub async fn run_startup_data_migrations(pool: &SqlitePool, encryption_key: &str) -> anyhow::Result<()> {
    if encryption_key.is_empty() {
        tracing::info!("ENCRYPTION_KEY not set; running legacy data migrations without tracking");
        migrate_encrypt_ufvks(pool, encryption_key).await?;
        migrate_ufvk_to_uivk(pool, encryption_key).await?;
        migrate_encrypt_webhook_secrets(pool, encryption_key).await?;
        migrate_encrypt_recovery_emails(pool, encryption_key).await?;
        migrate_blind_index_to_hmac(pool, encryption_key).await?;
        return Ok(());
    }
    for name in TRACKED_DATA_MIGRATIONS {
        run_tracked_migration(pool, name, || run_data_migration(pool, name, encryption_key)).await?;
    }
    Ok(())
}

async fn run_data_migration(pool: &SqlitePool, name: &str, encryption_key: &str) -> anyhow::Result<()> {
    match name {
        "data_encrypt_ufvks_v2026_04_07" => migrate_encrypt_ufvks(pool, encryption_key).await,
        "data_ufvk_to_uivk_v2026_04_07" => migrate_ufvk_to_uivk(pool, encryption_key).await,
        "data_encrypt_webhook_secrets_v2026_04_07" => {
            migrate_encrypt_webhook_secrets(pool, encryption_key).await
        }
        "data_encrypt_recovery_emails_v2026_04_07" => {
            migrate_encrypt_recovery_emails(pool, encryption_key).await
        }
        "data_blind_index_to_hmac_v2026_04_07" | "data_blind_index_fix_key_decode_v2026_06_12" => {
            migrate_blind_index_to_hmac(pool, encryption_key).await
        }
        other => anyhow::bail!("Unknown data migration {other}"),
    }
}

/// Tracked data migrations not yet recorded as applied in this database.
pub async fn pending_data_migrations(pool: &SqlitePool) -> anyhow::Result<Vec<&'static str>> {
    let applied: Vec<String> =
        sqlx::query_scalar("SELECT name FROM schema_migrations WHERE status = 'applied'")
            .fetch_all(pool)
            .await?;
    Ok(TRACKED_DATA_MIGRATIONS
        .into_iter()
        .filter(|name| !applied.iter().any(|a| a == name))
        .collect())
}

pub async fn create_pool(database_url: &str) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(5));

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    ensure_migration_tracking_table(&pool).await?;
    run_tracked_migration(&pool, "schema_inline_v2026_04_07", || {
        let pool = pool.clone();
        async move { apply_inline_schema_migration(pool).await }
    })
    .await?;

    // Billing email infrastructure: per-merchant fee rate, discount expiry, email idempotency
    run_tracked_migration(&pool, "billing_emails_v2026_04_10", || async {
        for sql in [
            "ALTER TABLE merchants ADD COLUMN fee_rate REAL",
            "ALTER TABLE merchants ADD COLUMN fee_discount_until TEXT",
            "ALTER TABLE fee_ledger ADD COLUMN fee_rate_applied REAL",
        ] {
            sqlx::query(sql).execute(&pool).await.ok();
        }

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS email_events (
                id TEXT PRIMARY KEY,
                merchant_id TEXT NOT NULL,
                template TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                sent_at TEXT NOT NULL,
                UNIQUE(merchant_id, template, entity_id)
            )",
        )
        .execute(&pool)
        .await
        .ok();

        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "payment_email_preferences_v2026_10_14", || {
        migrate_payment_email_preferences(&pool)
    })
    .await?;
    crate::email::migrate_payment_email_queue(&pool).await?;

    run_tracked_migration(&pool, "passkey_auth_v2026_04_20", || async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS passkey_credentials (
                id TEXT PRIMARY KEY,
                merchant_id TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
                credential_json TEXT NOT NULL,
                label TEXT NOT NULL DEFAULT '',
                last_used_at TEXT,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
            )",
        )
        .execute(&pool)
        .await
        .ok();

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_passkey_creds_merchant ON passkey_credentials(merchant_id)",
        )
        .execute(&pool)
        .await
        .ok();

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS passkey_challenges (
                id TEXT PRIMARY KEY,
                merchant_id TEXT,
                flow_type TEXT NOT NULL CHECK(flow_type IN ('register', 'login')),
                state_json TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
            )",
        )
        .execute(&pool)
        .await
        .ok();

        for sql in [
            "ALTER TABLE sessions ADD COLUMN reauth_at TEXT",
            "ALTER TABLE merchants ADD COLUMN last_token_login_at TEXT",
        ] {
            sqlx::query(sql).execute(&pool).await.ok();
        }

        Ok(())
    })
    .await?;

    // Drop the deposit-gated programmatic registration scaffolding. The flow was
    // never deployed; this migration only affects local dev DBs that ran the
    // earlier programmatic_registration_v2026_04_28 migration. Production never
    // had it, so this is a no-op there. SQLite's DROP COLUMN requires sqlite >= 3.35.
    run_tracked_migration(
        &pool,
        "remove_programmatic_registration_v2026_05_01",
        || async {
            sqlx::query("DROP TABLE IF EXISTS registration_requests")
                .execute(&pool)
                .await
                .ok();
            sqlx::query("ALTER TABLE merchants DROP COLUMN merchant_type")
                .execute(&pool)
                .await
                .ok();
            Ok(())
        },
    )
    .await?;

    // Restricted API keys: per-merchant scoped credentials. A row with key_type='full'
    // grants the same access as the legacy merchants.api_key_hash column (which we
    // keep for backwards compat). A row with key_type='restricted' is rejected on a
    // small deny-list of account-management endpoints (see crate::api_keys::scope).
    run_tracked_migration(&pool, "merchant_api_keys_v2026_05_01", || async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS merchant_api_keys (
                id TEXT PRIMARY KEY,
                merchant_id TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
                key_hash TEXT NOT NULL UNIQUE,
                key_prefix TEXT NOT NULL,
                key_type TEXT NOT NULL CHECK (key_type IN ('full', 'restricted')),
                label TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
                last_used_at TEXT,
                revoked_at TEXT
            )",
        )
        .execute(&pool)
        .await
        .ok();

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_merchant_api_keys_hash_active
             ON merchant_api_keys(key_hash) WHERE revoked_at IS NULL",
        )
        .execute(&pool)
        .await
        .ok();

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_merchant_api_keys_merchant
             ON merchant_api_keys(merchant_id)",
        )
        .execute(&pool)
        .await
        .ok();

        Ok(())
    })
    .await?;

    // Subscription pause/resume: add flag to schedule pause at period end.
    // The 'paused' status already exists in the subscriptions CHECK constraint.
    run_tracked_migration(&pool, "subscription_pause_v2026_05_08", || async {
        sqlx::query(
            "ALTER TABLE subscriptions ADD COLUMN pause_at_period_end INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&pool)
        .await
        .ok();
        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "pos_pin_v2026_05_11", || async {
        sqlx::query("ALTER TABLE merchants ADD COLUMN pos_pin_hash TEXT")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("ALTER TABLE sessions ADD COLUMN pos_scoped INTEGER NOT NULL DEFAULT 0")
            .execute(&pool)
            .await
            .ok();
        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "invoice_payments_v2026_06_12", || async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS invoice_payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            invoice_id TEXT NOT NULL REFERENCES invoices(id),
            txid TEXT NOT NULL,
            zatoshis INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
            UNIQUE(invoice_id, txid)
        )",
        )
        .execute(&pool)
        .await
        .ok();

        sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_invoice_payments_invoice ON invoice_payments(invoice_id)",
    )
    .execute(&pool)
    .await
    .ok();

        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "accounting_v2026_06_21", || async {
        for sql in [
            "ALTER TABLE invoices ADD COLUMN confirmed_rate REAL",
            "ALTER TABLE invoices ADD COLUMN confirmed_fiat_amount REAL",
        ] {
            sqlx::query(sql).execute(&pool).await.ok();
        }

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ledger_tokens (
          id TEXT PRIMARY KEY,
          merchant_id TEXT NOT NULL REFERENCES merchants(id) ON DELETE CASCADE,
          label TEXT NOT NULL DEFAULT '',
          expires_at TEXT,
          created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
          revoked_at TEXT
      )",
        )
        .execute(&pool)
        .await
        .ok();

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_ledger_tokens_merchant ON ledger_tokens(merchant_id)",
        )
        .execute(&pool)
        .await
        .ok();

        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "campaign_catchall_addresses_v2026_06_30", || async {
    for sql in [
        "ALTER TABLE payment_links ADD COLUMN campaign_address_hex TEXT",
        "ALTER TABLE payment_links ADD COLUMN campaign_diversifier_index INTEGER",
        "ALTER TABLE payment_links ADD COLUMN campaign_address_ua TEXT",
    ] {
        sqlx::query(sql).execute(&pool).await.ok();
    }

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS campaign_donations (
            id TEXT PRIMARY KEY,
            link_id TEXT NOT NULL REFERENCES payment_links(id),
            txid TEXT NOT NULL,
            zatoshis INTEGER NOT NULL,
            fiat_cents INTEGER NOT NULL,
            currency TEXT NOT NULL DEFAULT 'USD',
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
        )"
    )
    .execute(&pool)
    .await
    .ok();

    sqlx::query("CREATE UNIQUE INDEX IF NOT EXISTS idx_campaign_donations_txid_link ON campaign_donations(txid, link_id)")
        .execute(&pool)
        .await
        .ok();

    Ok(())
})
.await?;

    run_tracked_migration(&pool, "campaign_zec_tracking_v2026_06_30", || async {
        sqlx::query(
            "ALTER TABLE payment_links ADD COLUMN total_raised_zatoshis INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&pool)
        .await
        .ok();
        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "campaign_directory_v2026_07_04", || async {
        sqlx::query("ALTER TABLE payment_links ADD COLUMN listed INTEGER NOT NULL DEFAULT 1")
            .execute(&pool)
            .await
            .ok();
        Ok(())
    })
    .await?;

    run_tracked_migration(&pool, "audit_repairs_v2026_09_08", || async {
        let mut tx = pool.begin().await?;
        for sql in [
            "CREATE TABLE payment_consumptions (txid TEXT PRIMARY KEY, purpose TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')))",
            "INSERT OR IGNORE INTO payment_consumptions (txid, purpose) SELECT lower(deposit_txid), 'session' FROM agent_sessions",
            "INSERT OR IGNORE INTO payment_consumptions (txid, purpose) SELECT lower(txid), 'legacy-x402' FROM x402_verifications WHERE status = 'verified'",
            "CREATE TABLE session_charges (session_id TEXT NOT NULL, request_id TEXT NOT NULL, resource TEXT NOT NULL, amount INTEGER NOT NULL, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')), PRIMARY KEY(session_id, request_id))",
            "CREATE TABLE x402_idempotency_v2 (merchant_id TEXT NOT NULL, idempotency_key TEXT NOT NULL, request_hash TEXT NOT NULL, response_json TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')), PRIMARY KEY(merchant_id, idempotency_key))",
            "DROP TABLE IF EXISTS x402_idempotency",
        ] { sqlx::query(sql).execute(&mut *tx).await?; }
        tx.commit().await?;
        Ok(())
    }).await?;

    run_tracked_migration(&pool, "payment_outbox_v2026_09_08", || async {
        sqlx::query("CREATE TRIGGER invoice_payment_outbox AFTER UPDATE OF status ON invoices
            WHEN NEW.status != OLD.status AND NEW.status IN ('detected','underpaid','confirmed','expired','refunded')
            BEGIN
                INSERT INTO webhook_deliveries (id, invoice_id, merchant_id, url, payload, status, attempts, next_retry_at, event_type)
                SELECT lower(hex(randomblob(16))), NEW.id, m.id, m.webhook_url,
                    json_object('event',NEW.status,'invoice_id',NEW.id,'txid',NEW.detected_txid,
                        'timestamp',strftime('%Y-%m-%dT%H:%M:%SZ','now'),
                        'price_zec',NEW.price_zatoshis / 100000000.0,
                        'received_zec',NEW.received_zatoshis / 100000000.0,
                        'overpaid',json(CASE WHEN NEW.received_zatoshis > NEW.price_zatoshis + 1000 THEN 'true' ELSE 'false' END)),
                    'pending', 0, strftime('%Y-%m-%dT%H:%M:%SZ','now'), NEW.status
                FROM merchants m WHERE m.id = NEW.merchant_id AND m.webhook_url IS NOT NULL AND m.webhook_url != '';
            END")
            .execute(&pool).await?;
        Ok(())
    }).await?;

    run_tracked_migration(&pool, "crosschain_v2026_10_03", || {
        crate::crosschain::migrate(&pool)
    })
    .await?;

    run_tracked_migration(&pool, "crosschain_fees_v2026_10_05", || {
        crate::crosschain::fees::migrate(&pool)
    })
    .await?;

    run_tracked_migration(&pool, "crosschain_settlements_v2026_10_06", || {
        crate::crosschain::fees::migrate_settlements(&pool)
    })
    .await?;

    run_tracked_migration(&pool, "checkout_security_v2026_10_06", || {
        crate::crosschain::security::migrate(&pool)
    }).await?;

    run_tracked_migration(&pool, "referrals_v2026_10_06", || crate::referrals::migrate(&pool)).await?;

    run_tracked_migration(&pool, "referral_guardrails_v2026_10_06", || crate::referrals::guardrails::migrate(&pool)).await?;

    run_tracked_migration(&pool, "crosschain_controls_v2026_10_06", || crate::crosschain::operations::migrate(&pool)).await?;

    run_tracked_migration(&pool, "crosschain_provider_handled_v2026_10_14", || crate::crosschain::fees::migrate_provider_handled(&pool)).await?;

    run_tracked_migration(&pool, "crosschain_dismissals_v2026_11_15", || crate::crosschain::operations::migrate_dismissals(&pool)).await?;

    run_tracked_migration(&pool, "registers_v2026_12_29", || crate::registers::migrate(&pool)).await?;

    // The dashboard lists and totals invoices by merchant, newest first. Runs after the
    // schema migrations, which can rebuild the table and drop its indexes.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_invoices_merchant_created
         ON invoices(merchant_id, created_at)",
    )
    .execute(&pool)
    .await?;

    Ok(pool)
}

async fn migrate_payment_email_preferences(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        "ALTER TABLE merchants ADD COLUMN payment_email_notifications INTEGER NOT NULL DEFAULT 0
         CHECK (payment_email_notifications IN (0, 1))",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod payment_email_preference_tests {
    use super::*;

    #[tokio::test]
    async fn existing_merchants_default_to_no_payment_email_and_migration_is_tracked() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE merchants (id TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO merchants (id) VALUES ('existing')")
            .execute(&pool)
            .await
            .unwrap();
        let name = "payment_email_preferences_v2026_10_14";
        run_tracked_migration(&pool, name, || migrate_payment_email_preferences(&pool))
            .await
            .unwrap();
        let enabled: bool = sqlx::query_scalar(
            "SELECT payment_email_notifications FROM merchants WHERE id = 'existing'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!enabled);
        run_tracked_migration(&pool, name, || migrate_payment_email_preferences(&pool))
            .await
            .unwrap();
        assert!(
            sqlx::query("UPDATE merchants SET payment_email_notifications = 2")
                .execute(&pool)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn preference_migration_failures_are_reported_and_not_marked_applied() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let name = "payment_email_preferences_v2026_10_14";
        assert!(
            run_tracked_migration(&pool, name, || migrate_payment_email_preferences(&pool))
                .await
                .is_err()
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM schema_migrations WHERE name = ?")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "failed");
    }
}

#[cfg(test)]
mod data_migration_tracking_tests {
    use super::*;

    #[tokio::test]
    async fn check_reports_pending_data_migrations_until_startup_runs_them() {
        let path = std::env::temp_dir().join(format!("cipherpay-pending-{}.db", uuid::Uuid::new_v4()));
        let url = format!("sqlite:{}", path.display());
        let pool = create_pool(&url).await.unwrap();
        assert_eq!(pending_data_migrations(&pool).await.unwrap(), TRACKED_DATA_MIGRATIONS.to_vec());

        // Without a key the legacy path runs untracked and leaves them pending.
        run_startup_data_migrations(&pool, "").await.unwrap();
        assert_eq!(pending_data_migrations(&pool).await.unwrap().len(), TRACKED_DATA_MIGRATIONS.len());

        run_startup_data_migrations(&pool, &"11".repeat(32)).await.unwrap();
        assert!(pending_data_migrations(&pool).await.unwrap().is_empty());
        pool.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
