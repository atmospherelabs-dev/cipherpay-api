#!/bin/bash
# shellcheck disable=SC1091,SC2015,SC2016,SC2153  # sourced at runtime; pass/fail never fail; literal fixtures
# Tests for the release scripts' decision logic. Linux (GNU find/stat), no root,
# no network: GitHub responses and the candidate binary are fixtures.
#
#   scripts/release/tests/run.sh
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
release_dir=$(pwd -P)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CIPHERPAY_RELEASE_TESTING=1 CIPHERPAY_RELEASE_CONFIG_DIR=$work/etc
mkdir -p "$CIPHERPAY_RELEASE_CONFIG_DIR"
failures=0
pass() { echo "ok   $1"; }
fail() { echo "FAIL $1"; failures=$((failures + 1)); }
expect() { # expect <name> <expected-status> <command...>
    local name=$1 want=$2 got=0
    shift 2
    "$@" > "$work/out" 2>&1 || got=$?
    if [[ $got == "$want" ]]; then pass "$name"; else fail "$name (status $got, want $want)"; cat "$work/out"; fi
}
in_lib() { (source ./lib.sh; "$@"); }

# --- settings -------------------------------------------------------------
check_defaults() {
    load_instance mainnet
    [[ $SERVICE == cipherpay-api.service && $ROOT == /opt/cipherpay-api && $PORT == 3080 ]] &&
    [[ $DATABASE_PATH == /opt/cipherpay-api/data/cipherpay.db && $SERVICE_USER == cipherpay && $SERVICE_GROUP == cipherpay ]] &&
    [[ $DEPLOY_POLICY == manual && $HEALTH_URL == http://127.0.0.1:3080/api/health ]] &&
    [[ $DROPIN == /etc/systemd/system/cipherpay-api.service.d/zz-release.conf ]]
}
expect "mainnet defaults match the current host" 0 in_lib check_defaults

cp examples/testnet.env "$CIPHERPAY_RELEASE_CONFIG_DIR/testnet.env"
check_testnet() {
    load_instance testnet
    [[ $SERVICE == cipherpay-testnet.service && $DATABASE_PATH == /opt/cipherpay-testnet/data/cipherpay.db ]] &&
    [[ $DEPLOY_POLICY == latest-main && $REQUIRE_DATA_MIGRATIONS_APPLIED == false && $RELEASES == /opt/cipherpay-testnet/releases ]]
}
expect "testnet example parses" 0 in_lib check_testnet
expect "unconfigured non-mainnet instance is refused" 1 in_lib load_instance staging

printf 'ROOT=/opt/x\nEXEC_HOOK=/tmp/evil\n' > "$CIPHERPAY_RELEASE_CONFIG_DIR/bad-key.env"
expect "unknown setting is refused" 1 in_lib load_instance bad-key
printf 'DATABASE_PATH=cipherpay.db\n' > "$CIPHERPAY_RELEASE_CONFIG_DIR/relative.env"
expect "relative database path is refused" 1 in_lib load_instance relative
printf 'SERVICE_USER=root\n' > "$CIPHERPAY_RELEASE_CONFIG_DIR/root-user.env"
expect "root service user is refused" 1 in_lib load_instance root-user
printf 'ROOT=$(touch %s/pwned)\n' "$work" > "$CIPHERPAY_RELEASE_CONFIG_DIR/expand.env"
expect "values are not shell-expanded" 1 in_lib load_instance expand
[[ ! -e $work/pwned ]] && pass "no command substitution ran" || fail "command substitution ran"

# --- drift / staleness ----------------------------------------------------
now=$(date -u -d 2026-12-15T12:00:00Z +%s)
compare() { # compare <status> <ahead_by> <commit json...>
    local status=$1 ahead=$2
    shift 2
    jq -n --arg s "$status" --argjson a "$ahead" --argjson c "[$(IFS=,; echo "$*")]" '{status: $s, ahead_by: $a, commits: $c}'
}
commit() { # commit <iso date> <parent count> [committer email]
    jq -n --arg d "$1" --argjson p "$2" --arg e "${3:-dev@example.com}" \
        '{parents: [range($p) | {sha: "x"}], commit: {committer: {date: $d, email: $e}}}'
}
drift() { (source ./status.sh; load_instance mainnet; assess_drift "$1" "$now"); }
expect "identical is current" 0 drift "$(compare identical 0)"
expect "two fresh commits are within limits" 0 drift "$(compare ahead 2 "$(commit 2026-12-14T12:00:00Z 1)" "$(commit 2026-12-14T13:00:00Z 2)")"
expect "eleven commits ahead is stale" 3 drift "$(compare ahead 11 "$(commit 2026-12-15T10:00:00Z 2)")"
expect "a merge landed 8 days ago is stale" 3 drift "$(compare ahead 1 "$(commit 2026-12-07T11:00:00Z 2)")"
# A branch commit authored long ago but merged yesterday is not stale.
expect "old branch commits merged recently are not stale" 0 drift \
    "$(compare ahead 2 "$(commit 2026-11-01T00:00:00Z 1)" "$(commit 2026-12-14T12:00:00Z 2)")"
expect "GitHub squash commits count as landing time" 3 drift \
    "$(compare ahead 1 "$(commit 2026-12-01T00:00:00Z 1 noreply@github.com)")"
expect "diverged is not on main" 2 drift "$(compare diverged 1)"

# --- promotion selection ---------------------------------------------------
sha_a=$(printf 'a%.0s' {1..40}) sha_b=$(printf 'b%.0s' {1..40}) sha_c=$(printf 'c%.0s' {1..40})
asset() { jq -n --arg n "$1" --arg t "$2" '{name: $n, created_at: $t, browser_download_url: ("https://example.test/" + $n + "?" + $t)}'; }
releases=$(jq -n \
    --argjson a1 "$(asset promotion-mainnet.json 2026-12-10T00:00:00Z)" --argjson a2 "$(asset promotion-mainnet.sigstore.json 2026-12-10T00:00:00Z)" \
    --argjson b1 "$(asset promotion-mainnet.json 2026-12-12T00:00:00Z)" --argjson b2 "$(asset promotion-mainnet.sigstore.json 2026-12-12T00:00:00Z)" \
    --argjson c1 "$(asset promotion-mainnet.json 2026-12-14T00:00:00Z)" \
    --arg a "$sha_a" --arg b "$sha_b" --arg c "$sha_c" '[
        {tag_name: ("build-" + $b), assets: [$b1, $b2]},
        {tag_name: ("build-" + $a), assets: [$a1, $a2]},
        {tag_name: ("build-" + $c), assets: [$c1]},
        {tag_name: "v1.0.0", assets: [$b1, $b2]}]')
select_newest() { (source ./deploy-latest.sh; load_instance mainnet; select_promotion <<< "$releases"); }
selected=$(select_newest)
[[ ${selected%% *} == "$sha_b" ]] && pass "newest attested promotion wins; record without bundle ignored" || fail "selected '$selected'"
select_testnet() { (source ./deploy-latest.sh; load_instance testnet; select_promotion <<< "$releases"); }
[[ -z $(select_testnet) ]] && pass "promotion records are per instance" || fail "testnet picked a mainnet record"

record() { jq -n --arg sha "$1" --arg soak_commit "$2" --argjson up "$3" --argjson passed "$4" --arg instance "${5:-mainnet}" \
    '{sha: $sha, instance: $instance, run_url: "https://example.test/run", soak: {commit: $soak_commit, uptime_secs: $up, passed: $passed}}' > "$work/record.json"; }
check_record() { (source ./deploy-latest.sh; load_instance mainnet; check_promotion_record "$work/record.json" "$sha_b"); }
record "$sha_b" "$sha_b" 4000 true;  expect "soaked promotion is accepted" 0 check_record
record "$sha_b" "$sha_b" 1200 true;  expect "short soak is refused" 1 check_record
record "$sha_b" "$sha_a" 9000 true;  expect "soak of another commit is refused" 1 check_record
record "$sha_b" "$sha_b" 9000 false; expect "failed soak is refused" 1 check_record
record "$sha_a" "$sha_a" 9000 true;  expect "record for another commit is refused" 1 check_record
record "$sha_b" "$sha_b" 9000 true testnet; expect "record for another instance is refused" 1 check_record

# --- pruning ---------------------------------------------------------------
root=$work/opt/cipherpay-api
printf 'ROOT=%s\n' "$root" > "$CIPHERPAY_RELEASE_CONFIG_DIR/prune.env"
mkdir -p "$root/releases"
for d in 20261101-1111111 20261120-2222222 20261204-6642cad 20261215-24e43a6 20261215T120000Z-24e43a6 20261216T080000Z-3333333 20261216T090000Z-4444444 notes; do
    mkdir -p "$root/releases/$d"
done
prune_list() {
    (source ./deploy-latest.sh; load_instance prune
     DROPIN_DIR=$work/dropins; mkdir -p "$DROPIN_DIR"
     echo "EnvironmentFile=$RELEASES/20261101-1111111/near.env" > "$DROPIN_DIR/zz-crosschain.conf"
     releases_to_prune "$RELEASES/20261216T080000Z-3333333" "$RELEASES/20261204-6642cad")
}
pruned=$(prune_list | xargs -n1 basename | tr '\n' ' ')
[[ $pruned == "20261120-2222222 20261215-24e43a6 " ]] && pass "prune keeps newest 3, active, rollback and drop-in references" || fail "pruned: $pruned"

# --- database validation ---------------------------------------------------
fake_release() { # fake_release <dir> <binary body>
    mkdir -p "$1"
    printf '#!/bin/bash\nset -e\ndb=${DATABASE_URL#sqlite:}\n%s\n' "$2" > "$1/cipherpay"
    chmod +x "$1/cipherpay"
}
sqlite3 "$work/live.db" "CREATE TABLE invoices (id TEXT PRIMARY KEY, price_zatoshis INTEGER); INSERT INTO invoices VALUES ('i1', 150000000);"
validate() { python3 -I "$release_dir/validate-database.py" "$@"; }

fake_release "$work/r1" "sqlite3 \"\$db\" 'ALTER TABLE invoices ADD COLUMN memo TEXT'; echo pending_data_migrations="
expect "additive migration validates" 0 validate "$work/r1" --database "$work/live.db" --require-data-migrations-applied
[[ $(jq -c .pending_data_migrations "$work/r1/database-validation.json") == "[]" && -f $work/r1/migration-verified ]] \
    && pass "validation records no pending data migrations" || fail "validation json: $(cat "$work/r1/database-validation.json")"

fake_release "$work/r2" "sqlite3 \"\$db\" \"UPDATE invoices SET price_zatoshis = 1\"; echo pending_data_migrations="
expect "rewriting existing rows is refused" 1 validate "$work/r2" --database "$work/live.db"
[[ ! -e $work/r2/migration-verified ]] && pass "refused release is not marked verified" || fail "r2 marked verified"

fake_release "$work/r3" "echo pending_data_migrations=data_encrypt_ufvks_v2026_04_07,data_ufvk_to_uivk_v2026_04_07"
expect "pending data migrations are refused when required" 1 validate "$work/r3" --database "$work/live.db" --require-data-migrations-applied
fake_release "$work/r4" "echo pending_data_migrations=data_encrypt_ufvks_v2026_04_07"
expect "pending data migrations are recorded when allowed" 0 validate "$work/r4" --database "$work/live.db"
[[ $(jq -r '.pending_data_migrations[0]' "$work/r4/database-validation.json") == data_encrypt_ufvks_v2026_04_07 ]] \
    && pass "pending names recorded" || fail "pending not recorded"
fake_release "$work/r5" "true"
expect "older binaries without the report still validate" 0 validate "$work/r5" --database "$work/live.db" --require-data-migrations-applied
[[ $(jq -r .pending_data_migrations "$work/r5/database-validation.json") == null ]] && pass "unknown pending recorded as null" || fail "r5 json"
fake_release "$work/r6" 'env > "$(dirname "$db")/env.txt"'
expect "candidate runs" 0 validate "$work/r6" --database "$work/live.db"
! grep -q CIPHERPAY_RELEASE_CONFIG_DIR "$work/r6/validation/env.txt" && pass "candidate gets a minimal environment" || fail "environment leaked"

# --- installed layout -----------------------------------------------------
# /usr/local/sbin/cipherpay-* are symlinks; the scripts must find lib.sh next
# to their real path.
mkdir -p "$work/sbin"
ln -s "$release_dir/status.sh" "$work/sbin/cipherpay-status"
symlinked_status() { (source "$work/sbin/cipherpay-status"; load_instance mainnet; assess_drift '{"status":"identical"}'); }
expect "symlinked command finds lib.sh" 0 symlinked_status

# --- symlinked paths --------------------------------------------------------
sroot=$work/opt/symlinked
mkdir -p "$sroot/releases" "$sroot/data"
printf 'ROOT=%s\n' "$sroot" > "$CIPHERPAY_RELEASE_CONFIG_DIR/symlinked.env"
paths_safe() { (source ./lib.sh; load_instance symlinked; check_paths_safe); }
expect "real database and releases paths pass" 0 paths_safe
ln -s /etc/hostname "$sroot/data/cipherpay.db"
expect "symlinked database is refused" 1 paths_safe
rm "$sroot/data/cipherpay.db"; ln -s /etc/hostname "$sroot/data/cipherpay.db-wal"
expect "symlinked WAL file is refused" 1 paths_safe
rm "$sroot/data/cipherpay.db-wal"; mv "$sroot/releases" "$sroot/real-releases"; ln -s "$sroot/real-releases" "$sroot/releases"
expect "symlinked releases directory is refused" 1 paths_safe

# --- trust checks ----------------------------------------------------------
untrusted() { (unset CIPHERPAY_RELEASE_TESTING; source ./lib.sh; check_root_owned "$work/live.db"); }
if [[ $(id -u) != 0 ]]; then expect "files not owned by root are untrusted" 1 untrusted; fi

echo
if (( failures )); then echo "$failures test(s) failed"; exit 1; fi
echo "All release script tests passed"
