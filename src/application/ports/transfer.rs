use async_trait::async_trait;

#[derive(Debug, thiserror::Error)]
pub enum FileTransferError {
    #[error("Failed to transfer file to ERP server")]
    Network,
    #[error("ERP file transfer response ended unexpectedly")]
    UnexpectedEof,
}

#[async_trait]
pub trait FileTransferPort: Send + Sync {
    async fn transfer(
        &self,

        session_id: &str,
        filename: &str,
        content: &[u8],
    ) -> Result<String, FileTransferError>;
}
