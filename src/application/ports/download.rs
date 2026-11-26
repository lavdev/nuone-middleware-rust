use std::{
    fs::File,
    path::{Path, PathBuf},
};

use async_trait::async_trait;

use crate::domain::model::Session;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DownloadKind {
    File,
    Image,
}

pub struct DownloadRequest<'a> {
    pub remote_path: &'a str,
    pub real_filename: Option<&'a str>,
    pub kind: DownloadKind,
}

pub struct DownloadFile {
    pub filename: String,
    pub length: u64,
    pub file: File,
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("Invalid download ticket")]
    InvalidTicket,
    #[error("Unauthorized download token")]
    Unauthorized,
    #[error("Download ticket not found")]
    TicketNotFound,
    #[error("Download file not found")]
    FileNotFound,
    #[error("ERP file not found")]
    RemoteNotFound,
    #[error("Invalid download path")]
    InvalidPath,
    #[error("Remote download destination is not allowed")]
    ForbiddenDestination,
    #[error("Remote download exceeds configured size limit")]
    TooLarge,
    #[error("Remote download failed")]
    RemoteStatus,
    #[error("Failed to download file from ERP server")]
    Network,
    #[error("Failed to unpack downloaded file")]
    Unpack,
    #[error("Failed to access download storage")]
    Storage,
    #[error("Failed to access download tickets")]
    Repository,
    #[error("Failed to materialize download links")]
    InvalidResponse,
}

#[async_trait]
pub trait DownloadStorage: Send + Sync {
    async fn download(
        &self,
        session: &Session,
        request: DownloadRequest<'_>,
    ) -> Result<PathBuf, DownloadError>;
    async fn open(&self, path: PathBuf) -> Result<DownloadFile, DownloadError>;
    fn mime_type(&self, filename: &str) -> String;
}

#[async_trait]
pub trait TicketRepository: Send + Sync {
    async fn get_or_create(&self, session_id: &str, path: &Path) -> Result<String, DownloadError>;
    async fn find_path(&self, uuid: &str) -> Result<Option<PathBuf>, DownloadError>;
}
