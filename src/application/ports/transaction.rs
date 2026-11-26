use async_trait::async_trait;

use crate::domain::model::TransactionRequest;

#[derive(Debug, thiserror::Error)]
pub enum TransactionServerError {
    #[error("Nao foi possivel conectar ao servidor legado.")]
    Connect,
    #[error("Failed to execute legacy transaction")]
    Exchange,
}

#[async_trait]
pub trait TransactionServerPort: Send + Sync {
    async fn execute(&self, request: &TransactionRequest)
    -> Result<String, TransactionServerError>;
}

#[async_trait]
pub trait TransactionGuard: Send + Sync {
    async fn is_blocked(&self, transaction: &str) -> bool;
}
