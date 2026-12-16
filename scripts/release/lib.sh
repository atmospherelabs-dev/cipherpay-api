# shellcheck shell=bash
# shellcheck disable=SC2034  # settings are globals read by the scripts that source this
# Shared helpers for the CipherPay release scripts. Sourced, never executed.
#
# Host settings come from /etc/cipherpay-release/<instance>.env (KEY=value
# lines, root-owned, not group/world writable). With no file, "mainnet" uses
# the defaults below, which are the mainnet host's settings as of 2026-12-15.

CIPHERPAY_RELEASE_CONFIG_DIR=${CIPHERPAY_RELEASE_CONFIG_DIR:-/etc/cipherpay-release}

# Settings an instance file may set.
RELEASE_SETTINGS=(SERVICE ROOT DATABASE_PATH PORT SERVICE_USER SERVICE_GROUP REPO
    STALE_COMMITS STALE_DAYS KEEP_RELEASES DEPLOY_POLICY REQUIRE_DATA_MIGRATIONS_APPLIED
    MIN_SOAK_SECS)

die() {
    echo "$*" >&2
    exit 1
}

# Refuse to run release tooling that a non-root user could have changed, or that
# came out of a downloaded release tree. Root must only run reviewed helpers
# installed by install.sh.
require_trusted_self() {
    local script dir
    script=$(readlink -f "${BASH_SOURCE[1]}")
    dir=$(dirname "$script")
    if [[ ${CIPHERPAY_RELEASE_TESTING:-} == 1 ]]; then return 0; fi
    case $dir in
        */releases/*) die "Refusing to run release tooling from a release tree ($dir); use the installed helpers in /usr/local/lib/cipherpay-release" ;;
    esac
    check_root_owned "$script"
    check_root_owned "$(readlink -f "${BASH_SOURCE[0]}")"
    local path=$dir
    while :; do
        check_root_owned "$path"
        [[ $path == / ]] && break
        path=$(dirname "$path")
    done
}

# A path root owns and nobody else can write.
check_root_owned() {
    local owner mode
    owner=$(stat -c %u "$1") || die "Cannot stat $1"
    mode=$(stat -c %a "$1")
    [[ $owner == 0 ]] || die "$1 must be owned by root"
    # Group/other write bits (the sticky bit on /tmp-like dirs does not help here).
    (( (8#$mode & 8#022) == 0 )) || die "$1 must not be group/world writable (mode $mode)"
}

# Load settings for an instance into globals. Unknown keys are an error, values
# are taken literally (no shell expansion), and paths must be absolute.
load_instance() {
    local instance=${1:-mainnet}
    [[ $instance =~ ^[a-z0-9][a-z0-9-]*$ ]] || die "Invalid instance name: $instance"
    INSTANCE=$instance
    SERVICE=cipherpay-api.service
    ROOT=/opt/cipherpay-api
    DATABASE_PATH=
    PORT=3080
    SERVICE_USER=cipherpay
    SERVICE_GROUP=
    REPO=atmospherelabs-dev/cipherpay-api
    STALE_COMMITS=10
    STALE_DAYS=7
    KEEP_RELEASES=3
    DEPLOY_POLICY=manual
    REQUIRE_DATA_MIGRATIONS_APPLIED=true
    MIN_SOAK_SECS=3600

    local file=$CIPHERPAY_RELEASE_CONFIG_DIR/$instance.env
    if [[ -e $file ]]; then
        [[ ${CIPHERPAY_RELEASE_TESTING:-} == 1 ]] || check_root_owned "$file"
        parse_settings "$file"
    elif [[ $instance != mainnet ]]; then
        die "No settings for instance '$instance' ($file)"
    fi

    DATABASE_PATH=${DATABASE_PATH:-$ROOT/data/cipherpay.db}
    SERVICE_GROUP=${SERVICE_GROUP:-$SERVICE_USER}
    [[ $ROOT == /* && $DATABASE_PATH == /* ]] || die "ROOT and DATABASE_PATH must be absolute"
    [[ $SERVICE =~ ^[A-Za-z0-9@._-]+\.service$ ]] || die "SERVICE must be a .service unit name"
    [[ $SERVICE_USER =~ ^[a-z_][a-z0-9_-]*$ && $SERVICE_GROUP =~ ^[a-z_][a-z0-9_-]*$ ]] || die "Invalid SERVICE_USER/SERVICE_GROUP"
    [[ $SERVICE_USER != root ]] || die "SERVICE_USER must not be root"
    [[ $REPO =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || die "Invalid REPO"
    local n
    for n in PORT STALE_COMMITS STALE_DAYS KEEP_RELEASES MIN_SOAK_SECS; do
        [[ ${!n} =~ ^[0-9]+$ ]] || die "$n must be a non-negative integer"
    done
    (( KEEP_RELEASES >= 2 )) || die "KEEP_RELEASES must be at least 2 (current and rollback)"
    case $DEPLOY_POLICY in manual|latest-main|promoted) ;; *) die "DEPLOY_POLICY must be manual, latest-main or promoted" ;; esac
    case $REQUIRE_DATA_MIGRATIONS_APPLIED in true|false) ;; *) die "REQUIRE_DATA_MIGRATIONS_APPLIED must be true or false" ;; esac

    RELEASES=$ROOT/releases
    DROPIN_DIR=/etc/systemd/system/$SERVICE.d
    DROPIN=$DROPIN_DIR/zz-release.conf
    HEALTH_URL=http://127.0.0.1:$PORT/api/health
}

parse_settings() {
    local line key value lineno=0 allowed
    while IFS= read -r line || [[ -n $line ]]; do
        lineno=$((lineno + 1))
        [[ $line =~ ^[[:space:]]*(#.*)?$ ]] && continue
        [[ $line =~ ^([A-Z_]+)=(.*)$ ]] || die "$1:$lineno: expected KEY=value"
        key=${BASH_REMATCH[1]}
        value=${BASH_REMATCH[2]}
        if [[ $value =~ ^\"(.*)\"$ || $value =~ ^\'(.*)\'$ ]]; then value=${BASH_REMATCH[1]}; fi
        allowed=0
        for setting in "${RELEASE_SETTINGS[@]}"; do [[ $key == "$setting" ]] && allowed=1; done
        (( allowed )) || die "$1:$lineno: unknown setting $key"
        printf -v "$key" '%s' "$value"
    done < "$1"
}

# Paths root writes to or chowns must not be symlinks, and the releases
# directory must be root-owned. $ROOT is root-owned, but the service account
# owns the database directory (SQLite creates -wal/-shm beside the database),
# so it could point those paths at files elsewhere for root to change.
check_paths_safe() {
    local file
    for file in "$DATABASE_PATH" "$DATABASE_PATH-wal" "$DATABASE_PATH-shm" "$RELEASES"; do
        [[ ! -L $file ]] || die "$file is a symlink; refusing"
    done
    if [[ -e $RELEASES && ${CIPHERPAY_RELEASE_TESTING:-} != 1 ]]; then check_root_owned "$RELEASES"; fi
}

# GitHub REST call. Hosts call it without credentials (public repository;
# 60 requests/hour/IP); CI passes its GITHUB_TOKEN for a higher limit.
github_api() {
    local auth=()
    if [[ -n ${GITHUB_TOKEN:-} ]]; then auth=(-H "Authorization: Bearer $GITHUB_TOKEN"); fi
    curl -fsS --max-time 30 -H 'Accept: application/vnd.github+json' "${auth[@]}" "https://api.github.com/repos/$REPO/$1"
}

# Binary path of the unit's ExecStart.
running_binary() {
    systemctl show -p ExecStart --value "$SERVICE" | sed -n 's/.*path=\([^ ;]*\).*/\1/p' | head -n 1
}

# Commit recorded for the running release, or empty when unknown.
running_commit() {
    local binary info
    binary=$(running_binary)
    info=$(dirname "$binary")/release-info.json
    [[ -n $binary && -f $info ]] || return 0
    jq -r '.source_head // empty' "$info"
}

# Run a command as the service account, so code from a downloaded release never
# runs as root.
as_service_user() {
    if [[ $(id -u) != 0 ]]; then "$@"; return; fi
    setpriv --reuid="$SERVICE_USER" --regid="$SERVICE_GROUP" --init-groups --no-new-privs -- "$@"
}

# Verify a file's GitHub artifact attestation: provenance signed for a run of
# $workflow on refs/heads/main of $REPO, on a GitHub-hosted runner, and (when
# $sha is given) built from that commit. $bundle is the Sigstore bundle
# published next to the file.
verify_attestation() {
    local file=$1 bundle=$2 workflow=$3 sha=${4:-}
    if [[ ${CIPHERPAY_RELEASE_TESTING:-} == 1 && ${CIPHERPAY_RELEASE_SKIP_ATTESTATION:-} == 1 ]]; then return 0; fi
    local args=(attestation verify "$file" --bundle "$bundle" --repo "$REPO"
        --signer-workflow "$REPO/.github/workflows/$workflow"
        --source-ref refs/heads/main --deny-self-hosted-runners)
    if [[ -n $sha ]]; then args+=(--source-digest "$sha"); fi
    gh "${args[@]}" > /dev/null || die "Attestation check failed for $file"
}
