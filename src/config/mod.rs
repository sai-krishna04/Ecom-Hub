use std::{env, time::Duration};

use crate::crypto::Keyring;

/// Settings read once at startup from environment variables (or a .env file).
pub struct AppConfig {
    pub app_name: String,
    pub environment: String,
    pub server_host: String,
    pub server_port: u16,
    pub database_url: String,
    /// Keys that encrypt marketplace credentials before they are stored:
    /// CREDENTIAL_KEY seals, CREDENTIAL_KEYS_PREVIOUS only open (rotation).
    pub keyring: Keyring,
    /// Where each marketplace's API lives. The defaults are the real
    /// services; the environment variables exist so tests can point the app
    /// at a stand-in server.
    /// `true`: call Amazon's sandbox (mock orders) instead of the real API.
    pub amazon_sandbox: bool,
    pub amazon_token_url: String,
    pub amazon_api_url: Option<String>,
    pub flipkart_api_url: String,
    pub shopify_api_url: Option<String>,
    /// Our Shopify app, which sellers authorize; `None` until it is configured.
    pub shopify_app: Option<ShopifyApp>,
    /// `true`: talk to the built-in stand-in for Shopify (mock orders)
    /// instead of Shopify itself.
    pub shopify_mock: bool,
    /// Where this server reaches its own stand-in; set only in mock mode.
    pub shopify_mock_url: Option<String>,
    /// Days to keep the raw marketplace request log; 0 turns it off.
    pub marketplace_log_days: u32,
    /// Database connections the server may hold at once (DATABASE_MAX_CONNECTIONS).
    pub database_max_connections: u32,
    /// Longest a single database statement may run (DATABASE_STATEMENT_TIMEOUT_SECONDS).
    pub database_statement_timeout: Duration,
    /// How long one API request may spend fetching from a marketplace
    /// (REQUEST_DEADLINE_SECONDS). When it runs out, what was fetched so far
    /// is answered with `complete: false`, before the caller gives up.
    pub request_deadline: Duration,
    /// Requests the server works on at once (MAX_CONCURRENT_REQUESTS); more
    /// wait their turn.
    pub max_concurrent_requests: usize,
    /// Requests one caller may make per minute (RATE_LIMIT_PER_MINUTE).
    pub rate_limit_per_minute: u32,
}

/// The Shopify app's own credentials and addresses, from the Shopify Dev
/// Dashboard. One app serves every seller; each store's tokens are in the
/// database.
pub struct ShopifyApp {
    pub client_id: String,
    pub client_secret: String,
    /// Public address of this server, e.g. https://essdeeoms.ngrok-free.app
    pub app_url: String,
    /// Where Shopify sends the seller after approval. Must be listed, exactly,
    /// among the app's redirect URLs in the Dev Dashboard.
    pub redirect_url: String,
    /// Comma-separated access scopes to ask for.
    pub scopes: String,
}

impl AppConfig {
    /// APP_ENV=production.
    pub fn is_production(&self) -> bool {
        self.environment.eq_ignore_ascii_case("production")
    }

    /// Settings that are fine while developing but must never reach real
    /// sellers. Checked at startup; each problem is described.
    pub fn production_problems(&self) -> Vec<&'static str> {
        if !self.is_production() {
            return Vec::new();
        }
        let mut problems = Vec::new();
        if self.shopify_mock {
            problems.push("SHOPIFY_MOCK is on (Shopify calls would go to the built-in mock)");
        }
        if self.amazon_sandbox {
            problems.push("AMAZON_SANDBOX is on (Amazon would answer with test orders)");
        }
        if self.keyring.is_placeholder() {
            problems.push("CREDENTIAL_KEY is all zeros; create one with: openssl rand -hex 32");
        }
        let stand_ins = [
            &self.amazon_api_url,
            &self.shopify_api_url,
            &Some(self.flipkart_api_url.clone()),
            &Some(self.amazon_token_url.clone()),
        ];
        if stand_ins
            .iter()
            .filter_map(|url| url.as_deref())
            .any(|url| !url.starts_with("https://"))
        {
            problems.push("a marketplace API URL is not https:// (a test stand-in?)");
        }
        problems
    }

    /// Build the config from environment variables, falling back to
    /// development defaults. A missing or malformed required value is an
    /// error naming the variable, not a crash.
    pub fn from_env() -> Result<Self, String> {
        let server_port = match optional("APP_PORT") {
            None => 3000,
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| "APP_PORT must be a number between 0 and 65535".to_string())?,
        };
        let server_host = optional("APP_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
        let shopify_mock = flag("SHOPIFY_MOCK");
        // This server's own address, as seen from this machine.
        let local_url = match server_host.as_str() {
            "0.0.0.0" | "::" => format!("http://127.0.0.1:{server_port}"),
            host => format!("http://{host}:{server_port}"),
        };

        Ok(Self {
            app_name: optional("APP_NAME").unwrap_or_else(|| "Marketplace Middleware".to_string()),
            environment: optional("APP_ENV").unwrap_or_else(|| "development".to_string()),
            server_host,
            server_port,
            // Required, no default: it contains the database password.
            database_url: optional("DATABASE_URL")
                .ok_or("DATABASE_URL must be set (see .env.example)")?,
            keyring: keyring()?,
            amazon_sandbox: flag("AMAZON_SANDBOX"),
            amazon_token_url: optional_url("AMAZON_TOKEN_URL")
                .unwrap_or_else(|| "https://api.amazon.com/auth/o2/token".to_string()),
            // Unset: the host is chosen by the seller's region.
            amazon_api_url: optional_url("AMAZON_API_URL"),
            flipkart_api_url: optional_url("FLIPKART_API_URL")
                .unwrap_or_else(|| "https://api.flipkart.net".to_string()),
            // Unset: the host is the seller's own shop domain.
            shopify_api_url: optional_url("SHOPIFY_API_URL"),
            shopify_app: shopify_app(shopify_mock, &local_url),
            shopify_mock,
            marketplace_log_days: number("MARKETPLACE_LOG_DAYS", 30, 0..=3650)?,
            database_max_connections: number("DATABASE_MAX_CONNECTIONS", 20, 1..=500)?,
            database_statement_timeout: Duration::from_secs(
                number("DATABASE_STATEMENT_TIMEOUT_SECONDS", 15, 1..=3600)?.into(),
            ),
            request_deadline: Duration::from_secs(
                number("REQUEST_DEADLINE_SECONDS", 25, 5..=600)?.into(),
            ),
            max_concurrent_requests: number("MAX_CONCURRENT_REQUESTS", 64, 1..=10_000)? as usize,
            rate_limit_per_minute: number("RATE_LIMIT_PER_MINUTE", 120, 1..=100_000)?,
            shopify_mock_url: shopify_mock.then(|| format!("{local_url}/mock/shopify")),
        })
    }
}

/// A whole number from the environment, within `range`; `default` if unset.
fn number(name: &str, default: u32, range: std::ops::RangeInclusive<u32>) -> Result<u32, String> {
    match optional(name) {
        None => Ok(default),
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|value| range.contains(value))
            .ok_or_else(|| {
                format!(
                    "{name} must be a whole number from {} to {}",
                    range.start(),
                    range.end()
                )
            }),
    }
}

/// The Shopify app settings, if the client ID, client secret and app URL are
/// all set. In mock mode missing values get stand-ins, so the mock works
/// before real credentials exist.
fn shopify_app(mock: bool, local_url: &str) -> Option<ShopifyApp> {
    let stand_in = |value: &str| mock.then(|| value.to_string());
    // In mock mode the real client ID and secret are never used: they would
    // be sent to the mock, and the mock would sign with the real secret.
    let (client_id, client_secret) = if mock {
        (
            "mock-client-id".to_string(),
            "mock-client-secret".to_string(),
        )
    } else {
        (
            optional("SHOPIFY_CLIENT_ID")?,
            optional("SHOPIFY_CLIENT_SECRET")?,
        )
    };
    let app_url = optional_url("SHOPIFY_APP_URL").or_else(|| stand_in(local_url))?;
    let redirect_url = optional_url("SHOPIFY_REDIRECT_URL")
        .unwrap_or_else(|| format!("{app_url}/auth/shopify/callback"));
    Some(ShopifyApp {
        client_id,
        client_secret,
        app_url,
        redirect_url,
        scopes: optional("SHOPIFY_SCOPES").unwrap_or_else(|| "read_orders".to_string()),
    })
}

/// `true` if the variable is set to true, 1 or yes.
fn flag(name: &str) -> bool {
    env::var(name).is_ok_and(|value| matches!(value.trim(), "true" | "1" | "yes"))
}

/// A value from the environment; `None` if unset or empty.
fn optional(name: &str) -> Option<String> {
    let value = env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// CREDENTIAL_KEY: 32 random bytes written as 64 hex characters, and
/// CREDENTIAL_KEYS_PREVIOUS: earlier keys, comma-separated, while rotating.
/// Losing the key makes every stored marketplace credential unreadable.
fn keyring() -> Result<Keyring, String> {
    let current = optional("CREDENTIAL_KEY")
        .ok_or("CREDENTIAL_KEY must be set; create one with: openssl rand -hex 32")?;
    let current = parse_key("CREDENTIAL_KEY", &current)?;
    let previous = optional("CREDENTIAL_KEYS_PREVIOUS")
        .map(|keys| {
            keys.split(',')
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(|key| parse_key("CREDENTIAL_KEYS_PREVIOUS", key))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok(Keyring::new(current, previous))
}

fn parse_key(name: &str, hex_key: &str) -> Result<[u8; 32], String> {
    hex::decode(hex_key)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| format!("{name} must be exactly 64 hex characters (32 bytes)"))
}

/// A URL from the environment, without a trailing slash; `None` if unset.
fn optional_url(name: &str) -> Option<String> {
    let value = env::var(name).ok()?;
    let value = value.trim().trim_end_matches('/');
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_must_be_64_hex_characters() {
        assert!(parse_key("K", &"ab".repeat(32)).is_ok());
        assert!(parse_key("K", "abc").unwrap_err().contains("64 hex"));
        assert!(parse_key("K", &"zz".repeat(32)).is_err());
    }

    #[test]
    fn numbers_are_checked_against_their_range() {
        // Not set: the default.
        assert_eq!(number("ECOM_HUB_TEST_UNSET_NUMBER", 7, 1..=9), Ok(7));
    }
}
