# Deploying Ecom-Hub (`echub`)

This repository ships with a pure-bash, zero-extra-dependency installer (`deploy.sh`) and operations CLI (`echub`) backed by `systemd` and PostgreSQL physical backups (`pg_dump` / `pg_restore`). No Docker, Python, or Node runtime is required.

---

## Prerequisites

| Requirement | Minimum | Notes |
|---|---|---|
| OS | Linux with `systemd` | Tested on Ubuntu/Debian/RHEL-family |
| Rust toolchain | `1.88` (see `Cargo.toml` `rust-version`) | Install via `rustup`; update with `rustup update stable` |
| PostgreSQL server | `14+` | Reachable via `DATABASE_URL` in `.env` |
| PostgreSQL client tools | `psql`, `pg_dump`, `pg_restore` | Package `postgresql-client` on Debian/Ubuntu |
| Standard Linux tools | `bash`, `git`, `curl`, `sha256sum`, `flock` | `ss` or `lsof` recommended for port conflict detection |

---

## Quick Start (One-Click Install)

1. **Configure `.env`** (if `.env` does not exist yet, running `./deploy.sh` creates it from `.env.example` with mode `0600` and exits cleanly with instructions):

   ```bash
   cp .env.example .env
   chmod 600 .env
   openssl rand -hex 32   # paste into CREDENTIAL_KEY in .env
   ```

   Set `DATABASE_URL`, `CREDENTIAL_KEY`, `APP_HOST`, `APP_PORT`, and `APP_ENV` in `.env`.

2. **Bootstrap & deploy in one command:**

   - **System mode** (recommended for production servers):
     ```bash
     sudo ./deploy.sh
     ```
   - **User mode** (no `sudo` required; installs under `~/.local` and `~/.config`):
     ```bash
     ./deploy.sh --user
     ```
     > Tip for user mode: run `sudo loginctl enable-linger "$USER"` so your user systemd service stays running after logout.

   `./deploy.sh` runs four phases:
   1. Validates `.env` (port range, `CREDENTIAL_KEY` format, production guards) and checks `APP_PORT` for conflicts.
   2. Verifies Rust (`rustc`/`cargo` vs `Cargo.toml`), required CLI tools, and PostgreSQL reachability & version (`>= 14`).
   3. Installs the `echub` CLI, writes `deploy.env` (`0600`), renders `scripts/echub.service.tmpl`, reloads `systemd`, and enables `echub.service`.
   4. Runs `echub deploy` to take a backup, build the release binary, run migrations, swap atomically, start `echub.service`, and verify `GET /ready` returns HTTP `200`.

   Optional flags for `./deploy.sh`:
   - `--user` / `--system`: explicitly select install mode
   - `--no-deploy`: install CLI, config, and unit file without running the initial build/deploy
   - `--skip-db-check`: skip PostgreSQL reachability/version check during bootstrap

---

## Install Layout

| Component | System Mode (`sudo ./deploy.sh`) | User Mode (`./deploy.sh --user`) | Permissions |
|---|---|---|---|
| `echub` CLI | `/usr/local/bin/echub` | `~/.local/bin/echub` | `0755` |
| Persistent config | `/etc/echub/deploy.env` | `~/.config/echub/deploy.env` | `0600` |
| Live & rollback binaries | `/opt/echub/bin/` | `~/.local/share/echub/bin/` | `0755` |
| `systemd` unit | `/etc/systemd/system/echub.service` | `~/.config/systemd/user/echub.service` | `0644` |
| Physical DB backups | `/var/backups/echub` | `~/.local/share/echub/backups` | `0700` dir / `0600` files |

All paths can be overridden with `ECHUB_PREFIX`, `ECHUB_CONFIG`, `ECHUB_BACKUP_DIR`, and `ECHUB_SERVICE_NAME`.

---

## `echub` CLI Reference

### Preflight & Deployment

- **`echub doctor [--skip-db-check]`**
  Read-only health & preflight check of `.env`, `APP_PORT` occupancy, Rust version vs `Cargo.toml`, PostgreSQL connectivity & version (`>= 14`), `pg_dump`/`pg_restore`, installed binary, `.prev` rollback binary, `systemd` status, and live `/ready`.
- **`echub update [--deploy]`**
  Fast-forwards (`git pull --ff-only`) the currently checked-out branch from its remote. Refuses detached `HEAD` and dirty tracked files — never stashes or force-pulls. Pass `--deploy` to immediately build and deploy after pulling.
- **`echub deploy [--clean] [--skip-backup] [--skip-migrate]`**
  Safe, locked (`flock`), atomic deployment pipeline:
  1. Acquires deploy lock (`<install_dir>/deploy.lock`).
  2. Runs full preflight checks (`.env`, port occupancy, Rust version, PostgreSQL `>= 14`).
  3. Takes an atomic, SHA-256 verified pre-deploy DB backup (`echub backup --tag pre-deploy`) unless `--skip-backup` is passed. Aborts deploy if `pg_dump` fails.
  4. Cleans stale staging artifacts (and runs `cargo clean` if `--clean` is passed).
  5. Builds `cargo build --release --locked --package marketplace-middleware` and stages to `marketplace-middleware.new`.
  6. Runs database migrations with the **newly staged binary** (`marketplace-middleware.new migrate`) **before** touching the live binary or running service. If migrations fail, `.new` is deleted and the live service stays untouched.
  7. Copies the current live binary to `marketplace-middleware.prev` (and `current.rev` -> `prev.rev`), cleans stale bin files, and atomically `mv -f`s `.new` -> live binary.
  8. Restarts `echub.service` (`SIGTERM` graceful shutdown).
  9. Polls `GET http://<host>:<APP_PORT>/ready` up to `ECHUB_HEALTH_TIMEOUT` seconds (default `25`).
  10. **Automatic rollback:** if `systemctl restart` fails or `/ready` never returns HTTP `200`, `echub` prints recent `journalctl` logs, restores `marketplace-middleware.prev` -> live binary, restarts `echub.service`, re-verifies `/ready`, and exits non-zero.
- **`echub rollback`**
  Manually swaps `marketplace-middleware.prev` back to live, restarts `echub.service`, and verifies `/ready`.
- **`echub clean`**
  Removes Cargo `target/` and stale `.new`/`.tmp` staging files while preserving the live binary, `.prev` rollback binary, revision metadata, and all completed DB backups.

### Database Migrations & Backups

- **`echub migrate [--check | --force]`**
  Runs schema migrations against PostgreSQL using the installed binary.
- **`echub backup [--tag <label>] [--format custom|sql]`**
  Creates an atomic physical backup in `ECHUB_BACKUP_DIR` (`echub_<YYYYMMDD_HHMMSS>[_<tag>].dump` using `pg_dump --format=custom --compress=6 --no-owner --no-privileges`, or `.sql.gz` with `--format sql`), verifies non-zero size and `pg_restore --list`, writes a `.sha256` checksum file (`0600`), and prunes old backups beyond `ECHUB_BACKUP_KEEP` (default `14`).
- **`echub backups`**
  Lists available physical backups with timestamps, sizes, and checksum presence.
- **`echub restore <backup-file> [--yes]`**
  Verifies the `.sha256` checksum (aborting immediately on mismatch), verifies archive integrity, prompts for confirmation (unless `--yes`), stops `echub.service`, restores with `pg_restore --clean --if-exists --no-owner --no-privileges`, restarts `echub.service`, and verifies `/ready`.

### Service Control

- **`echub status`** — Shows install mode, active revision, rollback target, `systemd` status, and live `GET /ready` probe.
- **`echub logs [-f] [-n <lines>]`** — Streams or displays `journalctl` logs for `echub.service`.
- **`echub start` / `echub stop` / `echub restart`** — Controls `echub.service` (`restart` also verifies `/ready`).

### App CLI Pass-Through

`echub` loads `.env` safely and executes the installed release binary directly (no `cargo run` needed on production hosts):

```bash
echub issue-secret seller@example.com "Seller Name"
echub connect amazon seller@example.com
echub disconnect flipkart seller@example.com
echub shopify-authorize seller@example.com my-store.myshopify.com
echub fetch-orders shopify seller@example.com 2026-01-01 2026-01-31
echub fetch-order amazon seller@example.com 123-4567890-1234567
```

---

## Production Safety Guards

When `APP_ENV=production` (or `prod`), both `./deploy.sh` and `echub` refuse to proceed if:
- `CREDENTIAL_KEY` is missing, not 64 hex characters, or all zeros (`0000...0000`).
- `SHOPIFY_MOCK=true` or `AMAZON_SANDBOX=true` is enabled.
- `APP_PORT` is missing, out of `1..65535`, or bound by a non-`echub` process.

Secrets (`DATABASE_URL`, `CREDENTIAL_KEY`, `SHOPIFY_CLIENT_SECRET`) are parsed literally without shell evaluation and are never printed to stdout, stderr, or logs.

---

## Optional Environment Variables

| Variable | Default | Description |
|---|---|---|
| `ECHUB_HEALTH_TIMEOUT` | `25` | Seconds to wait for `GET /ready` HTTP `200` |
| `ECHUB_BACKUP_KEEP` | `14` | Number of newest DB backups to retain |
| `ECHUB_BACKUP_DIR` | `/var/backups/echub` or `~/.local/share/echub/backups` | Physical backup directory |
| `ECHUB_SERVICE_NAME` | `echub` | `systemd` service unit name |
| `ECHUB_CONFIG` | `/etc/echub/deploy.env` or `~/.config/echub/deploy.env` | Path to persistent `deploy.env` |
| `ECHUB_PREFIX` | *(unset)* | Install all files under a custom prefix |
| `ECHUB_NO_SYSTEMD` | `0` | Set to `1` to bypass `systemctl` (for CI/testing) |

---

## Verification & Testing

Run the pure-bash deployment test suite (requires no Postgres or root privileges):

```bash
./scripts/test_deploy.sh
```
