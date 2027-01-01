use crate::timefmt::{Duration, OffsetDateTime, TimestampExt};
mod api;
pub mod blocks;
pub mod decrypt;
mod invoice_detection;
pub mod mempool;
pub mod metrics;
pub mod ws;

use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

use crate::billing;
use crate::config::Config;
use crate::invoices;
use crate::invoices::matching;
use crate::invoices::pricing::PriceService;
use crate::webhooks;

pub type SeenTxids = Arc<RwLock<HashMap<String, Instant>>>;

const SEEN_TXID_TTL_SECS: u64 = 3600; // 1 hour
const SEEN_TXID_EVICT_INTERVAL: u64 = 300; // run eviction every 5 minutes

/// Longest a payment sent on time is expected to wait for a block. When only its block is
/// known, a payment counts as on time if it was mined within this long after the deadline.
const PAYMENT_GRACE: Duration = Duration::minutes(10);
/// Longest a payment sent on time is expected to take to reach us through the mempool. A
/// pushed payment that arrives within this long after the deadline counts as on time.
const MEMPOOL_ARRIVAL_GRACE: Duration = Duration::seconds(60);
/// The explorer may answer a mempool read from a cache up to this old.
const MEMPOOL_CACHE_AGE: Duration = Duration::seconds(20);
/// How long mempool reads are remembered while waiting for a block newer than them.
const MEMPOOL_READS_KEPT: Duration = Duration::hours(1);
/// How often an idle scanner parses transactions from the tip, and how many.
const PARSER_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
const PARSER_PROBE_TXS: usize = 5;

/// What the block scanner remembers between passes.
#[derive(Default)]
struct BlockProgress {
    /// Height and time of the last tip that was scanned.
    tip: Option<(u64, OffsetDateTime)>,
    /// When transactions of a current block were last parsed.
    parsed_at: Option<Instant>,
}

/// Deadlines before this moment can be enforced: every payment that met them was looked for.
///
/// A complete mempool read settles the deadlines whose payments had time to reach it, once a
/// block at least as recent as the read has been scanned: a payment was either still in that
/// mempool or already in a scanned block. A read newer than the tip proves nothing, because the
/// explorer lists blocks later than its node drops their transactions from the mempool. Without
/// a usable read, scanned blocks alone settle deadlines `PAYMENT_GRACE` before the tip.
fn deadlines_covered(
    mempool_reads: &[OffsetDateTime],
    tip_time: OffsetDateTime,
) -> OffsetDateTime {
    let by_blocks = tip_time - PAYMENT_GRACE;
    let by_mempool = mempool_reads.iter().copied().filter(|read_at| *read_at <= tip_time).max();
    by_mempool.map_or(by_blocks, |read_at| {
        (read_at - MEMPOOL_CACHE_AGE - MEMPOOL_ARRIVAL_GRACE).max(by_blocks)
    })
}

fn remember_mempool_read(reads: &mut Vec<OffsetDateTime>, read_at: OffsetDateTime) {
    reads.retain(|earlier| *earlier > read_at - MEMPOOL_READS_KEPT);
    reads.push(read_at);
}

/// Pre-computed decryption keys for all merchants, refreshed when the merchant set changes.
struct KeyCache {
    keys: Vec<(String, decrypt::CachedKeys)>,
    merchant_ids: Vec<String>,
}

pub async fn run(
    config: Config,
    pool: SqlitePool,
    scanner_http: reqwest::Client,
    webhook_http: reqwest::Client,
    price_service: PriceService,
) {
    // scanner_http: internal client for ZecBlock API calls (carries X-Service-Key)
    // webhook_http: outbound client for merchant webhooks (no service keys, no redirects)
    let http = scanner_http;
    let circuit_breaker = Arc::new(blocks::CircuitBreaker::new());
    let seen_txids: SeenTxids = Arc::new(RwLock::new(HashMap::new()));

    let persisted_height = crate::db::get_scanner_state(&pool, "last_height")
        .await
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(h) = persisted_height {
        tracing::info!(height = h, "Resumed scanner from persisted block height");
    }
    let last_height: Arc<RwLock<Option<u64>>> = Arc::new(RwLock::new(persisted_height));

    tracing::info!(
        api = %config.cipherscan_api_url,
        mempool_interval = config.mempool_poll_interval_secs,
        block_interval = config.block_poll_interval_secs,
        "Scanner started"
    );

    metrics::global().mark_started().await;
    if let Some(h) = persisted_height {
        metrics::global().set_last_block_height(h);
    }

    // Spawn WS client if service key is configured
    let mut ws_rx: Option<tokio::sync::mpsc::Receiver<ws::MempoolPush>> = None;
    if let Some(ref key) = config.cipherscan_service_key {
        let ws_url = ws::api_url_to_ws(&config.cipherscan_api_url);
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        ws_rx = Some(rx);
        let ws_key = key.clone();
        tokio::spawn(async move {
            ws::run(ws_url, ws_key, tx).await;
        });
    }

    let mempool_config = config.clone();
    let mempool_pool = pool.clone();
    let mempool_http = http.clone();
    let mempool_webhook_http = webhook_http.clone();
    let mempool_seen = seen_txids.clone();
    let mempool_cb = circuit_breaker.clone();
    // Recent mempool reads in which every transaction could be checked.
    let mempool_reads: Arc<RwLock<Vec<OffsetDateTime>>> = Default::default();
    let block_mempool_reads = mempool_reads.clone();
    let has_ws = ws_rx.is_some();

    let mempool_handle = tokio::spawn(async move {
        let mut key_cache: Option<KeyCache> = None;
        let mut unreadable = HashSet::new();
        let mut ws_receiver = ws_rx;

        // With WS: poll every 30s as a slow fallback. Without: use configured interval.
        let poll_secs = if has_ws {
            30
        } else {
            mempool_config.mempool_poll_interval_secs
        };
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(poll_secs));

        if has_ws {
            tracing::info!(
                poll_fallback_secs = poll_secs,
                "Mempool: WebSocket mode + polling fallback"
            );
        }

        loop {
            tokio::select! {
                result = async {
                    match ws_receiver.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match result {
                        Some(push) => {
                            if let Err(e) = process_ws_mempool_tx(
                                &mempool_config, &mempool_pool, &mempool_http, &mempool_webhook_http,
                                &push, &mut key_cache,
                            ).await {
                                tracing::error!(error = %e, txid = %push.txid, "WS mempool tx error");
                            } else {
                                mempool_seen.write().await.insert(push.txid.clone(), Instant::now());
                            }
                        }
                        None => {
                            tracing::warn!("[WS] Channel closed, falling back to polling only");
                            ws_receiver = None;
                        }
                    }
                }
                _ = interval.tick() => {
                    if mempool_cb.is_open() {
                        tracing::debug!("ZecBlock circuit breaker open, skipping mempool scan");
                        continue;
                    }
                    let mempool_start = Instant::now();
                    match scan_mempool(&mempool_config, &mempool_pool, &mempool_http, &mempool_webhook_http, &mempool_seen, &mut unreadable, &mut key_cache).await {
                        Ok(complete) => {
                            if let Some(read_at) = complete {
                                remember_mempool_read(&mut *mempool_reads.write().await, read_at);
                            }
                            mempool_cb.record_success();
                            metrics::global().set_last_mempool_scan_ms(mempool_start.elapsed().as_millis() as u64);
                        }
                        Err(e) => {
                            mempool_cb.record_failure();
                            metrics::global().record_scan_error(&format!("Mempool: {e}"));
                            tracing::error!(error = %e, "Mempool scan error");
                        }
                    }

                    if mempool_config.fee_enabled() {
                        let _ = billing::check_settlement_payments(&mempool_pool, &mempool_config).await;
                    }
                }
            }
        }
    });

    let retry_webhook_http = webhook_http.clone();

    let block_config = config.clone();
    let block_pool = pool.clone();
    let block_http = http.clone();
    let block_webhook_http = webhook_http;
    let block_seen = seen_txids.clone();
    let block_cb = circuit_breaker.clone();
    let block_prices = price_service.clone();

    let block_handle = tokio::spawn(async move {
        let mut key_cache: Option<KeyCache> = None;
        let mut progress = BlockProgress::default();
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(
            block_config.block_poll_interval_secs,
        ));
        loop {
            interval.tick().await;
            if block_cb.is_open() {
                tracing::debug!("ZecBlock circuit breaker open, skipping block scan");
                continue;
            }
            let block_start = Instant::now();
            match scan_blocks_and_expire(
                &block_config,
                &block_pool,
                &block_http,
                &block_webhook_http,
                &block_seen,
                &last_height,
                &mut key_cache,
                &block_prices,
                &block_mempool_reads,
                &mut progress,
            )
            .await
            {
                Ok(_) => {
                    block_cb.record_success();
                    metrics::global()
                        .set_last_block_scan_ms(block_start.elapsed().as_millis() as u64);
                }
                Err(e) => {
                    block_cb.record_failure();
                    metrics::global().record_scan_error(&format!("Block: {e}"));
                    tracing::error!(error = %e, "Block scan error");
                }
            }
        }
    });

    let evict_seen = seen_txids.clone();
    let evict_handle = tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(SEEN_TXID_EVICT_INTERVAL));
        loop {
            interval.tick().await;
            let cutoff = Instant::now() - std::time::Duration::from_secs(SEEN_TXID_TTL_SECS);
            let mut set = evict_seen.write().await;
            let before = set.len();
            set.retain(|_, ts| *ts > cutoff);
            let evicted = before - set.len();
            if evicted > 0 {
                tracing::debug!(evicted, remaining = set.len(), "Evicted stale seen_txids");
            }
            metrics::global().evict_old_errors().await;
        }
    });

    let retry_config = config.clone();
    let retry_pool = pool.clone();
    let luma_retry_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            retry_due_luma_registrations(&retry_config, &retry_pool, &retry_webhook_http).await;
        }
    });

    let payment_email_handle = tokio::spawn(crate::email::run_payment_email_worker(
        pool.clone(),
        config.clone(),
    ));

    let _ = tokio::join!(
        mempool_handle,
        block_handle,
        evict_handle,
        luma_retry_handle,
        payment_email_handle
    );
}

/// Build or refresh the PIVK cache when the merchant set changes.
/// Compares merchant IDs (not just count) so additions, deletions,
/// or replacements all trigger a rebuild.
/// When `fee_ufvk` is set, a synthetic "__platform_fee__" entry is
/// appended so settlement invoice payments to `fee_address` are
/// decrypted and matched like any other invoice.
fn refresh_key_cache<'a>(
    cache: &'a mut Option<KeyCache>,
    merchants: &[crate::merchants::Merchant],
    fee_ufvk: Option<&str>,
) -> &'a [(String, decrypt::CachedKeys)] {
    let current_ids: Vec<String> = merchants.iter().map(|m| m.id.clone()).collect();

    let needs_refresh = match cache {
        Some(c) => c.merchant_ids != current_ids,
        None => true,
    };

    if needs_refresh {
        let mut keys = Vec::with_capacity(merchants.len() + 1);
        for m in merchants {
            match decrypt::prepare_keys(&m.ufvk) {
                Ok(k) => keys.push((m.id.clone(), k)),
                Err(e) => tracing::warn!(merchant_id = %m.id, error = %e, "Failed to prepare PIVK"),
            }
        }
        if let Some(ufvk) = fee_ufvk {
            match decrypt::prepare_keys(ufvk) {
                Ok(k) => keys.push(("__platform_fee__".to_string(), k)),
                Err(e) => tracing::warn!(error = %e, "Failed to prepare fee wallet PIVK"),
            }
        }
        tracing::info!(merchants = keys.len(), "PIVK cache refreshed");
        *cache = Some(KeyCache {
            merchant_ids: current_ids,
            keys,
        });
    }

    &cache.as_ref().unwrap().keys
}

/// State transitions persist the webhook in the same database transaction.
/// Wake the worker only after the transition has committed.
fn spawn_payment_webhook(
    _pool: &SqlitePool,
    _http: &reqwest::Client,
    _invoice_id: &str,
    _event: &str,
    _txid: &str,
    _price: i64,
    _received: i64,
    _overpaid: bool,
    _key: &str,
) {
    crate::webhooks::wake();
}

/// Returns when the mempool was read if the whole of it has been checked, or `None` if
/// part of it could not be. Transactions the parser rejects are kept in `unreadable`: they are
/// skipped and reported once, and do not stop the others from being checked.
async fn scan_mempool(
    config: &Config,
    pool: &SqlitePool,
    http: &reqwest::Client,
    webhook_http: &reqwest::Client,
    seen: &SeenTxids,
    unreadable: &mut HashSet<String>,
    key_cache: &mut Option<KeyCache>,
) -> anyhow::Result<Option<OffsetDateTime>> {
    let read_at = crate::timefmt::now();
    let pending = invoices::get_pending_invoices(pool).await?;
    if pending.is_empty() {
        return Ok(Some(read_at));
    }

    let merchants = crate::merchants::get_all_merchants(pool, &config.encryption_key).await?;
    let fee_ufvk = config.fee_ufvk.as_deref();
    if merchants.is_empty() && fee_ufvk.is_none() {
        return Ok(Some(read_at));
    }

    let cached_keys = refresh_key_cache(key_cache, &merchants, fee_ufvk);

    let (mempool_txids, all_listed) = mempool::fetch_mempool_txids(http, &config.cipherscan_api_url).await?;
    unreadable.retain(|txid| mempool_txids.contains(txid));

    let new_txids: Vec<String> = {
        let seen_set = seen.read().await;
        mempool_txids
            .into_iter()
            .filter(|txid| !seen_set.contains_key(txid) && !unreadable.contains(txid))
            .collect()
    };

    if new_txids.is_empty() {
        return Ok((all_listed && unreadable.is_empty()).then_some(read_at));
    }

    metrics::global().record_mempool_txs(new_txids.len() as u64);
    tracing::debug!(count = new_txids.len(), "New mempool transactions");

    let raw_txs = mempool::fetch_raw_txs_batch(http, &config.cipherscan_api_url, &new_txids).await;
    let mut all_read = true;

    let invoice_index = matching::InvoiceIndex::build(&pending);

    // How long these transactions have been waiting is unknown.
    let sent_at = read_at - MEMPOOL_CACHE_AGE - PAYMENT_GRACE;

    for (listed_txid, fetched) in raw_txs {
        let tx = match fetched {
            Ok(tx) => tx,
            Err(mempool::FetchTxError::Transport(e)) => {
                tracing::debug!(txid = %listed_txid, error = %e, "Mempool transaction not fetched");
                all_read = false;
                continue;
            }
            // Wrong bytes say nothing about the listed transaction: ask again next time.
            Err(mempool::FetchTxError::InvalidTx(e @ decrypt::TxError::TxidMismatch { .. })) => {
                metrics::global().record_scan_error(&e.to_string());
                all_read = false;
                continue;
            }
            Err(mempool::FetchTxError::InvalidTx(e)) => {
                metrics::global().record_scan_error(&format!("Unreadable mempool transaction: {e}"));
                tracing::warn!(txid = %listed_txid, error = %e, "Skipping unreadable mempool transaction");
                unreadable.insert(listed_txid);
                continue;
            }
        };
        let txid = tx.txid();
        let invoice_totals = invoice_detection::collect_mempool_invoice_totals(
            &tx,
            cached_keys,
            &invoice_index,
            invoice_detection::MempoolSource::Polling,
        );
        let detected = invoice_detection::apply_mempool_invoice_totals(
            pool,
            webhook_http,
            config,
            txid,
            Some(sent_at),
            &invoice_totals,
        )
        .await?;
        for invoice_id in &detected {
            try_detect_fee(pool, config, &tx, invoice_id, None).await;
        }
        seen.write().await.insert(listed_txid, Instant::now());
    }

    let complete = all_listed && unreadable.is_empty() && all_read;
    Ok(complete.then_some(read_at))
}

/// Process a single mempool transaction pushed via WebSocket (with raw_hex included).
/// Skips the HTTP fetch entirely — goes straight to trial decryption.
async fn process_ws_mempool_tx(
    config: &Config,
    pool: &SqlitePool,
    _http: &reqwest::Client,
    webhook_http: &reqwest::Client,
    push: &ws::MempoolPush,
    key_cache: &mut Option<KeyCache>,
) -> anyhow::Result<()> {
    // First, so that a refused push is never marked as seen: polling then fetches the
    // transaction itself.
    let tx = decrypt::CheckedTransaction::parse(&push.txid, &push.raw_hex)?;

    let pending = invoices::get_pending_invoices(pool).await?;
    if pending.is_empty() {
        return Ok(());
    }

    let merchants = crate::merchants::get_all_merchants(pool, &config.encryption_key).await?;
    let fee_ufvk = config.fee_ufvk.as_deref();
    if merchants.is_empty() && fee_ufvk.is_none() {
        return Ok(());
    }

    let cached_keys = refresh_key_cache(key_cache, &merchants, fee_ufvk);
    let invoice_index = matching::InvoiceIndex::build(&pending);

    let invoice_totals = invoice_detection::collect_mempool_invoice_totals(
        &tx,
        cached_keys,
        &invoice_index,
        invoice_detection::MempoolSource::WebSocket,
    );
    let detected = invoice_detection::apply_mempool_invoice_totals(
        pool,
        webhook_http,
        config,
        tx.txid(),
        Some(push.received_at - MEMPOOL_ARRIVAL_GRACE),
        &invoice_totals,
    )
    .await?;
    for invoice_id in &detected {
        try_detect_fee(pool, config, &tx, invoice_id, None).await;
    }

    Ok(())
}

/// Fetch the current ZEC/fiat rate for the invoice's currency and compute
/// the confirmed fiat amount from `price_zec`. Returns `(None, None)` if
/// the rate fetch fails — we never block confirmation on price data.
async fn confirmed_fiat(
    price_service: &PriceService,
    invoice: &invoices::Invoice,
) -> (Option<f64>, Option<f64>) {
    let rates = match price_service.get_rates().await {
        Ok(r) => r,
        Err(_) => return (None, None),
    };
    let cur = invoice.currency.as_deref().unwrap_or("EUR");
    let rate = match cur {
        "USD" => rates.zec_usd,
        "GBP" => rates.zec_gbp,
        "CAD" => rates.zec_cad,
        "BRL" => rates.zec_brl,
        _ => rates.zec_eur,
    };
    let fiat = invoice.price_zec * rate;
    (Some(rate), Some(fiat))
}

const MAX_BLOCKS_PER_SCAN: u64 = 100;
const MAX_BLOCKS_CATCHUP: u64 = 1000;

/// Shortest target block spacing the chain uses. NU7 cuts the post-Blossom 75 s
/// target by `NU7_POW_TARGET_SPACING_RATIO` (3) to 25 s. Converting elapsed time to a
/// block count must assume the *shortest* spacing: overestimating the number of
/// blocks only rescans a little more, while underestimating it skips blocks that
/// may hold payments for pending invoices.
const MIN_TARGET_BLOCK_SPACING_SECS: u64 = 25;
/// The longest target spacing, to turn unread blocks into time without falling short.
const MAX_TARGET_BLOCK_SPACING_SECS: i64 = 75;
/// How long after its deadline a payment to a closed invoice is still reported.
const LATE_PAYMENT_WINDOW: Duration = Duration::days(1);
/// About a month of blocks.
const MAX_LATE_LOOKBACK_BLOCKS: i64 = 100_000;
/// Extra blocks rescanned before the oldest relevant item (about two hours at 25 s),
/// covering clock skew and blocks arriving faster than the target.
const RELEVANCE_SAFETY_MARGIN_BLOCKS: u64 = 300;

/// Lowest height that can contain a payment for an item created `secs_ago` seconds
/// before the chain tip at `current_height`.
fn earliest_relevant_height(current_height: u64, secs_ago: u64) -> u64 {
    let blocks_ago =
        secs_ago.div_ceil(MIN_TARGET_BLOCK_SPACING_SECS) + RELEVANCE_SAFETY_MARGIN_BLOCKS;
    current_height.saturating_sub(blocks_ago)
}

/// Find the earliest time a payment to these could have been mined and not yet read.
/// An invoice that timed out was watched until its deadline, so only later blocks matter;
/// one that was cancelled may have been paid just before.
fn earliest_relevant_timestamp(
    pending: &[invoices::Invoice],
    campaigns: &[crate::payment_links::CampaignAddress],
) -> Option<String> {
    let invoice_earliest = pending
        .iter()
        .map(|i| match i.status.as_str() {
            "expired" if i.cancelled_at.is_none() => i.expires_at.as_str(),
            _ => i.created_at.as_str(),
        })
        .min();
    let campaign_earliest = campaigns.iter().map(|c| c.created_at.as_str()).min();
    match (invoice_earliest, campaign_earliest) {
        (Some(a), Some(b)) => Some(std::cmp::min(a, b).to_string()),
        (Some(a), None) => Some(a.to_string()),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    }
}

/// Recheck canonical confirmation of every contribution on every attempt.
/// A missing, dropped or reorged contribution never counts toward fulfillment.
async fn confirmed_payment_total(
    pool: &SqlitePool,
    http: &reqwest::Client,
    api_url: &str,
    required_confirmations: u64,
    invoice_id: &str,
) -> anyhow::Result<i64> {
    let payments = sqlx::query_as::<_, (String, i64)>(
        "SELECT txid, zatoshis FROM invoice_payments WHERE invoice_id = ?",
    )
    .bind(invoice_id)
    .fetch_all(pool)
    .await?;
    let mut total = 0i64;
    for (txid, amount) in payments {
        if blocks::check_tx_confirmations(http, api_url, &txid, required_confirmations).await? {
            total = total
                .checked_add(amount)
                .ok_or_else(|| anyhow::anyhow!("Payment total overflow"))?;
        }
    }
    sqlx::query("UPDATE invoices SET received_zatoshis = ? WHERE id = ? AND status = 'detected'")
        .bind(total)
        .bind(invoice_id)
        .execute(pool)
        .await?;
    Ok(total)
}

/// Scan new blocks, then expire the invoices whose deadline the scanner has covered.
async fn scan_blocks_and_expire(
    config: &Config,
    pool: &SqlitePool,
    http: &reqwest::Client,
    webhook_http: &reqwest::Client,
    seen: &SeenTxids,
    last_height: &Arc<RwLock<Option<u64>>>,
    key_cache: &mut Option<KeyCache>,
    price_service: &PriceService,
    mempool_reads: &RwLock<Vec<OffsetDateTime>>,
    progress: &mut BlockProgress,
) -> anyhow::Result<()> {
    // Taken before the tip is read, in case a block time runs ahead of the clock.
    let mempool_reads = mempool_reads.read().await.clone();
    let caught_up = scan_blocks(
        config,
        pool,
        http,
        webhook_http,
        seen,
        last_height,
        key_cache,
        price_service,
        progress,
    )
    .await?;
    if let Some(tip_time) = caught_up {
        invoices::expire_old_invoices(pool, deadlines_covered(&mempool_reads, tip_time)).await?;
    }
    Ok(())
}

/// Parse a few transactions of the tip block, the coinbase and the latest ones, so a parser
/// that cannot read current blocks shows up before an invoice depends on it.
async fn probe_parser(http: &reqwest::Client, api_url: &str, height: u64) -> anyhow::Result<()> {
    let block = blocks::fetch_block(http, api_url, height).await?;
    let (first, rest) = block.txids.split_at(block.txids.len().min(1));
    for txid in first.iter().chain(rest.iter().rev().take(PARSER_PROBE_TXS - 1)) {
        mempool::fetch_raw_tx(http, api_url, txid)
            .await
            .map_err(|e| anyhow::anyhow!("Cannot read block {height}: {e}"))?;
    }
    Ok(())
}

/// Returns the time of the tip once every block up to it has been scanned, or `None` while
/// catching up or idle.
async fn scan_blocks(
    config: &Config,
    pool: &SqlitePool,
    http: &reqwest::Client,
    webhook_http: &reqwest::Client,
    seen: &SeenTxids,
    last_height: &Arc<RwLock<Option<u64>>>,
    key_cache: &mut Option<KeyCache>,
    price_service: &PriceService,
    progress: &mut BlockProgress,
) -> anyhow::Result<Option<OffsetDateTime>> {
    if config.fee_enabled() {
        billing::credit_unapplied_receipts(pool).await?;
        // Only older invoices asked the buyer to pay the fee too.
        let fees: Vec<(String,String)>=sqlx::query_as("SELECT p.invoice_id,p.txid FROM invoice_payments p JOIN invoices i ON i.id=p.invoice_id
            LEFT JOIN direct_fee_checks c ON c.invoice_id=p.invoice_id AND c.txid=p.txid
            WHERE i.status='confirmed' AND i.zcash_uri LIKE '%&address.1=%' AND (c.next_check IS NULL OR c.next_check<strftime('%s','now'))
            AND NOT EXISTS(SELECT 1 FROM direct_fee_receipts r WHERE r.invoice_id=p.invoice_id AND r.txid=p.txid)
            ORDER BY COALESCE(c.next_check,0) LIMIT 8")
            .fetch_all(pool).await?;
        for (id,txid) in fees {
            sqlx::query("INSERT INTO direct_fee_checks VALUES (?,?,?) ON CONFLICT(invoice_id,txid) DO UPDATE SET next_check=excluded.next_check")
                .bind(&id).bind(&txid).bind(crate::timefmt::now().unix_timestamp()+300).execute(pool).await?;
            if matches!(blocks::check_tx_confirmed(http,&config.cipherscan_api_url,&txid).await,Ok(true)) {
                if let Ok(tx)=mempool::fetch_raw_tx(http,&config.cipherscan_api_url,&txid).await {
                    try_detect_fee(pool,config,&tx,&id,Some(&txid)).await;
                    sqlx::query("UPDATE direct_fee_checks SET next_check=? WHERE invoice_id=? AND txid=?")
                        .bind(crate::timefmt::now().unix_timestamp()+21600).bind(&id).bind(&txid).execute(pool).await?;
                }
            }
        }
    }
    let deliveries: Vec<(String,String)> = sqlx::query_as("SELECT d.invoice_id,d.txid FROM crosschain_deliveries d JOIN invoices i ON i.id=d.invoice_id
        WHERE i.status IN ('pending','underpaid') AND NOT EXISTS(SELECT 1 FROM invoice_payments p WHERE p.invoice_id=d.invoice_id AND lower(p.txid)=d.txid) LIMIT 8")
        .fetch_all(pool).await?;
    for (id, txid) in deliveries {
        let Some(invoice) = invoices::get_invoice(pool,&id).await? else { continue; };
        let merchant = crate::merchants::get_merchant_by_id(pool,&invoice.merchant_id,&config.encryption_key).await?;
        if let Some(merchant) = merchant {
            let ufvk = crate::crypto::decrypt_or_plaintext(&merchant.ufvk,&config.encryption_key)?;
            if let Ok(tx) = mempool::fetch_raw_tx(http,&config.cipherscan_api_url,&txid).await {
                let outputs = decrypt::decrypt_all_outputs_ivk(&tx,&ufvk);
                let amount: i64 = outputs.iter().filter(|o|Some(hex::encode(o.recipient_raw))==invoice.orchard_receiver_hex).map(|o|o.amount_zatoshis as i64).sum();
                if amount>0 {
                    let mut totals=HashMap::new(); totals.insert(id,(invoice,amount));
                    invoice_detection::apply_mempool_invoice_totals(pool,webhook_http,config,tx.txid(),None,&totals).await?;
                }
            }
        }
    }
    let pending = invoices::get_pending_invoices(pool).await?;

    // Confirm detected invoices (uses direct txid lookup, no block scanning)
    if !pending.is_empty() {
        let detected: Vec<_> = pending
            .iter()
            .filter(|i| i.status == "detected")
            .cloned()
            .collect();
        for invoice in &detected {
            if let Some(txid) = &invoice.detected_txid {
                match confirmed_payment_total(
                    pool,
                    http,
                    &config.cipherscan_api_url,
                    invoice
                        .required_confirmations
                        .map_or(config.invoice_confirmations, |n| n.max(1) as u64),
                    &invoice.id,
                )
                .await
                {
                    Ok(total) if total >= invoice.minimum_payment_zatoshis() => {
                        let mut invoice = invoice.clone();
                        invoice.received_zatoshis = total;
                        let invoice = &invoice;
                        let (conf_rate, conf_fiat) = confirmed_fiat(price_service, invoice).await;
                        let changed =
                            invoices::mark_confirmed(pool, &invoice.id, conf_rate, conf_fiat)
                                .await?;
                        if changed {
                            let overpaid =
                                invoice.received_zatoshis > invoice.price_zatoshis + 1000;
                            spawn_payment_webhook(
                                pool,
                                webhook_http,
                                &invoice.id,
                                "confirmed",
                                txid,
                                invoice.price_zatoshis,
                                invoice.received_zatoshis,
                                overpaid,
                                &config.encryption_key,
                            );
                            on_invoice_confirmed(pool, webhook_http, config, invoice).await;


                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!(txid, error = %e, "Confirmation check failed"),
                }
            }
        }
    }

    // Always track chain height so the scanner never falls behind during idle periods
    let current_height = blocks::get_chain_height(http, &config.cipherscan_api_url).await?;
    metrics::global().set_chain_tip(current_height);

    // Read again after the tip: an invoice created since the first read could be paid in
    // a block at or below it, and those blocks are not visited again.
    let persisted_start = {
        // A first scan starts at the tip. Keep that start, so that if it fails the retry
        // reads the same block and not only the ones after it.
        let mut last = last_height.write().await;
        *last.get_or_insert(current_height.saturating_sub(1)) + 1
    };

    // Closed invoices are included so that money sent to one is still reported. After an
    // outage, look back as far as the blocks still to be read.
    let unread = current_height.saturating_sub(persisted_start) as i64;
    let closed_since = crate::timefmt::now()
        - LATE_PAYMENT_WINDOW
        - Duration::seconds(unread.min(MAX_LATE_LOOKBACK_BLOCKS) * MAX_TARGET_BLOCK_SPACING_SECS);
    let mut pending = invoices::get_pending_invoices(pool).await?;
    pending.extend(invoices::get_recently_closed_invoices(pool, closed_since).await?);


    let active_campaigns = crate::payment_links::get_active_campaign_addresses(pool)
        .await
        .unwrap_or_default();

    // No pending invoices and no campaigns → jump straight to chain tip.
    if pending.is_empty() && active_campaigns.is_empty() {
        if persisted_start < current_height {
            let skipped = current_height - persisted_start;
            if skipped > MAX_BLOCKS_PER_SCAN {
                tracing::info!(
                    skipped,
                    chain_tip = current_height,
                    "No pending invoices or campaigns — jumping to chain tip"
                );
            }
        }
        // On failure the checkpoint stays put, so health reports the scanner as behind.
        if progress.parsed_at.is_none_or(|at| at.elapsed() >= PARSER_PROBE_INTERVAL) {
            probe_parser(http, &config.cipherscan_api_url, current_height).await?;
            progress.parsed_at = Some(Instant::now());
        }
        *last_height.write().await = Some(current_height);
        metrics::global().set_last_block_height(current_height);
        if let Err(e) =
            crate::db::set_scanner_state(pool, "last_height", &current_height.to_string()).await
        {
            tracing::warn!(error = %e, "Failed to persist last_height");
        }
        return Ok(None);
    }

    // When items exist, only scan from the oldest relevant creation time.
    // No point scanning blocks from before any pending invoice or campaign existed.
    // The estimate assumes NU7's 25 s target spacing plus a safety margin, so it never
    // skips forward past a block that could contain a relevant payment.
    let start_height = {
        let oldest_ts = earliest_relevant_timestamp(&pending, &active_campaigns);
        if let Some(ts) = oldest_ts {
            let now = crate::timefmt::now();
            if let Ok(created) = crate::timefmt::parse_rfc3339(&ts) {
                let secs_ago = (now - created)
                    .whole_seconds()
                    .max(0) as u64;
                let earliest_block = earliest_relevant_height(current_height, secs_ago);
                if earliest_block > persisted_start {
                    tracing::info!(
                        from = persisted_start,
                        to = earliest_block,
                        skipped = earliest_block - persisted_start,
                        oldest_item = %ts,
                        "Skipping irrelevant blocks — oldest item is recent"
                    );
                    earliest_block
                } else {
                    persisted_start
                }
            } else {
                persisted_start
            }
        } else {
            persisted_start
        }
    };

    // Use larger batches when catching up; smaller when near chain tip.
    let blocks_behind = current_height.saturating_sub(start_height);
    let batch_size = if blocks_behind > MAX_BLOCKS_CATCHUP {
        MAX_BLOCKS_CATCHUP
    } else {
        MAX_BLOCKS_PER_SCAN
    };
    let batch_end = std::cmp::min(current_height, start_height + batch_size - 1);

    if start_height <= batch_end {
        if batch_end < current_height {
            tracing::info!(
                start = start_height,
                batch_end,
                chain_tip = current_height,
                behind = current_height - batch_end,
                "Block scanner catching up"
            );
        }

        let merchants = crate::merchants::get_all_merchants(pool, &config.encryption_key).await?;
        let cached_keys = refresh_key_cache(key_cache, &merchants, config.fee_ufvk.as_deref());
        let scanned_blocks =
            blocks::fetch_blocks(http, &config.cipherscan_api_url, start_height, batch_end).await?;

        let block_invoice_index = matching::InvoiceIndex::build(&pending);

        let campaign_addresses = active_campaigns;

        let tip = scanned_blocks.last().map(|b| b.time);
        let block_txs: Vec<(String, Option<OffsetDateTime>)> = scanned_blocks
            .into_iter()
            .flat_map(|b| b.txids.into_iter().map(move |txid| (txid, b.time)))
            .collect();
        for (listed_txid, block_time) in &block_txs {
            // Block processing is independent of the mempool cache. On failure,
            // leave the checkpoint unchanged so the entire batch can be retried.
            let tx = mempool::fetch_raw_tx(http, &config.cipherscan_api_url, listed_txid).await?;
            let txid = tx.txid();

            let mut invoice_totals: HashMap<String, (invoices::Invoice, i64)> = HashMap::new();
            let mut campaign_totals: HashMap<String, (crate::payment_links::CampaignAddress, i64)> =
                HashMap::new();

            for (merchant_id, keys) in cached_keys.iter() {
                for output in decrypt::decrypt_with_keys(&tx, keys) {
                    let recipient_hex = hex::encode(output.recipient_raw);
                    if let Some(invoice) =
                        block_invoice_index.find(merchant_id, &recipient_hex, &output.memo)
                    {
                        let entry = invoice_totals
                            .entry(invoice.id.clone())
                            .or_insert((invoice.clone(), 0));
                        entry.1 += output.amount_zatoshis as i64;
                    } else if let Some(campaign) = campaign_addresses
                        .iter()
                        .find(|c| c.campaign_address_hex == recipient_hex)
                    {
                        let entry = campaign_totals
                            .entry(campaign.link_id.clone())
                            .or_insert((campaign.clone(), 0));
                        entry.1 += output.amount_zatoshis as i64;
                    }
                }
            }

            let sent_at = block_time.map(|mined_at| mined_at - PAYMENT_GRACE);
            let price_time = sent_at.unwrap_or_else(crate::timefmt::now);
            for (invoice_id, (invoice, tx_total)) in &invoice_totals {
                if !crate::crosschain::security::accepts_payment(pool, invoice_id, txid, price_time).await? { continue; }
                if invoice_detection::is_dust(pool, invoice, txid, *tx_total).await? {
                    tracing::debug!(invoice_id, tx_total, "Ignoring dust payment in block");
                    continue;
                }
                if let Some(sent_at) = sent_at {
                    if !invoices::accepts_payment_sent_at(pool, invoice_id, sent_at).await? {
                        invoices::record_late_payment(pool, invoice_id, txid, *tx_total).await?;
                        continue;
                    }
                }

                let new_received =
                    invoices::record_payment(pool, invoice_id, txid, *tx_total, price_time).await?;
                if !invoices::is_credited(pool, invoice_id, txid).await? {
                    invoices::record_late_payment(pool, invoice_id, txid, *tx_total).await?;
                    continue;
                }
                // It may have been reopened at a new price since the list was read.
                let Some(invoice) = invoices::get_invoice(pool, invoice_id).await? else {
                    continue;
                };

                let min = invoice.minimum_payment_zatoshis();

                if new_received >= min
                    && (invoice.status == "pending" || invoice.status == "underpaid")
                {
                    let detected =
                        invoices::mark_detected(pool, invoice_id, txid, new_received).await?;
                    if detected {
                        metrics::global().record_payment_detected();
                        // Confirmation is performed on the next scan after checking
                        // every contributing transaction, including mempool top-ups.
                        try_detect_fee(pool, config, &tx, invoice_id, None).await;
                    }
                } else if new_received < min && invoice.status == "pending" {
                    invoices::mark_underpaid(pool, invoice_id, new_received, txid).await?;
                    spawn_payment_webhook(
                        pool,
                        webhook_http,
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

            invoice_detection::apply_campaign_totals(pool, txid, &campaign_totals, price_service)
                .await?;

            seen.write().await.insert(listed_txid.clone(), Instant::now());
        }

        progress.parsed_at = Some(Instant::now());
        if let Some(time) = tip {
            progress.tip = Some((batch_end, time.unwrap_or_else(crate::timefmt::now)));
        }
    }

    // Always persist height progress — even when idle, keeps the scanner near chain tip
    *last_height.write().await = Some(batch_end);
    metrics::global().set_last_block_height(batch_end);
    if start_height <= batch_end {
        metrics::global().record_blocks_scanned(batch_end - start_height + 1);
    }
    if let Err(e) = crate::db::set_scanner_state(pool, "last_height", &batch_end.to_string()).await
    {
        tracing::warn!(error = %e, "Failed to persist last_height");
    }
    if batch_end < current_height {
        return Ok(None);
    }
    let tip_time = match progress.tip {
        Some((height, time)) if height == current_height => time,
        // Nothing new to scan since a restart: only the tip's time is missing.
        _ => {
            let tip = blocks::fetch_block(http, &config.cipherscan_api_url, current_height).await?;
            let time = tip.time.unwrap_or_else(crate::timefmt::now);
            progress.tip = Some((current_height, time));
            time
        }
    };
    // Miners set block times, so one may be slightly ahead of the clock.
    Ok(Some(tip_time.min(crate::timefmt::now())))
}

/// Add a donation invoice to its campaign total once; flag and total commit together.
async fn count_invoice_donation(
    pool: &SqlitePool,
    invoice_id: &str,
    link_id: &str,
    amount_cents: i64,
    zatoshis: i64,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let marked = sqlx::query(
        "UPDATE invoices SET campaign_counted = 1 WHERE id = ? AND campaign_counted = 0",
    )
    .bind(invoice_id)
    .execute(&mut *tx)
    .await?;
    if marked.rows_affected() > 0 {
        crate::payment_links::increment_raised(&mut *tx, link_id, amount_cents, zatoshis).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// When an invoice is confirmed, create a fee ledger entry, ensure a billing cycle exists,
/// advance the subscription period if this is a subscription invoice, and increment
/// campaign totals for donation invoices.
async fn on_invoice_confirmed(
    pool: &SqlitePool,
    outbound_http: &reqwest::Client,
    config: &Config,
    invoice: &invoices::Invoice,
) {
    // Donation campaign tracking: increment total_raised exactly once per invoice.
    // For donations, use actual received ZEC converted at confirmation rate — there's
    // no overpay/underpay concept, the received amount IS the donation.
    if invoice.is_donation == 1 && invoice.campaign_counted == 0 {
        if let Some(ref link_id) = invoice.payment_link_id {
            let amount_cents = if let Some(rate) = invoice.confirmed_rate {
                let received_zec = invoice.received_zatoshis as f64 / 100_000_000.0;
                (received_zec * rate * 100.0) as i64
            } else {
                (invoice.amount.unwrap_or(invoice.price_eur) * 100.0) as i64
            };
            if let Err(e) =
                count_invoice_donation(pool, &invoice.id, link_id, amount_cents, invoice.received_zatoshis).await
            {
                tracing::error!(invoice_id = %invoice.id, error = %e, "Failed to count donation");
            }
        }
    }
    if let Some(ref product_id) = invoice.product_id {
        match crate::events::is_product_backed_by_event(pool, product_id).await {
            Ok(true) => {
                // Check if this is a Luma-linked event
                let luma_info: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                    "SELECT e.luma_event_id, p.luma_ticket_type_id
                     FROM events e
                     LEFT JOIN prices p ON p.id = ?
                     WHERE e.product_id = ?",
                )
                .bind(invoice.price_id.as_deref())
                .bind(product_id)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);

                let luma_event_id = luma_info.as_ref().and_then(|r| r.0.as_ref());

                if let Some(luma_eid) = luma_event_id {
                    // Luma path: register guest on Luma, skip create_ticket
                    handle_luma_registration(
                        pool,
                        outbound_http,
                        config,
                        invoice,
                        luma_eid,
                        luma_info.as_ref().and_then(|r| r.1.as_deref()),
                    )
                    .await;
                } else {
                    // Private event path: create CipherPay ticket
                    match crate::tickets::create_ticket(
                        pool,
                        &invoice.id,
                        product_id,
                        invoice.price_id.as_deref(),
                        &invoice.merchant_id,
                    )
                    .await
                    {
                        Ok(Some(ticket)) => {
                            let event_ctx =
                                crate::events::get_event_context_by_product(pool, product_id)
                                    .await
                                    .ok()
                                    .flatten();
                            let payload = serde_json::json!({
                                "invoice_id": invoice.id,
                                "ticket_id": ticket.id,
                                "ticket_code": ticket.code,
                                "product_id": product_id,
                                "price_id": invoice.price_id,
                                "event_title": event_ctx.as_ref().map(|e| e.event_title.clone()),
                                "event_date": event_ctx.as_ref().and_then(|e| e.event_date.clone()),
                                "event_location": event_ctx.as_ref().and_then(|e| e.event_location.clone()),
                            });
                            let pool = pool.clone();
                            let wh_http = outbound_http.clone();
                            let merchant_id = invoice.merchant_id.clone();
                            let enc_key = config.encryption_key.clone();
                            let inv_id = invoice.id.clone();
                            tokio::spawn(async move {
                                if let Err(e) = webhooks::dispatch_event(
                                    &pool,
                                    &wh_http,
                                    &merchant_id,
                                    "ticket.created",
                                    payload,
                                    &enc_key,
                                )
                                .await
                                {
                                    tracing::error!(invoice_id = %inv_id, error = %e, "Failed to dispatch ticket.created webhook");
                                }
                            });
                        }
                        Ok(None) => {
                            tracing::warn!(invoice_id = %invoice.id, product_id, "Ticket creation returned None (idempotent duplicate or code collision)");
                        }
                        Err(e) => {
                            tracing::error!(invoice_id = %invoice.id, error = %e, "Failed to create ticket for confirmed invoice");
                        }
                    }
                }
            }
            Ok(false) => {}
            Err(e) => {
                tracing::error!(invoice_id = %invoice.id, error = %e, "Failed to check event-backed product");
            }
        }
    }

    // Advance subscription period immediately on payment (with status guard)
    if let Some(ref sub_id) = invoice.subscription_id {
        match crate::subscriptions::renew_from_confirmed_invoice(pool, &invoice.id).await {
            Ok(Some(sub)) => {
                tracing::info!(
                    sub_id,
                    invoice_id = %invoice.id,
                    new_period_end = %sub.current_period_end,
                    "Subscription advanced on payment confirmation"
                );
                let payload = serde_json::json!({
                    "subscription_id": sub.id,
                    "invoice_id": invoice.id,
                    "new_period_start": sub.current_period_start,
                    "new_period_end": sub.current_period_end,
                });
                if let Err(e) = crate::webhooks::dispatch_event(
                    pool,
                    outbound_http,
                    &invoice.merchant_id,
                    "subscription.renewed",
                    payload,
                    &config.encryption_key,
                )
                .await
                {
                    tracing::error!(sub_id, error = %e, "Failed to dispatch subscription.renewed webhook");
                }
            }
            Ok(None) => {
                tracing::debug!(sub_id, "Renewal invoice already applied or ineligible");
            }
            Err(e) => {
                tracing::error!(sub_id, error = %e, "Failed to advance subscription period");
            }
        }
    }

    if invoice.memo_code.starts_with("SETTLE-") { return; }
    if !config.fee_enabled() {
        return;
    }

    let fee_rate = match crate::referrals::service_bps(pool, &invoice.id).await {
        Ok(bps) => bps as f64 / 10000.0,
        Err(e) => { tracing::error!(error=%e,"Missing invoice fee policy"); return; }
    };

    let fee_amount = invoice.price_zec * fee_rate;
    if fee_amount < 0.00025 {
        return;
    }

    if let Err(e) = billing::ensure_billing_cycle(pool, &invoice.merchant_id, config).await {
        tracing::error!(error = %e, "Failed to ensure billing cycle");
    }

    if let Err(e) = billing::create_fee_entry(
        pool,
        &invoice.id,
        &invoice.merchant_id,
        fee_amount,
        fee_rate,
    )
    .await
    {
        tracing::error!(error = %e, "Failed to create fee entry");
    }
}

/// Register a buyer on Luma after payment confirmation.
/// Decrypts stored PII, calls Luma add_guest + get_guest, stores result, then wipes PII.
async fn handle_luma_registration(
    pool: &SqlitePool,
    outbound_http: &reqwest::Client,
    config: &Config,
    invoice: &invoices::Invoice,
    luma_event_id: &str,
    luma_ticket_type_id: Option<&str>,
) {
    // Idempotency: skip if already registered
    let current_status: Option<String> =
        sqlx::query_scalar("SELECT luma_registration_status FROM invoices WHERE id = ?")
            .bind(&invoice.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();

    if current_status.as_deref() == Some("registered") {
        tracing::debug!(invoice_id = %invoice.id, "Luma registration already complete, skipping");
        return;
    }

    let enc_key = &config.encryption_key;

    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT attendee_name, attendee_email FROM invoices WHERE id = ?")
            .bind(&invoice.id)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);

    let (enc_name, enc_email) = match row {
        Some(r) => r,
        None => {
            tracing::error!(invoice_id = %invoice.id, "Invoice not found for Luma registration");
            return;
        }
    };

    let email = match enc_email {
        Some(ref e) if !e.is_empty() => {
            if enc_key.is_empty() {
                e.clone()
            } else {
                match crate::crypto::decrypt(e, enc_key) {
                    Ok(d) => d,
                    Err(err) => {
                        tracing::error!(invoice_id = %invoice.id, error = %err, "Failed to decrypt attendee email");
                        mark_luma_failed(pool, &invoice.id).await;
                        return;
                    }
                }
            }
        }
        _ => {
            tracing::error!(invoice_id = %invoice.id, "No attendee email for Luma registration");
            mark_luma_failed(pool, &invoice.id).await;
            return;
        }
    };

    let name = enc_name
        .as_ref()
        .filter(|n| !n.is_empty())
        .map(|n| {
            if enc_key.is_empty() {
                Ok(n.clone())
            } else {
                crate::crypto::decrypt(n, enc_key)
            }
        })
        .transpose()
        .ok()
        .flatten();

    // Decrypt merchant's Luma API key
    let api_key: Option<String> =
        sqlx::query_scalar("SELECT luma_api_key FROM merchants WHERE id = ?")
            .bind(&invoice.merchant_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten();

    let api_key = match api_key {
        Some(k) if !k.is_empty() => {
            if enc_key.is_empty() {
                k
            } else {
                match crate::crypto::decrypt(&k, enc_key) {
                    Ok(d) => d,
                    Err(err) => {
                        tracing::error!(invoice_id = %invoice.id, error = %err, "Failed to decrypt Luma API key");
                        mark_luma_failed(pool, &invoice.id).await;
                        return;
                    }
                }
            }
        }
        _ => {
            tracing::error!(invoice_id = %invoice.id, "No Luma API key for merchant");
            mark_luma_failed(pool, &invoice.id).await;
            return;
        }
    };

    // Call Luma add_guest
    match crate::luma::add_guest(
        outbound_http,
        &api_key,
        luma_event_id,
        &email,
        name.as_deref(),
        luma_ticket_type_id,
    )
    .await
    {
        Ok(resp) => {
            tracing::info!(
                invoice_id = %invoice.id,
                luma_event_id,
                approval_status = ?resp.approval_status,
                "Luma guest added"
            );
        }
        Err(e) => {
            let err_str = e.to_string();
            tracing::error!(invoice_id = %invoice.id, error = %err_str, "Failed to add guest on Luma");
            if is_transient_luma_error(&err_str) {
                schedule_luma_retry(pool, &invoice.id).await;
            } else {
                mark_luma_failed(pool, &invoice.id).await;
            }
            return;
        }
    }

    // Call Luma get_guest to retrieve check-in QR and full guest record
    let guest_data = match crate::luma::get_guest(outbound_http, &api_key, luma_event_id, &email)
        .await
    {
        Ok(Some(g)) => serde_json::to_string(&g).unwrap_or_else(|_| "{}".into()),
        Ok(None) => {
            tracing::warn!(invoice_id = %invoice.id, "Luma get_guest returned empty after add");
            "{}".into()
        }
        Err(e) => {
            tracing::warn!(invoice_id = %invoice.id, error = %e, "Failed to get guest details from Luma (registration still succeeded)");
            "{}".into()
        }
    };

    // Store result and delete PII
    sqlx::query(
        "UPDATE invoices SET luma_registration_status = 'registered', luma_guest_data = ?, attendee_name = NULL, attendee_email = NULL, luma_retry_at = NULL WHERE id = ?",
    )
    .bind(&guest_data)
    .bind(&invoice.id)
    .execute(pool)
    .await
    .ok();

    tracing::info!(invoice_id = %invoice.id, "Luma registration complete, PII deleted");

    // Dispatch webhook
    let payload = serde_json::json!({
        "invoice_id": invoice.id,
        "product_id": invoice.product_id,
        "luma_event_id": luma_event_id,
        "luma_registered": true,
    });
    let pool = pool.clone();
    let wh_http = outbound_http.clone();
    let merchant_id = invoice.merchant_id.clone();
    let enc_key = config.encryption_key.clone();
    let inv_id = invoice.id.clone();
    tokio::spawn(async move {
        if let Err(e) = webhooks::dispatch_event(
            &pool,
            &wh_http,
            &merchant_id,
            "luma.registered",
            payload,
            &enc_key,
        )
        .await
        {
            tracing::error!(invoice_id = %inv_id, error = %e, "Failed to dispatch luma.registered webhook");
        }
    });
}

fn is_transient_luma_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("429")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
}

const MAX_LUMA_RETRIES: i64 = 5;

async fn schedule_luma_retry(pool: &SqlitePool, invoice_id: &str) {
    let retry_count: i64 =
        sqlx::query_scalar("SELECT COALESCE(luma_retry_count, 0) FROM invoices WHERE id = ?")
            .bind(invoice_id)
            .fetch_one(pool)
            .await
            .unwrap_or(0);

    let new_count = retry_count + 1;
    if new_count > MAX_LUMA_RETRIES {
        tracing::error!(
            invoice_id,
            retries = new_count,
            "Luma registration exceeded max retries, marking failed"
        );
        mark_luma_failed(pool, invoice_id).await;
        return;
    }

    // Exponential backoff: min(60, 5 * 2^(attempt-1)) minutes
    let backoff_minutes = std::cmp::min(60, 5 * (1i64 << (new_count - 1)));
    let retry_at = crate::timefmt::now() + crate::timefmt::Duration::minutes(backoff_minutes);
    let retry_at_str = retry_at.format_naive();

    tracing::warn!(
        invoice_id,
        attempt = new_count,
        retry_at = %retry_at_str,
        "Scheduling Luma registration retry"
    );

    sqlx::query(
        "UPDATE invoices SET luma_registration_status = 'retry', luma_retry_count = ?, luma_retry_at = ? WHERE id = ?"
    )
    .bind(new_count)
    .bind(&retry_at_str)
    .bind(invoice_id)
    .execute(pool)
    .await
    .ok();
}

async fn retry_due_luma_registrations(
    config: &Config,
    pool: &SqlitePool,
    outbound_http: &reqwest::Client,
) {
    let now = crate::timefmt::now().format_naive();

    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT i.id, i.product_id, i.price_id FROM invoices i
         WHERE i.luma_registration_status = 'retry'
         AND i.luma_retry_at IS NOT NULL
         AND i.luma_retry_at <= ?
         AND i.status IN ('detected', 'confirmed')",
    )
    .bind(&now)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    if rows.is_empty() {
        return;
    }

    tracing::info!(
        count = rows.len(),
        "Processing due Luma registration retries"
    );

    for (invoice_id, product_id, price_id) in rows {
        let product_id = match product_id {
            Some(pid) => pid,
            None => continue,
        };

        let invoice = match invoices::get_invoice(pool, &invoice_id).await {
            Ok(Some(inv)) => inv,
            _ => continue,
        };

        let luma_info: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT e.luma_event_id, p.luma_ticket_type_id
             FROM events e
             LEFT JOIN prices p ON p.id = ?
             WHERE e.product_id = ?",
        )
        .bind(price_id.as_deref())
        .bind(&product_id)
        .fetch_optional(pool)
        .await
        .unwrap_or(None);

        let luma_event_id = luma_info.as_ref().and_then(|r| r.0.as_ref());
        if let Some(luma_eid) = luma_event_id {
            tracing::info!(invoice_id = %invoice.id, attempt = "retry", "Retrying Luma registration");
            handle_luma_registration(
                pool,
                outbound_http,
                config,
                &invoice,
                luma_eid,
                luma_info.as_ref().and_then(|r| r.1.as_deref()),
            )
            .await;
        }
    }
}

async fn mark_luma_failed(pool: &SqlitePool, invoice_id: &str) {
    sqlx::query("UPDATE invoices SET luma_registration_status = 'failed', luma_retry_at = NULL WHERE id = ?")
        .bind(invoice_id)
        .execute(pool)
        .await
        .ok();
}

/// After a merchant payment is detected, try to decrypt the same tx against
/// the CipherPay fee UFVK to check if the fee output was included (ZIP 321).
async fn try_detect_fee(pool: &SqlitePool, config: &Config, tx: &decrypt::CheckedTransaction, invoice_id: &str, confirmed_txid: Option<&str>) {
    let Some(txid)=confirmed_txid else { return; };
    let fee_ufvk = match &config.fee_ufvk {
        Some(u) => u,
        None => return,
    };

    let fee_memo_prefix = format!("FEE-{}", invoice_id);

    let outputs = decrypt::decrypt_all_outputs(tx, fee_ufvk);
    let units: i64=outputs.iter().filter(|o|o.memo==fee_memo_prefix).map(|o|o.amount_zatoshis as i64).sum();
    if units>0 {
        if let Err(e)=billing::record_direct_receipt(pool,invoice_id,txid,units).await {
            tracing::error!(error=%e,invoice_id,"Could not record confirmed fee receipt");
        }
    }
}

#[cfg(test)]
mod stall_tests;
#[cfg(test)]
pub(crate) use nu7_block_scan_tests::config as test_config;

#[cfg(test)]
mod payment_confirmation_tests {
    use super::*;
    use std::io::{Read, Write};
    #[tokio::test]
    async fn unconfirmed_partial_payment_never_counts_toward_fulfillment() {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "a").await;
        crate::repair_tests::invoice(&pool, "one", "a").await;
        invoices::record_payment(&pool, "one", "first", 400, crate::timefmt::now())
            .await
            .unwrap();
        invoices::record_payment(&pool, "one", "second", 600, crate::timefmt::now())
            .await
            .unwrap();
        invoices::mark_detected(&pool, "one", "second", 1000)
            .await
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for mut stream in listener.incoming().take(2).map(Result::unwrap) {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                assert!(request.starts_with("GET /v1/transactions/"));
                let body = if request.contains("/first ") {
                    "{\"data\":{\"confirmations\":0,\"block_height\":100},\"meta\":{}}"
                } else {
                    "{\"data\":{\"confirmations\":2},\"meta\":{}}"
                };
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            }
        });
        let total = confirmed_payment_total(&pool, &reqwest::Client::new(), &url, 1, "one")
            .await
            .unwrap();
        assert_eq!(total, 600);
        assert_eq!(
            invoices::get_invoice(&pool, "one")
                .await
                .unwrap()
                .unwrap()
                .status,
            "detected"
        );
        server.join().unwrap();
    }
}

#[cfg(test)]
mod catch_up_window_tests {
    use super::earliest_relevant_height;

    #[test]
    fn window_covers_every_block_at_nu7_spacing() {
        let tip = 3_600_000;
        // An invoice created 3 hours ago spans 432 NU7 blocks (25 s). The old
        // 75 s estimate (144 + 100 = 244 blocks) would have skipped ~188 of them.
        let secs_ago = 3 * 3600;
        let nu7_blocks = secs_ago / 25;
        assert!(earliest_relevant_height(tip, secs_ago) <= tip - nu7_blocks);
        assert!(
            tip - (secs_ago / 75 + 100) > tip - nu7_blocks,
            "old estimate was short"
        );

        // Exact window: ceil(elapsed / 25 s) plus the safety margin.
        assert_eq!(earliest_relevant_height(tip, 3601), tip - (145 + 300));
        assert_eq!(earliest_relevant_height(tip, 0), tip - 300);
    }

    #[test]
    fn window_never_underflows() {
        assert_eq!(earliest_relevant_height(50, 10 * 86_400), 0);
    }
}

#[cfg(test)]
mod nu7_block_scan_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ACTIVATION_HEIGHT: u64 = 4_465_026;
    const COINBASE: (&str, &str) = (
        "98ccf227cfa19e8ad89312500bf724090997443e6ae0656e33b2d5cec99bb608",
        include_str!("fixtures/nu7_testnet/activation_v6_coinbase_4465026.hex"),
    );
    const V5: (&str, &str) = (
        "a85b0f6a352b9699d4221a93eeadbab457862c4dec2a3ac7ccd0d2f034fc89ea",
        include_str!("fixtures/nu7_testnet/activation_v5_4465026.hex"),
    );

    /// Explorer stub serving testnet block 4,465,026 (the NU7 activation block).
    async fn explorer() -> String {
        explorer_with(None, Default::default()).await
    }

    /// Same stub. Records each requested path; when `create_on_tip` is set, invoice
    /// "late" is created just before the chain tip is returned.
    async fn explorer_with(
        create_on_tip: Option<SqlitePool>,
        requested: Arc<RwLock<Vec<String>>>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut buf = [0; 1024];
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let path = line.split(' ').nth(1).unwrap_or("");
                requested.write().await.push(path.to_string());
                let data = match path {
                    "/v1/transactions/paid" => serde_json::json!({"confirmations": 1}),
                    "/v1/network/blockchain-info" => {
                        if let Some(pool) = &create_on_tip {
                            crate::repair_tests::invoice(pool, "late", "m").await;
                        }
                        serde_json::json!({"blocks": ACTIVATION_HEIGHT})
                    }
                    "/v1/blocks/4465026" => serde_json::json!({
                        "height": ACTIVATION_HEIGHT,
                        "transactions": [{"txid": COINBASE.0}, {"txid": V5.0}],
                    }),
                    p if p == format!("/v1/transactions/{}/raw", COINBASE.0) => {
                        serde_json::json!({"hex": COINBASE.1.trim()})
                    }
                    p if p == format!("/v1/transactions/{}/raw", V5.0) => {
                        serde_json::json!({"hex": V5.1.trim()})
                    }
                    _ => serde_json::Value::Null,
                };
                let (status, body) = if data.is_null() {
                    (404, "{}".to_string())
                } else {
                    (
                        200,
                        serde_json::json!({"data": data, "meta": {"network": "testnet"}})
                            .to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        base
    }

    pub(crate) fn config(api_url: String) -> Config {
        Config {
            database_url: "sqlite::memory:".into(),
            cipherscan_api_url: api_url,
            network: "testnet".into(),
            api_host: "127.0.0.1".into(),
            api_port: 0,
            mempool_poll_interval_secs: 5,
            block_poll_interval_secs: 15,
            encryption_key: String::new(),
            invoice_expiry_minutes: 30,
            invoice_confirmations: 1,
            data_purge_days: 30,
            coingecko_api_url: "http://127.0.0.1:9".into(),
            price_cache_secs: 60,
            allowed_origins: vec![],
            cookie_domain: None,
            frontend_url: None,
            smtp_pass: None,
            smtp_from: None,
            fee_ufvk: None,
            fee_address: None,
            fee_rate: 0.0,
            billing_cycle_days_new: 30,
            billing_cycle_days_standard: 30,
            admin_key: None,
            cipherscan_service_key: None,
            checkout_service_key: None,
            webauthn_rp_id: "localhost".into(),
            webauthn_rp_origin: "http://localhost".into(),
            referrals_enabled: false,
        }
    }

    /// With a pending invoice, the block scanner must parse every transaction in
    /// the NU7 activation block and advance its checkpoint past it. Before the parser
    /// upgrade, validation failed with "invalid consensus branch id" and the scanner
    /// retried the same block forever.
    #[tokio::test]
    async fn block_scanner_crosses_nu7_activation_with_pending_invoice() {
        use orchard::keys::{FullViewingKey, SpendingKey};
        use zcash_address::unified::{Encoding, Fvk, Revision, Ufvk, Uitem};

        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        let fvk = FullViewingKey::from(&SpendingKey::from_bytes([7u8; 32]).unwrap());
        let ufvk = Ufvk::try_from_items(Revision::R0, vec![Uitem::Data(Fvk::Orchard(fvk.to_bytes()))])
            .unwrap()
            .encode(&zcash_protocol::consensus::NetworkType::Test);
        sqlx::query("UPDATE merchants SET ufvk = ? WHERE id = 'm'")
            .bind(&ufvk)
            .execute(&pool)
            .await
            .unwrap();
        crate::repair_tests::invoice(&pool, "inv", "m").await;

        let config = config(explorer().await);
        let http = reqwest::Client::new();
        let seen: SeenTxids = Arc::new(RwLock::new(HashMap::new()));
        let last_height = Arc::new(RwLock::new(Some(ACTIVATION_HEIGHT - 1)));
        let mut key_cache = None;
        let prices = PriceService::new(&config.coingecko_api_url, 60);

        scan_blocks(
            &config,
            &pool,
            &http,
            &http,
            &seen,
            &last_height,
            &mut key_cache,
            &prices,
            &mut BlockProgress::default(),
        )
        .await
        .expect("scan of the NU7 activation block must succeed");

        assert_eq!(*last_height.read().await, Some(ACTIVATION_HEIGHT));
        let persisted: Option<String> =
            sqlx::query_scalar("SELECT value FROM scanner_state WHERE key = 'last_height'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(persisted.as_deref(), Some("4465026"));
        let invoice = invoices::get_invoice(&pool, "inv").await.unwrap().unwrap();
        assert_eq!(invoice.status, "pending");
    }

    async fn scan(pool: &SqlitePool, api_url: String, last_height: &Arc<RwLock<Option<u64>>>) {
        let config = config(api_url);
        let http = reqwest::Client::new();
        let prices = PriceService::new(&config.coingecko_api_url, 60);
        let seen: SeenTxids = Arc::new(RwLock::new(HashMap::new()));
        scan_blocks(&config, pool, &http, &http, &seen, last_height, &mut None, &prices, &mut BlockProgress::default())
            .await
            .unwrap();
    }

    async fn shop() -> SqlitePool {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        pool
    }

    async fn status(pool: &SqlitePool, id: &str) -> (String, i64, String) {
        let i = invoices::get_invoice(pool, id).await.unwrap().unwrap();
        (i.status, i.received_zatoshis, i.expires_at)
    }

    async fn see_payment(pool: &SqlitePool, txid: &str, zatoshis: i64) {
        let invoice = invoices::get_invoice(pool, "inv").await.unwrap().unwrap();
        let totals = HashMap::from([("inv".to_string(), (invoice, zatoshis))]);
        let http = reqwest::Client::new();
        invoice_detection::apply_mempool_invoice_totals(
            pool,
            &http,
            &config("http://127.0.0.1:9".into()),
            txid,
            Some(crate::timefmt::now()),
            &totals,
        )
        .await
        .unwrap();
    }

    /// A payment that needs longer than its 30 minute detection window to be mined
    /// must still confirm once it is.
    #[tokio::test]
    async fn detected_invoice_confirms_after_its_expiry_has_passed() {
        let pool = shop().await;
        crate::repair_tests::invoice(&pool, "inv", "m").await;
        invoices::record_payment(&pool, "inv", "paid", 1000, crate::timefmt::now()).await.unwrap();
        assert!(invoices::mark_detected(&pool, "inv", "paid", 1000).await.unwrap());
        sqlx::query("UPDATE invoices SET expires_at = '2020-01-01T00:00:00Z' WHERE id = 'inv'")
            .execute(&pool)
            .await
            .unwrap();
        let tip = Arc::new(RwLock::new(Some(ACTIVATION_HEIGHT)));
        scan(&pool, explorer().await, &tip).await;
        assert_eq!(status(&pool, "inv").await.0, "confirmed");
    }

    #[tokio::test]
    async fn small_top_up_that_completes_the_invoice_is_accepted() {
        let pool = shop().await;
        crate::repair_tests::invoice(&pool, "inv", "m").await;
        sqlx::query("UPDATE invoices SET price_zatoshis = 10000000 WHERE id = 'inv'")
            .execute(&pool)
            .await
            .unwrap();
        // Dust alone never counts.
        see_payment(&pool, "dust", 60_000).await;
        assert_eq!(status(&pool, "inv").await.1, 0);
        see_payment(&pool, "first", 9_900_000).await;
        assert_eq!(status(&pool, "inv").await.0, "underpaid");
        // Below the 1% dust floor, but it is what checkout asks the buyer to add.
        see_payment(&pool, "second", 100_000 - 1).await;
        let (state, received, _) = status(&pool, "inv").await;
        assert_eq!((state.as_str(), received), ("detected", 9_999_999));
    }

    #[tokio::test]
    async fn seeing_the_same_payment_again_does_not_extend_expiry() {
        let pool = shop().await;
        crate::repair_tests::invoice(&pool, "inv", "m").await;
        sqlx::query("UPDATE invoices SET price_zatoshis = 10000000 WHERE id = 'inv'")
            .execute(&pool)
            .await
            .unwrap();
        see_payment(&pool, "first", 5_000_000).await;
        sqlx::query("UPDATE invoices SET expires_at = '2099-01-01T00:00:00Z' WHERE id = 'inv'")
            .execute(&pool)
            .await
            .unwrap();
        see_payment(&pool, "first", 5_000_000).await;
        assert_eq!(status(&pool, "inv").await.2, "2099-01-01T00:00:00Z");
    }

    /// An invoice created while the idle scanner is fetching the tip must have the
    /// blocks up to that tip scanned, not skipped.
    #[tokio::test]
    async fn idle_scanner_does_not_skip_blocks_for_a_just_created_invoice() {
        let pool = shop().await;
        let requested: Arc<RwLock<Vec<String>>> = Default::default();
        let url = explorer_with(Some(pool.clone()), requested.clone()).await;
        let last_height = Arc::new(RwLock::new(Some(ACTIVATION_HEIGHT - 1)));
        scan(&pool, url, &last_height).await;
        assert!(requested.read().await.iter().any(|p| p == "/v1/blocks/4465026"));
        assert_eq!(*last_height.read().await, Some(ACTIVATION_HEIGHT));
    }
}
