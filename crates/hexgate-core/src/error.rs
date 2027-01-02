use thiserror::Error;

#[derive(Debug, Error)]
pub enum HexError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("authentication required or cookie expired: {0}")]
    Auth(String),

    #[error("rate limited by upstream: {0}")]
    RateLimited(String),

    #[error("upstream risk control blocked request: {0}")]
    RiskBlocked(String),

    #[error("daily background API budget exceeded for account {account} ({used}/{limit})")]
    DailyBudgetExceeded {
        account: String,
        used: u64,
        limit: u64,
    },

    #[error("account {account} is in rate-limit cooldown until {until}")]
    RateLimitCooldown { account: String, until: String },

    #[error("crypto error: {0}")]
    Crypto(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("upstream error (code={code}): {message}")]
    Upstream { code: i64, message: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("parse error: {0}")]
    Parse(String),

    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("{0}")]
    Other(String),
}

impl HexError {
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::Upstream {
            code: 0,
            message: message.into(),
        }
    }

    pub fn is_rate_limited_or_risk(&self) -> bool {
        matches!(self, Self::RateLimited(_) | Self::RiskBlocked(_))
    }

    /// Returns `true` when the error represents local account budget exhaustion or
    /// rate-limit cooldown (`DailyBudgetExceeded` / `RateLimitCooldown`), which should
    /// trigger failover to another healthy account without auto-disabling foreground playback.
    pub fn is_budget_or_cooldown(&self) -> bool {
        matches!(
            self,
            Self::RateLimitCooldown { .. } | Self::DailyBudgetExceeded { .. }
        )
    }

    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth(_))
    }
}

pub type Result<T> = std::result::Result<T, HexError>;
