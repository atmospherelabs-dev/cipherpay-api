# Releasing the CipherPay API

Production runs a CI-built, attested binary from a commit on `main`, never a
binary built from a working tree. Every deployed release records its commit in
`release-info.json`, and `/api/health` reports `build.commit` and
`build.binary_sha256`, so what is serving can be proved from outside the host.

## Flow

1. **Merge to `main`.** `.github/workflows/release-build.yml` runs the tests,
   builds on Ubuntu 24.04 (matching the hosts) with `CIPHERPAY_BUILD_COMMIT`
   set, attests every file with `actions/attest-build-provenance`, and
   publishes a `build-<sha>` prerelease: binary, source archive,
   `build-info.json`, `SHA256SUMS` and `provenance.sigstore.json`.
2. **Testnet deploys it automatically.** `cipherpay-deploy@testnet.timer`
   (every 10 minutes, `DEPLOY_POLICY=latest-main`) stages and activates the
   build of `main`'s head as soon as it is published.
3. **Mainnet is promoted.** After testnet has served the commit healthily for
   at least an hour, run **Promote to mainnet** (`promote-mainnet.yml`) with
   the full SHA. It waits for approval in the `mainnet` GitHub Environment,
   re-checks the testnet soak and writes an attested
   `promotion-mainnet.json` to that build's release.
   `cipherpay-deploy@mainnet.timer` (`DEPLOY_POLICY=promoted`) deploys the
   newest verified promotion. Hosts hold no deploy credentials, and CI never
   connects to them.
4. **Watch.** `deploy-monitor.yml` fails (and GitHub notifies) when testnet
   lags `main` for more than 24 h, mainnet is stale, a scanner is behind, or
   a real testnet merchant registration fails.

One-time host and GitHub setup (testnet migration to a non-root service,
helpers, timers, the `mainnet` Environment) is in
[TESTNET_HOST.md](TESTNET_HOST.md).

## Host tools

The release helpers are installed root-owned by `scripts/release/install.sh`
into `/usr/local/lib/cipherpay-release`, with `cipherpay-stage`,
`cipherpay-activate`, `cipherpay-status` and `cipherpay-deploy-latest` in
`/usr/local/sbin`. They refuse to run from a release directory, and nothing
in a downloaded release is executed as root: the candidate binary runs
`--check-database` as the service user (`setpriv`). Deploys never update the
helpers; re-run `install.sh` from a reviewed checkout after changing
`scripts/release`.

Each instance is configured in `/etc/cipherpay-release/<instance>.env`
(root-owned; `KEY=value`, no shell expansion; see
`scripts/release/examples/`). Without a file, `mainnet` uses the built-in
defaults, which match the mainnet host:

| Setting | Mainnet default | Meaning |
|---|---|---|
| `SERVICE` | `cipherpay-api.service` | systemd unit |
| `ROOT` | `/opt/cipherpay-api` | releases go in `$ROOT/releases` |
| `DATABASE_PATH` | `$ROOT/data/cipherpay.db` | absolute SQLite path |
| `PORT` | `3080` | local health check port |
| `SERVICE_USER` / `SERVICE_GROUP` | `cipherpay` | runs the candidate and owns the database |
| `DEPLOY_POLICY` | `manual` | `manual`, `latest-main` or `promoted` |
| `MIN_SOAK_SECS` | `3600` | testnet uptime a promotion must show |
| `REQUIRE_DATA_MIGRATIONS_APPLIED` | `true` | refuse builds whose first start would run data migrations |
| `STALE_COMMITS` / `STALE_DAYS` | `10` / `7` | when `status` reports stale |
| `KEEP_RELEASES` | `3` | releases kept by the timer's prune |

### Host layout

Both hosts use the same layout (mainnet since 2026-12-16):

- `$ROOT` and `$ROOT/releases` are owned by root. The service account cannot
  rename or replace anything root later writes to.
- `$ROOT/data` (`0700`, service account) holds the database and its
  `-wal`/`-shm` files, and is the unit's `WorkingDirectory` and only
  `ReadWritePaths` entry (`ProtectSystem=strict`).
- The API environment is `/etc/<service>/cipherpay.env` (`0640`, `root:<service group>`)
  with an absolute `DATABASE_URL=sqlite:$ROOT/data/cipherpay.db`.
- On mainnet, `cipherpay-backup.timer` takes a verified daily snapshot of the
  database into the root-only `$ROOT/backups`, keeping 14 days.

## Manual steps

Stage (service keeps running):

```bash
sudo cipherpay-stage [--instance testnet] <full-sha>
```

Refuses commits not on `main`, verifies the attestation (`release-build.yml`,
`refs/heads/main`, that commit, GitHub-hosted runner) and the checksums it
covers, migrates a private copy of the live database as the service user and
asserts every existing table/column is unchanged. Output:
`$ROOT/releases/<YYYYMMDDTHHMMSSZ>-<sha7>/`; the timestamp lets the same
commit be staged again the same day.

Activate:

```bash
sudo cipherpay-activate [--instance testnet] <release-dir>
```

Takes a consistent database backup, stops the service, runs
`--check-database` on the live database as the service user, points
`<service>.d/zz-release.conf` at the new binary and waits for a healthy
`/api/health` that reports the staged commit. Any failure restores the
previous drop-in/binary, keeps current payment data and marks the release
`activation-failed`.

Check drift:

```bash
cipherpay-status [--instance testnet]
```

Exit 0: serving `main`, or behind by at most `STALE_COMMITS` commits that
landed less than `STALE_DAYS` ago. Exit 2: dirty, unknown or not on `main`.
Exit 3: stale.

Deploy now instead of waiting for the timer:

```bash
sudo systemctl start cipherpay-deploy@testnet.service
journalctl -u cipherpay-deploy@testnet.service -n 50
```

A failed stage or activation is not retried automatically for the same
commit. Read the release directory's logs, fix the cause, remove that release
directory and start the service again.

**Rollback** on mainnet is a promotion of the earlier commit: the timer
deploys the newest promotion, whatever its age. For an immediate rollback,
`cipherpay-activate` the previous release directory by hand, then promote it
so the timer agrees.

## Startup data migrations

`--check-database` applies schema migrations but not the startup data
migrations (`db::TRACKED_DATA_MIGRATIONS`, run in `main` after
`Config::from_env`): they need `ENCRYPTION_KEY` and rewrite rows, so they
cannot pass the "existing rows unchanged" check. The binary prints
`pending_data_migrations=<names>`, and `validate-database.py` records it in
`database-validation.json`. With `REQUIRE_DATA_MIGRATIONS_APPLIED=true`
(mainnet) a pending name fails staging, so a new data migration cannot reach
mainnet through the timer: run that release by hand under review. Testnet has
no `ENCRYPTION_KEY`, runs the legacy migrations untracked and sets it to
`false`. Binaries from before this report record `null` (unknown).

## Rules

- Do not deploy uncommitted changes or branch builds. Land them on `main` first.
- Migrations must be additive; `validate-database.py` rejects changes to
  existing rows.
- Environment files are untouched by these scripts. The historical
  `zz-crosschain-20261021.conf` drop-in still supplies the NEAR cross-chain
  `EnvironmentFile`; prune never deletes a release a drop-in refers to, but
  move that file to a stable path before removing it by hand.
- The attestation only proves "built by this workflow from `main`". It is as
  strong as `main`'s protection: keep `main` protected and the `mainnet`
  Environment restricted to the owner.
