use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::{sleep, timeout},
};

use crate::{
    application::ports::transfer::{FileTransferError, FileTransferPort},
    domain::protocol::{decode_proto_text, encode_proto_text},
};

use super::{TcpBotGateway, TcpCommunication};

pub(crate) const FILE_FINALIZER: &[u8] = b"HTTPEAS/";
const MAX_UPLOAD_REPLY: usize = 64 * 1024;

pub struct LegacyFileTransfer {
    tcp: Arc<TcpCommunication>,
    gateway: Arc<TcpBotGateway>,
    port: u16,
    processing_delay: Duration,
}

impl LegacyFileTransfer {
    pub fn new(
        tcp: Arc<TcpCommunication>,
        gateway: Arc<TcpBotGateway>,
        port: u16,
        processing_delay: Duration,
    ) -> Self {
        Self {
            tcp,
            gateway,
            port,
            processing_delay,
        }
    }

    async fn send_upload<W: AsyncWrite + Unpin>(
        &self,
        stream: &mut W,
        header: &str,
        content: &[u8],
    ) -> Result<(), FileTransferError> {
        let encrypted = self.tcp.crypto.apply_tcp_xor(&encode_proto_text(header));
        timeout(self.tcp.settings.socket_timeout, async {
            stream.write_all(&encrypted).await?;
            stream.write_all(content).await?;
            stream.write_all(FILE_FINALIZER).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| FileTransferError::Network)?
        .map_err(|_| FileTransferError::Network)
    }

    async fn read_upload_reply<R: AsyncRead + Unpin>(
        &self,
        stream: &mut R,
    ) -> Result<String, FileTransferError> {
        let mut response = Vec::new();
        let mut buffer = [0; 4096];
        timeout(self.tcp.settings.socket_timeout, async {
            loop {
                let count = stream
                    .read(&mut buffer)
                    .await
                    .map_err(|_| FileTransferError::Network)?;
                if count == 0 {
                    return Err(FileTransferError::UnexpectedEof);
                }
                let scan_from = response.len().saturating_sub(FILE_FINALIZER.len() - 1);
                response.extend(self.tcp.crypto.apply_tcp_xor(&buffer[..count]));
                if let Some(at) = response[scan_from..]
                    .windows(FILE_FINALIZER.len())
                    .position(|part| part == FILE_FINALIZER)
                {
                    let end = scan_from + at;
                    if end > MAX_UPLOAD_REPLY {
                        return Err(FileTransferError::Network);
                    }
                    return Ok(decode_proto_text(&response[..end]));
                }
                if response.len() > MAX_UPLOAD_REPLY + FILE_FINALIZER.len() - 1 {
                    return Err(FileTransferError::Network);
                }
            }
        })
        .await
        .map_err(|_| FileTransferError::Network)?
    }
}

#[async_trait]
impl FileTransferPort for LegacyFileTransfer {
    async fn transfer(
        &self,

        session_id: &str,
        filename: &str,
        content: &[u8],
    ) -> Result<String, FileTransferError> {
        let mut destination = self
            .gateway
            .session_peer(session_id)
            .await
            .map_err(|_| FileTransferError::Network)?;
        destination.set_port(self.port);
        let mut stream = self
            .tcp
            .connect(destination)
            .await
            .map_err(|_| FileTransferError::Network)?;
        self.send_upload(
            &mut stream,
            &format!("SENDFILE {filename} {session_id} "),
            content,
        )
        .await?;
        sleep(self.processing_delay).await;
        self.read_upload_reply(&mut stream).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{
        crypto::CryptoAdapter, protocol::DeflatePackerAdapter, tcp::TcpSettings,
    };

    fn adapter() -> LegacyFileTransfer {
        let tcp = Arc::new(TcpCommunication::new(
            Arc::new(CryptoAdapter::new("1234567890123456")),
            Arc::new(DeflatePackerAdapter),
            TcpSettings {
                socket_timeout: Duration::from_millis(50),
                ..TcpSettings::default()
            },
        ));
        LegacyFileTransfer::new(
            tcp.clone(),
            Arc::new(TcpBotGateway::new(tcp)),
            4081,
            Duration::ZERO,
        )
    }

    #[tokio::test]
    async fn upload_preserves_binary_content_and_plain_finalizer() {
        let adapter = adapter();
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let content = [0, 255, 10, 20, 30, 40];
        let header = b"SENDFILE table.csv D574 ";
        adapter
            .send_upload(&mut writer, "SENDFILE table.csv D574 ", &content)
            .await
            .unwrap();
        let expected: Vec<u8> = header
            .iter()
            .map(|byte| byte ^ 69)
            .chain(content)
            .chain(FILE_FINALIZER.iter().copied())
            .collect();
        let mut actual = vec![0; expected.len()];
        reader.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn upload_reads_split_finalizer_and_reports_early_eof_and_timeout() {
        let adapter = adapter();
        let (mut writer, mut reader) = tokio::io::duplex(3);
        let encrypted: Vec<u8> = b"OKHTTPEAS/".iter().map(|byte| byte ^ 69).collect();
        let (sent, response) = tokio::join!(
            writer.write_all(&encrypted),
            adapter.read_upload_reply(&mut reader),
        );
        sent.unwrap();
        assert_eq!(response.unwrap(), "OK");
        assert!(matches!(
            adapter.read_upload_reply(&mut reader).await,
            Err(FileTransferError::Network)
        ));
        drop(writer);
        assert!(matches!(
            adapter.read_upload_reply(&mut reader).await,
            Err(FileTransferError::UnexpectedEof)
        ));
    }
}
