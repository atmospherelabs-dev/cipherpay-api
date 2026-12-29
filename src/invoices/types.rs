use serde::{Deserialize, Serialize};
use sqlx::FromRow;

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Invoice {
    pub id: String,
    pub merchant_id: String,
    pub memo_code: String,
    pub product_id: Option<String>,
    pub product_name: Option<String>,
    pub size: Option<String>,
    pub price_eur: f64,
    pub price_usd: Option<f64>,
    pub currency: Option<String>,
    pub price_zec: f64,
    pub zec_rate_at_creation: f64,
    pub amount: Option<f64>,
    pub price_id: Option<String>,
    pub payment_address: String,
    pub zcash_uri: String,
    pub merchant_name: Option<String>,
    pub refund_address: Option<String>,
    pub status: String,
    pub detected_txid: Option<String>,
    pub detected_at: Option<String>,
    pub confirmed_at: Option<String>,
    pub refunded_at: Option<String>,
    pub refund_txid: Option<String>,
    pub expires_at: String,
    pub purge_after: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing)]
    pub orchard_receiver_hex: Option<String>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub diversifier_index: Option<i64>,
    #[serde(default)]
    #[sqlx(default)]
    pub exact_payment: bool,
    pub price_zatoshis: i64,
    pub received_zatoshis: i64,
    pub subscription_id: Option<String>,
    pub payment_link_id: Option<String>,
    pub is_donation: i32,
    pub campaign_counted: i32,
    pub confirmed_rate: Option<f64>,
    pub confirmed_fiat_amount: Option<f64>,
    /// Set when the merchant cancelled the invoice. Its status is `expired`, and unlike
    /// other expired invoices it can never be reopened.
    #[sqlx(default)]
    pub cancelled_at: Option<String>,
    /// The merchant's own order or sale number.
    #[sqlx(default)]
    pub external_reference: Option<String>,
    #[sqlx(default)]
    pub register_id: Option<String>,
    /// Confirmations this invoice waits for, if not the server's setting.
    #[serde(skip_serializing)]
    #[sqlx(default)]
    pub required_confirmations: Option<i64>,
    /// Received after the invoice closed, and so not counted as paid.
    #[serde(default)]
    #[sqlx(default)]
    pub late_zatoshis: i64,
}

#[derive(Debug, Serialize, FromRow)]
pub struct InvoiceStatus {
    #[sqlx(rename = "id")]
    pub invoice_id: String,
    pub status: String,
    pub detected_txid: Option<String>,
    pub received_zatoshis: i64,
    pub price_zatoshis: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CreateInvoiceRequest {
    pub product_id: Option<String>,
    pub price_id: Option<String>,
    pub product_name: Option<String>,
    pub size: Option<String>,
    #[serde(alias = "price_eur")]
    pub amount: f64,
    pub currency: Option<String>,
    pub refund_address: Option<String>,
    /// The merchant's own order or sale number.
    pub reference: Option<String>,
}

/// Set by the server, never by the request body.
#[derive(Debug, Default)]
pub struct InvoiceOptions {
    pub idempotency_key: Option<String>,
    pub register_id: Option<String>,
    pub required_confirmations: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Cancelled now or earlier.
    Cancelled,
    /// Paid, part paid, expired or never opened: nothing was changed.
    NotOpen,
}

#[derive(Debug, Serialize)]
pub struct CreateInvoiceResponse {
    pub checkout_token: String,
    pub invoice_id: String,
    pub memo_code: String,
    pub amount: f64,
    pub currency: String,
    pub price_eur: f64,
    pub price_usd: f64,
    pub price_zec: f64,
    pub zec_rate: f64,
    pub price_id: Option<String>,
    pub payment_address: String,
    pub zcash_uri: String,
    pub expires_at: String,
    /// For devices whose own clock may be wrong.
    pub seconds_left: i64,
    pub status: String,
    pub reference: Option<String>,
}

pub struct FeeConfig {
    pub fee_address: String,
    pub fee_rate: f64,
}

impl Invoice {
    pub fn minimum_payment_zatoshis(&self) -> i64 {
        if self.exact_payment {
            self.price_zatoshis
        } else {
            (self.price_zatoshis as f64 * crate::scanner::decrypt::SLIPPAGE_TOLERANCE) as i64
        }
    }
}
