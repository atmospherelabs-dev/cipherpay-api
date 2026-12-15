#!/bin/bash
# Report which commit a CipherPay service is serving and whether it has drifted from main.
#
#   cipherpay-status [--instance NAME]
#
# Exit 0: serving main, or main is ahead by at most STALE_COMMITS commits that
#         landed less than STALE_DAYS days ago.
# Exit 2: the running build is dirty, unknown, or not on main.
# Exit 3: stale (main is further ahead than the limits above).
set -euo pipefail
# Resolve symlinks: /usr/local/sbin/cipherpay-* point at the installed scripts.
here=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=scripts/release/lib.sh
source "$here/lib.sh"

# Age in seconds of the oldest change on main that is not deployed, from a
# compare API response. The compare lists every commit of merged branches with
# its original date, so merge commits and GitHub-made commits (squash, web
# merges), whose committer date is when they landed on main, are used when present.
undeployed_age_secs() {
    local compare=$1 now=${2:-$(date -u +%s)}
    jq -r --argjson now "$now" '
        [.commits[] | select((.parents | length) > 1 or .commit.committer.email == "noreply@github.com")] as $landed
        | (if ($landed | length) > 0 then $landed else .commits end)
        | map(.commit.committer.date | fromdateiso8601) | min
        | if . == null then 0 else ($now - .) end' <<< "$compare"
}

# Prints the drift line and returns the exit status for a compare response.
assess_drift() {
    local compare=$1 now=${2:-} status ahead age days
    status=$(jq -r .status <<< "$compare")
    case $status in
        identical)
            echo "drift:   none (serving main)"
            return 0 ;;
        ahead)
            ahead=$(jq -r .ahead_by <<< "$compare")
            age=$(undeployed_age_secs "$compare" ${now:+"$now"})
            days=$((age / 86400))
            if (( ahead > STALE_COMMITS || age > STALE_DAYS * 86400 )); then
                echo "drift:   STALE: main is $ahead commit(s) ahead, oldest undeployed change ${days}d old (limits: $STALE_COMMITS commits, $STALE_DAYS days)"
                return 3
            fi
            echo "drift:   main is $ahead commit(s) ahead (oldest ${days}d); within limits"
            return 0 ;;
        *)
            echo "drift:   NOT ON MAIN (compare status: $status)"
            return 2 ;;
    esac
}

main() {
    local instance=mainnet
    while [[ $# -gt 0 ]]; do
        case $1 in
            --instance) instance=${2:?--instance needs a name}; shift 2 ;;
            --instance=*) instance=${1#*=}; shift ;;
            *) die "Unknown argument $1" ;;
        esac
    done
    load_instance "$instance"

    local binary info sha dirty
    binary=$(running_binary)
    info=$(dirname "$binary")/release-info.json
    echo "service: $SERVICE ($INSTANCE)"
    echo "binary:  $binary"
    if [[ -z $binary || ! -f $info ]]; then
        echo "drift:   UNKNOWN (no release-info.json; not deployed by stage.sh)"
        return 2
    fi

    sha=$(jq -r '.source_head // empty' "$info")
    # Not `//`: jq treats false as missing there, which hid "dirty": false.
    dirty=$(jq -r 'if has("dirty") then .dirty elif has("source_dirty") then .source_dirty else "unknown" end' "$info")
    echo "commit:  $sha (dirty: $dirty)"
    if [[ $dirty != false || ! $sha =~ ^[0-9a-f]{40}$ ]]; then
        echo "drift:   DIRTY (running code is not a committed revision)"
        return 2
    fi
    assess_drift "$(github_api "compare/$sha...main")"
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
