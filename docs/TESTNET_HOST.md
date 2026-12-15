# Host runbook: automatic testnet, promoted mainnet

One-time setup for the deploy flow in [RELEASING.md](RELEASING.md). An
operator with root on the hosts runs these steps by hand. Nothing here runs
from CI.

State on 2026-12-15 (from the NU8 release log; re-check before starting):

- **Mainnet** (165.22.31.39): `cipherpay-api.service` as user `cipherpay`,
  `/opt/cipherpay-api`, release `20261215-24e43a6` through
  `cipherpay-api.service.d/zz-release.conf`, port 3080.
- **Testnet** (167.99.220.196, 1 vCPU / 961 MB, shared with
  `cipherpay-staging`): `cipherpay-testnet.service` runs **as root** with a
  **relative** database path, ExecStart through
  `cipherpay-testnet.service.d/zz-release.conf` →
  `/root/cipherpay-testnet-releases/20261215-24e43a6/cipherpay`. The old
  source checkout `/root/cipherpay-api-testnet` is still on disk. UFW denies
  incoming except 22, 80, 443 (tcp) and 443 (udp). Caddy serves
  `api.testnet.cipherpay.app` → `localhost:3080`. Testnet listens on
  127.0.0.1:3080 and staging on 127.0.0.1:3081. Testnet's `.env` sets
  `ENCRYPTION_KEY`, and all six tracked data migrations are applied.

Do this **after mainnet NU8 activation** (height 3,685,000), in this order.

## 1. GitHub (owner) — done 2026-12-15

- **`main` is protected** by the ruleset "Protect main" (id 29613319): changes
  only through a pull request (0 approvals required, since there is one
  maintainer), no force pushes, no deletion, and no bypass, admins included.
  Attestations prove "built by `release-build.yml` from `refs/heads/main`",
  which is only as strong as this rule.
- **Environment `mainnet`**: required reviewer Kenbak, administrators cannot
  bypass, deployment branches `main` only. Self-review is allowed, because the
  same person dispatches and approves. `promote-mainnet.yml` refuses to run if
  the Environment ever loses its required reviewer, because GitHub recreates a
  missing Environment unprotected.
- The three deploy-flow PRs (#18–#20) are merged. `build-5d2125a…` is the
  first attested build. Earlier builds, including `24e43a6`, have no
  `provenance.sigstore.json` and cannot be staged by the new scripts.
- **Deploy monitor** fails with "build commit unknown" until both hosts run a
  build that reports `build.commit`. That is expected.

To check the settings later:

```bash
gh api repos/atmospherelabs-dev/cipherpay-api/rules/branches/main --jq '.[].type'
gh api repos/atmospherelabs-dev/cipherpay-api/environments/mainnet --jq '{can_admins_bypass, rules: [.protection_rules[].type]}'
```

## 2. Install the helpers (both hosts)

Ubuntu 24.04's packaged `gh` (2.45) is too old for
`gh attestation verify --source-digest`. Install GitHub's package:

```bash
sudo install -d -m 755 /etc/apt/keyrings
curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg | sudo tee /etc/apt/keyrings/githubcli-archive-keyring.gpg > /dev/null
echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" | sudo tee /etc/apt/sources.list.d/github-cli.list
sudo apt-get update && sudo apt-get install -y gh jq sqlite3 util-linux
gh attestation verify --help | grep -- --source-digest
```

`gh attestation verify --bundle` checks the bundle against Sigstore's public
trust root and needs no GitHub login on recent versions. If your `gh` still
asks for `gh auth login`, give root a fine-grained token with **no
permissions** (public read only) in `GH_TOKEN` via a root-only drop-in for
`cipherpay-deploy@.service`. Never store a token with write access on a host.

Install from a reviewed checkout of `main`, not from a release directory:

```bash
sudo git clone https://github.com/atmospherelabs-dev/cipherpay-api /root/cipherpay-release-tools
cd /root/cipherpay-release-tools
sudo git checkout <reviewed main sha>
sudo git log -1 --format='%H %s'          # the commit you reviewed
sudo scripts/release/install.sh
cat /usr/local/lib/cipherpay-release/installed-from
```

To update the helpers later: `git fetch`, review
`git diff <installed-from>..origin/main -- scripts/release`, check out, re-run
`install.sh`. Deploys never update them.

## 3. Migrate testnet to a non-root service

Commands use `cipherpay-testnet`, `/opt/cipherpay-testnet` and port **3080**.
Substitute what step 3.1 shows.

### 3.1 Inspect and back up

```bash
systemctl cat cipherpay-testnet.service            # WorkingDirectory, EnvironmentFile, drop-ins
sudo cat /proc/$(systemctl show -p MainPID --value cipherpay-testnet)/environ | tr '\0' '\n' | grep -E '^(DATABASE_URL|API_HOST|API_PORT|NETWORK)='
sudo ss -ltnp | grep -E ':308[0-9]'
grep -n -A3 api.testnet.cipherpay.app /etc/caddy/Caddyfile
curl -s http://127.0.0.1:3080/api/health | jq -c '{status, checks: .checks.database}'
```

Note the real database file (the relative `DATABASE_URL` is resolved
against `WorkingDirectory`) and where the settings come from. The binary
also reads `.env` from its working directory (`dotenvy`), so check for a
`.env` there.

```bash
sudo install -d -m 700 /root/cipherpay-testnet-migration
sudo sqlite3 <current-db-path> ".backup /root/cipherpay-testnet-migration/before.db"
sudo sqlite3 /root/cipherpay-testnet-migration/before.db 'pragma integrity_check; select count(*) from invoices;'
```

### 3.2 Account and directories

```bash
sudo useradd --system --home-dir /opt/cipherpay-testnet --shell /usr/sbin/nologin cipherpay-testnet
sudo install -d -o root -g root -m 755 /opt/cipherpay-testnet /opt/cipherpay-testnet/releases
sudo install -d -o cipherpay-testnet -g cipherpay-testnet -m 700 /opt/cipherpay-testnet/data
sudo install -d -o root -g cipherpay-testnet -m 750 /etc/cipherpay-testnet
```

Settings go into `/etc/cipherpay-testnet/cipherpay.env` (root:cipherpay-testnet,
0640). Copy every variable the running service uses (step 3.1), with:

```
DATABASE_URL=sqlite:/opt/cipherpay-testnet/data/cipherpay.db
API_HOST=127.0.0.1
API_PORT=3080
```

Keep the values out of shell history and logs: edit the file with
`sudoedit`.

Carry over the current CI binary as the rollback release:

```bash
sudo cp -a /root/cipherpay-testnet-releases/20261215-24e43a6 /opt/cipherpay-testnet/releases/
sudo chown -R root:cipherpay-testnet /opt/cipherpay-testnet/releases/20261215-24e43a6
sudo chmod 750 /opt/cipherpay-testnet/releases/20261215-24e43a6
sudo find /opt/cipherpay-testnet/releases/20261215-24e43a6 -name '*.db' -delete   # old database copies do not belong in a release
```

### 3.3 Hardened unit

Move the old drop-ins aside (they point into `/root`), then replace the
unit:

```bash
sudo mv /etc/systemd/system/cipherpay-testnet.service.d /root/cipherpay-testnet-migration/old-dropins
sudo cp /etc/systemd/system/cipherpay-testnet.service /root/cipherpay-testnet-migration/old.service
sudoedit /etc/systemd/system/cipherpay-testnet.service
```

```ini
[Unit]
Description=CipherPay API (testnet)
Wants=network-online.target
After=network-online.target

[Service]
User=cipherpay-testnet
Group=cipherpay-testnet
EnvironmentFile=/etc/cipherpay-testnet/cipherpay.env
WorkingDirectory=/opt/cipherpay-testnet/data
# Replaced by cipherpay-testnet.service.d/zz-release.conf on each activation.
ExecStart=/opt/cipherpay-testnet/releases/20261215-24e43a6/cipherpay
Restart=on-failure
RestartSec=5
UMask=0077

NoNewPrivileges=yes
CapabilityBoundingSet=
AmbientCapabilities=
ProtectSystem=strict
ReadWritePaths=/opt/cipherpay-testnet/data
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
ProtectProc=invisible
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallFilter=~@privileged @resources
# Shares 961 MB with cipherpay-staging and Caddy.
MemoryHigh=300M
MemoryMax=400M

[Install]
WantedBy=multi-user.target
```

### 3.4 Move the database and switch

```bash
sudo systemctl stop cipherpay-testnet.service
sudo sqlite3 <current-db-path> ".backup /opt/cipherpay-testnet/data/cipherpay.db"
sudo chown cipherpay-testnet:cipherpay-testnet /opt/cipherpay-testnet/data/cipherpay.db
sudo chmod 600 /opt/cipherpay-testnet/data/cipherpay.db
sudo -u cipherpay-testnet sqlite3 /opt/cipherpay-testnet/data/cipherpay.db 'pragma integrity_check; select count(*) from invoices;'
sudo systemctl daemon-reload
sudo systemctl start cipherpay-testnet.service
systemd-analyze security cipherpay-testnet.service | tail -1
ps -o user= -p "$(systemctl show -p MainPID --value cipherpay-testnet)"   # cipherpay-testnet
curl -s http://127.0.0.1:3080/api/health | jq -c '{status, database: .checks.database, scanner: .checks.scanner}'
curl -s https://api.testnet.cipherpay.app/api/health | jq -c .status
```

The invoice count must match step 3.1. If the service fails, read
`journalctl -u cipherpay-testnet -n 100`. A hardening line can be relaxed
one at a time. To roll back, restore `old.service` and `old-dropins`, then
`daemon-reload` and start; the original database was not modified.

### 3.5 Firewall

The API listens on `127.0.0.1` only. Only Caddy is public:

```bash
sudo ss -ltnp | grep -E ':(80|443|308[0-9])\b'    # 308x on 127.0.0.1 only
sudo ufw status verbose                           # deny incoming; allow 22/tcp, 80/tcp, 443/tcp, 443/udp
```

No UFW change is needed if this matches. Do not open 308x.

### 3.6 Enable automatic deploys

```bash
sudo install -m 644 -o root -g root /root/cipherpay-release-tools/scripts/release/examples/testnet.env /etc/cipherpay-release/testnet.env
sudoedit /etc/cipherpay-release/testnet.env        # PORT, paths from above
sudo cipherpay-deploy-latest --instance testnet --dry-run
sudo systemctl start cipherpay-deploy@testnet.service
journalctl -u cipherpay-deploy@testnet.service -n 80 --no-pager
cipherpay-status --instance testnet
curl -s https://api.testnet.cipherpay.app/api/health | jq -c .build
sudo systemctl enable --now cipherpay-deploy@testnet.timer
```

`.build.commit` must equal `main`'s head. Staging validated a copy of the
database. Activation backed up the live one to
`<release>/database-immediately-before.db`.

Old material in `/root` (`cipherpay-testnet-releases`, the
`cipherpay-api-testnet` checkout, migration backups) holds payment data. Keep
it for a week of normal service, then delete it deliberately. The timer
never touches `/root`.

## 4. Mainnet

The service already runs as `cipherpay` from `/opt/cipherpay-api`, and the
defaults match it. After step 2 on the mainnet host:

```bash
sudo install -m 644 -o root -g root /root/cipherpay-release-tools/scripts/release/examples/mainnet.env /etc/cipherpay-release/mainnet.env
cipherpay-status                                    # exit 0, or 3 if stale
sudo cipherpay-deploy-latest --dry-run              # "No promotion-mainnet.json record found"
sudo systemctl enable --now cipherpay-deploy@mainnet.timer
```

First promotion: when testnet has served an attested build for over an
hour, run **Actions → Promote to mainnet → Run workflow** on `main` with that
full SHA, and approve the `mainnet` deployment. Then:

```bash
journalctl -u cipherpay-deploy@mainnet.service -f   # within ~10 minutes
cipherpay-status
curl -s https://api.cipherpay.app/api/health | jq -c '{status, build}'
```

Then check checkout and scanner progress, as after every mainnet release.
`/opt/cipherpay-api/releases/20261204-6642cad` and `20261215-24e43a6` use the
old directory names. Prune treats them like the others and keeps the active
and rollback releases plus any release a drop-in references (the NEAR
`zz-crosschain-20261021.conf` `EnvironmentFile`).

## 5. Afterwards

- **Deploy monitor** passes. The **Promote to mainnet** run is attached to
  the build release as `promotion-mainnet.json`.
- Record the host changes in the wiki (CipherPay entity page and log): users,
  paths, unit, timer state and first automatic deploy SHAs.
- Mainnet unit hardening (as in 3.3) is a separate, later change.
