use async_trait::async_trait;

use crate::error::AppError;

pub mod embedded;
pub mod nds;
pub mod redirect_server;

#[cfg(feature = "embedded-portal")]
pub mod nft_manager;

pub use nds::NdsPortal;

/// What the gate says about one client (Go `valve.ClientState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientState {
    /// The gate lists the address.
    pub registered: bool,
    /// The gate lists the address as authenticated.
    pub authenticated: bool,
}

#[async_trait]
pub trait CaptivePortal: Send + Sync {
    async fn grant_access(&self, mac: &str) -> Result<(), AppError>;
    async fn revoke_access(&self, mac: &str) -> Result<(), AppError>;
    async fn poll_usage(&self, mac: &str) -> Result<(u64, u64), AppError>;
    async fn is_authenticated(&self, mac: &str) -> bool;
    /// Ask the gate about a client without changing anything (Go
    /// `valve.CheckClientState`). An `Err` means the gate could not answer,
    /// which is not the same as "not registered": a caller that fails open on
    /// an unanswerable gate says so where it does. The default is a portal
    /// that cannot answer.
    async fn client_state(&self, _mac: &str) -> Result<ClientState, AppError> {
        Err(AppError::Internal(
            "this portal cannot report a client's state".to_string(),
        ))
    }
}
