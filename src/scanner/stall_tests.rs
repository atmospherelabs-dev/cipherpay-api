//! Payments and expiry while the scanner, the explorer or the parser falls behind.
use super::*;
use crate::timefmt::now;
use decrypt::tests::payment_txid as payment;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const COINBASE: &str = "98ccf227cfa19e8ad89312500bf724090997443e6ae0656e33b2d5cec99bb608";
/// The explorer serves bytes the parser rejects.
const UNREADABLE: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const HEIGHT: u64 = 4_726_020;
const PAID: i64 = 2_000_000;

struct TestBlock {
    time: OffsetDateTime,
    txids: Vec<&'static str>,
}

/// Explorer stub with an editable chain. Heights without an entry hold one coinbase.
#[derive(Default)]
struct Chain {
    down: bool,
    tip: u64,
    blocks: HashMap<u64, TestBlock>,
    mempool: Vec<&'static str>,
    /// Mempool transactions the explorer counts but does not list.
    unlisted: usize,
    requested: Vec<String>,
    /// Serve another transaction's bytes under every txid: the payment's, except for the payment.
    swap_bytes: bool,
}

struct Shop {
    pool: SqlitePool,
    config: Config,
    chain: Arc<RwLock<Chain>>,
    last_height: Arc<RwLock<Option<u64>>>,
    mempool_reads: RwLock<Vec<OffsetDateTime>>,
    progress: BlockProgress,
    unreadable: HashSet<String>,
    seen: SeenTxids,
}

async fn serve(chain: Arc<RwLock<Chain>>) -> String {
    let coinbase =
        include_str!("fixtures/nu7_testnet/activation_v6_coinbase_4465026.hex").trim();
    let mut unknown_branch = hex::decode(coinbase).unwrap();
    unknown_branch[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    let unreadable = hex::encode(unknown_branch);
    let payment_hex = decrypt::tests::payment_to_test_merchant().0;
    let raw = |txid: &str| format!("transactions/{txid}/raw");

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
            let line = String::from_utf8_lossy(&request).into_owned();
            let path = line.split(' ').nth(1).unwrap_or("").to_string();
            let mut chain = chain.write().await;
            chain.requested.push(path.clone());
            let tx_list = |txids: &[&str]| -> Vec<serde_json::Value> {
                txids.iter().map(|t| serde_json::json!({ "txid": t })).collect()
            };
            let data = match path.trim_start_matches("/v1/") {
                _ if chain.down => serde_json::Value::Null,
                "network/blockchain-info" => serde_json::json!({ "blocks": chain.tip }),
                "mempool" => serde_json::json!({
                    "count": chain.mempool.len() + chain.unlisted,
                    "transactions": tx_list(&chain.mempool),
                }),
                p if p == format!("transactions/{}", payment()) => {
                    serde_json::json!({ "confirmations": 3 })
                }
                p if p.starts_with("transactions/") && chain.swap_bytes => {
                    let other = if p == raw(payment()) { coinbase } else { payment_hex.as_str() };
                    serde_json::json!({ "hex": other })
                }
                p if p == raw(payment()) => serde_json::json!({ "hex": payment_hex }),
                p if p == raw(UNREADABLE) => serde_json::json!({ "hex": unreadable }),
                p if p == raw(COINBASE) => serde_json::json!({ "hex": coinbase }),
                p => match p.strip_prefix("blocks/").map(|h| h.parse::<u64>().unwrap()) {
                    Some(h) => {
                        let default = TestBlock { time: fresh(), txids: vec![COINBASE] };
                        let block = chain.blocks.get(&h).unwrap_or(&default);
                        serde_json::json!({
                            "timestamp": block.time.unix_timestamp().to_string(),
                            "transactions": tx_list(&block.txids),
                        })
                    }
                    None => serde_json::Value::Null,
                },
            };
            let status = if data.is_null() { 503 } else { 200 };
            let body = serde_json::json!({ "data": data, "meta": {} }).to_string();
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    base
}

impl Shop {
    /// A merchant whose scanner last saw the block before `HEIGHT`.
    async fn new() -> Self {
        let pool = crate::repair_tests::pool().await;
        crate::repair_tests::merchant(&pool, "m").await;
        sqlx::query("UPDATE merchants SET ufvk = ? WHERE id = 'm'")
            .bind(decrypt::tests::payment_to_test_merchant().1)
            .execute(&pool)
            .await
            .unwrap();
        let chain = Arc::new(RwLock::new(Chain { tip: HEIGHT, ..Default::default() }));
        let config = test_config(serve(chain.clone()).await);
        Self {
            pool,
            config,
            chain,
            last_height: Arc::new(RwLock::new(Some(HEIGHT - 1))),
            mempool_reads: Default::default(),
            progress: BlockProgress::default(),
            unreadable: HashSet::new(),
            seen: Default::default(),
        }
    }

    /// An open invoice for exactly what the test payment sends.
    async fn invoice(&self, expires_at: OffsetDateTime) {
        crate::repair_tests::invoice(&self.pool, "inv", "m").await;
        sqlx::query("UPDATE invoices SET price_zatoshis = ?, expires_at = ?, created_at = ?, orchard_receiver_hex = ? WHERE id = 'inv'")
            .bind(PAID)
            .bind(expires_at.format_z())
            .bind((expires_at - Duration::minutes(30)).format_z())
            .bind(hex::encode(decrypt::tests::payment_to_test_merchant().2))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn mine(&self, height: u64, time: OffsetDateTime, txids: Vec<&'static str>) {
        let mut chain = self.chain.write().await;
        chain.blocks.insert(height, TestBlock { time, txids });
        chain.tip = chain.tip.max(height);
    }

    async fn scan_blocks(&mut self) -> anyhow::Result<()> {
        let http = reqwest::Client::new();
        let prices = PriceService::new(&self.config.coingecko_api_url, 60);
        scan_blocks_and_expire(
            &self.config,
            &self.pool,
            &http,
            &http,
            &self.seen,
            &self.last_height,
            &mut None,
            &prices,
            &self.mempool_reads,
            &mut self.progress,
        )
        .await
    }

    async fn scan_mempool(&mut self) -> Option<OffsetDateTime> {
        let http = reqwest::Client::new();
        let read = scan_mempool(
            &self.config,
            &self.pool,
            &http,
            &http,
            &self.seen,
            &mut self.unreadable,
            &mut None,
        )
        .await
        .unwrap();
        if let Some(read_at) = read {
            remember_mempool_read(&mut *self.mempool_reads.write().await, read_at);
        }
        read
    }

    async fn push(&self, received_at: OffsetDateTime) {
        let push = ws::MempoolPush {
            txid: payment().into(),
            raw_hex: decrypt::tests::payment_to_test_merchant().0,
            received_at,
        };
        let http = reqwest::Client::new();
        process_ws_mempool_tx(&self.config, &self.pool, &http, &http, &push, &mut None)
            .await
            .unwrap();
    }

    async fn status(&self) -> (String, i64) {
        let i = invoices::get_invoice(&self.pool, "inv").await.unwrap().unwrap();
        (i.status, i.received_zatoshis)
    }

    async fn late(&self) -> i64 {
        invoices::get_invoice(&self.pool, "inv").await.unwrap().unwrap().late_zatoshis
    }

    async fn webhooks(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT event_type FROM webhook_deliveries ORDER BY rowid")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn requests(&self, path: &str) -> usize {
        self.chain.read().await.requested.iter().filter(|p| *p == path).count()
    }
}

fn ago(minutes: i64) -> OffsetDateTime {
    now() - Duration::minutes(minutes)
}

/// Block time newer than every mempool read of the test.
fn fresh() -> OffsetDateTime {
    now() + Duration::seconds(30)
}

fn pending() -> (String, i64) {
    ("pending".into(), 0)
}

#[tokio::test]
async fn payment_made_on_time_during_an_outage_is_credited_after_it() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(60)).await;
    shop.mine(HEIGHT, ago(62), vec![COINBASE, payment()]).await;
    shop.mine(HEIGHT + 1, fresh(), vec![COINBASE]).await;

    shop.chain.write().await.down = true;
    assert!(shop.scan_blocks().await.is_err());
    assert_eq!(shop.status().await, pending(), "must not expire during an outage");

    shop.chain.write().await.down = false;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("detected".into(), PAID));
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("confirmed".into(), PAID));
    assert_eq!(shop.webhooks().await, ["detected", "confirmed"]);
}

#[tokio::test]
async fn payment_mined_shortly_after_the_deadline_is_credited_but_a_late_one_is_not() {
    for (mined_after, expected) in [(5, ("detected", PAID)), (11, ("expired", 0))] {
        let mut shop = Shop::new().await;
        shop.invoice(ago(60)).await;
        shop.mine(HEIGHT, ago(60 - mined_after), vec![COINBASE, payment()]).await;
        shop.mine(HEIGHT + 1, fresh(), vec![COINBASE]).await;
        shop.scan_mempool().await.unwrap();
        shop.scan_blocks().await.unwrap();
        let (status, received) = shop.status().await;
        assert_eq!((status.as_str(), received), expected, "mined {mined_after} min late");
        let late = if status == "expired" { PAID } else { 0 };
        assert_eq!(shop.late().await, late, "mined {mined_after} min late");
    }
}

#[tokio::test]
async fn invoices_expire_only_once_the_scanner_has_caught_up() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(20)).await;
    shop.chain.write().await.tip = HEIGHT + 149;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(*shop.last_height.read().await, Some(HEIGHT + 99));
    assert_eq!(shop.status().await, pending());
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("expired".into(), 0));
    assert_eq!(shop.webhooks().await, ["expired"]);
}

/// An explorer whose node stopped following the chain still answers every request.
#[tokio::test]
async fn invoices_do_not_expire_on_a_frozen_tip() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(30)).await;
    shop.mine(HEIGHT, ago(60), vec![COINBASE]).await;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending());
    shop.mine(HEIGHT + 1, fresh(), vec![COINBASE]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("expired".into(), 0));
}

/// The explorer lists a block a while after its transactions have left the mempool.
#[tokio::test]
async fn payment_in_a_block_the_explorer_has_not_listed_yet_is_credited() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(2)).await;
    shop.mine(HEIGHT, ago(4), vec![COINBASE]).await;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending(), "the tip is older than the mempool read");
    shop.mine(HEIGHT + 1, ago(3), vec![COINBASE, payment()]).await;
    shop.mine(HEIGHT + 2, fresh(), vec![COINBASE]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("detected".into(), PAID));
}

#[tokio::test]
async fn a_truncated_mempool_list_does_not_settle_a_deadline() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(2)).await;
    shop.chain.write().await.unlisted = 1;
    assert_eq!(shop.scan_mempool().await, None);
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending());
}

#[test]
fn deadlines_are_covered_up_to_the_last_read_older_than_the_tip() {
    let tip = now();
    let at = |seconds: i64| tip + Duration::seconds(seconds);
    assert_eq!(deadlines_covered(&[at(-60), at(-30), at(1)], tip), at(-30 - 20 - 60));
    assert_eq!(deadlines_covered(&[at(1)], tip), tip - PAYMENT_GRACE);
    assert_eq!(deadlines_covered(&[], tip), tip - PAYMENT_GRACE);
}

#[tokio::test]
async fn deadline_waits_for_a_mempool_read_or_for_enough_blocks() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(2)).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending(), "the mempool was never read");
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await.0, "expired");

    let mut shop = Shop::new().await;
    shop.invoice(ago(11)).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await.0, "expired", "blocks alone settle older deadlines");
}

#[tokio::test]
async fn unreadable_mempool_transaction_does_not_hide_the_others() {
    let mut shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(30)).await;
    shop.chain.write().await.mempool = vec![UNREADABLE, payment()];
    assert_eq!(shop.scan_mempool().await, None, "the read was not complete");
    assert_eq!(shop.status().await, ("detected".into(), PAID));

    // It is not fetched again, and stops counting once it leaves the mempool.
    assert_eq!(shop.scan_mempool().await, None);
    assert_eq!(shop.requests(&format!("/v1/transactions/{UNREADABLE}/raw")).await, 1);
    shop.chain.write().await.mempool = vec![payment()];
    assert!(shop.scan_mempool().await.is_some());
}

#[tokio::test]
async fn block_scan_still_stops_at_an_unreadable_transaction() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(60)).await;
    shop.mine(HEIGHT, now(), vec![COINBASE, UNREADABLE]).await;
    assert!(shop.scan_blocks().await.is_err());
    assert_eq!(*shop.last_height.read().await, Some(HEIGHT - 1));
    assert_eq!(shop.status().await, pending());
}

/// A payment can leave the mempool for a block mined just before the read, which the explorer
/// lists only later. A tip older than the read must not settle the deadline.
#[tokio::test]
async fn payment_mined_between_the_tip_and_the_mempool_read_is_credited() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(5)).await;
    shop.mine(HEIGHT, now() - Duration::seconds(10), vec![COINBASE]).await;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending());
    shop.mine(HEIGHT + 1, now() - Duration::seconds(5), vec![COINBASE, payment()]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("detected".into(), PAID));
}

#[tokio::test]
async fn pushed_payment_may_arrive_shortly_after_the_deadline() {
    for (seconds_late, expected) in [
        (-5, ("detected".into(), PAID)),
        (5, ("detected".into(), PAID)),
        (55, ("detected".into(), PAID)),
        (65, pending()),
    ] {
        let shop = Shop::new().await;
        let deadline = ago(2);
        shop.invoice(deadline).await;
        shop.push(deadline + Duration::seconds(seconds_late)).await;
        assert_eq!(shop.status().await, expected, "{seconds_late} s after the deadline");
    }
}

/// The blocks after the deadline may not include the payment yet.
#[tokio::test]
async fn invoice_stays_open_until_a_last_second_payment_had_time_to_arrive() {
    let mut shop = Shop::new().await;
    shop.invoice(now() - Duration::seconds(45)).await;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending());

    shop.push(now()).await;
    assert_eq!(shop.status().await, ("detected".into(), PAID));
    shop.mine(HEIGHT + 1, fresh(), vec![COINBASE]).await;
    shop.scan_mempool().await.unwrap();
    shop.scan_blocks().await.unwrap();
    assert!(!shop.webhooks().await.contains(&"expired".to_string()));
}

#[tokio::test]
async fn idle_scanner_reports_blocks_it_cannot_parse() {
    let mut shop = Shop::new().await;
    shop.mine(HEIGHT, now(), vec![COINBASE, UNREADABLE]).await;
    let error = shop.scan_blocks().await.unwrap_err().to_string();
    assert!(error.contains("Cannot read block"), "{error}");
    assert_eq!(*shop.last_height.read().await, Some(HEIGHT - 1));

    // Once blocks can be read again it catches up, and does not probe on every pass.
    shop.mine(HEIGHT, now(), vec![COINBASE]).await;
    let before = shop.requests(&format!("/v1/transactions/{COINBASE}/raw")).await;
    shop.scan_blocks().await.unwrap();
    shop.mine(HEIGHT + 1, fresh(), vec![COINBASE]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(*shop.last_height.read().await, Some(HEIGHT + 1));
    assert_eq!(shop.requests(&format!("/v1/transactions/{COINBASE}/raw")).await, before + 1);
}

/// A cross-chain quote locks the price until the invoice deadline. The buyer may still pay
/// ZEC directly until then, whenever the scanner gets to read it.
#[tokio::test]
async fn direct_payment_on_a_crosschain_invoice_is_judged_by_when_it_was_sent() {
    for (mined, expected) in [(62, ("detected", PAID)), (49, ("expired", 0))] {
        let mut shop = Shop::new().await;
        shop.invoice(ago(60)).await;
        sqlx::raw_sql(
            "UPDATE invoices SET exact_payment = 1;
             INSERT INTO crosschain_attempts (invoice_id, state, price_expires_at)
             SELECT id, 'CREATING', expires_at FROM invoices;",
        )
        .execute(&shop.pool)
        .await
        .unwrap();
        shop.mine(HEIGHT, ago(mined), vec![COINBASE, payment()]).await;
        shop.mine(HEIGHT + 1, fresh(), vec![COINBASE]).await;
        shop.scan_mempool().await.unwrap();
        shop.scan_blocks().await.unwrap();
        let (status, received) = shop.status().await;
        assert_eq!((status.as_str(), received), expected, "mined {mined} min ago");
    }
}

/// Recovery keeps an invoice open for the provider's delivery, long after its price expired.
#[tokio::test]
async fn reopened_crosschain_invoice_still_refuses_a_late_direct_payment() {
    let mut shop = Shop::new().await;
    shop.invoice(now() + Duration::hours(24)).await;
    sqlx::query("INSERT INTO crosschain_attempts (invoice_id, state, price_expires_at) VALUES ('inv', 'CREATING', ?)")
        .bind(ago(60).format_z())
        .execute(&shop.pool)
        .await
        .unwrap();
    shop.chain.write().await.mempool = vec![payment()];
    shop.scan_mempool().await.unwrap();
    assert_eq!(shop.status().await, pending());
    shop.mine(HEIGHT, now(), vec![COINBASE, payment()]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, pending());
}

/// The payment's bytes served under other txids must not credit an invoice, and must not make
/// the scanner give up on the transactions that were really listed.
#[tokio::test]
async fn bytes_of_another_transaction_credit_nothing_and_are_fetched_again() {
    let mut shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(30)).await;
    {
        let mut chain = shop.chain.write().await;
        chain.mempool = vec![COINBASE, payment()];
        chain.swap_bytes = true;
    }
    assert_eq!(shop.scan_mempool().await, None, "the read was not complete");
    assert!(shop.unreadable.is_empty());
    assert_eq!(shop.status().await, pending());

    shop.mine(HEIGHT, now(), vec![payment(), COINBASE]).await;
    assert!(shop.scan_blocks().await.is_err());
    assert_eq!(*shop.last_height.read().await, Some(HEIGHT - 1), "the block is read again");

    shop.chain.write().await.swap_bytes = false;
    assert!(shop.scan_mempool().await.is_some());
    assert_eq!(shop.status().await.1, PAID, "the mempool fetched it again");
    shop.scan_blocks().await.unwrap();
    assert_eq!(*shop.last_height.read().await, Some(HEIGHT));
    let (_, received) = shop.status().await;
    assert_eq!(received, PAID, "credited once");
}

/// A new install has no saved height. If its first scan fails, the retry must not start at
/// the newer tip and skip the block.
#[tokio::test]
async fn a_failed_first_scan_does_not_skip_its_block() {
    let mut shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(30)).await;
    *shop.last_height.write().await = None;
    shop.mine(HEIGHT, now(), vec![payment()]).await;
    shop.chain.write().await.swap_bytes = true;
    assert!(shop.scan_blocks().await.is_err());

    shop.chain.write().await.swap_bytes = false;
    shop.mine(HEIGHT + 1, now(), vec![COINBASE]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await.1, PAID);
}

#[tokio::test]
async fn pushed_bytes_of_another_transaction_are_refused() {
    let shop = Shop::new().await;
    let http = reqwest::Client::new();
    let push = |txid: &str| ws::MempoolPush {
        txid: txid.into(),
        raw_hex: decrypt::tests::payment_to_test_merchant().0,
        received_at: now(),
    };
    // Also without an open invoice: an accepted push is marked as seen and not fetched again.
    for with_invoice in [false, true] {
        if with_invoice {
            shop.invoice(now() + Duration::minutes(30)).await;
        }
        let result =
            process_ws_mempool_tx(&shop.config, &shop.pool, &http, &http, &push(COINBASE), &mut None)
                .await;
        assert!(result.unwrap_err().to_string().contains("Txid mismatch"));
    }
    assert_eq!(shop.status().await, pending());
}

/// Payments are recorded under the txid of the bytes, whatever the case it was announced in.
#[tokio::test]
async fn a_payment_announced_in_upper_case_is_credited_once() {
    let mut shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(30)).await;
    let http = reqwest::Client::new();
    let push = ws::MempoolPush {
        txid: payment().to_uppercase(),
        raw_hex: decrypt::tests::payment_to_test_merchant().0,
        received_at: now(),
    };
    process_ws_mempool_tx(&shop.config, &shop.pool, &http, &http, &push, &mut None).await.unwrap();
    shop.mine(HEIGHT, now(), vec![COINBASE, payment()]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await.1, PAID);
    let recorded: Vec<String> = sqlx::query_scalar("SELECT txid FROM invoice_payments")
        .fetch_all(&shop.pool)
        .await
        .unwrap();
    assert_eq!(recorded, [payment()]);
}

#[tokio::test]
async fn payment_to_a_cancelled_invoice_is_reported_once_and_never_reopens_it() {
    let mut shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(20)).await;
    assert_eq!(invoices::cancel(&shop.pool, "inv").await.unwrap(), invoices::CancelOutcome::Cancelled);

    // Unmined, it may still never arrive.
    shop.chain.write().await.mempool = vec![payment()];
    shop.scan_mempool().await.unwrap();
    assert_eq!(shop.late().await, 0);

    shop.mine(HEIGHT, now(), vec![COINBASE, payment()]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("expired".into(), 0));
    assert_eq!(shop.late().await, PAID);
    assert_eq!(shop.webhooks().await, ["expired", "late_payment"]);

    *shop.last_height.write().await = Some(HEIGHT - 1);
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.late().await, PAID);
    assert_eq!(shop.webhooks().await, ["expired", "late_payment"]);
}

/// The scanner reads the open invoices first; one may be cancelled before it gets to them.
#[tokio::test]
async fn cancelling_while_a_payment_is_being_read_loses_nothing() {
    let shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(20)).await;
    invoices::cancel(&shop.pool, "inv").await.unwrap();
    let total = invoices::record_payment(&shop.pool, "inv", "tx", PAID, now()).await.unwrap();
    assert_eq!(total, 0);
    assert!(!invoices::is_credited(&shop.pool, "inv", "tx").await.unwrap());
    // Reported late, it is never credited afterwards, even if the invoice is open again.
    assert!(invoices::record_late_payment(&shop.pool, "inv", "tx", PAID).await.unwrap());
    sqlx::query("UPDATE invoices SET status = 'pending'").execute(&shop.pool).await.unwrap();
    assert_eq!(invoices::record_payment(&shop.pool, "inv", "tx", PAID, now()).await.unwrap(), 0);

    let shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(20)).await;
    invoices::record_payment(&shop.pool, "inv", "tx", PAID, now()).await.unwrap();
    assert_eq!(invoices::cancel(&shop.pool, "inv").await.unwrap(), invoices::CancelOutcome::NotOpen);
    assert_eq!(shop.status().await, ("pending".into(), PAID));
    // The same transaction is never also a late one.
    assert!(!invoices::record_late_payment(&shop.pool, "inv", "tx", PAID).await.unwrap());
}

#[tokio::test]
async fn an_invoice_reopened_after_expiry_is_still_paid_normally() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(5)).await;
    sqlx::query("UPDATE invoices SET status = 'expired' WHERE id = 'inv'").execute(&shop.pool).await.unwrap();
    let rates = PriceService::fixed(100.0).get_rates().await.unwrap();
    invoices::finalize_invoice(&shop.pool, "inv", &rates).await.unwrap();
    sqlx::query("UPDATE invoices SET price_zatoshis = ? WHERE id = 'inv'")
        .bind(PAID).execute(&shop.pool).await.unwrap();
    shop.mine(HEIGHT, now(), vec![COINBASE, payment()]).await;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.status().await, ("detected".into(), PAID));
    assert_eq!(shop.late().await, 0);
}

#[tokio::test]
async fn an_invoice_waits_for_its_own_number_of_confirmations() {
    // The explorer reports three.
    for (required, expected) in [(4, "detected"), (3, "confirmed")] {
        let mut shop = Shop::new().await;
        shop.invoice(now() + Duration::minutes(20)).await;
        sqlx::query("UPDATE invoices SET required_confirmations = ? WHERE id = 'inv'")
            .bind(required).execute(&shop.pool).await.unwrap();
        shop.mine(HEIGHT, now(), vec![COINBASE, payment()]).await;
        shop.scan_blocks().await.unwrap();
        shop.scan_blocks().await.unwrap();
        assert_eq!(shop.status().await.0, expected);
    }
}

#[tokio::test]
async fn an_invoice_that_can_still_be_paid_from_another_chain_is_not_cancelled() {
    let shop = Shop::new().await;
    shop.invoice(now() + Duration::minutes(20)).await;
    sqlx::query("INSERT INTO crosschain_attempts (invoice_id, state) VALUES ('inv', 'PENDING_DEPOSIT')")
        .execute(&shop.pool).await.unwrap();
    assert_eq!(invoices::cancel(&shop.pool, "inv").await.unwrap(), invoices::CancelOutcome::NotOpen);
    assert_eq!(shop.status().await, pending());
}

/// The scanner was down for two days; the payment was mined just after the cancel.
#[tokio::test]
async fn a_late_payment_is_reported_after_a_long_outage() {
    let mut shop = Shop::new().await;
    shop.invoice(ago(60 * 48)).await;
    sqlx::query("UPDATE invoices SET status = 'expired', cancelled_at = expires_at, created_at = expires_at")
        .execute(&shop.pool).await.unwrap();
    shop.mine(HEIGHT, ago(60 * 47), vec![COINBASE, payment()]).await;
    shop.chain.write().await.tip = HEIGHT + 2500;
    shop.scan_blocks().await.unwrap();
    assert_eq!(shop.late().await, PAID);
}

/// The bill belongs to the merchant but is paid to CipherPay's wallet, which only the fee key
/// can read.
#[tokio::test]
async fn paying_the_fee_bill_restores_the_account() {
    use zcash_address::unified::{Address, Encoding, Receiver, Revision, Uitem};
    let mut shop = Shop::new().await;
    let (_, fee_key, receiver) = decrypt::tests::payment_to_test_merchant();
    let fee_address = Address::try_from_items(Revision::R0, vec![Uitem::Data(Receiver::Orchard(receiver))])
        .unwrap()
        .encode(&zcash_protocol::consensus::NetworkType::Test);
    shop.config.fee_ufvk = Some(fee_key);
    shop.config.fee_address = Some(fee_address.clone());
    shop.config.fee_rate = 0.01;
    sqlx::query("UPDATE merchants SET ufvk = 'another-wallet', billing_status = 'suspended'")
        .execute(&shop.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO billing_cycles (id, merchant_id, period_start, period_end, status, grace_until,
             total_fees_zatoshis, outstanding_zatoshis, total_fees_zec, outstanding_zec)
         VALUES ('bill', 'm', ?1, ?1, 'suspended', ?1, ?2, ?2, ?2 / 1e8, ?2 / 1e8)",
    )
    .bind(ago(60 * 24).format_z()).bind(PAID).execute(&shop.pool).await.unwrap();
    let (bill, owed) = billing::settle(&shop.pool, "m", &fee_address, 900.0, 1000.0)
        .await.unwrap().unwrap();
    assert_eq!(owed, PAID);

    let http = reqwest::Client::new();
    let memo = invoices::get_invoice(&shop.pool, &bill).await.unwrap().unwrap().memo_code;
    for (memo, expected) in [("SETTLE-00000000", "pending"), (memo.as_str(), "detected")] {
        let raw_hex = decrypt::tests::payment_with_memo(memo).0;
        let push = ws::MempoolPush { txid: decrypt::tests::txid_of(&raw_hex), raw_hex, received_at: now() };
        process_ws_mempool_tx(&shop.config, &shop.pool, &http, &http, &push, &mut None).await.unwrap();
        let invoice = invoices::get_invoice(&shop.pool, &bill).await.unwrap().unwrap();
        assert_eq!(invoice.status, expected);
    }
    assert!(invoices::mark_confirmed(&shop.pool, &bill, None, None).await.unwrap());
    billing::check_settlement_payments(&shop.pool, &shop.config).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT billing_status FROM merchants WHERE id = 'm'")
        .fetch_one(&shop.pool).await.unwrap();
    assert_eq!(status, "active");
}
