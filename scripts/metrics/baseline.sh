#!/usr/bin/env bash
# CipherPay commercial baseline (read-only). See scripts/metrics/README.md.
#
#   baseline.sh [-x EXCLUSIONS.sql] DB_PATH   run locally against DB_PATH, read-only
#   baseline.sh [-x EXCLUSIONS.sql] --print   write the SQL stream to stdout
#                                             (pipe it to sqlite3 on the host)
#
# EXCLUSIONS.sql is a private file of lines like
#   INSERT INTO excluded_merchant(id, reason) VALUES ('<merchant id>', 'owner');
# Keep it outside the repository. Merchant ids are never printed.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
exclusions=""
if [[ ${1:-} == "-x" ]]; then
    exclusions=${2:?"-x needs a file"}
    shift 2
    [[ -r $exclusions ]] || { echo "cannot read $exclusions" >&2; exit 2; }
    # Only plain INSERTs into the temp exclusion table are accepted.
    if grep -v -E '^[[:space:]]*($|--)' "$exclusions" \
        | grep -v -q -E "^[[:space:]]*INSERT INTO excluded_merchant ?\(id, ?reason\) VALUES \('[^']+', ?'[^']*'\);[[:space:]]*$"; then
        echo "$exclusions: only INSERT INTO excluded_merchant(id, reason) VALUES ('…','…'); lines are allowed" >&2
        exit 2
    fi
fi
target=${1:?"usage: baseline.sh [-x EXCLUSIONS.sql] DB_PATH|--print"}

stream() {
    echo "CREATE TEMP TABLE excluded_merchant (id TEXT PRIMARY KEY, reason TEXT NOT NULL DEFAULT 'owner_list');"
    [[ -n $exclusions ]] && cat "$exclusions"
    cat "$here/baseline.sql"
}

if [[ $target == "--print" ]]; then
    stream
    exit 0
fi

[[ -f $target ]] || { echo "no database at $target" >&2; exit 2; }
stream | sqlite3 -readonly -bail "file:${target}?mode=ro"
