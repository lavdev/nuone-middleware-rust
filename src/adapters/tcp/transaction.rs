use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Mutex,
    time::sleep,
};

use crate::{
    application::ports::transaction::{TransactionServerError, TransactionServerPort},
    domain::model::TransactionRequest,
};

use super::TcpCommunication;

const MAX_TRANSACTION_RESPONSE: usize = 10 * 1024 * 1024;

pub struct TcpTransactionServer {
    tcp: Arc<TcpCommunication>,
    host: String,
    port: u16,
    delay: Duration,
    operations: Mutex<()>,
}

impl TcpTransactionServer {
    pub fn new(tcp: Arc<TcpCommunication>, host: String, port: u16, delay: Duration) -> Self {
        Self {
            tcp,
            host,
            port,
            delay,
            operations: Mutex::new(()),
        }
    }

    async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        request: &TransactionRequest,
    ) -> Result<String, TransactionServerError> {
        let message = self.tcp.build_handshake_message(&request.to_proto());
        self.tcp
            .send(stream, &message)
            .await
            .map_err(|_| TransactionServerError::Exchange)?;
        sleep(self.delay).await;
        tokio::time::timeout(
            self.tcp.settings.socket_timeout,
            self.tcp.receive_limited(stream, MAX_TRANSACTION_RESPONSE),
        )
        .await
        .map_err(|_| TransactionServerError::Exchange)?
        .map_err(|_| TransactionServerError::Exchange)
    }
}

#[async_trait]
impl TransactionServerPort for TcpTransactionServer {
    async fn execute(
        &self,
        request: &TransactionRequest,
    ) -> Result<String, TransactionServerError> {
        let _operation = self.operations.lock().await;
        let mut stream = self
            .tcp
            .connect((self.host.as_str(), self.port))
            .await
            .map_err(|_| TransactionServerError::Connect)?;
        self.exchange(&mut stream, request).await
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use crate::{
        adapters::{crypto::CryptoAdapter, protocol::DeflatePackerAdapter, tcp::TcpSettings},
        domain::protocol::{CLIENT_ACK_OK, PROTO_FINALIZER, PROTO_SEPARATOR, encode_proto_text},
    };

    use super::*;

    #[tokio::test]
    async fn sends_latin1_handshake_with_xor_and_reads_the_erp_reply() {
        let tcp = Arc::new(TcpCommunication::new(
            Arc::new(CryptoAdapter::new("1234567890123456")),
            Arc::new(DeflatePackerAdapter),
            TcpSettings::default(),
        ));
        let server = TcpTransactionServer::new(tcp, "127.0.0.1".into(), 1, Duration::ZERO);
        let request = TransactionRequest {
            transaction: "PAYMENT".into(),
            customer_id: "tenant".into(),
            username: "user".into(),
            password: "pass".into(),
        };
        let (mut client, mut erp) = duplex(256);
        let reply = format!(
            "{CLIENT_ACK_OK}{PROTO_SEPARATOR}\u{00a4}bas{PROTO_SEPARATOR}OK?tail{PROTO_FINALIZER}"
        );
        let mock = async {
            let expected = [
                "XONGAS",
                "?0",
                "\u{00a4}TS",
                "tenant",
                "user",
                "pass",
                "0",
                "90",
                "PAYMENT",
            ]
            .join(PROTO_SEPARATOR)
                + PROTO_FINALIZER;
            let expected: Vec<_> = encode_proto_text(&expected)
                .into_iter()
                .map(|byte| byte ^ 69)
                .collect();
            let mut wire = vec![0; expected.len()];
            erp.read_exact(&mut wire).await.unwrap();
            assert_eq!(wire, expected);
            let encoded: Vec<_> = encode_proto_text(&reply)
                .into_iter()
                .map(|byte| byte ^ 69)
                .collect();
            erp.write_all(&encoded).await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(server.exchange(&mut client, &request), mock)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), reply);
    }
}
