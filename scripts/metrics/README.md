# Commercial baseline

`baseline.sql` measures real outside adoption and fee income from the
production SQLite database. It is read-only and prints aggregate counts and
integer zatoshi sums only: no merchant ids, names, addresses, keys or txids.

## Run it on mainnet (owner only)

From a checkout on your own machine, stream the SQL to the host. The database
never leaves the host and the exclusion list never reaches it as a file:

```bash
scripts/metrics/baseline.sh -x ~/private/cipherpay-excluded.sql --print | ssh <mainnet-host> 'sudo -u cipherpay sqlite3 -readonly -bail "file:/opt/cipherpay-api/data/cipherpay.db?mode=ro"' > baseline-$(date -u +%F).txt
```

The database opens with `-readonly` and `mode=ro`, and the script sets
`PRAGMA query_only` before its first SELECT. It only creates TEMP views and
one TEMP table, which live in memory. Running as `cipherpay` means SQLite
cannot create root-owned `-wal`/`-shm` files next to the live database.

Locally (dev or testnet copy you are allowed to hold):

```bash
scripts/metrics/baseline.sh [-x exclusions.sql] path/to/cipherpay.db
```

## Excluding test, owner and internal merchants

The schema has no test or internal flag on merchants, and the mainnet
database cannot tell a test payment from a real one. Two rules apply:

1. **Owner list (authoritative).** A private file outside the repository,
   one line per merchant you own, test or operate:

   ```sql
   INSERT INTO excluded_merchant(id, reason) VALUES ('<merchant id>', 'owner');
   ```

   The script refuses a file with any other statement in it.
   `0_owner_list_unmatched` reports ids that matched no merchant.
2. **Name heuristic (automatic).** Merchant names containing `test`, `demo`,
   `sandbox`, `example`, `cipherpay`, `cipherscan`, `zecblock`, `zipher` or
   `atmosphere` (case-insensitive) are excluded. This can catch a real
   merchant ("Contest Shop"), so `0_exclusions` shows how many merchants and
   paying merchants each rule removed. If it misfires, edit the pattern
   list in `v_merchant`.

Also reported as a sensitivity check: independent merchants with at least
0.01 ZEC (1,000,000 zatoshis) of paid volume, which screens out one-off probe
payments. Self-payments by a merchant cannot be detected: the payer is not
recorded.

## Definitions (from source)

| Term | Meaning | Source |
|---|---|---|
| Paid invoice | `status IN ('confirmed','refunded')`; both were confirmed on-chain. `detected` and `underpaid` are not paid. | `src/invoices/mod.rs` (`mark_confirmed`, `mark_refunded`) |
| Settlement invoice | `memo_code` starts with `SETTLE-`; a fee payment by the merchant to CipherPay. Excluded from merchant volume, shown under fees. | `src/billing/mod.rs`, `src/scanner/mod.rs` |
| Paid time | `COALESCE(confirmed_at, detected_at)` | |
| ISO week | Monday of the paid date (no `strftime('%V')` needed) | |
| Volume | `received_zatoshis` (actual receipt, may exceed price); refunded amounts shown separately | |
| Fee accrued | `fee_ledger.fee_amount_zatoshis`, one row per paid invoice when fees are enabled and the fee is at least 0.00025 ZEC | `src/billing/fee_ledger.rs`, `src/scanner/mod.rs` |
| Fee collected | `fee_ledger.collected_zatoshis`: fee outputs seen in payments plus confirmed settlement invoices | `apply_collected`, `check_settlement_payments` |
| x402 / MPP | `x402_verifications` with `status='verified'`, per `protocol` | `src/api/x402.rs` |
| Agent session | `agent_sessions` (prepaid credit) | `src/sessions/mod.rs` |

NULL means not recorded, unknown or no rows. It is never silently turned into 0.

## Known gaps

- **Deleted merchants.** `delete_merchant` removes a merchant and its invoices,
  fee rows and x402 rows, so every figure covers surviving accounts only.
- **Agent sessions** are deleted once they expire (`src/db/maintenance.rs`),
  so session figures cover retained sessions only. `payment_consumptions`
  keeps every consumed deposit txid by purpose, but without merchant
  attribution, so test merchants cannot be excluded there.
- **Agent payers.** x402 rows store no payer identity, so distinct and repeat
  payers are NULL. Agents paying ordinary invoices (payment-request flow) are
  indistinguishable from other invoices: NULL. Distinct session refund
  addresses are only a lower bound (the field is optional).
- **Fee history.** Settlements paid before `referrals_v2026_10_06` may not be
  in `collected_zatoshis`; `e_settlement_invoices` and `e_billing_cycles` are
  cross-checks, not addends. Crosschain fees are in other assets and are only
  counted, never summed as zatoshis.
- Times use the database clock ("now" at run time) and UTC months.

## Output sections

`0_*` metadata, exclusions and data quality; `a_b_c_merchants` (a) paying
merchants, (b) 2+ ISO weeks, (c) last 30 days and 30-day retention with its
eligible denominator; `d_*` volume all-time and per month; `e_*` fees;
`f_*` x402, MPP and sessions; `g_*` signup funnel by month.

Tested against a freshly migrated database (`cipherpay --check-database`
on an empty file) with a synthetic fixture whose expected answers were worked
out by hand.
