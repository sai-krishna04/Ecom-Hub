#!/usr/bin/env bash
# =============================================================================
# scripts/test_deploy.sh — Pure-Bash Test Suite for deploy.sh & scripts/echub
# =============================================================================
# Zero external dependencies (no Docker, Python, Node, or running Postgres
# required). Uses isolated temp directories and cleans up automatically on exit.
# =============================================================================

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/echub-test.XXXXXX")"
PASS_COUNT=0
FAIL_COUNT=0
SPAWNED_PID_FILES=()

cleanup() {
  local pf pid
  for pf in "${SPAWNED_PID_FILES[@]:-}"; do
    if [[ -n "$pf" && -r "$pf" ]]; then
      pid="$(cat "$pf" 2>/dev/null || true)"
      if [[ "$pid" =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null; then
        kill -TERM "$pid" 2>/dev/null || true
        sleep 0.1
        kill -KILL "$pid" 2>/dev/null || true
      fi
    fi
  done
  rm -rf "$TEST_ROOT"
}
trap cleanup EXIT

pass() {
  PASS_COUNT=$((PASS_COUNT + 1))
  printf '  [PASS] %s\n' "$*"
}

fail() {
  FAIL_COUNT=$((FAIL_COUNT + 1))
  printf '  [FAIL] %s\n' "$*" >&2
}

assert_eq() {
  local expected="$1" actual="$2" msg="$3"
  if [[ "$expected" == "$actual" ]]; then
    pass "$msg"
  else
    fail "${msg} (expected='${expected}', actual='${actual}')"
  fi
}

assert_contains() {
  local haystack="$1" needle="$2" msg="$3"
  if [[ "$haystack" == *"$needle"* ]]; then
    pass "$msg"
  else
    fail "${msg} (missing '${needle}')"
  fi
}

assert_not_contains() {
  local haystack="$1" needle="$2" msg="$3"
  if [[ "$haystack" != *"$needle"* ]]; then
    pass "$msg"
  else
    fail "${msg} (unexpectedly found '${needle}')"
  fi
}

assert_file_mode() {
  local path="$1" expected="$2" msg="$3"
  local actual
  actual="$(stat -c '%a' "$path" 2>/dev/null || echo missing)"
  assert_eq "$expected" "$actual" "$msg"
}

SECRET_DB_PASS="SUPER_SECRET_PG_PASS_999"
VALID_KEY="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
ZERO_KEY="0000000000000000000000000000000000000000000000000000000000000000"

# Helper: create a minimal fake repo copy containing deploy.sh, scripts/, Cargo.toml, .env.example
make_test_repo() {
  local dir="$1"
  mkdir -p "${dir}/scripts"
  cp "${REPO_ROOT}/deploy.sh" "${dir}/deploy.sh"
  cp "${REPO_ROOT}/scripts/echub" "${dir}/scripts/echub"
  cp "${REPO_ROOT}/scripts/echub.service.tmpl" "${dir}/scripts/echub.service.tmpl"
  cp "${REPO_ROOT}/.env.example" "${dir}/.env.example"
  chmod +x "${dir}/deploy.sh" "${dir}/scripts/echub"
  cat > "${dir}/Cargo.toml" <<'EOF'
[package]
name = "marketplace-middleware"
version = "0.1.0"
edition = "2024"
rust-version = "1.88"
EOF
}

write_valid_env() {
  local env_file="$1"
  local port="${2:-49199}"
  local app_env="${3:-development}"
  cat > "$env_file" <<EOF
APP_NAME="Marketplace Middleware"
APP_ENV=${app_env}
APP_HOST=127.0.0.1
APP_PORT=${port}
DATABASE_URL=postgres://oms_user:${SECRET_DB_PASS}@127.0.0.1:5432/oms_test
CREDENTIAL_KEY=${VALID_KEY}
EOF
  chmod 0600 "$env_file"
}

printf '=== Ecom-Hub Deploy & echub CLI Test Suite ===\n'

# =============================================================================
# 1. Bash Syntax Checks
# =============================================================================
printf '\n[1/8] Bash syntax checks\n'
for f in deploy.sh scripts/echub scripts/test_deploy.sh; do
  if bash -n "${REPO_ROOT}/${f}"; then
    pass "bash -n ${f}"
  else
    fail "bash -n ${f}"
  fi
done

# =============================================================================
# 2. .env Creation & Validation + Secret Non-Leak Checks
# =============================================================================
printf '\n[2/8] .env creation, validation & secret safety\n'
ENV_REPO="${TEST_ROOT}/env-repo"
ENV_PREFIX="${TEST_ROOT}/env-prefix"
make_test_repo "$ENV_REPO"

# 2a. Missing .env -> creates from .env.example (mode 0600) and exits non-zero
out="$(ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "Missing .env exits non-zero"
if [[ -f "${ENV_REPO}/.env" ]]; then
  assert_file_mode "${ENV_REPO}/.env" "600" "Auto-created .env has mode 0600"
else
  fail "Auto-created .env missing"
fi

# 2b. Missing APP_PORT
cat > "${ENV_REPO}/.env" <<EOF
APP_ENV=development
APP_HOST=127.0.0.1
DATABASE_URL=postgres://u:${SECRET_DB_PASS}@127.0.0.1:5432/db
CREDENTIAL_KEY=${VALID_KEY}
EOF
out="$(ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "Missing APP_PORT rejected"
assert_contains "$out" "APP_PORT is not set" "Missing APP_PORT error message clear"
assert_not_contains "$out" "$SECRET_DB_PASS" "DATABASE_URL password never printed"
assert_not_contains "$out" "$VALID_KEY" "CREDENTIAL_KEY never printed"

# 2c. Invalid APP_PORT (out of range & non-numeric)
for bad_port in "abc" "0" "70000"; do
  write_valid_env "${ENV_REPO}/.env" "$bad_port" "development"
  out="$(ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
  assert_eq "1" "$rc" "Invalid APP_PORT=${bad_port} rejected"
done

# 2d. Production + SHOPIFY_MOCK=true rejected
write_valid_env "${ENV_REPO}/.env" "49199" "production"
printf 'SHOPIFY_MOCK=true\n' >> "${ENV_REPO}/.env"
out="$(ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "APP_ENV=production + SHOPIFY_MOCK=true rejected"
assert_contains "$out" "SHOPIFY_MOCK=true is forbidden" "SHOPIFY_MOCK production guard message"

# 2e. Production + AMAZON_SANDBOX=true rejected
write_valid_env "${ENV_REPO}/.env" "49199" "production"
printf 'AMAZON_SANDBOX=true\n' >> "${ENV_REPO}/.env"
out="$(ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "APP_ENV=production + AMAZON_SANDBOX=true rejected"
assert_contains "$out" "AMAZON_SANDBOX=true is forbidden" "AMAZON_SANDBOX production guard message"

# 2f. Production + all-zero CREDENTIAL_KEY rejected
cat > "${ENV_REPO}/.env" <<EOF
APP_ENV=production
APP_HOST=127.0.0.1
APP_PORT=49199
DATABASE_URL=postgres://u:${SECRET_DB_PASS}@127.0.0.1:5432/db
CREDENTIAL_KEY=${ZERO_KEY}
EOF
out="$(ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "APP_ENV=production + all-zero CREDENTIAL_KEY rejected"
assert_contains "$out" "must not be all zeros" "All-zero CREDENTIAL_KEY guard message"
assert_not_contains "$out" "$ZERO_KEY" "All-zero key value not echoed"

# 2g. Shell injection attempt in .env is NOT executed
INJECT_MARKER="${TEST_ROOT}/pwned"
cat > "${ENV_REPO}/.env" <<EOF
APP_NAME="\$(touch ${INJECT_MARKER})"
APP_ENV=development
APP_HOST=127.0.0.1
APP_PORT=49199
DATABASE_URL=postgres://u:${SECRET_DB_PASS}@127.0.0.1:5432/db
CREDENTIAL_KEY=${VALID_KEY}
EOF
ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check >/dev/null 2>&1 || true
if [[ ! -e "$INJECT_MARKER" ]]; then
  pass "Safe .env parser did not execute command substitution"
else
  fail "Safe .env parser executed shell command!"
fi

# =============================================================================
# 3. Rust Semver Comparison Tests
# =============================================================================
printf '\n[3/8] Rust semver compatibility checks\n'
MOCK_RUST_DIR="${TEST_ROOT}/mock-rust"
mkdir -p "$MOCK_RUST_DIR"
write_valid_env "${ENV_REPO}/.env" "49199" "development"

make_mock_rust() {
  local ver="$1"
  cat > "${MOCK_RUST_DIR}/rustc" <<EOF
#!/usr/bin/env bash
echo "rustc ${ver} (deadbeef 2026-01-01)"
EOF
  cat > "${MOCK_RUST_DIR}/cargo" <<EOF
#!/usr/bin/env bash
echo "cargo ${ver} (deadbeef 2026-01-01)"
EOF
  chmod +x "${MOCK_RUST_DIR}/rustc" "${MOCK_RUST_DIR}/cargo"
}

# 3a. Too old (1.87.9 < 1.88.0) -> rejected with rustup update hint
make_mock_rust "1.87.9"
out="$(PATH="${MOCK_RUST_DIR}:${PATH}" ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "rustc 1.87.9 rejected when Cargo.toml requires 1.88"
assert_contains "$out" "rustup update" "Old Rust error includes rustup update instructions"

# 3b. Exact minimum (1.88.0 == 1.88.0) -> accepted
make_mock_rust "1.88.0"
out="$(PATH="${MOCK_RUST_DIR}:${PATH}" ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "rustc 1.88.0 accepted for minimum 1.88"

# 3c. Higher 3-digit minor (1.100.0 > 1.88.0) -> accepted (proper semver, not string compare)
make_mock_rust "1.100.0"
out="$(PATH="${MOCK_RUST_DIR}:${PATH}" ECHUB_PREFIX="$ENV_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --user --no-deploy --skip-db-check 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "rustc 1.100.0 accepted for minimum 1.88"

# =============================================================================
# 4. Install Prefix, Permissions & System/User Unit Rendering
# =============================================================================
printf '\n[4/8] Install layout, permissions & systemd unit rendering\n'
assert_file_mode "${ENV_PREFIX}/bin/echub" "755" "Installed echub CLI has mode 0755"
assert_file_mode "${ENV_PREFIX}/etc/echub/deploy.env" "600" "deploy.env has mode 0600"
assert_file_mode "${ENV_PREFIX}/backups" "700" "Backup directory has mode 0700"

user_unit="$(cat "${ENV_PREFIX}/systemd/echub.service")"
assert_not_contains "$user_unit" "{{" "User systemd unit has no unrendered template tokens"
assert_contains "$user_unit" "WantedBy=default.target" "User systemd unit targets default.target"
assert_not_contains "$user_unit" "PrivateTmp=true" "User systemd unit omits PrivateTmp"
assert_contains "$user_unit" "KillSignal=SIGTERM" "Systemd unit uses SIGTERM for graceful shutdown"

SYS_PREFIX="${TEST_ROOT}/sys-prefix"
ECHUB_PREFIX="$SYS_PREFIX" ECHUB_NO_SYSTEMD=1 "${ENV_REPO}/deploy.sh" --system --no-deploy --skip-db-check >/dev/null 2>&1
sys_unit="$(cat "${SYS_PREFIX}/systemd/echub.service")"
assert_not_contains "$sys_unit" "{{" "System systemd unit has no unrendered template tokens"
assert_contains "$sys_unit" "WantedBy=multi-user.target" "System systemd unit targets multi-user.target"
assert_contains "$sys_unit" "PrivateTmp=true" "System systemd unit includes PrivateTmp=true"
assert_contains "$sys_unit" "NoNewPrivileges=true" "System systemd unit includes NoNewPrivileges=true"

# =============================================================================
# 5. echub update (local bare git remote: ff-only + dirty refusal + detached HEAD)
# =============================================================================
printf '\n[5/8] echub update (git ff-only, dirty-tree refusal, detached HEAD)\n'
BARE_REMOTE="${TEST_ROOT}/origin.git"
SEED_REPO="${TEST_ROOT}/seed"
WORK_REPO="${TEST_ROOT}/work"
UPD_PREFIX="${TEST_ROOT}/upd-prefix"

git init --bare -q "$BARE_REMOTE"
git clone -q "$BARE_REMOTE" "$SEED_REPO"
git -C "$SEED_REPO" config user.email "test@example.com"
git -C "$SEED_REPO" config user.name "Test"
git -C "$SEED_REPO" checkout -q -b main
make_test_repo "$SEED_REPO"
printf 'v1\n' > "${SEED_REPO}/README.txt"
git -C "$SEED_REPO" add -A
git -C "$SEED_REPO" commit -q -m "initial commit"
git -C "$SEED_REPO" push -q -u origin main

git clone -q -b main "$BARE_REMOTE" "$WORK_REPO"
write_valid_env "${WORK_REPO}/.env" "49199" "development"
ECHUB_PREFIX="$UPD_PREFIX" ECHUB_NO_SYSTEMD=1 "${WORK_REPO}/deploy.sh" --user --no-deploy --skip-db-check >/dev/null 2>&1
ECHUB_UPD="${UPD_PREFIX}/bin/echub"

# Push a new commit to bare remote
printf 'v2\n' > "${SEED_REPO}/README.txt"
git -C "$SEED_REPO" commit -q -am "second commit"
git -C "$SEED_REPO" push -q origin main

# 5a. Dirty tracked file -> refused
printf 'local edit\n' > "${WORK_REPO}/README.txt"
out="$(ECHUB_CONFIG="${UPD_PREFIX}/etc/echub/deploy.env" "$ECHUB_UPD" update 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "echub update refuses dirty tracked files"
assert_contains "$out" "uncommitted changes" "Dirty-tree error explains why update refused"
assert_eq "local edit" "$(cat "${WORK_REPO}/README.txt")" "Dirty file was not stashed or overwritten"

# 5b. Clean working tree -> fast-forward pulls new commit
git -C "$WORK_REPO" checkout -- README.txt
out="$(ECHUB_CONFIG="${UPD_PREFIX}/etc/echub/deploy.env" "$ECHUB_UPD" update 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "echub update succeeds on clean branch"
assert_contains "$out" "second commit" "echub update displays pulled commit range"
assert_eq "v2" "$(cat "${WORK_REPO}/README.txt")" "Working tree updated to v2"

# 5c. Detached HEAD -> refused
git -C "$WORK_REPO" checkout -q --detach HEAD
out="$(ECHUB_CONFIG="${UPD_PREFIX}/etc/echub/deploy.env" "$ECHUB_UPD" update 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "echub update refuses detached HEAD"
assert_contains "$out" "detached HEAD" "Detached HEAD error message clear"
git -C "$WORK_REPO" checkout -q main

# =============================================================================
# 6. Deploy, Migration Failure Safety, AUTOMATIC ROLLBACK & Manual Rollback
# =============================================================================
printf '\n[6/8] echub deploy, migration failure guard, automatic rollback & manual rollback\n'
DEPLOY_PREFIX="${TEST_ROOT}/deploy-prefix"
MOCK_BIN_DIR="${TEST_ROOT}/mock-tools"
STUB_DIR="${TEST_ROOT}/stubs"
mkdir -p "$MOCK_BIN_DIR" "$STUB_DIR"

ECHUB_PREFIX="$DEPLOY_PREFIX" ECHUB_NO_SYSTEMD=1 "${WORK_REPO}/deploy.sh" --user --no-deploy --skip-db-check >/dev/null 2>&1
DEPLOY_CFG="${DEPLOY_PREFIX}/etc/echub/deploy.env"
DEPLOY_ECHUB="${DEPLOY_PREFIX}/bin/echub"
STATE_FILE="${DEPLOY_PREFIX}/share/echub/running_version"
SPAWNED_PID_FILES+=("${DEPLOY_PREFIX}/share/echub/echub.pid")

# Helper: build a stub marketplace-middleware binary
# Args: <path> <version_label> <migrate_rc>
make_stub_binary() {
  local path="$1" label="$2" migrate_rc="$3"
  cat > "$path" <<EOF
#!/usr/bin/env bash
set -euo pipefail
case "\${1:-}" in
  migrate)
    echo "stub-${label}: running migrate"
    exit ${migrate_rc}
    ;;
  issue-secret)
    echo "stub-${label}: issue-secret for \${2:-none} (env=\${APP_ENV:-unset})"
    exit 0
    ;;
esac
echo "${label}" > "${STATE_FILE}"
trap 'exit 0' TERM INT
while true; do sleep 0.2; done
EOF
  chmod +x "$path"
}

make_stub_binary "${STUB_DIR}/bin_v1_ok"         "v1-healthy"     0
make_stub_binary "${STUB_DIR}/bin_v2_bad_mig"    "v2-bad-migrate" 1
make_stub_binary "${STUB_DIR}/bin_v2_bad_ready"  "v2-unhealthy"   0
make_stub_binary "${STUB_DIR}/bin_v3_ok"         "v3-healthy"     0

# Mock curl: returns HTTP 200 when running_version ends with "-healthy", else HTTP 503.
cat > "${MOCK_BIN_DIR}/curl" <<EOF
#!/usr/bin/env bash
out_file=""
while [[ \$# -gt 0 ]]; do
  case "\$1" in
    -o) out_file="\$2"; shift 2 ;;
    *) shift ;;
  esac
done
ver="\$(cat "${STATE_FILE}" 2>/dev/null || echo none)"
if [[ "\$ver" == *-healthy ]]; then
  [[ -n "\$out_file" && "\$out_file" != "/dev/null" ]] && printf '{"status":"ready","ver":"%s"}\n' "\$ver" > "\$out_file"
  printf '200'
else
  [[ -n "\$out_file" && "\$out_file" != "/dev/null" ]] && printf '{"status":"not_ready","ver":"%s"}\n' "\$ver" > "\$out_file"
  printf '503'
fi
EOF
chmod +x "${MOCK_BIN_DIR}/curl"

# 6a. Deploy v1 (healthy) -> succeeds
out="$(PATH="${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 ECHUB_SKIP_DB_CHECK=1 ECHUB_HEALTH_TIMEOUT=3 ECHUB_TEST_BIN_SRC="${STUB_DIR}/bin_v1_ok" \
  "$DEPLOY_ECHUB" deploy --skip-backup 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "Initial deploy of v1-healthy succeeds"
assert_eq "v1-healthy" "$(cat "$STATE_FILE")" "Service is running v1-healthy"

# 6b. Deploy v2 with failing migrate -> aborts BEFORE swapping live binary
out="$(PATH="${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 ECHUB_SKIP_DB_CHECK=1 ECHUB_HEALTH_TIMEOUT=3 ECHUB_TEST_BIN_SRC="${STUB_DIR}/bin_v2_bad_mig" \
  "$DEPLOY_ECHUB" deploy --skip-backup 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "Deploy aborts when staged binary migrate fails"
assert_eq "v1-healthy" "$(cat "$STATE_FILE")" "Running v1-healthy service left untouched on migrate failure"
if [[ ! -e "${DEPLOY_PREFIX}/share/echub/bin/marketplace-middleware.new" ]]; then
  pass "Failed staged .new binary cleaned up after migrate failure"
else
  fail "Stale .new binary remained after migrate failure"
fi

# 6c. Deploy v2 (fails /ready -> 503) -> AUTOMATIC ROLLBACK to v1-healthy!
out="$(PATH="${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 ECHUB_SKIP_DB_CHECK=1 ECHUB_HEALTH_TIMEOUT=2 ECHUB_TEST_BIN_SRC="${STUB_DIR}/bin_v2_bad_ready" \
  "$DEPLOY_ECHUB" deploy --skip-backup 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "Deploy of unhealthy v2 exits non-zero"
assert_contains "$out" "AUTOMATIC ROLLBACK SUCCEEDED" "Automatic rollback reported success"
assert_eq "v1-healthy" "$(cat "$STATE_FILE")" "Automatic rollback restored and restarted v1-healthy"

# 6d. Deploy v3 (healthy) -> succeeds; .prev now holds v1-healthy
out="$(PATH="${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 ECHUB_SKIP_DB_CHECK=1 ECHUB_HEALTH_TIMEOUT=3 ECHUB_TEST_BIN_SRC="${STUB_DIR}/bin_v3_ok" \
  "$DEPLOY_ECHUB" deploy --skip-backup 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "Deploy of v3-healthy succeeds"
assert_eq "v3-healthy" "$(cat "$STATE_FILE")" "Service upgraded to v3-healthy"

# 6e. Manual echub rollback -> restores v1-healthy
out="$(PATH="${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 ECHUB_HEALTH_TIMEOUT=3 \
  "$DEPLOY_ECHUB" rollback 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "Manual echub rollback succeeds"
assert_eq "v1-healthy" "$(cat "$STATE_FILE")" "Manual rollback restored v1-healthy"

# 6f. App CLI pass-through
out="$(ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 "$DEPLOY_ECHUB" issue-secret alice@example.com 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "App CLI pass-through (issue-secret) succeeds"
assert_contains "$out" "stub-v1-healthy: issue-secret for alice@example.com (env=development)" "Pass-through ran live binary with .env loaded"

# Stop test stub service cleanly
ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 "$DEPLOY_ECHUB" stop >/dev/null 2>&1

# =============================================================================
# 7. echub backup, checksums, retention pruning, failure atomicity & restore
# =============================================================================
printf '\n[7/8] echub backup, atomic write, checksum, pruning & restore\n'
MOCK_PG_DIR="${TEST_ROOT}/mock-pg"
mkdir -p "$MOCK_PG_DIR"

# Mock pg_dump & pg_restore (writes deterministic custom dump payload)
cat > "${MOCK_PG_DIR}/pg_dump" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
out_file=""
for arg in "$@"; do
  case "$arg" in
    --file=*) out_file="${arg#--file=}" ;;
  esac
done
if [[ "${MOCK_PG_DUMP_FAIL:-0}" == "1" ]]; then
  echo "pg_dump: simulated error connecting to postgres://user:secret@host/db" >&2
  [[ -n "$out_file" ]] && printf 'partial' > "$out_file"
  exit 1
fi
payload="PGDMP-MOCK-$(date -u +%s)-${RANDOM}"
if [[ -n "$out_file" ]]; then
  printf '%s\n' "$payload" > "$out_file"
else
  printf '%s\n' "$payload"
fi
EOF
cat > "${MOCK_PG_DIR}/pg_restore" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "--list" ]]; then
  grep -q '^PGDMP-MOCK-' "$2"
  exit $?
fi
# Simulate restore
exit 0
EOF
chmod +x "${MOCK_PG_DIR}/pg_dump" "${MOCK_PG_DIR}/pg_restore"

# 7a. Successful backup with --tag pre-deploy
out="$(PATH="${MOCK_PG_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_BACKUP_KEEP=2 "$DEPLOY_ECHUB" backup --tag pre-deploy 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "echub backup --tag pre-deploy succeeds"
assert_not_contains "$out" "$SECRET_DB_PASS" "Backup output does not leak DATABASE_URL password"

first_dump="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name 'echub_*_pre-deploy.dump' | head -n1)"
if [[ -n "$first_dump" && -f "${first_dump}.sha256" ]]; then
  assert_file_mode "$first_dump" "600" "Backup .dump file has mode 0600"
  assert_file_mode "${first_dump}.sha256" "600" "Backup .sha256 file has mode 0600"
  if (cd "${DEPLOY_PREFIX}/backups" && sha256sum -c "$(basename "${first_dump}.sha256")" >/dev/null 2>&1); then
    pass "Backup SHA-256 checksum verifies cleanly"
  else
    fail "Backup SHA-256 checksum failed"
  fi
else
  fail "Backup .dump or .sha256 missing"
fi

# 7b. Failed pg_dump leaves no corrupt dump or .tmp file and sanitizes stderr
before_cnt="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name 'echub_*.dump' | wc -l)"
out="$(PATH="${MOCK_PG_DIR}:${PATH}" MOCK_PG_DUMP_FAIL=1 ECHUB_CONFIG="$DEPLOY_CFG" "$DEPLOY_ECHUB" backup --tag broken 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "Failed pg_dump exits non-zero"
assert_not_contains "$out" "user:secret" "Failed pg_dump sanitizes postgres URI from stderr"
after_cnt="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name 'echub_*.dump' | wc -l)"
tmp_cnt="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name '*.tmp*' | wc -l)"
assert_eq "$before_cnt" "$after_cnt" "Failed pg_dump leaves no corrupt .dump file"
assert_eq "0" "$tmp_cnt" "Failed pg_dump cleans up temp file"

# 7c. Retention pruning (ECHUB_BACKUP_KEEP=2 with 4 total backups)
PATH="${MOCK_PG_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_BACKUP_KEEP=2 "$DEPLOY_ECHUB" backup --tag b2 >/dev/null 2>&1
PATH="${MOCK_PG_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_BACKUP_KEEP=2 "$DEPLOY_ECHUB" backup --tag b3 >/dev/null 2>&1
PATH="${MOCK_PG_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_BACKUP_KEEP=2 "$DEPLOY_ECHUB" backup --tag b4 >/dev/null 2>&1
dump_cnt="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name 'echub_*.dump' | wc -l)"
sha_cnt="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name 'echub_*.dump.sha256' | wc -l)"
assert_eq "2" "$dump_cnt" "Retention pruning kept exactly 2 newest backups"
assert_eq "2" "$sha_cnt" "Retention pruning removed old .sha256 sidecars too"

# 7d. echub backups lists remaining backups
out="$(ECHUB_CONFIG="$DEPLOY_CFG" "$DEPLOY_ECHUB" backups 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "echub backups exits 0"
assert_contains "$out" "b4.dump" "echub backups lists latest backup"

# 7e. echub restore verifies checksum & rejects tampered backup
latest_dump="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name '*_b4.dump' | head -n1)"
out="$(PATH="${MOCK_PG_DIR}:${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 ECHUB_HEALTH_TIMEOUT=3 \
  "$DEPLOY_ECHUB" restore "$latest_dump" --yes 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "echub restore --yes succeeds with valid checksum"
ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 "$DEPLOY_ECHUB" stop >/dev/null 2>&1

printf 'tampered' >> "$latest_dump"
out="$(PATH="${MOCK_PG_DIR}:${MOCK_BIN_DIR}:${PATH}" ECHUB_CONFIG="$DEPLOY_CFG" ECHUB_NO_SYSTEMD=1 \
  "$DEPLOY_ECHUB" restore "$latest_dump" --yes 2>&1)" && rc=0 || rc=$?
assert_eq "1" "$rc" "echub restore rejects backup with mismatched SHA-256 checksum"
assert_contains "$out" "checksum verification FAILED" "Tampered backup checksum failure reported"

# =============================================================================
# 8. echub clean (preserves live binary, .prev binary, and completed backups)
# =============================================================================
printf '\n[8/8] echub clean\n'
mkdir -p "${WORK_REPO}/target/release"
printf 'artifact' > "${WORK_REPO}/target/release/dummy"
printf 'stale' > "${DEPLOY_PREFIX}/share/echub/bin/marketplace-middleware.new"
printf 'tmp'   > "${DEPLOY_PREFIX}/backups/echub_interrupted.dump.tmp.999"

out="$(ECHUB_CONFIG="$DEPLOY_CFG" "$DEPLOY_ECHUB" clean 2>&1)" && rc=0 || rc=$?
assert_eq "0" "$rc" "echub clean succeeds"
[[ ! -d "${WORK_REPO}/target" ]] \
  && pass "echub clean removed Cargo target/" \
  || fail "echub clean did not remove target/"
[[ ! -e "${DEPLOY_PREFIX}/share/echub/bin/marketplace-middleware.new" ]] \
  && pass "echub clean removed stale .new binary" \
  || fail "echub clean left stale .new binary"
[[ ! -e "${DEPLOY_PREFIX}/backups/echub_interrupted.dump.tmp.999" ]] \
  && pass "echub clean removed interrupted backup temp file" \
  || fail "echub clean left backup temp file"
[[ -x "${DEPLOY_PREFIX}/share/echub/bin/marketplace-middleware" ]] \
  && pass "echub clean preserved live binary" \
  || fail "echub clean deleted live binary!"
[[ -x "${DEPLOY_PREFIX}/share/echub/bin/marketplace-middleware.prev" ]] \
  && pass "echub clean preserved .prev rollback binary" \
  || fail "echub clean deleted .prev rollback binary!"
remaining_dumps="$(find "${DEPLOY_PREFIX}/backups" -maxdepth 1 -name 'echub_*.dump' | wc -l)"
assert_eq "2" "$remaining_dumps" "echub clean preserved completed DB backups"

# =============================================================================
# Summary
# =============================================================================
printf '\n=== Summary: %d passed, %d failed ===\n' "$PASS_COUNT" "$FAIL_COUNT"
(( FAIL_COUNT == 0 ))
