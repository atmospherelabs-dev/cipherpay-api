#!/bin/bash
# Switch a CipherPay service to a release staged by stage.sh; restore the
# previous binary (keeping current payment data) if any step fails.
#
#   sudo cipherpay-activate [--instance NAME] <release-dir>
set -euo pipefail
# Resolve symlinks: /usr/local/sbin/cipherpay-* point at the installed scripts.
here=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
# shellcheck source=scripts/release/lib.sh
source "$here/lib.sh"
require_trusted_self

instance=mainnet
while [[ $# -gt 0 ]]; do
    case $1 in
        --instance) instance=${2:?--instance needs a name}; shift 2 ;;
        --instance=*) instance=${1#*=}; shift ;;
        -*) die "Unknown option $1" ;;
        *) break ;;
    esac
done
load_instance "$instance"
check_paths_safe
release=$(realpath "${1:?usage: activate.sh [--instance NAME] <release-dir>}")
[[ $release == "$RELEASES"/* ]] || die "$release is not under $RELEASES"
[[ $(id -u) == 0 ]] || die "Run as root"
[[ -f $release/migration-verified ]] || die "$release was not validated by stage.sh"
[[ ! -e $release/stage-failed ]] || die "$release failed staging"
[[ -x $release/cipherpay ]] || die "$release has no binary"
[[ $(jq -r .dirty "$release/release-info.json") == false ]] || die "$release is not a clean build"
sha=$(jq -r .source_head "$release/release-info.json")
cd /  # no stray .env from the caller's directory reaches the candidate

# Sorts after the historical audit/subscriptions/crosschain drop-ins, so its
# ExecStart wins. EnvironmentFile entries from earlier drop-ins still apply.
previous_exec=$(running_binary)
echo "$previous_exec" > "$release/previous-binary"
if [[ -f $DROPIN ]]; then cp -p "$DROPIN" "$release/previous-dropin.conf"; fi

python3 -I - "$DATABASE_PATH" "$release" <<'PY'
from pathlib import Path
import sqlite3, sys, os
os.umask(0o077)
live, r = Path(sys.argv[1]), Path(sys.argv[2])
assert live.is_file(), f'No database at {live}'
with sqlite3.connect(live) as source, \
        sqlite3.connect(r / 'database-immediately-before.db') as backup:
    source.backup(backup)
    assert backup.execute('pragma integrity_check').fetchone()[0] == 'ok'
PY

systemctl stop "$SERVICE"
recover() {
    trap - ERR
    touch "$release/activation-failed"
    if [[ -f $release/previous-dropin.conf ]]; then
        cp -p "$release/previous-dropin.conf" "$DROPIN"
    else
        rm -f "$DROPIN"
    fi
    systemctl daemon-reload
    systemctl restart "$SERVICE"
    echo "Activation failed; restored $previous_exec with current payment data retained." >&2
    exit 1
}
trap recover ERR

# Schema migrations on the live database, run by the candidate as the service user.
as_service_user env -i PATH=/usr/bin:/bin DATABASE_URL="sqlite:$DATABASE_PATH" RUST_LOG=cipherpay=info \
    "$release/cipherpay" --check-database > "$release/database-live.log" 2>&1
for file in "$DATABASE_PATH" "$DATABASE_PATH-wal" "$DATABASE_PATH-shm"; do
    if [[ -f $file && ! -L $file ]]; then chown --no-dereference "$SERVICE_USER:$SERVICE_GROUP" "$file"; fi
done

install -d -m 755 "$DROPIN_DIR"
cat > "$DROPIN" <<EOF
[Service]
ExecStart=
ExecStart=$release/cipherpay
EOF
chmod 644 "$DROPIN"
systemctl daemon-reload
systemctl start "$SERVICE"

# Healthy, and (for binaries that report it) serving the staged commit.
for _ in $(seq 1 18); do
    if curl --silent --fail --max-time 4 "$HEALTH_URL" > "$release/health-after.json" &&
        jq -e --arg sha "$sha" '.checks.database == "ok" and (.status == "ok" or .status == "degraded")
            and ((.build.commit // "unknown") as $c | $c == "unknown" or $c == $sha)' \
            "$release/health-after.json" > /dev/null; then
        trap - ERR
        date -u +%FT%TZ > "$release/activated-at"
        echo "Activated $release (was $previous_exec). Verify scanner progress and checkout."
        exit 0
    fi
    sleep 2
done
false
