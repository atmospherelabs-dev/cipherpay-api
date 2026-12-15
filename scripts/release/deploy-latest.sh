#!/bin/bash
# Pull-based deploy, run by cipherpay-deploy@<instance>.timer. Hosts hold no
# deploy credentials and CI never reaches into them; each run decides from
# public GitHub data what the instance should serve:
#
#   DEPLOY_POLICY=latest-main  the build-<sha> release of main's head (testnet)
#   DEPLOY_POLICY=promoted     the newest promotion-<instance>.json record,
#                              written and attested by promote-<instance>.yml after
#                              an approved GitHub Environment run (mainnet)
#   DEPLOY_POLICY=manual       nothing (default)
#
# then stages, activates and prunes old releases to KEEP_RELEASES.
#
#   sudo cipherpay-deploy-latest [--instance NAME] [--dry-run]
#
# A failed stage or activation marks its release directory and is not retried
# automatically for the same commit; remove the release directory to retry.
set -euo pipefail
# Resolve symlinks: /usr/local/sbin/cipherpay-* point at the installed scripts.
here=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=scripts/release/lib.sh
source "$here/lib.sh"

# The newest promotion record for $INSTANCE in a releases API response, as
# "<sha> <record-url> <bundle-url>". Ordered by GitHub's upload time of the record.
select_promotion() {
    jq -r --arg record "promotion-$INSTANCE.json" --arg bundle "promotion-$INSTANCE.sigstore.json" '
        [ .[] | select(.tag_name | test("^build-[0-9a-f]{40}$"))
          | . as $r
          | ($r.assets | map(select(.name == $record)) | first) as $rec
          | ($r.assets | map(select(.name == $bundle)) | first) as $bun
          | select($rec != null and $bun != null)
          | {sha: ($r.tag_name | ltrimstr("build-")), at: $rec.created_at,
             record: $rec.browser_download_url, bundle: $bun.browser_download_url} ]
        | sort_by(.at) | last
        | if . == null then empty else "\(.sha) \(.record) \(.bundle)" end'
}

# Checks the content of a verified promotion record for $sha.
check_promotion_record() {
    local record=$1 sha=$2
    jq -e --arg sha "$sha" --arg instance "$INSTANCE" --argjson soak "$MIN_SOAK_SECS" '
        .sha == $sha and .instance == $instance
        and .soak.commit == $sha and .soak.passed == true
        and (.soak.uptime_secs | type == "number" and . >= $soak)' "$record" > /dev/null
}

# Release directories to delete: all but the newest KEEP_RELEASES, never the
# active or rollback release, nor one a systemd drop-in still refers to.
releases_to_prune() {
    local active=$1 rollback=$2 dir keep=() all=()
    mapfile -t all < <(find "$RELEASES" -mindepth 1 -maxdepth 1 -type d \
        -regextype posix-extended -regex '.*/[0-9]{8}(T[0-9]{6}Z)?-[0-9a-f]{7}' | sort)
    if (( ${#all[@]} > KEEP_RELEASES )); then
        keep=("${all[@]: -KEEP_RELEASES}")
    else
        return 0
    fi
    for dir in "${all[@]}"; do
        [[ " ${keep[*]} " == *" $dir "* ]] && continue
        [[ $dir == "$active" || $dir == "$rollback" ]] && continue
        if [[ -d $DROPIN_DIR ]] && grep -rqsF -- "$dir" "$DROPIN_DIR"; then continue; fi
        echo "$dir"
    done
}

prune() {
    local binary active rollback=""
    binary=$(running_binary)
    active=$(dirname "$binary")
    if [[ -f $active/previous-binary ]]; then rollback=$(dirname "$(cat "$active/previous-binary")"); fi
    local dir
    while IFS= read -r dir; do
        [[ -n $dir && $dir == "$RELEASES"/* ]] || continue
        echo "Pruning $dir"
        rm -rf -- "$dir"
    done < <(releases_to_prune "$active" "$rollback")
}

main() {
    local instance=mainnet dry_run=0
    while [[ $# -gt 0 ]]; do
        case $1 in
            --instance) instance=${2:?--instance needs a name}; shift 2 ;;
            --instance=*) instance=${1#*=}; shift ;;
            --dry-run) dry_run=1; shift ;;
            *) die "Unknown argument $1" ;;
        esac
    done
    require_trusted_self
    load_instance "$instance"
    check_paths_safe
    [[ $(id -u) == 0 ]] || die "Run as root"

    exec 9> "/run/lock/cipherpay-deploy-$INSTANCE.lock"
    if ! flock -n 9; then echo "Another deploy for $INSTANCE is running"; return 0; fi

    local current target
    current=$(running_commit)
    case $DEPLOY_POLICY in
        manual)
            echo "DEPLOY_POLICY=manual for $INSTANCE; nothing to do"
            return 0 ;;
        latest-main)
            target=$(github_api commits/main | jq -r .sha)
            [[ $target =~ ^[0-9a-f]{40}$ ]] || die "Could not read main's head"
            if ! github_api "releases/tags/build-$target" > /dev/null 2>&1; then
                echo "build-$target is not published yet; serving ${current:-unknown}"
                return 0
            fi ;;
        promoted)
            local selected record_url bundle_url
            selected=$(github_api "releases?per_page=50" | select_promotion)
            if [[ -z $selected ]]; then echo "No promotion-$INSTANCE.json record found"; return 0; fi
            read -r target record_url bundle_url <<< "$selected"
            if [[ $target == "$current" ]]; then
                echo "Serving the newest promoted commit $current"
                prune
                return 0
            fi
            tmp=$(mktemp -d)
            trap 'rm -rf "$tmp"' EXIT
            curl -fsSL --max-time 60 -o "$tmp/record.json" "$record_url"
            curl -fsSL --max-time 60 -o "$tmp/record.sigstore.json" "$bundle_url"
            verify_attestation "$tmp/record.json" "$tmp/record.sigstore.json" "promote-$INSTANCE.yml"
            check_promotion_record "$tmp/record.json" "$target" \
                || die "promotion-$INSTANCE.json for $target does not meet the soak requirement"
            echo "Promotion of $target approved in $(jq -r .run_url "$tmp/record.json")" ;;
    esac

    if [[ $target == "$current" ]]; then
        echo "Serving $current; up to date"
        prune
        return 0
    fi
    local failed
    failed=$(find "$RELEASES" -mindepth 2 -maxdepth 2 \( -name stage-failed -o -name activation-failed \) \
        -path "*-${target:0:7}/*" -print -quit 2>/dev/null || true)
    if [[ -n $failed ]]; then
        die "An earlier deploy of $target failed ($failed); not retrying automatically. Remove $(dirname "$failed") to retry."
    fi
    echo "Deploying $target to $INSTANCE (serving ${current:-unknown})"
    if (( dry_run )); then return 0; fi

    "$here/stage.sh" --instance "$INSTANCE" "$target"
    local release
    release=$(find "$RELEASES" -mindepth 1 -maxdepth 1 -type d -name "*-${target:0:7}" | sort | tail -n 1)
    [[ -f $release/release-info.json ]] || die "Staged release for $target not found"
    "$here/activate.sh" --instance "$INSTANCE" "$release"
    "$here/status.sh" --instance "$INSTANCE" || true
    prune
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
