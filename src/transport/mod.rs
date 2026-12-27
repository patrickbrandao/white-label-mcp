//! Rotas HTTP, Streamable HTTP, HTTP+SSE e sessões antigas. Dono das sessões e
//! das conexões.

pub mod server;

use axum::{Router, routing::get};

use crate::observability::health;

/// Rotas da porta principal.
pub fn router() -> Router {
    Router::new().route("/healthz", get(health::healthz))
}
