#!/usr/bin/env python3
"""Migrate a private copy of the live database and prove existing columns keep their data.

Usage: validate-database.py <release-dir> [--database PATH] [--user USER --group GROUP]
                            [--require-data-migrations-applied]

Migrations must be additive: every table and column that exists before the
candidate's --check-database run must hold identical rows afterwards.

--check-database applies schema migrations but not the startup data
migrations (they need ENCRYPTION_KEY and rewrite rows). Binaries that report
them print "pending_data_migrations=<names>"; with
--require-data-migrations-applied any pending name fails validation, because
the release would rewrite rows at its first start without this check seeing it.

When run as root the candidate binary runs as --user/--group, never as root.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess

parser = argparse.ArgumentParser()
parser.add_argument('release')
parser.add_argument('--database', default='/opt/cipherpay-api/cipherpay.db')
parser.add_argument('--user', default='cipherpay')
parser.add_argument('--group')
parser.add_argument('--require-data-migrations-applied', action='store_true')
args = parser.parse_args()

release = Path(args.release).resolve()
live = Path(args.database)
assert live.is_absolute() and live.is_file(), f'No database at {live}'
snapshot = release / 'database-before.db'
workdir = release / 'validation'
validation = workdir / 'validation.db'
os.umask(0o077)
assert not snapshot.exists(), 'Snapshot already exists; use a new release path'
with sqlite3.connect(live) as src, sqlite3.connect(snapshot) as dest:
    src.backup(dest)
workdir.mkdir(mode=0o700)
with sqlite3.connect(snapshot) as src, sqlite3.connect(validation) as dest:
    src.backup(dest)

command = [str(release / 'cipherpay'), '--check-database']
if os.geteuid() == 0:
    # The candidate only gets its own copy of the database.
    group = args.group or args.user
    shutil.chown(workdir, args.user, group)
    shutil.chown(validation, args.user, group)
    command = ['setpriv', f'--reuid={args.user}', f'--regid={group}', '--init-groups',
               '--no-new-privs', '--'] + command


def quote(name):
    return '"' + name.replace('"', '""') + '"'


with sqlite3.connect(snapshot) as before:
    tables = [r[0] for r in before.execute(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")]
    columns = {t: [r[1] for r in before.execute('PRAGMA table_info(' + quote(t) + ')')] for t in tables}

    def digest(db, table):
        rows = db.execute('SELECT ' + ','.join(map(quote, columns[table])) + ' FROM ' + quote(table)).fetchall()
        encoded = sorted(repr(row) for row in rows)
        return len(rows), hashlib.sha256('\n'.join(encoded).encode()).hexdigest()

    baseline = {t: digest(before, t) for t in tables if t not in ('schema_migrations', '_sqlx_migrations')}

environment = {k: v for k, v in os.environ.items() if k in ('PATH', 'LANG', 'LC_ALL', 'TZ')}
environment['DATABASE_URL'] = 'sqlite:' + str(validation)
environment['RUST_LOG'] = 'cipherpay=info'
log_path = release / 'database-validation.log'
with log_path.open('w') as log:
    subprocess.run(command, cwd=workdir, env=environment, stdout=log, stderr=subprocess.STDOUT, check=True)

pending = None
for line in log_path.read_text().splitlines():
    if line.startswith('pending_data_migrations='):
        pending = [name for name in line.split('=', 1)[1].split(',') if name]

with sqlite3.connect(validation) as after:
    assert after.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
    assert not after.execute('PRAGMA foreign_key_check').fetchall()
    changes = [table for table, old in baseline.items() if digest(after, table) != old]
    assert not changes, 'Existing data changed: ' + ', '.join(changes)
    invoice_count = after.execute('SELECT count(*) FROM invoices').fetchone()[0]

if args.require_data_migrations_applied and pending:
    raise SystemExit('Startup data migrations would rewrite rows at first start and were not validated: '
                     + ', '.join(pending) + '. Run them under review, or stage with an instance that allows it.')

result = {'existing_tables_preserved': len(baseline), 'invoice_count': invoice_count,
          'integrity': 'ok', 'foreign_keys': 'ok',
          # None: the binary predates the report, so pending migrations are unknown.
          'pending_data_migrations': pending}
(release / 'database-validation.json').write_text(json.dumps(result, indent=2) + '\n')
(release / 'migration-verified').touch()
print(json.dumps(result))
