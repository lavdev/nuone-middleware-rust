use std::{sync::Arc, time::Duration};

use async_trait::async_trait;

use crate::{
    application::ports::{
        proto_to_json::{ProtoToJsonError, ProtoToJsonPort},
        session::{
            BotGateway, GatewayError, SessionOperationLock, SessionOperationLockError,
            SessionRepository, SessionRepositoryError,
        },
        transfer::{FileTransferError, FileTransferPort},
    },
    domain::protocol::{CLIENT_ACK_OK, PROTO_GETFILE, PROTO_SEPARATOR},
};

pub struct UploadCommand {
    pub session_id: String,
    pub filename: String,
    pub content: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("Invalid upload request")]
    InvalidRequest,
    #[error("Invalid upload filename")]
    InvalidFilename,
    #[error("Upload exceeds configured size limit")]
    TooLarge,
    #[error("Invalid session")]
    InvalidSession,
    #[error("Session is not initialized")]
    NotInitialized,
    #[error("ERP server host is not available for upload")]
    MissingHost,
    #[error("Failed to transfer file to ERP server")]
    TransferRejected,
    #[error("ERP server rejected uploaded file")]
    FileRejected,
    #[error("ERP server did not confirm uploaded file")]
    NoAcknowledgement,
    #[error(transparent)]
    Transfer(#[from] FileTransferError),
    #[error("ERP upload confirmation failed")]
    Gateway(#[from] GatewayError),
    #[error("Could not read ERP session")]
    Repository(#[from] SessionRepositoryError),
    #[error("Could not serialize ERP session operations")]
    SessionLock(#[from] SessionOperationLockError),
    #[error("Failed to build upload response")]
    InvalidResponse,
    #[error("Failed to build upload response")]
    Translation(#[from] ProtoToJsonError),
}

#[async_trait]
pub trait UploadFileUseCase: Send + Sync {
    async fn upload(&self, command: UploadCommand) -> Result<String, UploadError>;
}

pub struct UploadFileService<P> {
    dependencies: UploadDependencies,
    proto_to_json: P,
    max_bytes: usize,
    confirmation_delay: Duration,
}

pub struct UploadDependencies {
    pub transfer: Arc<dyn FileTransferPort>,
    pub gateway: Arc<dyn BotGateway>,
    pub sessions: Arc<dyn SessionRepository>,
    pub locks: Arc<dyn SessionOperationLock>,
}

impl<P: ProtoToJsonPort> UploadFileService<P> {
    pub fn new(
        dependencies: UploadDependencies,
        proto_to_json: P,
        max_bytes: usize,
        confirmation_delay: Duration,
    ) -> Self {
        Self {
            dependencies,
            proto_to_json,
            max_bytes,
            confirmation_delay,
        }
    }
}

#[async_trait]
impl<P: ProtoToJsonPort> UploadFileUseCase for UploadFileService<P> {
    async fn upload(&self, command: UploadCommand) -> Result<String, UploadError> {
        if command.session_id.is_empty()
            || command.session_id.contains(char::is_whitespace)
            || command.session_id.contains(char::is_control)
        {
            return Err(UploadError::InvalidRequest);
        }
        let filename = normalize_filename(&command.filename)?;
        if command.content.len() > self.max_bytes {
            return Err(UploadError::TooLarge);
        }

        let session_id = command.session_id.as_str();
        let deps = &self.dependencies;
        let _guard = deps.locks.acquire(session_id).await?;
        let session = deps
            .sessions
            .find_by_id(session_id)?
            .ok_or(UploadError::InvalidSession)?;
        if !session.authenticated() || !session.initialized() {
            return Err(UploadError::NotInitialized);
        }
        session
            .server_host()
            .filter(|host| !host.trim().is_empty())
            .ok_or(UploadError::MissingHost)?;

        if deps
            .transfer
            .transfer(session_id, &filename, &command.content)
            .await?
            != "OK"
        {
            return Err(UploadError::TransferRejected);
        }

        drop(command.content);
        deps.gateway
            .send_to_session(session_id, &format!("GETFILE{PROTO_SEPARATOR}{filename}"))
            .await?;
        if !deps
            .gateway
            .receive_session(session_id)
            .await?
            .contains(PROTO_GETFILE)
        {
            return Err(UploadError::FileRejected);
        }
        deps.gateway.send_to_session(session_id, "1").await?;
        // The ERP consumes the transferred bytes before it acknowledges the session command.
        tokio::time::sleep(self.confirmation_delay).await;
        let response = deps.gateway.receive_session(session_id).await?;
        if !response.contains(CLIENT_ACK_OK) {
            return Err(UploadError::NoAcknowledgement);
        }
        Ok(self.proto_to_json.translate(&response)?)
    }
}

pub fn normalize_filename(filename: &str) -> Result<String, UploadError> {
    if filename.trim().is_empty()
        || matches!(filename.trim_end_matches(' '), "." | "..")
        || filename.contains(['/', '\\', ':'])
        || filename.contains(PROTO_SEPARATOR)
        || filename.contains(crate::domain::protocol::PROTO_FINALIZER)
        || filename.contains(crate::domain::protocol::PROTO_ENDBLOCK)
        || filename
            .chars()
            .any(|ch| ch.is_control() || (ch.is_whitespace() && ch != ' '))
    {
        return Err(UploadError::InvalidFilename);
    }
    Ok(filename.replace(' ', "_"))
}
