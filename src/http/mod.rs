//! HTTP server module — axum router with all tollgate routes.

pub mod routes;

use axum::extract::DefaultBodyLimit;
use axum::Router;
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};

/// Shared application state passed to all route handlers.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<crate::config::Config>,
    pub identity: Arc<crate::identity::MerchantIdentity>,
    pub wallet: Arc<tokio::sync::RwLock<Option<crate::wallet::wallet::TollWallet>>>,
    pub sessions: Arc<tokio::sync::Mutex<crate::session::SessionManager>>,
    pub portal: Arc<dyn crate::portal::CaptivePortal>,
    /// Shared token verifier — reuses the internal reqwest::Client across
    /// all payment requests instead of constructing one per POST /.
    pub verifier: Arc<crate::wallet::verify::TokenVerifier>,
    pub rate_limiter: Arc<crate::rate_limiter::RateLimiter>,
    /// Durable Lightning quote store — paid invoices must remain
    /// settleable across restarts (issue #9).
    pub ln_quotes: Arc<crate::lightning_quotes::QuoteStore>,
    /// The session-ticket state: a signing key and the store of ticket
    /// handles, both memory-only on purpose (Go `src/merchant/session_ticket.go`).
    /// Nothing here survives a restart, so no ticket can either.
    pub tickets: Arc<tokio::sync::Mutex<crate::session::ticket::TicketState>>,
}

/// Build the main HTTP router with all routes.
pub fn create_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route(
            "/",
            axum::routing::get(routes::discovery::handle_discovery).post(routes::pay::handle_pay),
        )
        .route("/whoami", axum::routing::get(routes::whoami::handle_whoami))
        .route(
            "/identity",
            axum::routing::get(routes::identity::handle_get_identity),
        )
        .route(
            "/identity/reveal-seed",
            axum::routing::post(routes::identity::handle_reveal_seed),
        )
        .route("/usage", axum::routing::get(routes::usage::handle_usage))
        .route(
            "/session-state",
            axum::routing::get(routes::usage::handle_session_state),
        )
        .route(
            "/balance",
            axum::routing::get(routes::balance::handle_balance),
        )
        .route(
            "/ln-invoice",
            axum::routing::post(routes::ln_invoice::handle_create_ln_invoice)
                .get(routes::ln_invoice::handle_get_ln_invoice),
        )
        // Go answers a wrong method with a JSON body on /wan-health, so the
        // handler reads the method itself instead of relying on the router.
        .route(
            "/wan-health",
            axum::routing::any(routes::wan_health::handle_wan_health),
        )
        .route(
            "/session/ticket",
            axum::routing::post(routes::session::handle_session_ticket),
        )
        .route(
            "/session/rebind",
            axum::routing::post(routes::session::handle_session_rebind),
        )
        .layer(cors)
        .layer(DefaultBodyLimit::max(1_000_000))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use axum::response::Response;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    fn test_state() -> AppState {
        let quotes_dir = tempfile::tempdir().unwrap();
        AppState {
            config: Arc::new(crate::config::Config::default()),
            identity: Arc::new(
                crate::identity::MerchantIdentity::from_privkey_hex(&"01".repeat(32)).unwrap(),
            ),
            wallet: Arc::new(tokio::sync::RwLock::new(None)),
            sessions: Arc::new(tokio::sync::Mutex::new(
                crate::session::SessionManager::new(),
            )),
            portal: Arc::new(crate::portal::NdsPortal::new()),
            verifier: Arc::new(crate::wallet::verify::TokenVerifier::new(vec![])),
            rate_limiter: Arc::new(crate::rate_limiter::RateLimiter::new(1000)),
            ln_quotes: Arc::new(crate::lightning_quotes::QuoteStore::load(quotes_dir.path())),
            tickets: Arc::new(tokio::sync::Mutex::new(
                crate::session::ticket::TicketState::new(),
            )),
        }
    }

    /// RFC 5737 documentation address: never leased and never in the ARP
    /// table, so the real resolver refuses it on any host.
    const NO_SUCH_CLIENT: &str = "192.0.2.1:4321";

    const DEVICE_UNRESOLVED: &[u8] = br#"{"status":0,"error":"We could not identify your device on the network. Reconnect to the TollGate Wi-Fi and try again.","code":"device-unresolved"}"#;

    async fn call(app: &Router, method: &str, uri: &str, peer: &str, body: &str) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
            .body(Body::from(body.to_string()))
            .unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    async fn body_of(response: Response) -> axum::body::Bytes {
        axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn wan_health_is_served_ungated_and_cross_origin_readable() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var(
            "TOLLGATE_WAN_HEALTH_PATH",
            dir.path().join("wan-health.json"),
        );
        let app = create_router(test_state());

        let request = Request::builder()
            .method("GET")
            .uri("/wan-health")
            .header("origin", "http://192.168.12.1:2050")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        let body = body_of(response).await;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["success"], true);
        assert_eq!(body["message"], "no wan-health data yet");
        std::env::remove_var("TOLLGATE_WAN_HEALTH_PATH");
    }

    #[tokio::test]
    async fn wan_health_answers_a_wrong_method_through_the_router() {
        let app = create_router(test_state());

        let response = call(&app, "POST", "/wan-health", "127.0.0.1:4000", "").await;

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()["content-type"], "application/json");
        let body = body_of(response).await;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], "method not allowed");
    }

    #[tokio::test]
    async fn session_routes_are_registered_and_post_only() {
        let app = create_router(test_state());

        for (method, uri) in [
            ("GET", "/session/ticket"),
            ("PUT", "/session/ticket"),
            ("GET", "/session/rebind"),
            ("DELETE", "/session/rebind"),
        ] {
            let response = call(&app, method, uri, "127.0.0.1:4000", "").await;
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {uri}"
            );
            assert!(
                body_of(response).await.is_empty(),
                "Go's 405 carries no body"
            );
        }

        let response = call(&app, "POST", "/session/renew", "127.0.0.1:4000", "").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn session_routes_refuse_an_unidentifiable_client_whatever_it_claims() {
        let app = create_router(test_state());

        let response = call(
            &app,
            "POST",
            "/session/ticket?mac=02:11:22:33:44:55",
            NO_SUCH_CLIENT,
            "",
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_of(response).await, DEVICE_UNRESOLVED);

        let response = call(
            &app,
            "POST",
            "/session/rebind",
            NO_SUCH_CLIENT,
            r#"{"ticket":"v1.cGF5bG9hZA.c2ln"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_of(response).await, DEVICE_UNRESOLVED);
    }
}
