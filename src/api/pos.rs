use crate::timefmt::TimestampExt;
use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::merchants;

const POS_SESSION_HOURS: i64 = 4;

/// Wrong PINs per address: 5 at once, then one every 10 seconds. A PIN has only 10,000 values.
static GUESSES: LazyLock<Guesses> = LazyLock::new(Guesses::default);
const GUESS_BURST: u32 = 5;
const GUESS_EVERY: Duration = Duration::from_secs(10);

/// When each address will have no wrong PIN left counted against it.
#[derive(Default)]
struct Guesses(Mutex<HashMap<IpAddr, Instant>>);

impl Guesses {
    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, Instant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counted before the PIN is checked, so guesses sent together cannot slip through.
    fn take(&self, ip: IpAddr, now: Instant) -> bool {
        let mut clear_at = self.lock();
        if clear_at.len() > 1000 {
            clear_at.retain(|_, at| *at > now);
        }
        let next = clear_at.get(&ip).map_or(now, |at| (*at).max(now)) + GUESS_EVERY;
        let allowed = next <= now + GUESS_EVERY * GUESS_BURST;
        if allowed {
            clear_at.insert(ip, next);
        }
        allowed
    }

    /// The PIN was right: this attempt does not count. Earlier wrong ones still do.
    fn give_back(&self, ip: IpAddr) {
        if let Some(at) = self.lock().get_mut(&ip) {
            *at -= GUESS_EVERY;
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SetPinRequest {
    pub pin: String,
}

#[derive(Debug, Deserialize)]
pub struct VerifyPinRequest {
    pub pin: String,
    pub merchant_id: Option<String>,
}

/// PUT /api/merchants/me/pos-pin — set or change POS PIN (requires full dashboard auth)
pub async fn set_pin(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    body: web::Json<SetPinRequest>,
) -> HttpResponse {
    let merchant = match super::auth::resolve_full_session(&req, &pool).await {
        Some(m) => m,
        None => return super::auth::not_authenticated_response(),
    };

    if body.pin.is_empty() {
        // Remove PIN
        if let Err(e) = sqlx::query("UPDATE merchants SET pos_pin_hash = NULL WHERE id = ?")
            .bind(&merchant.id)
            .execute(pool.get_ref())
            .await
        {
            tracing::error!(error = %e, "Failed to remove POS PIN");
            return HttpResponse::InternalServerError().json(serde_json::json!({
                "error": "Failed to update PIN"
            }));
        }
        return HttpResponse::Ok().json(serde_json::json!({ "status": "removed" }));
    }

    if body.pin.len() != 4 || !body.pin.chars().all(|c| c.is_ascii_digit()) {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "error": "PIN must be exactly 4 digits"
        }));
    }

    let hash = merchants::hash_key(&body.pin);

    if let Err(e) = sqlx::query("UPDATE merchants SET pos_pin_hash = ? WHERE id = ?")
        .bind(&hash)
        .bind(&merchant.id)
        .execute(pool.get_ref())
        .await
    {
        tracing::error!(error = %e, "Failed to set POS PIN");
        return HttpResponse::InternalServerError().json(serde_json::json!({
            "error": "Failed to update PIN"
        }));
    }

    HttpResponse::Ok().json(serde_json::json!({ "status": "set" }))
}

/// GET /api/merchants/me/pos-pin — check if POS PIN is set (requires dashboard auth)
pub async fn has_pin(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
) -> HttpResponse {
    let merchant = match super::auth::resolve_session(&req, &pool).await {
        Some(m) => m,
        None => return super::auth::not_authenticated_response(),
    };

    let has_pin: bool = sqlx::query_scalar::<_, Option<String>>(
        "SELECT pos_pin_hash FROM merchants WHERE id = ?",
    )
    .bind(&merchant.id)
    .fetch_optional(pool.get_ref())
    .await
    .ok()
    .flatten()
    .flatten()
    .map(|h| !h.is_empty())
    .unwrap_or(false);

    HttpResponse::Ok().json(serde_json::json!({ "has_pin": has_pin }))
}

/// POST /api/auth/pos-session — verify POS PIN and create scoped session
pub async fn create_pos_session(
    req: HttpRequest,
    pool: web::Data<SqlitePool>,
    config: web::Data<Config>,
    body: web::Json<VerifyPinRequest>,
) -> HttpResponse {
    if body.pin.len() != 4 || !body.pin.chars().all(|c| c.is_ascii_digit()) {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "error": "PIN must be 4 digits"
        }));
    }

    let ip = super::client_ip::client_bucket(&req);
    if !GUESSES.take(ip, Instant::now()) {
        return HttpResponse::TooManyRequests()
            .insert_header(("Retry-After", GUESS_EVERY.as_secs().to_string()))
            .json(serde_json::json!({ "error": "Too many wrong PINs. Wait 10 seconds." }));
    }

    // Identify the merchant: either from an existing dashboard session
    // or from the merchant_id provided by the device (set during POS setup).
    let merchant = if let Some(m) = super::auth::resolve_session(&req, &pool).await {
        m
    } else {
        let mid = match &body.merchant_id {
            Some(id) if !id.is_empty() => id.clone(),
            _ => {
                return HttpResponse::BadRequest().json(serde_json::json!({
                    "error": "merchant_id is required for standalone POS login"
                }));
            }
        };

        match merchants::get_merchant_by_id(pool.get_ref(), &mid, &config.encryption_key).await {
            Ok(Some(m)) => m,
            _ => {
                return HttpResponse::Unauthorized().json(serde_json::json!({
                    "error": "Invalid PIN"
                }));
            }
        }
    };

    // If merchant has a PIN set, verify it. If no PIN is set,
    // fall through only if they have a valid dashboard session.
    let stored_hash: Option<String> = sqlx::query_scalar(
        "SELECT pos_pin_hash FROM merchants WHERE id = ?",
    )
    .bind(&merchant.id)
    .fetch_optional(pool.get_ref())
    .await
    .ok()
    .flatten();

    match stored_hash {
        Some(ref h) if !h.is_empty() => {
            let pin_hash = merchants::hash_key(&body.pin);
            if pin_hash != *h {
                return HttpResponse::Unauthorized().json(serde_json::json!({
                    "error": "Invalid PIN"
                }));
            }
        }
        _ => {
            // No PIN set: only allow if caller has a full dashboard session
            if super::auth::resolve_session(&req, &pool).await.is_none() {
                return HttpResponse::BadRequest().json(serde_json::json!({
                    "error": "pos_pin_not_set"
                }));
            }
        }
    }

    GUESSES.give_back(ip);

    // Create a POS-scoped session
    let session_id = uuid::Uuid::new_v4().to_string();
    let expires_at = (crate::timefmt::now() + crate::timefmt::Duration::hours(POS_SESSION_HOURS))
        .format_z();

    if let Err(e) = sqlx::query(
        "INSERT INTO sessions (id, merchant_id, expires_at, pos_scoped) VALUES (?, ?, ?, 1)",
    )
    .bind(&session_id)
    .bind(&merchant.id)
    .bind(&expires_at)
    .execute(pool.get_ref())
    .await
    {
        tracing::error!(error = %e, "Failed to create POS session");
        return HttpResponse::InternalServerError().json(serde_json::json!({
            "error": "Failed to create session"
        }));
    }

    let cookie = super::auth::build_pos_cookie(&session_id, &config, false);

    HttpResponse::Ok().cookie(cookie).json(serde_json::json!({
        "merchant_id": merchant.id,
        "merchant_name": merchant.name,
        "pos_scoped": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test, App};

    macro_rules! app {
        ($pool:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new($pool.clone()))
                    .app_data(web::Data::new(crate::scanner::test_config("http://127.0.0.1:9".into())))
                    .configure(crate::api::configure),
            )
            .await
        };
    }

    macro_rules! sign_in {
        ($app:expr, $ip:expr, $merchant:expr, $pin:expr) => {{
            let req = test::TestRequest::post()
                .uri("/api/auth/pos-session")
                .peer_addr(format!("{}:1", $ip).parse().unwrap())
                .set_json(serde_json::json!({ "merchant_id": $merchant, "pin": $pin }))
                .to_request();
            test::call_service(&$app, req).await.status().as_u16()
        }};
    }

    async fn shop() -> SqlitePool {
        let pool = crate::repair_tests::pool().await;
        for id in ["m", "other"] {
            crate::repair_tests::merchant(&pool, id).await;
        }
        sqlx::query("UPDATE merchants SET pos_pin_hash = ?")
            .bind(merchants::hash_key("4821"))
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[actix_web::test]
    async fn busy_tills_sign_in_but_wrong_pins_stay_limited() {
        let pool = shop().await;
        let app = app!(pool);
        for _ in 0..20 {
            assert_eq!(sign_in!(app, "203.0.113.1", "m", "4821"), 200);
        }

        // Right PINs in between neither use up nor reset the wrong ones, and another shop or an
        // unknown one does not give more.
        for (merchant, pin) in [("m", "0000"), ("m", "0001"), ("other", "0002"), ("nobody", "0003"), ("m", "0004")] {
            assert_eq!(sign_in!(app, "203.0.113.2", merchant, pin), 401);
            if pin != "0004" {
                assert_eq!(sign_in!(app, "203.0.113.2", "m", "4821"), 200);
            }
        }
        // Not even the right PIN is told apart any more.
        assert_eq!(sign_in!(app, "203.0.113.2", "m", "0005"), 429);
        assert_eq!(sign_in!(app, "203.0.113.2", "m", "4821"), 429);
        assert_eq!(sign_in!(app, "203.0.113.3", "m", "4821"), 200);
    }

    #[actix_web::test]
    async fn sign_ins_as_a_whole_are_limited_and_other_auth_keeps_its_limit() {
        let pool = shop().await;
        let app = app!(pool);
        let mut allowed = 0;
        for _ in 0..40 {
            if sign_in!(app, "203.0.113.4", "m", "4821") == 200 {
                allowed += 1;
            }
        }
        assert!((30..36).contains(&allowed), "{allowed}");

        let mut last = 0;
        for _ in 0..7 {
            let req = test::TestRequest::post()
                .uri("/api/auth/logout")
                .peer_addr("203.0.113.5:1".parse().unwrap())
                .to_request();
            last = test::call_service(&app, req).await.status().as_u16();
        }
        assert_eq!(last, 429);
    }

    #[actix_web::test]
    async fn one_wrong_pin_is_forgiven_every_ten_seconds() {
        let (guesses, ip, start) = (Guesses::default(), IpAddr::from([203, 0, 113, 9]), Instant::now());
        let at = |secs| start + Duration::from_secs(secs);
        assert_eq!((0..8).filter(|_| guesses.take(ip, start)).count(), 5);
        assert!(!guesses.take(ip, at(9)));
        assert!(guesses.take(ip, at(10)));
        assert!(!guesses.take(ip, at(10)));
        assert_eq!((0..8).filter(|_| guesses.take(ip, at(1000))).count(), 5);
    }
}
