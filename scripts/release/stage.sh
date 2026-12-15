#!/bin/bash
# Stage a CI-built release on a CipherPay host without touching the running service.
#
#   sudo cipherpay-stage [--instance NAME] <full-commit-sha>
#
# Refuses commits that are not on main, verifies the build's GitHub artifact
# attestation (release-build.yml on refs/heads/main at that commit) and the
# checksums it covers, then migrates a private copy of the live database as the
# service user and proves existing data is unchanged. Activate afterwards with
# cipherpay-activate. Run only the installed copy (see install.sh): nothing from
# the downloaded release is executed as root.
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
sha=${1:?usage: stage.sh [--instance NAME] <full-commit-sha>}
[[ $sha =~ ^[0-9a-f]{40}$ ]] || die "Pass the full 40-character commit SHA"
load_instance "$instance"
check_paths_safe
[[ $(id -u) == 0 || ${CIPHERPAY_RELEASE_TESTING:-} == 1 ]] || die "Run as root"

# Only commits reachable from main may ship: main must be identical to or ahead of $sha.
status=$(github_api "compare/$sha...main" | jq -r .status)
case $status in
    identical|ahead) ;;
    *) die "Commit $sha is not on main (compare status: $status)" ;;
esac

# Timestamped, so the same commit can be staged again (e.g. after a failed try).
release=$RELEASES/$(date -u +%Y%m%dT%H%M%SZ)-${sha:0:7}
[[ ! -e $release ]] || die "$release already exists"
install -d -m 755 "$RELEASES"
install -d -m 750 -o root -g "$SERVICE_GROUP" "$release"
mark_failed() {
    local code=$?
    if (( code != 0 )); then touch "$release/stage-failed"; echo "Staging failed; see $release" >&2; fi
}
trap mark_failed EXIT
cd "$release"

base=https://github.com/$REPO/releases/download/build-$sha
for asset in cipherpay-linux-x86_64 source.tar.gz build-info.json SHA256SUMS provenance.sigstore.json; do
    curl -fsSL --max-time 300 -o "$asset" "$base/$asset"
done
verify_attestation SHA256SUMS provenance.sigstore.json release-build.yml "$sha"
verify_attestation cipherpay-linux-x86_64 provenance.sigstore.json release-build.yml "$sha"
sha256sum --check --strict SHA256SUMS
[[ $(jq -r .source_head build-info.json) == "$sha" ]] || die "build-info.json is for another commit"
[[ $(jq -r .dirty build-info.json) == false ]] || die "build-info.json reports a dirty build"
mv cipherpay-linux-x86_64 cipherpay
chmod 755 cipherpay
# Kept for reference only; nothing in it is executed.
mkdir source && tar -xzf source.tar.gz -C source --no-same-owner --no-same-permissions

validate_args=("$release" --database "$DATABASE_PATH" --user "$SERVICE_USER" --group "$SERVICE_GROUP")
if [[ $REQUIRE_DATA_MIGRATIONS_APPLIED == true ]]; then validate_args+=(--require-data-migrations-applied); fi
python3 -I "$here/validate-database.py" "${validate_args[@]}"

jq -n --arg sha "$sha" --arg release "$release" --arg instance "$INSTANCE" \
      --arg binary_sha256 "$(sha256sum cipherpay | cut -d' ' -f1)" \
      --arg run_url "$(jq -r .run_url build-info.json)" \
      --arg staged_at "$(date -u +%FT%TZ)" \
      '{source_head: $sha, dirty: false, instance: $instance, release_path: $release,
        binary_sha256: $binary_sha256, attestation_verified: true,
        build_run: $run_url, staged_at: $staged_at}' > release-info.json
echo "Staged $release. Activate with: cipherpay-activate --instance $INSTANCE $release"
