use std::sync::Arc;

use async_trait::async_trait;

use crate::{
    application::ports::transaction::{
        TransactionGuard, TransactionServerError, TransactionServerPort,
    },
    domain::{
        model::TransactionRequest,
        protocol::{CLIENT_ACK_OK, PROTO_ENDBLOCK, PROTO_FINALIZER, PROTO_SEPARATOR},
    },
};

#[derive(Debug, PartialEq, Eq)]
pub struct TransactionResult {
    pub status: u16,
    pub body: String,
}

impl TransactionResult {
    fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
        }
    }
}

#[async_trait]
pub trait ExecuteTransactionUseCase: Send + Sync {
    async fn execute(&self, request: TransactionRequest) -> TransactionResult;
}

pub struct TransactionService {
    server: Arc<dyn TransactionServerPort>,
    guard: Arc<dyn TransactionGuard>,
}

impl TransactionService {
    pub fn new(server: Arc<dyn TransactionServerPort>, guard: Arc<dyn TransactionGuard>) -> Self {
        Self { server, guard }
    }
}

#[async_trait]
impl ExecuteTransactionUseCase for TransactionService {
    async fn execute(&self, request: TransactionRequest) -> TransactionResult {
        let fields = [
            &request.transaction,
            &request.username,
            &request.password,
            &request.customer_id,
        ];
        if fields.iter().any(|value| {
            value.contains(PROTO_SEPARATOR)
                || value.contains(PROTO_ENDBLOCK)
                || value.contains(PROTO_FINALIZER)
        }) || self.guard.is_blocked(&request.transaction).await
        {
            return TransactionResult::new(
                400,
                "Potential SQL injection or unsafe transaction detected.",
            );
        }

        match self.server.execute(&request).await {
            Ok(reply) => parse_response(&reply),
            // Java returns a connection failure string to the parser, which
            // treats it as a response without the ERP authentication marker.
            Err(TransactionServerError::Connect) => {
                parse_response("Nao foi possivel conectar ao servidor legado.")
            }
            Err(err) => TransactionResult::new(
                500,
                format!("The request to legacy Transaction cannot be done. {err}"),
            ),
        }
    }
}

fn parse_response(reply: &str) -> TransactionResult {
    if has_legacy_error_log(reply) {
        return TransactionResult::new(
            400,
            "The command cannot be executed. Verify the command syntax",
        );
    }
    if !reply.contains("\u{00a4}bas") {
        return TransactionResult::new(400, "The ERP User/Password cannot be validated.");
    }

    let sanitized = reply
        .replace(CLIENT_ACK_OK, "")
        .replace(PROTO_FINALIZER, "")
        .replace(PROTO_ENDBLOCK, "");
    match sanitized
        .split(PROTO_SEPARATOR)
        .nth(2)
        .and_then(|result| result.split_once('?'))
    {
        Some((body, _)) => TransactionResult::new(200, body),
        None => TransactionResult::new(200, "The return cannot be parsed Invalid legacy response"),
    }
}

fn has_legacy_error_log(reply: &str) -> bool {
    reply
        .to_ascii_lowercase()
        .match_indices("erro")
        .any(|(at, _)| {
            let suffix = &reply[at + 4..];
            let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
            digits > 0
                && suffix
                    .get(digits..digits + 4)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(".log"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_legacy_transaction_responses() {
        let reply = format!(
            "{CLIENT_ACK_OK}{PROTO_SEPARATOR}\u{00a4}bas{PROTO_SEPARATOR}processed?tail{PROTO_FINALIZER}"
        );
        assert_eq!(
            parse_response(&reply),
            TransactionResult::new(200, "processed")
        );
        assert_eq!(
            parse_response("ERRO12.Log").body,
            "The command cannot be executed. Verify the command syntax"
        );
        assert_eq!(parse_response("invalid").status, 400);
        assert!(
            parse_response("\u{00a4}bas")
                .body
                .starts_with("The return cannot be parsed ")
        );
    }
}
