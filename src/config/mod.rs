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
}

impl AppConfig {
    /// Build the config from environment variables, falling back to development defaults.
    pub fn from_env() -> Self {
        let server_port = env::var("APP_PORT")
            .unwrap_or_else(|_| "3000".to_string())
            .parse::<u16>()
            .expect("APP_PORT must be a number between 0 and 65535");

        Self {
            app_name: env::var("APP_NAME").unwrap_or_else(|_| "Marketplace Middleware".to_string()),
            environment: env::var("APP_ENV").unwrap_or_else(|_| "development".to_string()),
            server_host: env::var("APP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string()),
            server_port,
            // Required, no default: it contains the database password.
            database_url: env::var("DATABASE_URL")
                .expect("DATABASE_URL must be set (see .env.example)"),
            credential_key: credential_key(),
            amazon_sandbox: env::var("AMAZON_SANDBOX")
                .is_ok_and(|value| matches!(value.trim(), "true" | "1" | "yes")),
            amazon_token_url: env::var("AMAZON_TOKEN_URL")
                .unwrap_or_else(|_| "https://api.amazon.com/auth/o2/token".to_string()),
            // Unset: the host is chosen by the seller's region.
            amazon_api_url: optional_url("AMAZON_API_URL"),
            flipkart_api_url: optional_url("FLIPKART_API_URL")
                .unwrap_or_else(|| "https://api.flipkart.net".to_string()),
            // Unset: the host is the seller's own shop domain.
            shopify_api_url: optional_url("SHOPIFY_API_URL"),
        }
    }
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
