use std::env;

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub cipherscan_api_url: String,
    pub network: String,
    pub api_host: String,
    pub api_port: u16,
    pub mempool_poll_interval_secs: u64,
    pub block_poll_interval_secs: u64,
    #[allow(dead_code)]
    pub encryption_key: String,
    pub invoice_expiry_minutes: i64,
    /// Blocks an invoice payment needs before it is `confirmed`.
    pub invoice_confirmations: u64,
    #[allow(dead_code)]
    pub data_purge_days: i64,
    pub coingecko_api_url: String,
    pub price_cache_secs: u64,
    pub allowed_origins: Vec<String>,
    pub cookie_domain: Option<String>,
    pub frontend_url: Option<String>,
    pub smtp_pass: Option<String>,
    pub smtp_from: Option<String>,
    pub fee_ufvk: Option<String>,
    pub fee_address: Option<String>,
    pub fee_rate: f64,
    pub billing_cycle_days_new: i64,
    pub billing_cycle_days_standard: i64,
    pub admin_key: Option<String>,
    pub cipherscan_service_key: Option<String>,
    pub checkout_service_key: Option<String>,
    pub webauthn_rp_id: String,
    pub webauthn_rp_origin: String,
    /// Referral program (codes, applying a code, billing summary). Off unless
    /// REFERRALS_ENABLED=true; fee-policy tables and migrations run either way.
    pub referrals_enabled: bool,
    /// SHA-256 hashes of decoy API keys (see `api_keys::decoy`). Empty = off.
    pub decoy_api_key_hashes: Vec<String>,
    /// Operator alert URL; the URL-encoded message is appended to it.
    pub alert_webhook: Option<String>,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let network = env::var("NETWORK").unwrap_or_else(|_| "testnet".into());
        let api_url = env::var("ZECBLOCK_API_URL")
            .or_else(|_| env::var("CIPHERSCAN_API_URL"))
            .unwrap_or_else(|_| default_explorer_url(&network).into());
        Ok(Self {
            referrals_enabled: flag_enabled(env::var("REFERRALS_ENABLED").ok().as_deref()),
            decoy_api_key_hashes: env::var("DECOY_API_KEY_HASHES")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            alert_webhook: env::var("ALERT_WEBHOOK").ok().filter(|s| !s.is_empty()),
            database_url: env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:cipherpay.db".into()),
            cipherscan_api_url: api_url.trim_end_matches('/').to_string(),
            network,
            api_host: env::var("API_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            api_port: env::var("API_PORT")
                .unwrap_or_else(|_| "3080".into())
                .parse()?,
            mempool_poll_interval_secs: env::var("MEMPOOL_POLL_INTERVAL_SECS")
                .unwrap_or_else(|_| "5".into())
                .parse()?,
            block_poll_interval_secs: env::var("BLOCK_POLL_INTERVAL_SECS")
                .unwrap_or_else(|_| "15".into())
                .parse()?,
            encryption_key: env::var("ENCRYPTION_KEY").unwrap_or_default(),
            invoice_expiry_minutes: env::var("INVOICE_EXPIRY_MINUTES")
                .unwrap_or_else(|_| "30".into())
                .parse()?,
            invoice_confirmations: env::var("INVOICE_CONFIRMATIONS")
                .unwrap_or_else(|_| "3".into())
                .parse()?,
            data_purge_days: env::var("DATA_PURGE_DAYS")
                .unwrap_or_else(|_| "30".into())
                .parse()?,
            coingecko_api_url: env::var("COINGECKO_API_URL")
                .unwrap_or_else(|_| "https://api.coingecko.com/api/v3".into()),
            price_cache_secs: env::var("PRICE_CACHE_SECS")
                .unwrap_or_else(|_| "300".into())
                .parse()?,
            allowed_origins: env::var("ALLOWED_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            cookie_domain: env::var("COOKIE_DOMAIN").ok().filter(|s| !s.is_empty()),
            frontend_url: env::var("FRONTEND_URL").ok().filter(|s| !s.is_empty()),
            smtp_pass: env::var("SMTP_PASS").ok().filter(|s| !s.is_empty()),
            smtp_from: env::var("SMTP_FROM").ok().filter(|s| !s.is_empty()),
            fee_ufvk: env::var("FEE_UFVK").ok().filter(|s| !s.is_empty()),
            fee_address: env::var("FEE_ADDRESS").ok().filter(|s| !s.is_empty()),
            fee_rate: env::var("FEE_RATE")
                .unwrap_or_else(|_| "0.01".into())
                .parse()?,
            billing_cycle_days_new: env::var("BILLING_CYCLE_DAYS_NEW")
                .unwrap_or_else(|_| "7".into())
                .parse()?,
            billing_cycle_days_standard: env::var("BILLING_CYCLE_DAYS_STANDARD")
                .unwrap_or_else(|_| "30".into())
                .parse()?,
            admin_key: env::var("ADMIN_KEY").ok().filter(|s| !s.is_empty()),
            cipherscan_service_key: env::var("ZECBLOCK_SERVICE_KEY")
                .or_else(|_| env::var("CIPHERSCAN_SERVICE_KEY"))
                .ok()
                .filter(|s| !s.is_empty()),
            checkout_service_key: env::var("CHECKOUT_SERVICE_KEY")
                .ok()
                .filter(|s| !s.is_empty()),
            webauthn_rp_id: env::var("WEBAUTHN_RP_ID").unwrap_or_else(|_| "localhost".into()),
            webauthn_rp_origin: env::var("WEBAUTHN_RP_ORIGIN").unwrap_or_else(|_| {
                // Derive from FRONTEND_URL if set, otherwise default to localhost
                env::var("FRONTEND_URL")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "http://localhost:3001".into())
            }),
        })
    }

    pub fn is_testnet(&self) -> bool {
        self.network == "testnet"
    }

    pub fn smtp_configured(&self) -> bool {
        self.smtp_from.is_some() && self.smtp_pass.is_some()
    }

    pub fn fee_enabled(&self) -> bool {
        self.fee_address.is_some() && self.fee_ufvk.is_some() && self.fee_rate > 0.0
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=100).contains(&self.invoice_confirmations) {
            anyhow::bail!("INVOICE_CONFIRMATIONS must be between 1 and 100");
        }
        if !self.is_testnet() && self.encryption_key.is_empty() {
            anyhow::bail!(
                "ENCRYPTION_KEY is required in production (mainnet). Set a 64-char hex key."
            );
        }
        if !self.is_testnet() && self.allowed_origins.is_empty() {
            anyhow::bail!(
                "ALLOWED_ORIGINS is required in production (mainnet). Set comma-separated origins, e.g. https://cipherpay.app,https://www.cipherpay.app"
            );
        }
        Ok(())
    }
}

fn default_explorer_url(network: &str) -> &'static str {
    if network == "testnet" {
        "https://api.testnet.zecblock.com"
    } else {
        "https://api.zecblock.com"
    }
}

#[cfg(test)]
mod tests {
    use super::default_explorer_url;

    #[test]
    fn explorer_defaults_follow_network() {
        assert_eq!(
            default_explorer_url("testnet"),
            "https://api.testnet.zecblock.com"
        );
        assert_eq!(default_explorer_url("mainnet"), "https://api.zecblock.com");
    }
}

fn flag_enabled(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "TRUE" | "yes"))
}

#[cfg(test)]
mod flag_tests {
    use super::flag_enabled;

    #[test]
    fn referrals_flag_defaults_off() {
        assert!(!flag_enabled(None));
        assert!(!flag_enabled(Some("")));
        assert!(!flag_enabled(Some("false")));
        assert!(flag_enabled(Some("true")));
        assert!(flag_enabled(Some(" 1 ")));
    }
}
