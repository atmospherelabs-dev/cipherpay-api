#!/bin/bash
# Install the release helpers root-owned on a CipherPay host.
#
#   sudo scripts/release/install.sh
#
# Run it from a checkout you have reviewed (for example a tagged clone of main),
# never from a release directory: the timer and root run only these installed
# copies, and deploys never update them. Re-run after a reviewed change to
# scripts/release.
set -euo pipefail
src=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
dest=/usr/local/lib/cipherpay-release
[[ $(id -u) == 0 ]] || { echo "Run as root" >&2; exit 1; }
case $src in */releases/*) echo "Refusing to install from a release tree ($src)" >&2; exit 1 ;; esac
for tool in gh jq curl sqlite3 python3 setpriv flock sha256sum; do
    command -v "$tool" > /dev/null || { echo "Missing $tool" >&2; exit 1; }
done
# Read the help text first: `| grep -q` would exit early, gh would get SIGPIPE
# and pipefail would report a current gh as too old.
gh_help=$(gh attestation verify --help 2>&1 || true)
[[ $gh_help == *--source-digest* ]] \
    || { echo "gh is too old for attestation checks; install a current gh from cli.github.com" >&2; exit 1; }

install -d -o root -g root -m 755 "$dest" /etc/cipherpay-release
for file in lib.sh stage.sh activate.sh status.sh deploy-latest.sh validate-database.py; do
    mode=755; [[ $file == lib.sh ]] && mode=644
    install -o root -g root -m "$mode" "$src/$file" "$dest/$file"
done
for tool in stage activate status deploy-latest; do
    ln -sfn "$dest/$tool.sh" "/usr/local/sbin/cipherpay-$tool"
done
install -o root -g root -m 644 "$src/systemd/cipherpay-deploy@.service" "$src/systemd/cipherpay-deploy@.timer" /etc/systemd/system/
systemctl daemon-reload
git -C "$src" rev-parse HEAD 2>/dev/null > "$dest/installed-from" || echo unknown > "$dest/installed-from"
echo "Installed to $dest from $(cat "$dest/installed-from")."
echo "Enable a deploy timer with: systemctl enable --now cipherpay-deploy@<instance>.timer"
