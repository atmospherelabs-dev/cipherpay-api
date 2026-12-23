use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

const PL_COLUMNS: &str = "id, merchant_id, price_id, slug, name, success_url, metadata, active, total_created, mode, donation_config, total_raised, created_at, campaign_address_hex, campaign_diversifier_index, campaign_address_ua, total_raised_zatoshis, listed";

pub const PL_COLUMNS_PUB: &str = PL_COLUMNS;

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PaymentLink {
    pub id: String,
    pub merchant_id: String,
    pub price_id: Option<String>,
    pub slug: String,
    pub name: Option<String>,
    pub success_url: Option<String>,
    pub metadata: Option<String>,
    pub active: i32,
    pub total_created: i32,
    pub mode: String,
    pub donation_config: Option<String>,
    pub total_raised: i64,
    pub created_at: String,
    pub campaign_address_hex: Option<String>,
    pub campaign_diversifier_index: Option<i64>,
    pub campaign_address_ua: Option<String>,
    pub total_raised_zatoshis: i64,
    pub listed: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DonationConfig {
    pub mission: Option<String>,
    pub thank_you: Option<String>,
    pub suggested_amounts: Option<Vec<i64>>,
    pub currency: String,
    pub min_amount: Option<i64>,
    pub max_amount: Option<i64>,
    pub campaign_name: Option<String>,
    pub campaign_goal: Option<i64>,
    pub cover_image_url: Option<String>,
    pub cover_image_position: Option<String>,
    pub contact_email: Option<String>,
    pub website_url: Option<String>,
    pub social_share_text: Option<String>,
}

impl DonationConfig {
    pub fn effective_min(&self) -> i64 {
        self.min_amount.unwrap_or(100) // $1 in cents
    }

    pub fn effective_max(&self) -> i64 {
        self.max_amount.unwrap_or(1_000_000) // $10,000 in cents
    }
}

#[derive(Debug, Deserialize)]
pub struct CreatePaymentLinkRequest {
    pub price_id: String,
    pub name: Option<String>,
    pub success_url: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct CreateDonationLinkRequest {
    pub name: String,
    pub mission: Option<String>,
    pub thank_you: Option<String>,
    pub suggested_amounts: Option<Vec<i64>>,
    pub currency: Option<String>,
    pub min_amount: Option<i64>,
    pub max_amount: Option<i64>,
    pub campaign_name: Option<String>,
    pub campaign_goal: Option<i64>,
    pub cover_image_url: Option<String>,
    pub cover_image_position: Option<String>,
    pub contact_email: Option<String>,
    pub website_url: Option<String>,
    pub social_share_text: Option<String>,
    pub success_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdatePaymentLinkRequest {
    pub name: Option<String>,
    pub success_url: Option<String>,
    pub active: Option<bool>,
    pub metadata: Option<serde_json::Value>,
    pub donation_config: Option<DonationConfig>,
    pub listed: Option<bool>,
}

impl PaymentLink {
    pub fn metadata_json(&self) -> Option<serde_json::Value> {
        self.metadata
            .as_ref()
            .and_then(|m| serde_json::from_str(m).ok())
    }

    pub fn donation_config_parsed(&self) -> Option<DonationConfig> {
        self.donation_config
            .as_ref()
            .and_then(|c| serde_json::from_str(c).ok())
    }

    pub fn is_donation(&self) -> bool {
        self.mode == "donation"
    }
}

fn generate_slug() -> String {
    let id = Uuid::new_v4().to_string().replace('-', "");
    format!("pl_{}", &id[..12])
}

fn slugify(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

const RESERVED_SLUGS: &[&str] = &[
    "paypal",
    "stripe",
    "gofundme",
    "venmo",
    "cashapp",
    "zelle",
    "unicef",
    "redcross",
    "red-cross",
    "who",
    "unhcr",
    "bitcoin",
    "ethereum",
    "coinbase",
    "binance",
    "admin",
    "api",
    "login",
    "dashboard",
    "settings",
    "cipherpay",
    "cipherscan",
    "atmosphere",
    "atmospherelabs",
];

fn is_slug_reserved(slug: &str) -> bool {
    RESERVED_SLUGS
        .iter()
        .any(|r| slug == *r || slug.starts_with(&format!("{}-", r)))
}

async fn generate_donation_slug(pool: &SqlitePool, name: &str) -> anyhow::Result<String> {
    let base = slugify(name);
    if base.is_empty() || base.len() < 3 {
        return Ok(generate_slug());
    }

    let base = if base.len() > 60 {
        base[..60].trim_end_matches('-').to_string()
    } else {
        base
    };

    if is_slug_reserved(&base) {
        anyhow::bail!("This campaign name is not allowed — it conflicts with a reserved name");
    }

    let existing: Option<(String,)> = sqlx::query_as("SELECT id FROM payment_links WHERE slug = ?")
        .bind(&base)
        .fetch_optional(pool)
        .await?;

    if existing.is_none() {
        return Ok(base);
    }

    for i in 2..=99 {
        let candidate = format!("{}-{}", base, i);
        let exists: Option<(String,)> =
            sqlx::query_as("SELECT id FROM payment_links WHERE slug = ?")
                .bind(&candidate)
                .fetch_optional(pool)
                .await?;
        if exists.is_none() {
            return Ok(candidate);
        }
    }

    Ok(generate_slug())
}

pub async fn create_payment_link(
    pool: &SqlitePool,
    merchant_id: &str,
    req: &CreatePaymentLinkRequest,
) -> anyhow::Result<PaymentLink> {
    let price = crate::prices::get_price(pool, &req.price_id).await?;
    let price = match price {
        Some(p) if p.active == 1 => p,
        Some(_) => anyhow::bail!("Price is not active"),
        None => anyhow::bail!("Price not found"),
    };

    let product = match crate::products::get_product(pool, &price.product_id).await? {
        Some(p) if p.merchant_id == merchant_id && p.active == 1 => p,
        Some(p) if p.merchant_id != merchant_id => {
            anyhow::bail!("Price does not belong to this merchant")
        }
        Some(_) => anyhow::bail!("Product is not active"),
        None => anyhow::bail!("Product not found"),
    };

    if let Some(ref url) = req.success_url {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            anyhow::bail!("success_url must be a valid HTTP(S) URL");
        }
    }

    let id = Uuid::new_v4().to_string();
    let slug = generate_slug();
    let metadata_json = req
        .metadata
        .as_ref()
        .map(|m| serde_json::to_string(m).unwrap_or_default());
    let display_name = match &req.name {
        Some(n) if !n.is_empty() => n.clone(),
        _ => product.name.clone(),
    };

    sqlx::query(
        "INSERT INTO payment_links (id, merchant_id, price_id, slug, name, success_url, metadata, mode)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'payment')"
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(&req.price_id)
    .bind(&slug)
    .bind(&display_name)
    .bind(&req.success_url)
    .bind(&metadata_json)
    .execute(pool)
    .await?;

    tracing::info!(link_id = %id, slug = %slug, "Payment link created");

    get_payment_link(pool, &id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Payment link not found after insert"))
}

pub async fn create_donation_link(
    pool: &SqlitePool,
    merchant_id: &str,
    merchant_ufvk: &str,
    req: &CreateDonationLinkRequest,
) -> anyhow::Result<PaymentLink> {
    if req.name.trim().is_empty() {
        anyhow::bail!("name is required for donation links");
    }

    if let Some(ref url) = req.cover_image_url {
        if !url.starts_with("https://") {
            anyhow::bail!("cover_image_url must be an HTTPS URL");
        }
    }
    if let Some(ref url) = req.website_url {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            anyhow::bail!("website_url must be a valid HTTP(S) URL");
        }
    }
    if let Some(ref url) = req.success_url {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            anyhow::bail!("success_url must be a valid HTTP(S) URL");
        }
    }

    let config = DonationConfig {
        mission: req.mission.clone(),
        thank_you: req.thank_you.clone(),
        suggested_amounts: req.suggested_amounts.clone(),
        currency: req.currency.clone().unwrap_or_else(|| "USD".to_string()),
        min_amount: req.min_amount,
        max_amount: req.max_amount,
        campaign_name: req.campaign_name.clone(),
        campaign_goal: req.campaign_goal,
        cover_image_url: req.cover_image_url.clone(),
        cover_image_position: req.cover_image_position.clone(),
        contact_email: req.contact_email.clone(),
        website_url: req.website_url.clone(),
        social_share_text: req.social_share_text.clone(),
    };

    let config_json = serde_json::to_string(&config)?;
    let id = Uuid::new_v4().to_string();
    let slug_source = req.campaign_name.as_deref().unwrap_or(&req.name);
    let slug = generate_donation_slug(pool, slug_source).await?;

    let div_index = crate::merchants::next_diversifier_index(pool, merchant_id).await?;
    let derived = crate::addresses::derive_invoice_address(merchant_ufvk, div_index)?;

    sqlx::query(
        "INSERT INTO payment_links (id, merchant_id, slug, name, success_url, mode, donation_config, campaign_address_hex, campaign_diversifier_index, campaign_address_ua)
         VALUES (?, ?, ?, ?, ?, 'donation', ?, ?, ?, ?)"
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(&slug)
    .bind(req.name.trim())
    .bind(&req.success_url)
    .bind(&config_json)
    .bind(&derived.orchard_receiver_hex)
    .bind(div_index as i64)
    .bind(&derived.ua_string)
    .execute(pool)
    .await?;

    tracing::info!(link_id = %id, slug = %slug, campaign_address = %derived.orchard_receiver_hex, "Donation link created with campaign catch-all address");

    get_payment_link(pool, &id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Donation link not found after insert"))
}

pub async fn get_payment_link(pool: &SqlitePool, id: &str) -> anyhow::Result<Option<PaymentLink>> {
    let query = format!("SELECT {} FROM payment_links WHERE id = ?", PL_COLUMNS);
    let row = sqlx::query_as::<_, PaymentLink>(sqlx::AssertSqlSafe(query))
        .bind(id)
        .fetch_optional(pool)
        .await?;

    Ok(row)
}

pub async fn get_by_slug(pool: &SqlitePool, slug: &str) -> anyhow::Result<Option<PaymentLink>> {
    let query = format!("SELECT {} FROM payment_links WHERE slug = ?", PL_COLUMNS);
    let row = sqlx::query_as::<_, PaymentLink>(sqlx::AssertSqlSafe(query))
        .bind(slug)
        .fetch_optional(pool)
        .await?;

    Ok(row)
}

pub async fn list_payment_links(
    pool: &SqlitePool,
    merchant_id: &str,
) -> anyhow::Result<Vec<PaymentLink>> {
    let query = format!(
        "SELECT {} FROM payment_links WHERE merchant_id = ? ORDER BY created_at DESC",
        PL_COLUMNS
    );
    let rows = sqlx::query_as::<_, PaymentLink>(sqlx::AssertSqlSafe(query))
        .bind(merchant_id)
        .fetch_all(pool)
        .await?;

    Ok(rows)
}

pub async fn update_payment_link(
    pool: &SqlitePool,
    id: &str,
    merchant_id: &str,
    req: &UpdatePaymentLinkRequest,
) -> anyhow::Result<Option<PaymentLink>> {
    let existing = match get_payment_link(pool, id).await? {
        Some(pl) if pl.merchant_id == merchant_id => pl,
        Some(_) => anyhow::bail!("Payment link does not belong to this merchant"),
        None => return Ok(None),
    };

    if let Some(ref url) = req.success_url {
        if !url.is_empty() && !url.starts_with("https://") && !url.starts_with("http://") {
            anyhow::bail!("success_url must be a valid HTTP(S) URL");
        }
    }

    let name = req
        .name
        .as_deref()
        .unwrap_or(existing.name.as_deref().unwrap_or(""));
    let success_url = req.success_url.as_ref().or(existing.success_url.as_ref());
    let active = req
        .active
        .map(|a| if a { 1 } else { 0 })
        .unwrap_or(existing.active);
    let metadata_json = req
        .metadata
        .as_ref()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .or(existing.metadata);

    let listed = req
        .listed
        .map(|l| if l { 1 } else { 0 })
        .unwrap_or(existing.listed);

    let donation_config_json = if existing.mode == "donation" {
        match (&req.donation_config, &existing.donation_config) {
            (Some(updates), Some(existing_json)) => {
                let mut base: DonationConfig =
                    serde_json::from_str(existing_json).unwrap_or(DonationConfig {
                        mission: None,
                        thank_you: None,
                        suggested_amounts: None,
                        currency: "USD".to_string(),
                        min_amount: None,
                        max_amount: None,
                        campaign_name: None,
                        campaign_goal: None,
                        cover_image_url: None,
                        cover_image_position: None,
                        contact_email: None,
                        website_url: None,
                        social_share_text: None,
                    });
                if updates.mission.is_some() {
                    base.mission = updates.mission.clone();
                }
                if updates.thank_you.is_some() {
                    base.thank_you = updates.thank_you.clone();
                }
                if updates.suggested_amounts.is_some() {
                    base.suggested_amounts = updates.suggested_amounts.clone();
                }
                if updates.min_amount.is_some() {
                    base.min_amount = updates.min_amount;
                }
                if updates.max_amount.is_some() {
                    base.max_amount = updates.max_amount;
                }
                if updates.campaign_name.is_some() {
                    base.campaign_name = updates.campaign_name.clone();
                }
                if updates.campaign_goal.is_some() {
                    base.campaign_goal = updates.campaign_goal;
                }
                if updates.cover_image_url.is_some() {
                    base.cover_image_url = updates.cover_image_url.clone();
                }
                if updates.cover_image_position.is_some() {
                    base.cover_image_position = updates.cover_image_position.clone();
                }
                if updates.contact_email.is_some() {
                    base.contact_email = updates.contact_email.clone();
                }
                if updates.website_url.is_some() {
                    base.website_url = updates.website_url.clone();
                }
                if updates.social_share_text.is_some() {
                    base.social_share_text = updates.social_share_text.clone();
                }
                Some(serde_json::to_string(&base).unwrap_or_default())
            }
            (Some(dc), None) => Some(serde_json::to_string(dc).unwrap_or_default()),
            (None, existing_dc) => existing_dc.clone(),
        }
    } else {
        existing.donation_config
    };

    sqlx::query(
        "UPDATE payment_links SET name = ?, success_url = ?, active = ?, metadata = ?, donation_config = ?, listed = ?
         WHERE id = ? AND merchant_id = ?"
    )
    .bind(name)
    .bind(success_url)
    .bind(active)
    .bind(&metadata_json)
    .bind(&donation_config_json)
    .bind(listed)
    .bind(id)
    .bind(merchant_id)
    .execute(pool)
    .await?;

    tracing::info!(link_id = %id, "Payment link updated");
    get_payment_link(pool, id).await
}

pub async fn delete_payment_link(
    pool: &SqlitePool,
    id: &str,
    merchant_id: &str,
) -> anyhow::Result<bool> {
    let result = sqlx::query("DELETE FROM payment_links WHERE id = ? AND merchant_id = ?")
        .bind(id)
        .bind(merchant_id)
        .execute(pool)
        .await?;

    if result.rows_affected() > 0 {
        tracing::info!(link_id = %id, "Payment link deleted");
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Atomically increment total_created counter for tracking
pub async fn increment_created(pool: &SqlitePool, id: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE payment_links SET total_created = total_created + 1 WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically increment total_raised by fiat cents and zatoshis.
pub async fn increment_raised(
    executor: impl sqlx::SqliteExecutor<'_>,
    id: &str,
    amount_cents: i64,
    zatoshis: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE payment_links SET total_raised = total_raised + ?, total_raised_zatoshis = total_raised_zatoshis + ? WHERE id = ?"
    )
    .bind(amount_cents)
    .bind(zatoshis)
    .bind(id)
    .execute(executor)
    .await?;
    tracing::info!(link_id = %id, amount_cents, zatoshis, "Campaign total_raised incremented");
    Ok(())
}

/// Compact struct for scanner to match unmatched payments against campaign catch-all addresses.
#[derive(Debug, Clone)]
pub struct CampaignAddress {
    pub link_id: String,
    pub merchant_id: String,
    pub campaign_address_hex: String,
    pub currency: String,
    pub created_at: String,
}

/// Load all active donation campaigns that have a catch-all address.
pub async fn get_active_campaign_addresses(pool: &SqlitePool) -> anyhow::Result<Vec<CampaignAddress>> {
    let rows: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, merchant_id, campaign_address_hex, donation_config, created_at FROM payment_links
         WHERE mode = 'donation' AND active = 1 AND campaign_address_hex IS NOT NULL"
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(|(id, mid, addr, config_json, created)| {
        let currency = config_json
            .and_then(|c| serde_json::from_str::<DonationConfig>(&c).ok())
            .map(|c| c.currency)
            .unwrap_or_else(|| "USD".to_string());
        CampaignAddress {
            link_id: id,
            merchant_id: mid,
            campaign_address_hex: addr,
            currency,
            created_at: created,
        }
    }).collect())
}

/// Record a direct (off-invoice) donation and atomically increment campaign total.
/// Idempotent on (txid, link_id), so a retried block batch does not count twice.
pub async fn record_campaign_donation(
    pool: &SqlitePool,
    link_id: &str,
    txid: &str,
    zatoshis: i64,
    fiat_cents: i64,
    currency: &str,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let id = Uuid::new_v4().to_string();
    let result = sqlx::query(
        "INSERT OR IGNORE INTO campaign_donations (id, link_id, txid, zatoshis, fiat_cents, currency)
         VALUES (?, ?, ?, ?, ?, ?)"
    )
    .bind(&id)
    .bind(link_id)
    .bind(txid)
    .bind(zatoshis)
    .bind(fiat_cents)
    .bind(currency)
    .execute(&mut *tx)
    .await?;

    if result.rows_affected() > 0 {
        increment_raised(&mut *tx, link_id, fiat_cents, zatoshis).await?;
        tx.commit().await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod donation_total_tests {
    use super::*;

    /// A donation that was recorded but not added to the total would never be added
    /// later, because the duplicate check skips it.
    #[tokio::test]
    async fn donation_is_not_kept_when_the_total_update_fails() {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        sqlx::query("INSERT INTO payment_links (id, merchant_id, slug, mode) VALUES ('l', 'm', 'l', 'donation')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER fail BEFORE UPDATE ON payment_links BEGIN SELECT RAISE(ABORT, 'test failure'); END")
            .execute(&pool)
            .await
            .unwrap();
        assert!(record_campaign_donation(&pool, "l", "tx", 500, 10, "USD").await.is_err());
        sqlx::query("DROP TRIGGER fail").execute(&pool).await.unwrap();
        assert!(record_campaign_donation(&pool, "l", "tx", 500, 10, "USD").await.unwrap());
        assert!(!record_campaign_donation(&pool, "l", "tx", 500, 10, "USD").await.unwrap());
        let raised: (i64, i64) =
            sqlx::query_as("SELECT total_raised, total_raised_zatoshis FROM payment_links")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(raised, (10, 500));
    }
}
