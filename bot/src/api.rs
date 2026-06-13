use crate::metrics::{BotMetrics, load_transactions};
use axum::{
    routing::{get, post},
    Json, Router,
    extract::State,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};

#[derive(Serialize)]
pub struct StatsResponse {
    pub status: String,
    pub sandwich_mode: String,
    pub solver_mode: String,
    // Arb / Sandwich shared counters (deprecating sandwich part from here)
    pub opportunities_found: u64,
    pub simulations_run: u64,
    pub bundles_submitted: u64,
    pub expected_profit_wei: String,
    pub bundles_included: u64,
    pub gas_spent_wei: String,
    // Intent Solver (Engine III) dedicated counters
    pub intents_seen: u64,
    pub intents_fillable: u64,
    pub fills_sent: u64,
    pub fills_included: u64,
    pub intent_profit_wei: String,
    // Sandwich MEV (Engine II) dedicated counters
    pub sand_opportunities: u64,
    pub sand_simulations: u64,
    pub sand_bundles: u64,
    pub sand_included: u64,
    pub sand_profit_wei: String,
}

#[derive(Clone)]
pub struct ApiState {
    pub metrics: Arc<BotMetrics>,
    pub sandwich_mode: String,
    pub solver_mode: String,
}

pub async fn start_api_server(metrics: Arc<BotMetrics>, sandwich_mode: String, solver_mode: String) {
    let state = ApiState { metrics, sandwich_mode, solver_mode };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = Router::new()
        .route("/api/stats", get(get_stats))
        .route("/api/logs", get(get_logs))
        .route("/api/transactions", get(get_transactions))
        .route("/api/withdraw", post(post_withdraw))
        .with_state(state)
        .layer(cors);

    let port = std::env::var("API_PORT").unwrap_or_else(|_| "3030".to_string());
    let bind_addr = format!("0.0.0.0:{}", port);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await.unwrap();
    tracing::info!("API Server listening on http://{}", bind_addr);
    axum::serve(listener, app).await.unwrap();
}

async fn get_stats(State(state): State<ApiState>) -> Json<StatsResponse> {
    use std::sync::atomic::Ordering;
    let metrics = state.metrics;
    Json(StatsResponse {
        status: "online".to_string(),
        sandwich_mode: state.sandwich_mode,
        solver_mode: state.solver_mode,
        opportunities_found: metrics.opportunities_found.load(Ordering::Relaxed),
        simulations_run: metrics.simulations_passed.load(Ordering::Relaxed),
        bundles_submitted: metrics.bundles_submitted.load(Ordering::Relaxed),
        expected_profit_wei: metrics.net_profit_wei.load(Ordering::Relaxed).to_string(),
        bundles_included: metrics.tx_included.load(Ordering::Relaxed),
        gas_spent_wei: metrics.gas_spent_wei.load(Ordering::Relaxed).to_string(),
        // Intent Solver fields
        intents_seen:      metrics.intents_seen.load(Ordering::Relaxed),
        intents_fillable:  metrics.intents_fillable.load(Ordering::Relaxed),
        fills_sent:        metrics.fills_sent.load(Ordering::Relaxed),
        fills_included:    metrics.fills_included.load(Ordering::Relaxed),
        intent_profit_wei: metrics.intent_profit_wei.load(Ordering::Relaxed).to_string(),
        // Sandwich MEV fields
        sand_opportunities: metrics.sand_opportunities.load(Ordering::Relaxed),
        sand_simulations:   metrics.sand_simulations.load(Ordering::Relaxed),
        sand_bundles:       metrics.sand_bundles.load(Ordering::Relaxed),
        sand_included:      metrics.sand_included.load(Ordering::Relaxed),
        sand_profit_wei:    metrics.sand_profit_wei.load(Ordering::Relaxed).to_string(),
    })
}

async fn get_logs() -> String {
    let svc = std::env::var("SERVICE_NAME").unwrap_or_else(|_| "arb-bot".to_string());
    let output = std::process::Command::new("journalctl")
        .args(&["-u", &svc, "-n", "200", "--no-pager"])
        .output();
        
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Err(e) => format!("Error fetching logs: {}", e),
    }
}

async fn get_transactions() -> String {
    match load_transactions() {
        Ok(data) => data,
        Err(e) => format!("{{\"error\":\"{}\"}}", e),
    }
}

#[derive(Deserialize)]
pub struct WithdrawRequest {
    pub contract: String,
    pub token: String,
}

#[derive(Serialize)]
pub struct WithdrawResponse {
    pub success: bool,
    pub tx_hash: Option<String>,
    pub error: Option<String>,
}

async fn post_withdraw(Json(payload): Json<WithdrawRequest>) -> Json<WithdrawResponse> {
    match crate::sweeper::manual_sweep(&payload.contract, &payload.token).await {
        Ok(hash) => Json(WithdrawResponse {
            success: true,
            tx_hash: Some(hash),
            error: None,
        }),
        Err(e) => Json(WithdrawResponse {
            success: false,
            tx_hash: None,
            error: Some(e),
        })
    }
}
