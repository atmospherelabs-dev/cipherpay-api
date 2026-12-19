-- CipherPay commercial baseline: read-only, aggregate counts only.
--
-- Run it through scripts/metrics/baseline.sh, which opens the database
-- read-only and creates the TEMP table `excluded_merchant` (filled from an
-- optional private exclusion file) before this file runs. See README.md.
--
-- Conventions
--   * Money is integer zatoshis (1 ZEC = 100,000,000). No floats are summed.
--   * NULL means "not recorded / unknown / no rows", never zero. Sums are not
--     wrapped in COALESCE on purpose.
--   * "Paid" = invoice status 'confirmed' or 'refunded'. Source:
--     src/invoices/mod.rs — mark_confirmed only moves 'detected' to
--     'confirmed' (exact-payment invoices only once fully paid), and
--     mark_refunded only moves 'confirmed' to 'refunded', so both were
--     confirmed on-chain. 'detected' (seen, not yet confirmed) and
--     'underpaid' are reported separately and never counted as paid.
--   * Fee settlement invoices are stored under the merchant's own id with
--     memo_code 'SETTLE-…' (src/billing/mod.rs create_settlement_invoice; the
--     scanner skips fees for them the same way). They are CipherPay revenue,
--     not merchant sales, so they are removed from merchant metrics.
--   * Paid time = COALESCE(confirmed_at, detected_at). ISO week = the Monday
--     of the week (works on SQLite builds without strftime('%V')).
--   * Timestamps are UTC text '%Y-%m-%dT%H:%M:%SZ'. "Now" = the time of the run.

-- ---------------------------------------------------------------------------
-- Setup (TEMP schema only; the main database is opened read-only)
-- ---------------------------------------------------------------------------
CREATE TEMP TABLE IF NOT EXISTS excluded_merchant (
    id TEXT PRIMARY KEY,
    reason TEXT NOT NULL DEFAULT 'owner_list'
);

-- Merchant classification. owner_list wins; otherwise a name heuristic flags
-- obvious test/internal accounts. Names are never output.
CREATE TEMP VIEW v_merchant AS
SELECT
    m.id,
    m.created_at,
    CASE
        WHEN x.id IS NOT NULL THEN 'owner_list'
        WHEN lower(m.name) LIKE '%test%'
          OR lower(m.name) LIKE '%demo%'
          OR lower(m.name) LIKE '%sandbox%'
          OR lower(m.name) LIKE '%example%'
          OR lower(m.name) LIKE '%cipherpay%'
          OR lower(m.name) LIKE '%cipherscan%'
          OR lower(m.name) LIKE '%zecblock%'
          OR lower(m.name) LIKE '%zipher%'
          OR lower(m.name) LIKE '%atmosphere%'
            THEN 'name_heuristic'
    END AS excluded_reason
FROM main.merchants m
LEFT JOIN temp.excluded_merchant x ON x.id = m.id;

CREATE TEMP VIEW v_paid AS
SELECT
    i.id,
    i.merchant_id,
    i.status,
    i.received_zatoshis,
    i.price_zatoshis,
    COALESCE(i.confirmed_at, i.detected_at) AS paid_at,
    substr(COALESCE(i.confirmed_at, i.detected_at), 1, 7) AS paid_month,
    date(substr(COALESCE(i.confirmed_at, i.detected_at), 1, 10),
         '-' || ((CAST(strftime('%w', substr(COALESCE(i.confirmed_at, i.detected_at), 1, 10)) AS INTEGER) + 6) % 7) || ' days'
    ) AS paid_iso_week,
    vm.excluded_reason
FROM main.invoices i
JOIN v_merchant vm ON vm.id = i.merchant_id
WHERE i.status IN ('confirmed', 'refunded')
  AND substr(i.memo_code, 1, 7) <> 'SETTLE-';

CREATE TEMP VIEW v_indep_paid AS
SELECT * FROM v_paid WHERE excluded_reason IS NULL AND paid_at IS NOT NULL;

CREATE TEMP VIEW v_indep_merchant_paid AS
SELECT
    merchant_id,
    MIN(paid_at) AS first_paid_at,
    MAX(paid_at) AS last_paid_at,
    COUNT(*) AS paid_invoices,
    COUNT(DISTINCT paid_iso_week) AS paid_weeks,
    SUM(received_zatoshis) AS received_zatoshis
FROM v_indep_paid
GROUP BY merchant_id;

-- No writes of any kind from here on.
PRAGMA query_only = ON;

.headers on
.mode column
.nullvalue NULL

-- ---------------------------------------------------------------------------
-- 0. Run metadata and data quality
-- ---------------------------------------------------------------------------
SELECT '0_meta' AS section,
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now') AS as_of_utc,
    sqlite_version() AS sqlite_version,
    (SELECT COUNT(*) FROM main.schema_migrations) AS schema_migrations,
    (SELECT COUNT(*) FROM main.merchants) AS merchants_total,
    (SELECT COUNT(*) FROM main.invoices) AS invoices_total,
    (SELECT COUNT(*) FROM main.invoices WHERE substr(memo_code, 1, 7) = 'SETTLE-') AS settlement_invoices_excluded;

SELECT '0_invoice_status' AS section, status,
    COUNT(*) AS invoices,
    COUNT(CASE WHEN substr(memo_code, 1, 7) = 'SETTLE-' THEN 1 END) AS of_which_settlement
FROM main.invoices GROUP BY status ORDER BY status;

SELECT '0_exclusions' AS section,
    COALESCE(excluded_reason, 'independent') AS merchant_class,
    COUNT(*) AS merchants,
    COUNT(CASE WHEN id IN (SELECT merchant_id FROM v_paid) THEN 1 END) AS with_paid_invoice
FROM v_merchant GROUP BY 2 ORDER BY 2;

SELECT '0_owner_list_unmatched' AS section,
    COUNT(*) AS listed_ids_not_found
FROM temp.excluded_merchant x
WHERE NOT EXISTS (SELECT 1 FROM main.merchants m WHERE m.id = x.id);

SELECT '0_quality' AS section,
    (SELECT COUNT(*) FROM v_paid WHERE paid_at IS NULL) AS paid_without_timestamp,
    (SELECT COUNT(*) FROM main.invoices WHERE status = 'confirmed' AND confirmed_at IS NULL) AS confirmed_without_confirmed_at,
    (SELECT COUNT(*) FROM v_paid WHERE received_zatoshis < price_zatoshis) AS paid_below_price,
    (SELECT COUNT(*) FROM v_paid WHERE received_zatoshis > price_zatoshis) AS paid_above_price,
    (SELECT COUNT(*) FROM main.merchants WHERE fee_rate IS NOT NULL) AS merchants_with_fee_override;

-- ---------------------------------------------------------------------------
-- (a)(b)(c) Independent merchants with confirmed payments
-- ---------------------------------------------------------------------------
SELECT 'a_b_c_merchants' AS section,
    COUNT(*) AS a_merchants_with_paid_invoice,
    COUNT(CASE WHEN received_zatoshis >= 1000000 THEN 1 END) AS a_of_which_volume_ge_0_01_zec,
    COUNT(CASE WHEN paid_weeks >= 2 THEN 1 END) AS b_paid_in_2plus_iso_weeks,
    COUNT(CASE WHEN last_paid_at >= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-30 days') THEN 1 END) AS c_paid_in_last_30_days,
    COUNT(CASE WHEN first_paid_at <= strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-30 days') THEN 1 END) AS c_eligible_first_paid_30d_ago,
    COUNT(CASE WHEN EXISTS (
            SELECT 1 FROM v_indep_paid p
            WHERE p.merchant_id = mp.merchant_id
              AND julianday(substr(p.paid_at, 1, 19)) >= julianday(substr(mp.first_paid_at, 1, 19)) + 30
        ) THEN 1 END) AS c_active_30d_after_first_paid
FROM v_indep_merchant_paid mp;

-- Sensitivity: merchants whose only payments are detected but not yet confirmed.
SELECT 'a_detected_only' AS section,
    COUNT(DISTINCT i.merchant_id) AS independent_merchants_detected_not_confirmed
FROM main.invoices i JOIN v_merchant vm ON vm.id = i.merchant_id
WHERE i.status = 'detected' AND vm.excluded_reason IS NULL
  AND substr(i.memo_code, 1, 7) <> 'SETTLE-'
  AND i.merchant_id NOT IN (SELECT merchant_id FROM v_indep_merchant_paid);

-- Distribution of paid invoices per independent merchant (counts of merchants).
SELECT 'b_paid_invoice_buckets' AS section,
    CASE WHEN paid_invoices = 1 THEN '1'
         WHEN paid_invoices <= 4 THEN '2-4'
         WHEN paid_invoices <= 19 THEN '5-19'
         ELSE '20+' END AS paid_invoices,
    COUNT(*) AS merchants
FROM v_indep_merchant_paid GROUP BY 2 ORDER BY MIN(paid_invoices);

-- ---------------------------------------------------------------------------
-- (d) Paid volume, integer zatoshis
-- ---------------------------------------------------------------------------
SELECT 'd_volume_all_time' AS section,
    COALESCE(excluded_reason, 'independent') AS merchant_class,
    COUNT(*) AS paid_invoices,
    SUM(received_zatoshis) AS received_zatoshis,
    SUM(CASE WHEN status = 'refunded' THEN received_zatoshis END) AS of_which_refunded_zatoshis,
    SUM(CASE WHEN status = 'confirmed' THEN received_zatoshis END) AS net_confirmed_zatoshis,
    SUM(price_zatoshis) AS invoiced_price_zatoshis
FROM v_paid GROUP BY 2 ORDER BY 2;

SELECT 'd_volume_by_month' AS section,
    paid_month,
    COUNT(*) AS paid_invoices,
    COUNT(DISTINCT merchant_id) AS merchants,
    SUM(received_zatoshis) AS received_zatoshis,
    SUM(CASE WHEN status = 'refunded' THEN received_zatoshis END) AS of_which_refunded_zatoshis
FROM v_indep_paid GROUP BY paid_month ORDER BY paid_month;

-- Catch-all campaign donations are recorded outside invoices.
SELECT 'd_campaign_donations' AS section,
    COALESCE(vm.excluded_reason, 'independent') AS merchant_class,
    COUNT(*) AS donations,
    SUM(d.zatoshis) AS zatoshis
FROM main.campaign_donations d
JOIN main.payment_links l ON l.id = d.link_id
JOIN v_merchant vm ON vm.id = l.merchant_id
GROUP BY 2 ORDER BY 2;

-- ---------------------------------------------------------------------------
-- (e) Fee revenue (src/billing/fee_ledger.rs)
--   accrued   = fee_ledger.fee_amount_zatoshis (one row per paid invoice,
--               created at confirmation when fees are enabled and >= 0.00025 ZEC)
--   collected = fee_ledger.collected_zatoshis (fee outputs seen in payments
--               plus confirmed settlement invoices, both written here)
-- ---------------------------------------------------------------------------
SELECT 'e_fees_all_time' AS section,
    COALESCE(vm.excluded_reason, 'independent') AS merchant_class,
    COUNT(*) AS ledger_rows,
    SUM(f.fee_amount_zatoshis) AS accrued_zatoshis,
    SUM(f.collected_zatoshis) AS collected_zatoshis,
    SUM(f.fee_amount_zatoshis - f.collected_zatoshis) AS uncollected_zatoshis,
    COUNT(CASE WHEN f.collected_zatoshis >= f.fee_amount_zatoshis THEN 1 END) AS rows_fully_collected
FROM main.fee_ledger f
LEFT JOIN v_merchant vm ON vm.id = f.merchant_id
GROUP BY 2 ORDER BY 2;

SELECT 'e_fees_by_month' AS section,
    substr(f.created_at, 1, 7) AS accrued_month,
    COUNT(*) AS ledger_rows,
    SUM(f.fee_amount_zatoshis) AS accrued_zatoshis,
    SUM(f.collected_zatoshis) AS collected_zatoshis
FROM main.fee_ledger f
LEFT JOIN v_merchant vm ON vm.id = f.merchant_id
WHERE vm.excluded_reason IS NULL
GROUP BY 2 ORDER BY 2;

-- Cross-checks. Do not add these to the ledger totals: settlement payments
-- are already reflected in collected_zatoshis since referrals_v2026_10_06;
-- earlier settlements may only appear here.
SELECT 'e_settlement_invoices' AS section,
    status,
    COUNT(*) AS invoices,
    SUM(MIN(received_zatoshis, price_zatoshis)) AS applied_zatoshis
FROM main.invoices WHERE substr(memo_code, 1, 7) = 'SETTLE-'
GROUP BY status ORDER BY status;

SELECT 'e_billing_cycles' AS section,
    status,
    COUNT(*) AS cycles,
    SUM(total_fees_zatoshis) AS total_fees_zatoshis,
    SUM(auto_collected_zatoshis) AS auto_collected_zatoshis,
    SUM(outstanding_zatoshis) AS outstanding_zatoshis
FROM main.billing_cycles GROUP BY status ORDER BY status;

-- Crosschain fees are paid in other assets; counted, never summed as zatoshis.
SELECT 'e_deferred_fees' AS section, state, COUNT(*) AS invoices
FROM main.deferred_payment_fees GROUP BY state ORDER BY state;

SELECT 'e_crosschain_fees' AS section, state, asset_id, COUNT(*) AS invoices
FROM main.crosschain_fees GROUP BY state, asset_id ORDER BY state, asset_id;

-- ---------------------------------------------------------------------------
-- (f) Agent payments: x402 / MPP and prepaid agent sessions
--   x402_verifications stores no payer identity, so distinct and repeat
--   payers are NULL (unknown). Agents paying ordinary invoices through the
--   payment-request flow are indistinguishable from other invoices: NULL.
-- ---------------------------------------------------------------------------
SELECT 'f_x402_verified' AS section,
    v.protocol,
    COALESCE(vm.excluded_reason, 'independent') AS merchant_class,
    COUNT(*) AS verified_payments,
    COUNT(DISTINCT lower(v.txid)) AS distinct_txids,
    COUNT(DISTINCT v.merchant_id) AS merchants,
    SUM(v.amount_zatoshis) AS amount_zatoshis,
    COUNT(CASE WHEN v.amount_zatoshis IS NULL THEN 1 END) AS rows_without_amount,
    NULL AS distinct_payers,
    NULL AS repeat_payers
FROM main.x402_verifications v
JOIN v_merchant vm ON vm.id = v.merchant_id
WHERE v.status = 'verified'
GROUP BY 2, 3 ORDER BY 2, 3;

SELECT 'f_x402_repeat_merchants' AS section,
    COUNT(*) AS independent_merchants_with_verified_x402,
    COUNT(CASE WHEN weeks >= 2 THEN 1 END) AS with_verified_in_2plus_iso_weeks
FROM (
    SELECT v.merchant_id,
        COUNT(DISTINCT date(substr(v.created_at, 1, 10),
            '-' || ((CAST(strftime('%w', substr(v.created_at, 1, 10)) AS INTEGER) + 6) % 7) || ' days')) AS weeks
    FROM main.x402_verifications v JOIN v_merchant vm ON vm.id = v.merchant_id
    WHERE v.status = 'verified' AND vm.excluded_reason IS NULL
    GROUP BY v.merchant_id
);

-- All-time replay tombstones (never purged, no merchant attribution, so test
-- merchants cannot be excluded here).
SELECT 'f_payment_consumptions' AS section, purpose,
    COUNT(*) AS consumed_txids,
    MIN(substr(created_at, 1, 10)) AS first_day,
    MAX(substr(created_at, 1, 10)) AS last_day
FROM main.payment_consumptions GROUP BY purpose ORDER BY purpose;

-- agent_sessions rows are deleted after expiry (src/db/maintenance.rs), so this
-- covers only sessions still retained. Refund address is optional: distinct
-- refund addresses are a lower bound on distinct payers.
SELECT 'f_agent_sessions_retained' AS section,
    COALESCE(vm.excluded_reason, 'independent') AS merchant_class,
    COUNT(*) AS sessions,
    COUNT(DISTINCT s.merchant_id) AS merchants,
    SUM(s.balance_zatoshis) AS deposited_zatoshis,
    SUM(s.balance_zatoshis - s.balance_remaining) AS spent_zatoshis,
    SUM(s.requests_made) AS requests,
    COUNT(CASE WHEN s.requests_made >= 2 THEN 1 END) AS sessions_with_2plus_requests,
    COUNT(CASE WHEN s.refund_address IS NOT NULL THEN 1 END) AS sessions_with_refund_address,
    COUNT(DISTINCT s.refund_address) AS distinct_refund_addresses,
    (SELECT COUNT(*) FROM (
        SELECT s2.refund_address FROM main.agent_sessions s2
        JOIN v_merchant vm2 ON vm2.id = s2.merchant_id
        WHERE s2.refund_address IS NOT NULL
          AND COALESCE(vm2.excluded_reason, 'independent') = COALESCE(vm.excluded_reason, 'independent')
        GROUP BY s2.refund_address HAVING COUNT(*) >= 2)) AS refund_addresses_with_2plus_sessions
FROM main.agent_sessions s
JOIN v_merchant vm ON vm.id = s.merchant_id
GROUP BY 2 ORDER BY 2;

SELECT 'f_agent_invoice_payments' AS section,
    NULL AS paid_invoices_via_agents,
    'not recorded: no invoice source marker' AS note;

-- ---------------------------------------------------------------------------
-- (g) Onboarding funnel by signup month (surviving merchants only: deleted
--     accounts and their invoices are removed by delete_merchant)
-- ---------------------------------------------------------------------------
SELECT 'g_funnel_by_signup_month' AS section,
    substr(vm.created_at, 1, 7) AS signup_month,
    COUNT(*) AS signups_all,
    COUNT(CASE WHEN vm.excluded_reason IS NOT NULL THEN 1 END) AS signups_excluded,
    COUNT(CASE WHEN vm.excluded_reason IS NULL THEN 1 END) AS signups_independent,
    COUNT(CASE WHEN mp.merchant_id IS NOT NULL THEN 1 END) AS reached_first_paid,
    COUNT(CASE WHEN mp.merchant_id IS NOT NULL
              AND julianday(substr(mp.first_paid_at, 1, 19)) <= julianday(substr(vm.created_at, 1, 19)) + 30
             THEN 1 END) AS first_paid_within_30d,
    COUNT(CASE WHEN mp.paid_weeks >= 2 THEN 1 END) AS paid_in_2plus_weeks
FROM v_merchant vm
LEFT JOIN v_indep_merchant_paid mp ON mp.merchant_id = vm.id
GROUP BY 2 ORDER BY 2;

SELECT 'g_first_paid_by_month' AS section,
    substr(first_paid_at, 1, 7) AS first_paid_month,
    COUNT(*) AS new_paying_merchants
FROM v_indep_merchant_paid GROUP BY 2 ORDER BY 2;
