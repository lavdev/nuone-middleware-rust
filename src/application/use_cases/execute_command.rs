//! Executes a client command against an initialized ERP session.

use std::sync::Arc;

use async_trait::async_trait;

use crate::{
    application::ports::{
        download::DownloadError,
        json_to_proto::{JsonToProtoError, JsonToProtoPort},
        proto_to_json::{ProtoToJsonError, ProtoToJsonPort},
        session::{
            BotGateway, GatewayError, SessionOperationLock, SessionOperationLockError,
            SessionRepository, SessionRepositoryError,
        },
    },
    application::use_cases::{
        download::MaterializeDownloadLinks,
        session_lifecycle::{DisconnectSessionUseCase, SessionLifecycleError},
    },
    domain::protocol::CLIENT_ACK_OK,
};

#[derive(Clone, Debug)]
pub struct ExecuteCommand {
    pub session_id: String,
    pub command_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecuteCommandResult {
    pub session_id: String,
    pub raw_response: String,
    pub content_json: String,
    pub ack_ok: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecuteCommandError {
    #[error("Invalid command request")]
    InvalidRequest,
    #[error("Invalid session")]
    InvalidSession,
    #[error("Session is not initialized")]
    NotInitialized,
    #[error("command translation failed")]
    JsonToProto(#[from] JsonToProtoError),
    #[error("ERP command operation failed")]
    Gateway(#[from] GatewayError),
    #[error("session state could not be read")]
    Repository(#[from] SessionRepositoryError),
    #[error("session operation could not be serialized")]
    SessionLock(#[from] SessionOperationLockError),
    #[error("ERP response could not be translated")]
    ProtoToJson(#[from] ProtoToJsonError),
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error("unsupported command cleanup failed")]
    Disconnect(#[from] SessionLifecycleError),
}

#[async_trait]
pub trait ExecuteCommandUseCase: Send + Sync {
    async fn execute(
        &self,
        command: ExecuteCommand,
    ) -> Result<ExecuteCommandResult, ExecuteCommandError>;
}

pub struct ExecuteCommandService<G, S, L, J, P, D> {
    gateway: G,
    sessions: S,
    locks: L,
    json_to_proto: J,
    proto_to_json: P,
    disconnect: D,
    downloads: Arc<dyn MaterializeDownloadLinks>,
}

impl<G, S, L, J, P, D> ExecuteCommandService<G, S, L, J, P, D> {
    pub fn new(
        gateway: G,
        sessions: S,
        locks: L,
        json_to_proto: J,
        proto_to_json: P,
        disconnect: D,
        downloads: Arc<dyn MaterializeDownloadLinks>,
    ) -> Self {
        Self {
            gateway,
            sessions,
            locks,
            json_to_proto,
            proto_to_json,
            disconnect,
            downloads,
        }
    }
}

#[async_trait]
impl<G, S, L, J, P, D> ExecuteCommandUseCase for ExecuteCommandService<G, S, L, J, P, D>
where
    G: BotGateway,
    S: SessionRepository,
    L: SessionOperationLock,
    J: JsonToProtoPort,
    P: ProtoToJsonPort,
    D: DisconnectSessionUseCase,
{
    async fn execute(
        &self,
        command: ExecuteCommand,
    ) -> Result<ExecuteCommandResult, ExecuteCommandError> {
        if command.session_id.trim().is_empty() {
            return Err(ExecuteCommandError::InvalidRequest);
        }
        let session = self
            .sessions
            .find_by_id(&command.session_id)?
            .ok_or(ExecuteCommandError::InvalidSession)?;
        if !session.authenticated() || !session.initialized() {
            return Err(ExecuteCommandError::NotInitialized);
        }

        let _session_guard = self.locks.acquire(&command.session_id).await?;
        let proto = match self.json_to_proto.translate(&command.command_json) {
            Ok(proto) => proto,
            Err(error @ JsonToProtoError::UnsupportedCommand) => {
                // The Java service closes the session when the command root is unsupported.
                // Keep the original translation error as the client-visible result.
                let _ = self.disconnect.disconnect(&command.session_id, false).await;
                return Err(ExecuteCommandError::JsonToProto(error));
            }
            Err(error) => return Err(ExecuteCommandError::JsonToProto(error)),
        };

        self.gateway
            .send_to_session(&command.session_id, &proto)
            .await?;
        let raw_response = self.gateway.receive_session(&command.session_id).await?;
        let ack_ok = raw_response.contains(CLIENT_ACK_OK);
        let content_json = self.proto_to_json.translate(&raw_response)?;
        let content_json = self
            .downloads
            .materialize(&session, &raw_response, content_json)
            .await?;

        Ok(ExecuteCommandResult {
            session_id: command.session_id,
            raw_response,
            content_json,
            ack_ok,
        })
    }
}
