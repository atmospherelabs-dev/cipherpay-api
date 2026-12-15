#!/bin/bash
# External deployment check, run by .github/workflows/deploy-monitor.yml.
# Exits 1 if anything needs attention; each finding is printed as "ALERT ...".
#
#   GITHUB_TOKEN=... scripts/release/monitor.sh
#
# - testnet serves main's head, or the undeployed change is under 24 h old
# - mainnet is no staler than STALE_COMMITS / STALE_DAYS (10 commits / 7 days)
# - both report a known build, a healthy database and a scanner that is not behind
# - a real testnet merchant registration (POST /api/merchants with the fixture
#   UFVK) succeeds: 201 the first time, 409 "already registered" afterwards,
#   both only after the key was decoded and an address derived. Health alone
#   missed the zipher-cli 0.3.0 UFVK incident.
set -uo pipefail
# Resolve symlinks: /usr/local/sbin/cipherpay-* point at the installed scripts.
here=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
export CIPHERPAY_RELEASE_TESTING=1 CIPHERPAY_RELEASE_CONFIG_DIR=/nonexistent
# shellcheck source=scripts/release/status.sh
source "$here/status.sh"
load_instance mainnet

TESTNET_URL=${TESTNET_URL:-https://api.testnet.cipherpay.app}
MAINNET_URL=${MAINNET_URL:-https://api.cipherpay.app}
MAX_BLOCKS_BEHIND=${MAX_BLOCKS_BEHIND:-10}
fixture=${REGISTRATION_UFVK_FILE:-$here/../../tests/fixtures/testnet-registration-ufvk.txt}
alerts=0
alert() { echo "ALERT $*"; alerts=$((alerts + 1)); }

check_instance() { # check_instance <name> <base-url> <stale-commits> <stale-days>
    local name=$1 url=$2 health commit code
    # Dynamic scope: assess_drift reads these.
    local STALE_COMMITS=$3 STALE_DAYS=$4
    health=$(curl -sS --max-time 20 -w '\n%{http_code}' "$url/api/health") || { alert "$name: /api/health unreachable"; return; }
    code=${health##*$'\n'}
    health=${health%$'\n'*}
    if [[ $code != 200 ]]; then alert "$name: /api/health HTTP $code"; fi
    jq -e . > /dev/null 2>&1 <<< "$health" || { alert "$name: /api/health is not JSON"; return; }
    commit=$(jq -r '.build.commit // "unknown"' <<< "$health")
    echo "$name: status=$(jq -r .status <<< "$health") commit=$commit uptime=$(jq -r '.build.uptime_secs // "?"' <<< "$health")s scanner=$(jq -c '.checks.scanner | {status, blocks_behind, last_block_height}' <<< "$health")"
    [[ $(jq -r .checks.database <<< "$health") == ok ]] || alert "$name: database check is not ok"
    if jq -e --argjson max "$MAX_BLOCKS_BEHIND" '.checks.scanner.status == "behind" or (.checks.scanner.blocks_behind // 0) > $max' > /dev/null <<< "$health"; then
        alert "$name: scanner behind ($(jq -r .checks.scanner.blocks_behind <<< "$health") blocks)"
    fi
    if [[ ! $commit =~ ^[0-9a-f]{40}$ ]]; then
        alert "$name: build commit unknown (binary predates build reporting or was not built by release-build.yml)"
        return
    fi
    local drift status=0
    drift=$(assess_drift "$(github_api "compare/$commit...main")") || status=$?
    echo "$name: $drift"
    case $status in
        0) ;;
        3) alert "$name: stale: $drift" ;;
        *) alert "$name: $drift" ;;
    esac
}

check_registration() {
    local code
    [[ -s $fixture ]] || { alert "testnet registration: fixture $fixture missing"; return; }
    # The response carries the test merchant's credentials: keep it out of the log.
    code=$(jq -n --rawfile ufvk "$fixture" '{name: "Registration smoke test (deploy-monitor)", ufvk: ($ufvk | rtrimstr("\n"))}' |
        curl -sS --max-time 30 -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' --data-binary @- "$TESTNET_URL/api/merchants") || code=000
    case $code in
        201|409) echo "testnet registration: HTTP $code (viewing key accepted)" ;;
        *) alert "testnet registration: POST /api/merchants returned HTTP $code" ;;
    esac
}

# Testnet should follow main within a day; commit count does not matter.
check_instance testnet "$TESTNET_URL" 1000000 1
check_instance mainnet "$MAINNET_URL" "$STALE_COMMITS" "$STALE_DAYS"
check_registration

if (( alerts )); then echo "$alerts alert(s)"; exit 1; fi
echo "All deployment checks passed"
