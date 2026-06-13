//! Configuration loader.
//!
//! On AWS EC2 the private key is fetched from AWS Secrets Manager at runtime
//! and held in memory only — never written to disk or placed in an env var.
//!
//! Locally (dev / testing) set PRIVATE_KEY in your .env file.

use anyhow::{Context, Result};
use std::str::FromStr;

/// All runtime configuration for the bot.
#[derive(Debug, Clone)]
pub struct Config {
    // ── RPC ───────────────────────────────────────────────────────────
    /// Infura mainnet WebSocket URL
    /// e.g. wss://mainnet.infura.io/ws/v3/<key>
    pub rpc_ws_url: String,

    /// HTTP RPC URL for eth_call simulation
    /// e.g. https://mainnet.infura.io/v3/<key>
    /// HTTP endpoint for one-shot eth_call (simulation fallback when WS is busy).
    #[allow(dead_code)]
    pub rpc_http_url: String,

    /// Base Mainnet WebSocket URL
    pub base_rpc_ws_url: Option<String>,

    /// Arbitrum Mainnet WebSocket URL
    pub arb_rpc_ws_url: Option<String>,
    // ── Wallet ────────────────────────────────────────────────────────
    /// Hot wallet private key (hex, with or without 0x prefix).
    /// Fetched from AWS Secrets Manager on production; from .env locally.
    pub private_key: String,

    // ── Contracts ─────────────────────────────────────────────────────
    /// Deployed ArbitrageExecutor address (flashloan arb — set after deployment).
    pub arb_contract: String,

    /// Deployed SandwichExecutor address (sandwich MEV — set after deployment).
    /// If empty, sandwich execution is disabled (shadow mode only).
    pub sandwich_contract: String,

    // ── Strategy (shared) ────────────────────────────────────────────
    /// Minimum net profit to attempt any trade, in wei.
    pub min_profit_wei: u128,

    /// Maximum flashloan size in wei (arb bot only — caps position size risk).
    pub max_loan_wei: u128,

    // ── Strategy (sandwich-specific) ─────────────────────────────────

    /// BRIBE ORACLE — minimum bribe to ever pay a builder (% of gross profit).
    /// The BribeOracle adapts between this floor and `max_bribe_percent`.
    pub min_bribe_percent: u64,

    /// BRIBE ORACLE — maximum bribe to ever pay a builder (% of gross profit).
    /// Used on high-profit opportunities to guarantee inclusion.
    pub max_bribe_percent: u64,

    /// Kept for backward compat — the BribeOracle uses min/max and adapts.
    /// Initial starting point before the oracle accumulates block history.
    pub bribe_percent: u64,

    /// JIT MATH — minimum victim swap size (in WETH wei) to consider JIT.
    /// Below this, JIT gas (mint + burn) exceeds fee revenue.
    pub jit_min_size_wei: u128,

    /// TOKEN CLASSIFIER — tolerated deviation (bps) before flagging as TaxToken.
    /// 200 = 2%. Tokens with sell fee > this are sandwiched with adjusted math.
    /// Tokens with sell fee > 2× this are rejected entirely.
    pub tax_threshold_bps: u32,

    // ── AWS ───────────────────────────────────────────────────────────
    /// AWS region for Secrets Manager + CloudWatch.
    pub aws_region: String,

    /// AWS Secrets Manager secret name holding the private key.
    #[allow(dead_code)]
    pub secret_name: String,

    // ── Flashbots auth key ────────────────────────────────────────────
    /// Separate signer key used **only** for Flashbots bundle authentication.
    /// Does NOT need to be funded.  Generate a random throwaway key.
    pub flashbots_auth_key: String,

    // ── Engine III: Intent Solver ─────────────────────────────────────
    /// Master switch — set SOLVER_ENABLED=true to activate Engine III.
    pub solver_enabled: bool,

    /// Shadow mode — discover and log fills but do NOT execute on-chain.
    /// Run for 24-48h to validate profitability before going live.
    pub solver_shadow: bool,

    /// Deployed SolverExecutor.sol address on the current chain.
    /// If empty and shadow=false, execution will fail gracefully.
    pub solver_contract: String,

    /// UniswapX V2 Reactor contract address on the current chain.
    /// Base:     0x000000001Ec5656dcdB24D90DFa42742738De729
    /// Ethereum: 0x00000011F84B9aa48e5f8aA8B9897600006289Be
    pub uniswapx_reactor: String,

    /// Minimum net profit (in wei) required to attempt filling an intent.
    /// Default: 0.005 ETH = 5_000_000_000_000_000 wei
    pub solver_min_profit_wei: u128,

    /// How often to poll the UniswapX API (milliseconds).
    /// Lower = see orders earlier in the Dutch auction = higher spread.
    /// Default: 500ms  |  Minimum recommended: 200ms (API rate limit)
    pub solver_poll_interval_ms: u64,
}

impl Config {
    /// Load configuration from environment variables and (optionally) AWS.
    pub async fn load() -> Result<Self> {
        // Load .env file when present (local dev); silently ignore if absent.
        let _ = dotenvy::dotenv();

        let aws_region  = env("AWS_REGION").unwrap_or_else(|_| "us-east-1".into());
        let secret_name = env("SECRET_NAME").unwrap_or_else(|_| "prod/bot/keys".into());


        // Fetch private key — prefer AWS Secrets Manager; fall back to .env
        let private_key = match fetch_secret_from_aws(&aws_region, &secret_name).await {
            Ok(k) => {
                tracing::info!("Private key loaded from AWS Secrets Manager");
                k
            }
            Err(e) => {
                tracing::warn!("AWS Secrets Manager unavailable ({e}); falling back to env var");
                env("PRIVATE_KEY")?
            }
        };

        Ok(Config {
            rpc_ws_url:         env("RPC_WS_URL")?,
            rpc_http_url:       env("RPC_HTTP_URL")?,
            base_rpc_ws_url:    std::env::var("BASE_RPC_WS_URL").ok().filter(|s| !s.is_empty()),
            arb_rpc_ws_url:     std::env::var("ARB_RPC_WS_URL").ok().filter(|s| !s.is_empty()),
            private_key,
            arb_contract:       env("ARB_CONTRACT").unwrap_or_default(),
            sandwich_contract:  env("SANDWICH_CONTRACT").unwrap_or_default(),
            min_profit_wei:     parse_env("MIN_PROFIT_WEI", 200_000_000_000_000u128),
            max_loan_wei:       parse_env("MAX_LOAN_WEI", 100_000_000_000_000_000_000u128),
            // ── Sandwich-specific ──────────────────────────────────────────
            bribe_percent:      parse_env("BRIBE_PERCENT",     80u64),
            min_bribe_percent:  parse_env("MIN_BRIBE_PERCENT", 50u64),
            max_bribe_percent:  parse_env("MAX_BRIBE_PERCENT", 92u64),
            // 5 ETH minimum victim size for JIT to be profitable
            jit_min_size_wei:   parse_env("JIT_MIN_SIZE_WEI", 5_000_000_000_000_000_000u128),
            // Flag tokens with >200 bps (2%) sell fee
            tax_threshold_bps:  parse_env("TAX_THRESHOLD_BPS", 200u32),
            aws_region,
            secret_name,
            flashbots_auth_key: env("FLASHBOTS_AUTH_KEY").unwrap_or_default(),
            // ── Engine III: Intent Solver ──────────────────────────────────
            solver_enabled:          parse_env("SOLVER_ENABLED",           false),
            solver_shadow:           parse_env("SOLVER_SHADOW",            true), // safe default
            solver_contract:         env("SOLVER_CONTRACT").unwrap_or_default(),
            uniswapx_reactor:        env("UNISWAPX_REACTOR").unwrap_or_else(|_|
                // Base Mainnet default
                "0x000000001Ec5656dcdB24D90DFa42742738De729".into()
            ),
            solver_min_profit_wei:   parse_env("SOLVER_MIN_PROFIT_WEI",   5_000_000_000_000_000u128),
            solver_poll_interval_ms: parse_env("SOLVER_POLL_INTERVAL_MS", 500u64),
        })
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────

fn env(key: &str) -> Result<String> {
    std::env::var(key).with_context(|| format!("Missing env var: {key}"))
}

fn parse_env<T: FromStr + Clone>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Attempt to read a field from a JSON secret in AWS Secrets Manager.
///
/// The secret `prod/bot/keys` is stored as a JSON object:
///   { "PRIVATE_KEY": "0x...", "FLASHBOTS_AUTH_KEY": "0x..." }
///
/// Returns Err if not in an AWS environment or if the secret doesn't exist.
async fn fetch_secret_from_aws(region: &str, secret_name: &str) -> Result<String> {
    use aws_config::BehaviorVersion;

    let region_provider = aws_config::meta::region::RegionProviderChain::default_provider()
        .or_else(aws_sdk_secretsmanager::config::Region::new(region.to_owned()));

    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(region_provider)
        .load()
        .await;

    let client = aws_sdk_secretsmanager::Client::new(&sdk_config);

    let resp = client
        .get_secret_value()
        .secret_id(secret_name)
        .send()
        .await
        .context("Secrets Manager call failed")?;

    let raw = resp
        .secret_string()
        .context("SecretString field is empty")?
        .to_owned();

    // The secret is a JSON object — parse and extract PRIVATE_KEY
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).unwrap_or(serde_json::Value::String(raw.clone()));

    // If it's a plain string (legacy), return as-is
    if let Some(s) = parsed.as_str() {
        return Ok(s.to_owned());
    }

    // Otherwise expect { "PRIVATE_KEY": "0x..." }
    parsed
        .get("PRIVATE_KEY")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
        .context("Secret JSON missing 'PRIVATE_KEY' field")
}

/// Fetch the Flashbots auth key from the same JSON secret.
pub async fn fetch_flashbots_key_from_aws(region: &str, secret_name: &str) -> Option<String> {
    use aws_config::BehaviorVersion;

    let region_provider = aws_config::meta::region::RegionProviderChain::default_provider()
        .or_else(aws_sdk_secretsmanager::config::Region::new(region.to_owned()));

    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(region_provider)
        .load()
        .await;

    let client = aws_sdk_secretsmanager::Client::new(&sdk_config);

    let resp = client
        .get_secret_value()
        .secret_id(secret_name)
        .send()
        .await
        .ok()?;

    let raw = resp.secret_string()?.to_owned();
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    parsed
        .get("FLASHBOTS_AUTH_KEY")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
}

