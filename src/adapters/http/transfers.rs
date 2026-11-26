use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::{
    application::{
        ports::{crypto::CryptoPort, download::DownloadError},
        use_cases::{
            download::DownloadUseCase,
            transaction::ExecuteTransactionUseCase,
            upload_file::{UploadCommand, UploadError, UploadFileUseCase, normalize_filename},
        },
    },
    domain::model::TransactionRequest,
};

use super::{HttpError, crypto_error, is_plain_text, session_id_alias};

const FILE_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Clone)]
pub struct TransferState {
    pub crypto: Arc<dyn CryptoPort>,
    pub upload: Arc<dyn UploadFileUseCase>,
    pub download: Arc<dyn DownloadUseCase>,
    pub transaction: Arc<dyn ExecuteTransactionUseCase>,
    pub development_mode: bool,
    pub max_upload_bytes: usize,
}

pub fn transfer_router(state: TransferState) -> Router {
    // Allow inner file Base64 and outer AES/Base64, plus JSON and block padding.
    let upload_body_limit =
        base64_limit(base64_limit(state.max_upload_bytes).saturating_add(64 * 1024));
    Router::new()
        .route(
            "/upload",
            post(upload).layer(DefaultBodyLimit::max(upload_body_limit)),
        )
        .route("/api/v1/download", get(download))
        .route("/transaction", post(transaction))
        .with_state(state)
}

fn base64_limit(bytes: usize) -> usize {
    bytes.div_ceil(3).saturating_mul(4)
}

async fn upload(State(state): State<TransferState>, headers: HeaderMap, body: String) -> Response {
    if !is_plain_text(&headers) {
        return HttpError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "415",
            "Content-Type must be text/plain",
        )
        .into_response();
    }
    if body.trim().is_empty() {
        return upload_error(UploadError::InvalidRequest).into_response();
    }
    let plaintext = match state.crypto.decrypt_http_body(&body) {
        Ok(plaintext) => plaintext,
        Err(error) => return crypto_error(error).into_response(),
    };
    drop(body);
    let command = match parse_upload(&plaintext, state.max_upload_bytes) {
        Ok(command) => command,
        Err(error) => return upload_error(error).into_response(),
    };
    drop(plaintext);
    // Keep the decoded Base64 and the decrypted request out of logs.
    if state.development_mode {
        tracing::info!(target: "nuone::http_payload", operation = "upload",
            direction = "gateway-to-middleware", session_id = %command.session_id,
            content_bytes = command.content.len(), "HTTP upload metadata");
    }
    match state.upload.upload(command).await {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(payload) => {
                if state.development_mode {
                    tracing::info!(target: "nuone::http_payload", operation = "upload",
                        direction = "middleware-to-gateway",
                        payload = %super::sanitize_payload(&payload), "HTTP endpoint payload");
                }
                Json(payload).into_response()
            }
            Err(_) => upload_error(UploadError::InvalidResponse).into_response(),
        },
        Err(error) => upload_error(error).into_response(),
    }
}

fn parse_upload(body: &str, max_bytes: usize) -> Result<UploadCommand, UploadError> {
    let request: Value = serde_json::from_str(body).map_err(|_| UploadError::InvalidRequest)?;
    let session_id = session_id_alias(&request).ok_or(UploadError::InvalidRequest)?;
    let file = &request["command"]["GetFile"]["files"][0];
    let filename = file["filename"]
        .as_str()
        .ok_or(UploadError::InvalidFilename)?;
    normalize_filename(filename)?;
    let encoded = file["content"]
        .as_str()
        .ok_or(UploadError::InvalidRequest)?;
    if encoded.len() > base64_limit(max_bytes) {
        return Err(UploadError::TooLarge);
    }
    let content = FILE_BASE64
        .decode(encoded)
        .map_err(|_| UploadError::InvalidRequest)?;
    if content.len() > max_bytes {
        return Err(UploadError::TooLarge);
    }
    Ok(UploadCommand {
        session_id: session_id.to_owned(),
        filename: filename.to_owned(),
        content,
    })
}

fn upload_error(error: UploadError) -> HttpError {
    use UploadError as E;
    let (status, code) = match error {
        E::InvalidRequest | E::InvalidFilename | E::InvalidSession | E::NotInitialized => {
            (StatusCode::BAD_REQUEST, "400")
        }
        E::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "413"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "500"),
    };
    HttpError::new(status, code, error.to_string())
}

#[derive(Deserialize)]
struct DownloadQuery {
    ticket: String,
    token: String,
    open: Option<String>,
}

async fn download(
    State(state): State<TransferState>,
    Query(query): Query<DownloadQuery>,
) -> Response {
    let open = match query
        .open
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "true" | "on" | "yes" | "1" => true,
        "" | "false" | "off" | "no" | "0" => false,
        _ => return (StatusCode::BAD_REQUEST, "Invalid open flag").into_response(),
    };
    let file = match state.download.find(&query.ticket, &query.token).await {
        Ok(file) => file,
        Err(error) => return download_error(error).into_response(),
    };
    let mime = mime_guess::from_path(&file.filename).first_or_octet_stream();
    let disposition = content_disposition(&file.filename, open);
    let stream = ReaderStream::new(tokio::fs::File::from_std(file.file).take(file.length));
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CONTENT_LENGTH, file.length)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if matches!(
        mime.essence_str(),
        "text/html" | "application/xhtml+xml" | "image/svg+xml"
    ) {
        response = response.header(header::CONTENT_SECURITY_POLICY, "sandbox");
    }
    response
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| HttpError::internal().into_response())
}

fn content_disposition(filename: &str, open: bool) -> String {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let inline = open
        && matches!(
            extension.as_deref(),
            Some("jpg" | "png" | "txt" | "pdf" | "doc" | "docx" | "htm" | "html")
        );
    let fallback: String = filename
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && !matches!(ch, '"' | '\\') || ch == ' ' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let disposition = if inline { "inline" } else { "attachment" };
    if filename == fallback {
        if inline {
            format!("inline; \"{fallback}\"")
        } else {
            format!("attachment; filename=\"{fallback}\"")
        }
    } else {
        let encoded = utf8_percent_encode(filename, NON_ALPHANUMERIC);
        format!("{disposition}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
    }
}

pub(super) fn download_error(error: DownloadError) -> HttpError {
    use DownloadError as E;
    let (status, code) = match error {
        E::InvalidTicket | E::InvalidPath | E::ForbiddenDestination => {
            (StatusCode::BAD_REQUEST, "400")
        }
        E::Unauthorized => (StatusCode::UNAUTHORIZED, "401"),
        E::TicketNotFound | E::FileNotFound | E::RemoteNotFound => (StatusCode::NOT_FOUND, "404"),
        // Mirrors MiddlewareExceptionHandler from the Java middleware.
        E::TooLarge => (StatusCode::INTERNAL_SERVER_ERROR, "413"),
        E::RemoteStatus => (StatusCode::INTERNAL_SERVER_ERROR, "502"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "500"),
    };
    HttpError::new(status, code, error.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransactionBody {
    transaction: String,
    username: String,
    password: String,
    customer_id: String,
}

async fn transaction(
    State(state): State<TransferState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !is_plain_text(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "The request body is empty.").into_response();
    }
    let request = state
        .crypto
        .decrypt_http_body(&body)
        .ok()
        .and_then(|decrypted| serde_json::from_str::<TransactionBody>(&decrypted).ok());
    let Some(request) = request else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The request to legacy Transaction cannot be done. Invalid transaction request",
        )
            .into_response();
    };
    let result = state
        .transaction
        .execute(TransactionRequest {
            transaction: request.transaction,
            username: request.username,
            password: request.password,
            customer_id: request.customer_id,
        })
        .await;
    let status = StatusCode::from_u16(result.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if state.development_mode {
        tracing::info!(target: "nuone::http_payload", operation = "transaction", %status, "HTTP transaction completed");
    }
    (status, result.body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_both_upload_session_aliases_and_rejects_paths_and_size_overflow() {
        for alias in ["sessionID", "sessionId"] {
            let body = json!({
                (alias): "session", "command": {"GetFile": {"files": [
                    {"filename": "test file.bin", "content": "AP8Q"}
                ]}}
            });
            let upload = parse_upload(&body.to_string(), 3).unwrap();
            assert_eq!(upload.session_id, "session");
            assert_eq!(upload.content, [0, 255, 16]);
            assert!(matches!(
                parse_upload(&body.to_string(), 2),
                Err(UploadError::TooLarge)
            ));
        }
        let body = json!({ "sessionId": "s", "command": {"GetFile": {"files": [
            {"filename": "..\\secret.bin", "content": "AA"}
        ]}}});
        assert!(matches!(
            parse_upload(&body.to_string(), 5),
            Err(UploadError::InvalidFilename)
        ));
    }
}
