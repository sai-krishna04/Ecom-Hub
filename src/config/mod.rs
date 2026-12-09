use std::env;

/// Settings read once at startup from environment variables (or a .env file).
pub struct AppConfig {
    pub app_name: String,
    pub environment: String,
    pub server_host: String,
    pub server_port: u16,
    pub database_url: String,
    /// Key that encrypts marketplace credentials before they are stored.
    pub credential_key: [u8; 32],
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
    /// Build the config from environment variables, falling back to development defaults.
    pub fn from_env() -> Self {
        let server_port = env::var("APP_PORT")
            .unwrap_or_else(|_| "3000".to_string())
            .parse::<u16>()
            .expect("APP_PORT must be a number between 0 and 65535");

        let environment = env::var("APP_ENV").unwrap_or_else(|_| "development".to_string());
        let server_host = env::var("APP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        let amazon_sandbox = flag("AMAZON_SANDBOX");
        let shopify_mock = flag("SHOPIFY_MOCK");
        if let Err(err) = validate_environment(&environment, shopify_mock, amazon_sandbox) {
            panic!("{err}");
        }
        // This server's own address, as seen from this machine.
        let local_url = match server_host.as_str() {
            "0.0.0.0" | "::" => format!("http://127.0.0.1:{server_port}"),
            host => format!("http://{host}:{server_port}"),
        };

        Self {
            app_name: env::var("APP_NAME").unwrap_or_else(|_| "Marketplace Middleware".to_string()),
            environment,
            server_host,
            server_port,
            // Required, no default: it contains the database password.
            database_url: env::var("DATABASE_URL")
                .expect("DATABASE_URL must be set (see .env.example)"),
            credential_key: credential_key(),
            amazon_sandbox,
            amazon_token_url: env::var("AMAZON_TOKEN_URL")
                .unwrap_or_else(|_| "https://api.amazon.com/auth/o2/token".to_string()),
            // Unset: the host is chosen by the seller's region.
            amazon_api_url: optional_url("AMAZON_API_URL"),
            flipkart_api_url: optional_url("FLIPKART_API_URL")
                .unwrap_or_else(|| "https://api.flipkart.net".to_string()),
            // Unset: the host is the seller's own shop domain.
            shopify_api_url: optional_url("SHOPIFY_API_URL"),
            shopify_app: shopify_app(shopify_mock, &local_url),
            shopify_mock,
            marketplace_log_days: match optional("MARKETPLACE_LOG_DAYS") {
                None => 30,
                Some(days) => days
                    .parse()
                    .expect("MARKETPLACE_LOG_DAYS must be a whole number of days (0 = off)"),
            },
            shopify_mock_url: shopify_mock.then(|| format!("{local_url}/mock/shopify")),
        }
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

/// CREDENTIAL_KEY: 32 random bytes written as 64 hex characters.
/// Losing it makes every stored marketplace credential unreadable.
fn credential_key() -> [u8; 32] {
    let hex_key = env::var("CREDENTIAL_KEY")
        .expect("CREDENTIAL_KEY must be set; create one with: openssl rand -hex 32");
    let bytes = hex::decode(hex_key.trim()).expect("CREDENTIAL_KEY must be hex characters");
    bytes
        .try_into()
        .expect("CREDENTIAL_KEY must be exactly 64 hex characters (32 bytes)")
}

/// A URL from the environment, without a trailing slash; `None` if unset.
fn optional_url(name: &str) -> Option<String> {
    let value = env::var(name).ok()?;
    let value = value.trim().trim_end_matches('/');
    (!value.is_empty()).then(|| value.to_string())
}

/// Refuse startup when production is accidentally paired with mock/sandbox flags.
fn validate_environment(
    environment: &str,
    shopify_mock: bool,
    amazon_sandbox: bool,
) -> Result<(), String> {
    if environment.trim().eq_ignore_ascii_case("production") {
        let mut forbidden = Vec::new();
        if shopify_mock {
            forbidden.push("SHOPIFY_MOCK");
        }
        if amazon_sandbox {
            forbidden.push("AMAZON_SANDBOX");
        }
        if !forbidden.is_empty() {
            let flags = forbidden.join(" and ");
            return Err(format!(
                "refusing to start in production (APP_ENV={environment}) with {flags} enabled; \
                 disable {flags} before running in production"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_environment;

    #[test]
    fn production_rejects_shopify_mock() {
        let err = validate_environment("production", true, false).unwrap_err();
        assert!(err.contains("SHOPIFY_MOCK"), "unexpected error: {err}");
        assert!(!err.contains("AMAZON_SANDBOX"), "unexpected error: {err}");
    }

    #[test]
    fn production_rejects_amazon_sandbox() {
        let err = validate_environment("Production", false, true).unwrap_err();
        assert!(err.contains("AMAZON_SANDBOX"), "unexpected error: {err}");
        assert!(!err.contains("SHOPIFY_MOCK"), "unexpected error: {err}");
    }

    #[test]
    fn production_rejects_both_mock_and_sandbox_case_insensitively() {
        let err = validate_environment("PRODUCTION", true, true).unwrap_err();
        assert!(err.contains("SHOPIFY_MOCK"), "unexpected error: {err}");
        assert!(err.contains("AMAZON_SANDBOX"), "unexpected error: {err}");
    }

    #[test]
    fn production_allows_real_marketplaces() {
        assert!(validate_environment("production", false, false).is_ok());
    }

    #[test]
    fn non_production_allows_mock_and_sandbox() {
        assert!(validate_environment("development", true, true).is_ok());
        assert!(validate_environment("staging", true, false).is_ok());
        assert!(validate_environment("test", false, true).is_ok());
    }
}
