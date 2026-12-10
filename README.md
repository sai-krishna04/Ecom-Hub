# Ecom-Hub (Marketplace Middleware)

A Rust server between the Frappe OMS app (Frappe-Ecom) and the marketplaces:
**Amazon**, **Flipkart** and **Shopify**. Frappe asks Ecom-Hub for orders;
Ecom-Hub holds each seller's marketplace credentials (encrypted), calls the
marketplace and answers in one common format.

```
Frappe-Ecom  ──HTTP (user ID + secret)──▶  Ecom-Hub  ──▶  Amazon / Flipkart / Shopify
                                               │
                                           PostgreSQL
```

- Several **organizations**, each with its own users and seller accounts.
- Several **seller accounts per marketplace** in one organization.
- Marketplace credentials are sealed with AES-GCM using `CREDENTIAL_KEY`.

---

## 1. Requirements

| Tool | Version | Notes |
|---|---|---|
| Linux | any recent | Ubuntu/Debian tested |
| Rust | 1.88 or newer | `curl https://sh.rustup.rs -sSf \| sh` |
| PostgreSQL | 14 or newer | or Docker: `./ecom-hub setup` starts one from `docker-compose.yml` |
| Docker + Compose | optional | only for the local Postgres |
| `openssl`, `git`, `curl` | any | |

## 2. First-time setup

```bash
git clone <this repository> ecom-hub
cd ecom-hub
./ecom-hub setup
```

`setup` does everything needed for a first run:

1. checks the Rust toolchain;
2. creates `.env` from `.env.example` (if missing), with a random
   `CREDENTIAL_KEY` and a random Postgres password;
3. starts Postgres with Docker if `DATABASE_URL` is not reachable;
4. applies the database migrations (`migrations/`).

> **Back up `CREDENTIAL_KEY`.** Without it the stored marketplace credentials
> cannot be read. Never commit `.env`.

### Using your own PostgreSQL instead of Docker

Create a database and user, then put the connection in `.env` before running
`./ecom-hub setup`:

```bash
DATABASE_URL=postgres://<user>:<password>@127.0.0.1:5432/<database>
```

### Settings in `.env`

The important ones (see `.env.example` for all, with explanations):

| Variable | Required | Meaning |
|---|---|---|
| `DATABASE_URL` | yes | PostgreSQL connection |
| `CREDENTIAL_KEY` | yes | 64 hex characters (`openssl rand -hex 32`) |
| `APP_HOST` / `APP_PORT` | no | default `127.0.0.1:3000` |
| `APP_ENV` | no | `development` (default) or `production` |
| `SHOPIFY_CLIENT_ID` / `SHOPIFY_CLIENT_SECRET` | for Shopify | from the Shopify Dev Dashboard |
| `SHOPIFY_APP_URL` / `SHOPIFY_REDIRECT_URL` | for Shopify | this server's public address; must match the Shopify app settings |
| `AMAZON_SANDBOX` / `SHOPIFY_MOCK` | no | practice / stand-in marketplaces for development; refused in production |
| `MARKETPLACE_LOG_DAYS` | no | days to keep the raw marketplace request log (default 30, 0 = off) |

## 3. Run it

```bash
./ecom-hub dev
```

Runs the server and rebuilds and restarts it whenever the code changes.
Check it:

```bash
curl http://127.0.0.1:3000/health   # the server is up
curl http://127.0.0.1:3000/ready    # the server and the database are up
```

## 4. Create a user for Frappe

Each Frappe site talks to Ecom-Hub as one user, with an API secret:

```bash
cargo run -- issue-secret <email> [name] [--org <organization>]
```

It prints the **user ID** and the **secret** (shown once only; only its hash
is stored). Users given the same `--org` share the organization and its seller
accounts.

In Frappe, open **Marketplace Middleware Settings** and fill in:

| Field | Value |
|---|---|
| Middleware URL | e.g. `http://127.0.0.1:3000` |
| User ID | the printed user ID |
| API Secret | the printed secret |

## 5. Connect seller accounts

**Amazon and Flipkart:** the command asks for the credentials and stores them
encrypted:

```bash
cargo run -- connect amazon <email>
cargo run -- connect flipkart <email>
```

**Shopify:** the seller approves the Shopify app in their browser (OAuth). The
server must be running and reachable at `SHOPIFY_APP_URL`. Either use
**Connect Shopify** in Frappe's Middleware Settings, or print the link:

```bash
cargo run -- shopify-authorize <email> <store>.myshopify.com
```

Other commands:

```bash
cargo run -- sellers <email>                                   # list connected sellers
cargo run -- disconnect <marketplace> <email> [seller]         # remove one
cargo run -- fetch-orders <marketplace> <email> <from> <to> [seller]   # test a connection
cargo run -- fetch-order <marketplace> <email> <order-id> [seller]
cargo run -- fetch-stock <marketplace> <email> [sku,sku|all] [seller]   # stock on the marketplace
cargo run -- check                                             # check config, database, migrations
cargo run -- help
```

Dates are `YYYY-MM-DD`. Connecting the same seller again replaces its
credentials; another seller is added beside the first.

## 6. API (used by Frappe)

Every `/api` request needs two headers:

```
X-User-Id: <user ID>
Authorization: Bearer <secret>
```

| Method | Path | What |
|---|---|---|
| GET | `/api/orders?marketplace=&from_date=&to_date=[&seller_id=]` | orders in a date range |
| GET | `/api/orders/{order_id}?marketplace=[&seller_id=]` | one order |
| GET | `/api/sellers` | the organization's seller accounts |
| GET | `/api/stock?marketplace=[&skus=A,B][&page=][&seller_id=]` | stock each listing shows on the marketplace (read only) |
| POST | `/api/shopify/connect` | start connecting a Shopify store |
| GET | `/api/shopify/status` | Shopify connection state |
| GET | `/api/info` | app name and environment |
| GET | `/health`, `/ready` | liveness and readiness (no login) |

### Shipment status

Every order has `shipment_status`, and every shipment a `state`, in the same
words for all three marketplaces (the marketplace's own word stays in the
shipment's `status`):

| State | Meaning |
|---|---|
| `not_shipped` | confirmed, not packed yet |
| `ready_to_ship` | packed or labelled, waiting for the courier |
| `in_transit` | with the courier |
| `out_for_delivery` | out for delivery |
| `delivered` | delivered |
| `delivery_failed` | a delivery attempt failed, or the buyer refused it |
| `return_requested` | the buyer asked to return it |
| `returning` | on its way back (buyer return or RTO) |
| `returned` | back with the seller |
| `cancelled` | cancelled |
| `lost` | lost or damaged in transit |
| `unknown` | a word not known yet (see `status`) |

The order's `shipment_status` is the state needing attention first (lost,
failed delivery, a return), else the shipment furthest behind.

### Stock

`/api/stock` reads what each listing shows: SKU, title, status, marketplace
IDs (ASIN; FSN and listing ID; Shopify product, variant and inventory item)
and `quantity` (Amazon: the seller's own stock, not FBA; Flipkart: enabled
locations; Shopify: "available" at the locations), plus `colour` (Amazon's
`color`, Shopify's Color option) and `image` (the main picture) where the
marketplace gives them. Without `skus` it lists
every listing a page at a time: while `complete` is false, ask again with
`page` = `next_page`. Flipkart can only be asked by SKU (at most 100).

`seller_id` is needed only when the organization has several sellers on that
marketplace. An answer with `"complete": false` means the marketplace had more
than could be fetched in time; ask again for a smaller range.

## 7. Everyday commands

```bash
./ecom-hub help
```

| Command | What it does |
|---|---|
| `./ecom-hub setup` | first run: toolchain, `.env`, Postgres, migrations |
| `./ecom-hub dev` | run with automatic rebuild and restart |
| `./ecom-hub build [--release]` | build |
| `./ecom-hub migrate [--check]` | apply new migrations (`--check` only lists them) |
| `./ecom-hub update` | `git pull`, then build and migrate only what changed |
| `./ecom-hub rebuild` | clean build, clippy, tests, migrate |
| `./ecom-hub clean` | delete build output |
| `./ecom-hub deploy` | production build, migrate, swap in, restart, check `/ready`, roll back on failure |
| `./ecom-hub systemd` | print the systemd unit file |

## 8. Tests

```bash
cargo test
```

Tests that need a database use `TEST_DATABASE_URL` (a throw-away database;
they are skipped without it):

```bash
TEST_DATABASE_URL=postgres://<user>:<password>@127.0.0.1:5432/<test-db> cargo test
cargo clippy --workspace --all-targets -- -D warnings
```

The deploy scripts have their own tests: `bash scripts/test_deploy.sh`.

## 9. Production

Two ways, both build a release binary, migrate, restart under systemd and
check `/ready`, rolling back if it fails:

- `./ecom-hub deploy`, with the unit from `./ecom-hub systemd`
  (template in `deploy/ecom-hub.service`);
- `./deploy.sh` and the `echub` CLI, with backups and restore: see
  [DEPLOY.md](DEPLOY.md).

In production set `APP_ENV=production` and turn off `AMAZON_SANDBOX` and
`SHOPIFY_MOCK` (the server refuses to start otherwise).

### Rotating `CREDENTIAL_KEY`

Put the new key in `CREDENTIAL_KEY` and the old one in
`CREDENTIAL_KEYS_PREVIOUS`, then run `./ecom-hub migrate`: every stored secret
is resealed with the new key. Remove the old key afterwards.

## 10. Project layout

| Path | What |
|---|---|
| `src/main.rs` | server start-up, router, `/health`, `/ready` |
| `src/api/` | `/api` handlers |
| `src/auth/` | user ID + secret check |
| `src/marketplace/` | Amazon, Flipkart, Shopify clients, common order format |
| `src/cli/` | the commands in section 5 |
| `src/crypto/` | credential encryption |
| `src/database/`, `src/entities/` | migrations and database models |
| `src/limits/` | deadlines, concurrency and rate limits |
| `migrations/` | SQL migrations |
| `xtask/` | the `./ecom-hub` commands |
| `deploy.sh`, `scripts/echub` | alternative deploy tooling ([DEPLOY.md](DEPLOY.md)) |
