#!/usr/bin/env bash
# =============================================================================
# deploy.sh — One-Click Installer & Bootstrap Script for Ecom-Hub (`echub`)
# =============================================================================
# Phases:
#   1. Environment & Port Check (.env creation/validation + port occupancy)
#   2. Version & Tool Compatibility Checks (Rust >= Cargo.toml, git, curl,
#      systemctl, psql/pg_dump, PostgreSQL >= 14)
#   3. Install `echub` CLI, persistent deploy.env (0600), and systemd unit
#   4. Run initial `echub deploy` (unless --no-deploy is passed)
#
# Supports both system mode (root/sudo -> /usr/local/bin, /opt/echub, /etc/echub)
# and user mode (normal user -> ~/.local/bin, ~/.local/share/echub, ~/.config/echub).
#
# Usage:
#   ./deploy.sh [--user|--system] [--no-deploy] [--skip-db-check]
# =============================================================================

set -euo pipefail

# Resolve repository root from this script's location.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_DIR="$SCRIPT_DIR"

# -----------------------------------------------------------------------------
# Logging & Secret-Safe Helpers
# -----------------------------------------------------------------------------
log_phase() { printf '\n==> %s\n' "$*"; }
log_info()  { printf '[deploy] %s\n' "$*"; }
log_ok()    { printf '[deploy] [OK] %s\n' "$*"; }
log_warn()  { printf '[deploy] [WARN] %s\n' "$*" >&2; }
log_err()   { printf '[deploy] [ERROR] %s\n' "$*" >&2; }
die()       { log_err "$*"; exit 1; }

sanitize_output() {
  sed -E 's#postgres(ql)?://[^[:space:]"'\'']+#postgres://***#g'
}

usage() {
  cat <<'EOF'
Usage: ./deploy.sh [OPTIONS]

Options:
  --user            Install in user mode (~/.local/bin, ~/.config/echub, systemd --user)
  --system          Install in system mode (/usr/local/bin, /etc/echub, system systemd; requires root)
  --no-deploy       Install echub CLI, config, and systemd unit without running initial deploy
  --skip-db-check   Skip PostgreSQL reachability & version check during bootstrap
  -h, --help        Show this help message

Environment Overrides:
  ECHUB_PREFIX        Custom installation prefix (overrides bin/install/config/backup/unit paths)
  ECHUB_CONFIG        Custom path for deploy.env
  ECHUB_SERVICE_NAME  systemd service name (default: echub)
  ECHUB_BACKUP_DIR    Backup directory override
  ECHUB_NO_SYSTEMD=1  Render unit file without invoking systemctl (useful for CI/tests)
EOF
}

# -----------------------------------------------------------------------------
# Argument Parsing & Mode Resolution
# -----------------------------------------------------------------------------
CLI_MODE=""
NO_DEPLOY=0
SKIP_DB_CHECK="${ECHUB_SKIP_DB_CHECK:-0}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --user)          CLI_MODE="user"; shift ;;
    --system)        CLI_MODE="system"; shift ;;
    --no-deploy)     NO_DEPLOY=1; shift ;;
    --skip-db-check) SKIP_DB_CHECK=1; shift ;;
    -h|--help)       usage; exit 0 ;;
    *)               die "Unknown option: $1 (run './deploy.sh --help' for usage)" ;;
  esac
done

# Determine install mode (system vs user).
if [[ -n "$CLI_MODE" ]]; then
  ECHUB_MODE="$CLI_MODE"
elif [[ -n "${ECHUB_MODE:-}" ]]; then
  :
elif [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
  ECHUB_MODE="system"
else
  ECHUB_MODE="user"
fi

if [[ "$ECHUB_MODE" != "system" && "$ECHUB_MODE" != "user" ]]; then
  die "ECHUB_MODE must be 'system' or 'user' (got '${ECHUB_MODE}')"
fi

# Guard against running --system without root (unless custom ECHUB_PREFIX + ECHUB_NO_SYSTEMD=1).
ECHUB_NO_SYSTEMD="${ECHUB_NO_SYSTEMD:-0}"
if [[ "$ECHUB_MODE" == "system" && "${EUID:-$(id -u)}" -ne 0 ]]; then
  if [[ -z "${ECHUB_PREFIX:-}" || "$ECHUB_NO_SYSTEMD" != "1" ]]; then
    die "System mode requires root privileges. Run 'sudo ./deploy.sh --system' or use './deploy.sh --user'."
  fi
fi

# Resolve installation paths (respecting ECHUB_PREFIX and explicit overrides).
if [[ -n "${ECHUB_PREFIX:-}" ]]; then
  ECHUB_BIN_DIR="${ECHUB_BIN_DIR:-${ECHUB_PREFIX}/bin}"
  ECHUB_INSTALL_DIR="${ECHUB_INSTALL_DIR:-${ECHUB_PREFIX}/share/echub}"
  ECHUB_CONFIG="${ECHUB_CONFIG:-${ECHUB_PREFIX}/etc/echub/deploy.env}"
  ECHUB_BACKUP_DIR="${ECHUB_BACKUP_DIR:-${ECHUB_PREFIX}/backups}"
  ECHUB_UNIT_DIR="${ECHUB_UNIT_DIR:-${ECHUB_PREFIX}/systemd}"
elif [[ "$ECHUB_MODE" == "system" ]]; then
  ECHUB_BIN_DIR="/usr/local/bin"
  ECHUB_INSTALL_DIR="/opt/echub"
  ECHUB_CONFIG="${ECHUB_CONFIG:-/etc/echub/deploy.env}"
  ECHUB_BACKUP_DIR="${ECHUB_BACKUP_DIR:-/var/backups/echub}"
  ECHUB_UNIT_DIR="/etc/systemd/system"
else
  ECHUB_BIN_DIR="${HOME}/.local/bin"
  ECHUB_INSTALL_DIR="${HOME}/.local/share/echub"
  ECHUB_CONFIG="${ECHUB_CONFIG:-${HOME}/.config/echub/deploy.env}"
  ECHUB_BACKUP_DIR="${ECHUB_BACKUP_DIR:-${HOME}/.local/share/echub/backups}"
  ECHUB_UNIT_DIR="${HOME}/.config/systemd/user"
fi

ECHUB_SERVICE_NAME="${ECHUB_SERVICE_NAME:-echub}"
ECHUB_SERVICE_NAME="${ECHUB_SERVICE_NAME%.service}"
ECHUB_ENV_FILE="${ECHUB_ENV_FILE:-${REPO_DIR}/.env}"

if [[ "$ECHUB_MODE" == "system" ]]; then
  ECHUB_SERVICE_USER="${ECHUB_SERVICE_USER:-${SUDO_USER:-$(id -un)}}"
else
  ECHUB_SERVICE_USER="${ECHUB_SERVICE_USER:-$(id -un)}"
fi

# Make service user's ~/.cargo/bin visible when running via sudo.
if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
  _svc_home=""
  if [[ -n "$ECHUB_SERVICE_USER" && "$ECHUB_SERVICE_USER" != "root" ]]; then
    _svc_home="$(getent passwd "$ECHUB_SERVICE_USER" 2>/dev/null | cut -d: -f6 || true)"
  fi
  if [[ -n "$_svc_home" && -d "${_svc_home}/.cargo/bin" ]]; then
    PATH="${_svc_home}/.cargo/bin:${PATH}"
    export PATH
  elif [[ -d "${HOME}/.cargo/bin" ]]; then
    PATH="${HOME}/.cargo/bin:${PATH}"
    export PATH
  fi
fi

# -----------------------------------------------------------------------------
# Safe .env Loader & Validation Helpers (never executes shell syntax in .env)
# -----------------------------------------------------------------------------
load_env_safely() {
  local file="$1"
  local line key val first last

  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    line="${line#"${line%%[![:space:]]*}"}"
    [[ -z "$line" || "${line:0:1}" == "#" ]] && continue

    if [[ "$line" == export[[:space:]]* ]]; then
      line="${line#export}"
      line="${line#"${line%%[![:space:]]*}"}"
    fi

    [[ "$line" == *"="* ]] || continue
    key="${line%%=*}"
    val="${line#*=}"
    key="${key%"${key##*[![:space:]]}"}"
    [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue

    val="${val#"${val%%[![:space:]]*}"}"
    if (( ${#val} >= 2 )); then
      first="${val:0:1}"
      last="${val: -1}"
      if [[ "$first" == "'" && "$last" == "'" ]]; then
        val="${val:1:${#val}-2}"
      elif [[ "$first" == '"' && "$last" == '"' ]]; then
        val="${val:1:${#val}-2}"
      else
        val="${val%"${val##*[![:space:]]}"}"
      fi
    else
      val="${val%"${val##*[![:space:]]}"}"
    fi

    # Do not let .env clobber explicit caller ECHUB_* overrides.
    if [[ "$key" == ECHUB_* && -n "${!key:-}" ]]; then
      continue
    fi

    printf -v "$key" '%s' "$val"
    export "${key?}"
  done < "$file"
}

is_truthy() {
  local v="${1:-}"
  v="${v,,}"
  [[ "$v" == "true" || "$v" == "1" || "$v" == "yes" ]]
}

is_production_env() {
  local env="${APP_ENV:-development}"
  env="${env,,}"
  [[ "$env" == "production" || "$env" == "prod" ]]
}

normalize_semver() {
  local v="$1"
  v="${v#v}"
  v="${v%%-*}"
  v="${v%%+*}"
  if [[ "$v" =~ ^[0-9]+$ ]]; then
    printf '%s.0.0\n' "$v"
  elif [[ "$v" =~ ^[0-9]+\.[0-9]+$ ]]; then
    printf '%s.0\n' "$v"
  else
    printf '%s\n' "$v"
  fi
}

version_ge() {
  local have want
  have="$(normalize_semver "$1")"
  want="$(normalize_semver "$2")"
  [[ "$(printf '%s\n%s\n' "$want" "$have" | sort -V | head -n1)" == "$want" ]]
}

get_min_rust_version() {
  local cargo_toml="${REPO_DIR}/Cargo.toml"
  local in_pkg=0 line val=""
  if [[ -r "$cargo_toml" ]]; then
    while IFS= read -r line || [[ -n "$line" ]]; do
      line="${line%$'\r'}"
      if [[ "$line" =~ ^[[:space:]]*\[package\][[:space:]]*$ ]]; then
        in_pkg=1; continue
      elif [[ "$line" =~ ^[[:space:]]*\[ ]]; then
        in_pkg=0; continue
      fi
      if (( in_pkg )) && [[ "$line" =~ ^[[:space:]]*rust-version[[:space:]]*=[[:space:]]*\"([^\"]+)\" ]]; then
        val="${BASH_REMATCH[1]}"
        break
      fi
    done < "$cargo_toml"
  fi
  [[ -n "$val" ]] || val="1.88.0"
  normalize_semver "$val"
}

systemctl_cmd() {
  if [[ "$ECHUB_MODE" == "user" ]]; then
    systemctl --user "$@"
  else
    systemctl "$@"
  fi
}

check_port_available() {
  local port="$1"
  local own_pid="0"
  local live_bin="${ECHUB_INSTALL_DIR}/bin/marketplace-middleware"

  if [[ "$ECHUB_NO_SYSTEMD" != "1" ]] && command -v systemctl >/dev/null 2>&1; then
    own_pid="$(systemctl_cmd show -p MainPID --value "${ECHUB_SERVICE_NAME}.service" 2>/dev/null || echo 0)"
    [[ "$own_pid" =~ ^[0-9]+$ ]] || own_pid="0"
  fi

  if command -v ss >/dev/null 2>&1; then
    local out line pid proc exe_path
    out="$(ss -tlnpH "sport = :${port}" 2>/dev/null || true)"
    [[ -z "$out" ]] && return 0

    while IFS= read -r line; do
      [[ -z "$line" ]] && continue
      pid=""
      proc=""
      if [[ "$line" =~ users:\(\(\"([^\"]+)\",pid=([0-9]+) ]]; then
        proc="${BASH_REMATCH[1]}"
        pid="${BASH_REMATCH[2]}"
      fi

      if [[ -n "$pid" ]]; then
        if [[ "$own_pid" -gt 0 && "$pid" == "$own_pid" ]]; then
          continue
        fi
        exe_path="$(readlink -f "/proc/${pid}/exe" 2>/dev/null || true)"
        if [[ "$exe_path" == "${live_bin}"* || "$exe_path" == *"marketplace-middleware"* ]]; then
          continue
        fi
        log_err "Port ${port} is already bound by non-echub process '${proc:-unknown}' (PID ${pid})."
        return 1
      else
        if [[ "$ECHUB_NO_SYSTEMD" != "1" ]] && command -v systemctl >/dev/null 2>&1 \
          && systemctl_cmd is-active --quiet "${ECHUB_SERVICE_NAME}.service" 2>/dev/null; then
          continue
        fi
        log_err "Port ${port} is already bound by another process (PID hidden; inspect with 'sudo ss -tlnp')."
        return 1
      fi
    done <<< "$out"
    return 0
  fi

  if command -v lsof >/dev/null 2>&1; then
    local lsof_out pid="" proc="" line exe_path
    lsof_out="$(lsof -nP -iTCP:"$port" -sTCP:LISTEN -F pc 2>/dev/null || true)"
    [[ -z "$lsof_out" ]] && return 0

    while IFS= read -r line; do
      case "$line" in
        p*) pid="${line#p}" ;;
        c*)
          proc="${line#c}"
          if [[ "$own_pid" -gt 0 && "$pid" == "$own_pid" ]]; then
            continue
          fi
          exe_path="$(readlink -f "/proc/${pid}/exe" 2>/dev/null || true)"
          if [[ "$exe_path" == "${live_bin}"* || "$exe_path" == *"marketplace-middleware"* ]]; then
            continue
          fi
          log_err "Port ${port} is already bound by non-echub process '${proc:-unknown}' (PID ${pid:-unknown})."
          return 1
          ;;
      esac
    done <<< "$lsof_out"
    return 0
  fi

  log_warn "Neither 'ss' nor 'lsof' is installed; skipping port occupancy check on port ${port}."
  return 0
}

# =============================================================================
# PHASE 1: Environment & Port Check
# =============================================================================
log_phase "Phase 1/4: Environment & Port Check (mode=${ECHUB_MODE})"

if [[ ! -f "$ECHUB_ENV_FILE" ]]; then
  if [[ -f "${REPO_DIR}/.env.example" ]]; then
    (
      umask 077
      cp "${REPO_DIR}/.env.example" "$ECHUB_ENV_FILE"
    )
    chmod 0600 "$ECHUB_ENV_FILE"
    if [[ "${EUID:-$(id -u)}" -eq 0 && -n "$ECHUB_SERVICE_USER" && "$ECHUB_SERVICE_USER" != "root" ]]; then
      chown "${ECHUB_SERVICE_USER}:${ECHUB_SERVICE_USER}" "$ECHUB_ENV_FILE" 2>/dev/null || true
    fi
    log_warn "Created ${ECHUB_ENV_FILE} from .env.example (mode 0600)."
    log_info "Please edit ${ECHUB_ENV_FILE} before running ./deploy.sh again:"
    log_info "  1. Set DATABASE_URL to your PostgreSQL connection string"
    log_info "  2. Set CREDENTIAL_KEY (generate with: openssl rand -hex 32)"
    log_info "  3. Confirm APP_HOST, APP_PORT, and APP_ENV"
    exit 1
  else
    die "Missing ${ECHUB_ENV_FILE} and no .env.example found in ${REPO_DIR}."
  fi
fi

load_env_safely "$ECHUB_ENV_FILE"

APP_HOST="${APP_HOST:-127.0.0.1}"
export APP_HOST

env_failures=0
if [[ -z "${APP_PORT:-}" ]]; then
  log_err "APP_PORT is not set in ${ECHUB_ENV_FILE}."
  env_failures=$((env_failures + 1))
elif [[ ! "$APP_PORT" =~ ^[0-9]+$ ]]; then
  log_err "APP_PORT must be numeric (1..65535)."
  env_failures=$((env_failures + 1))
else
  port_num=$((10#$APP_PORT))
  if (( port_num < 1 || port_num > 65535 )); then
    log_err "APP_PORT must be in range 1..65535 (got ${port_num})."
    env_failures=$((env_failures + 1))
  fi
fi

if [[ -z "${DATABASE_URL:-}" ]]; then
  log_err "DATABASE_URL is not set in ${ECHUB_ENV_FILE}."
  env_failures=$((env_failures + 1))
fi

if [[ -z "${CREDENTIAL_KEY:-}" ]]; then
  log_err "CREDENTIAL_KEY is not set in ${ECHUB_ENV_FILE} (generate with: openssl rand -hex 32)."
  env_failures=$((env_failures + 1))
elif [[ ! "$CREDENTIAL_KEY" =~ ^[0-9a-fA-F]{64}$ ]]; then
  log_err "CREDENTIAL_KEY must be exactly 64 hexadecimal characters."
  env_failures=$((env_failures + 1))
fi

if is_production_env; then
  if [[ "${CREDENTIAL_KEY:-}" =~ ^0{64}$ ]]; then
    log_err "CREDENTIAL_KEY must not be all zeros when APP_ENV=${APP_ENV}."
    env_failures=$((env_failures + 1))
  fi
  if is_truthy "${SHOPIFY_MOCK:-}"; then
    log_err "SHOPIFY_MOCK=true is forbidden when APP_ENV=${APP_ENV}."
    env_failures=$((env_failures + 1))
  fi
  if is_truthy "${AMAZON_SANDBOX:-}"; then
    log_err "AMAZON_SANDBOX=true is forbidden when APP_ENV=${APP_ENV}."
    env_failures=$((env_failures + 1))
  fi
fi

(( env_failures == 0 )) || die "Environment validation failed with ${env_failures} error(s)."
log_ok ".env validated (APP_ENV=${APP_ENV:-development}, APP_HOST=${APP_HOST}, APP_PORT=${APP_PORT})."

check_port_available "$APP_PORT" || die "Resolve the port ${APP_PORT} conflict or update APP_PORT in ${ECHUB_ENV_FILE}."
log_ok "Port ${APP_PORT} is free (or owned by ${ECHUB_SERVICE_NAME})."

# =============================================================================
# PHASE 2: Version & Tool Compatibility Checks
# =============================================================================
log_phase "Phase 2/4: Version & Tool Compatibility Checks"

# 2a. Rust toolchain version vs Cargo.toml `rust-version`
min_rust="$(get_min_rust_version)"
if ! command -v rustc >/dev/null 2>&1 || ! command -v cargo >/dev/null 2>&1; then
  log_err "Rust toolchain (rustc/cargo) not found (minimum required: ${min_rust})."
  log_err "Install rustup: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  log_err "Or update with: rustup update stable"
  exit 1
fi

rustc_ver="$(rustc --version | awk '{print $2}')"
cargo_ver="$(cargo --version | awk '{print $2}')"
if ! version_ge "$rustc_ver" "$min_rust"; then
  log_err "rustc ${rustc_ver} is older than minimum required ${min_rust} (from Cargo.toml)."
  log_err "Run: rustup update stable"
  exit 1
fi
if ! version_ge "$cargo_ver" "$min_rust"; then
  log_err "cargo ${cargo_ver} is older than minimum required ${min_rust} (from Cargo.toml)."
  log_err "Run: rustup update stable"
  exit 1
fi
log_ok "Rust toolchain OK (rustc ${rustc_ver}, cargo ${cargo_ver} >= ${min_rust})."

# 2b. Required system utilities
missing_tools=()
for tool in git curl sha256sum flock; do
  command -v "$tool" >/dev/null 2>&1 || missing_tools+=("$tool")
done
if [[ "$ECHUB_NO_SYSTEMD" != "1" ]]; then
  command -v systemctl >/dev/null 2>&1 || missing_tools+=("systemctl")
fi
if (( ${#missing_tools[@]} > 0 )); then
  die "Missing required tool(s): ${missing_tools[*]}"
fi
log_ok "Core tools present (git, curl, sha256sum, flock$([[ "$ECHUB_NO_SYSTEMD" != "1" ]] && echo ', systemctl'))."

if command -v pg_dump >/dev/null 2>&1 && command -v psql >/dev/null 2>&1; then
  log_ok "PostgreSQL client tools present (psql, pg_dump)."
else
  if [[ "$SKIP_DB_CHECK" == "1" ]]; then
    log_warn "psql/pg_dump not found (continuing because --skip-db-check was set)."
  else
    die "Missing psql and/or pg_dump (install postgresql-client, or pass --skip-db-check to defer)."
  fi
fi

# 2c. PostgreSQL reachability & version >= 14
if [[ "$SKIP_DB_CHECK" == "1" ]]; then
  log_warn "Skipping PostgreSQL reachability & version check (--skip-db-check)."
else
  pg_err_file="$(mktemp)"
  if ! pg_ver_num="$(PGCONNECT_TIMEOUT=5 psql "$DATABASE_URL" -Atc "SHOW server_version_num;" 2>"$pg_err_file")"; then
    pg_err_msg="$(sanitize_output < "$pg_err_file" | head -n 3)"
    rm -f "$pg_err_file"
    log_err "Unable to reach PostgreSQL using DATABASE_URL from ${ECHUB_ENV_FILE}."
    [[ -n "$pg_err_msg" ]] && log_err "psql detail: ${pg_err_msg}"
    exit 1
  fi
  rm -f "$pg_err_file"

  pg_ver_num="${pg_ver_num//[[:space:]]/}"
  if [[ ! "$pg_ver_num" =~ ^[0-9]+$ ]]; then
    die "Unexpected PostgreSQL server_version_num output."
  fi
  pg_major=$((10#$pg_ver_num / 10000))
  if (( 10#$pg_ver_num < 140000 )); then
    die "PostgreSQL ${pg_major} detected; version >= 14 is required."
  fi
  log_ok "PostgreSQL reachable (version ${pg_major} >= 14)."
fi

# =============================================================================
# PHASE 3: Install `echub` CLI, Persistent Config & systemd Service
# =============================================================================
log_phase "Phase 3/4: Installing echub CLI, Config & systemd Service"

[[ -f "${REPO_DIR}/scripts/echub" ]] || die "Missing ${REPO_DIR}/scripts/echub"
[[ -f "${REPO_DIR}/scripts/echub.service.tmpl" ]] || die "Missing ${REPO_DIR}/scripts/echub.service.tmpl"

# Create runtime directories.
mkdir -p "$ECHUB_BIN_DIR" "${ECHUB_INSTALL_DIR}/bin" "$ECHUB_BACKUP_DIR" "$(dirname "$ECHUB_CONFIG")" "$ECHUB_UNIT_DIR"
chmod 0700 "$ECHUB_BACKUP_DIR"

# Write persistent deploy.env atomically with mode 0600 (never writes secrets).
config_tmp="${ECHUB_CONFIG}.tmp.$$"
(
  umask 077
  cat > "$config_tmp" <<EOF
# Managed by deploy.sh — persistent configuration for the echub CLI.
ECHUB_REPO_DIR='${REPO_DIR}'
ECHUB_INSTALL_DIR='${ECHUB_INSTALL_DIR}'
ECHUB_ENV_FILE='${ECHUB_ENV_FILE}'
ECHUB_BACKUP_DIR='${ECHUB_BACKUP_DIR}'
ECHUB_MODE='${ECHUB_MODE}'
ECHUB_SERVICE_NAME='${ECHUB_SERVICE_NAME}'
ECHUB_SERVICE_USER='${ECHUB_SERVICE_USER}'
EOF
)
chmod 0600 "$config_tmp"
mv -f "$config_tmp" "$ECHUB_CONFIG"
log_ok "Wrote config: ${ECHUB_CONFIG} (mode 0600)."

# Install `echub` CLI executable.
install -m 0755 "${REPO_DIR}/scripts/echub" "${ECHUB_BIN_DIR}/echub"
log_ok "Installed CLI: ${ECHUB_BIN_DIR}/echub (mode 0755)."

# Verify `echub` is on PATH.
if [[ ":${PATH}:" != *":${ECHUB_BIN_DIR}:"* ]]; then
  log_warn "${ECHUB_BIN_DIR} is not currently on your PATH."
  log_warn "Add it to your shell profile: export PATH=\"${ECHUB_BIN_DIR}:\$PATH\""
else
  log_ok "Verified ${ECHUB_BIN_DIR}/echub is on PATH."
fi

# Render systemd unit file from scripts/echub.service.tmpl.
unit_path="${ECHUB_UNIT_DIR}/${ECHUB_SERVICE_NAME}.service"
bin_path="${ECHUB_INSTALL_DIR}/bin/marketplace-middleware"

if [[ "$ECHUB_MODE" == "system" ]]; then
  after_units="network-online.target postgresql.service"
  if [[ -n "$ECHUB_SERVICE_USER" && "$ECHUB_SERVICE_USER" != "root" ]]; then
    service_identity=$'User='"${ECHUB_SERVICE_USER}"$'\n'
  else
    service_identity=""
  fi
  system_hardening=$'PrivateTmp=true\n'
  wanted_by="multi-user.target"
else
  after_units="network-online.target"
  service_identity=""
  system_hardening=""
  wanted_by="default.target"
fi

tmpl_content="$(<"${REPO_DIR}/scripts/echub.service.tmpl")"
tmpl_content="${tmpl_content//\{\{SERVICE_NAME\}\}/$ECHUB_SERVICE_NAME}"
tmpl_content="${tmpl_content//\{\{AFTER_UNITS\}\}/$after_units}"
tmpl_content="${tmpl_content//\{\{SERVICE_IDENTITY\}\}/$service_identity}"
tmpl_content="${tmpl_content//\{\{REPO_DIR\}\}/$REPO_DIR}"
tmpl_content="${tmpl_content//\{\{ENV_FILE\}\}/$ECHUB_ENV_FILE}"
tmpl_content="${tmpl_content//\{\{BIN_PATH\}\}/$bin_path}"
tmpl_content="${tmpl_content//\{\{SYSTEM_HARDENING\}\}/$system_hardening}"
tmpl_content="${tmpl_content//\{\{WANTED_BY\}\}/$wanted_by}"

unit_tmp="${unit_path}.tmp.$$"
printf '%s\n' "$tmpl_content" > "$unit_tmp"
chmod 0644 "$unit_tmp"
mv -f "$unit_tmp" "$unit_path"
log_ok "Rendered systemd unit: ${unit_path}."

if [[ "$ECHUB_NO_SYSTEMD" == "1" ]]; then
  log_warn "ECHUB_NO_SYSTEMD=1 set; skipping systemctl daemon-reload and enable."
else
  systemctl_cmd daemon-reload
  systemctl_cmd enable "${ECHUB_SERVICE_NAME}.service"
  log_ok "Enabled systemd service: ${ECHUB_SERVICE_NAME}.service (${ECHUB_MODE} mode)."
  if [[ "$ECHUB_MODE" == "user" ]] && command -v loginctl >/dev/null 2>&1; then
    linger_state="$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || echo no)"
    if [[ "$linger_state" != "yes" ]]; then
      log_info "Tip: to keep user services running after logout, run: sudo loginctl enable-linger $(id -un)"
    fi
  fi
fi

# =============================================================================
# PHASE 4: Initial Build, Migrate & Deploy
# =============================================================================
if (( NO_DEPLOY )); then
  log_phase "Phase 4/4: Skipped (--no-deploy)"
  log_ok "Bootstrap complete! Run 'echub deploy' whenever you are ready to build and start the service."
  exit 0
fi

log_phase "Phase 4/4: Initial Build, Migrate & Deploy"
ECHUB_CONFIG="$ECHUB_CONFIG" "${ECHUB_BIN_DIR}/echub" deploy
