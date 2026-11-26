use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use nuone_middleware::{
    adapters::{
        crypto::CryptoAdapter,
        http::{TransferState, transfer_router},
        persistence::{
            FileTransactionGuard, InMemorySessionOperationLock, InMemorySessionRepository,
            SqliteTicketRepository,
        },
        protocol::{DeflatePackerAdapter, JsonToProtoAdapter, ProtoToJsonAdapter},
        tcp::{
            DownloadStorageSettings, LegacyDownloadStorage, LegacyFileTransfer, LegacyPingAgent,
            LegacyPingConfig, TcpBotGateway, TcpCommunication, TcpSettings, TcpTransactionServer,
        },
    },
    application::{
        ports::{
            crypto::CryptoPort,
            download::TicketRepository,
            session::{BotGateway, SessionRepository},
        },
        use_cases::{
            download::{DownloadService, MaterializeDownloadLinks},
            execute_command::{ExecuteCommand, ExecuteCommandService, ExecuteCommandUseCase},
            session_lifecycle::SessionLifecycleService,
            transaction::TransactionService,
            upload_file::{UploadDependencies, UploadFileService},
        },
    },
    domain::{
        model::Session,
        protocol::{
            CLIENT_ACK_OK, PROTO_ADD_HIPERLINK, PROTO_ENDBLOCK, PROTO_EVENT_FILE_TRANSFER,
            PROTO_EVENT_START_BROWSER, PROTO_FINALIZER, PROTO_GETFILE, PROTO_SEPARATOR,
            decode_proto_text, encode_proto_text,
        },
    },
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tower::ServiceExt;

const PEER_TIMEOUT: Duration = Duration::from_secs(3);
const HOST: &str = "127.0.0.1";
const SESSION: &str = "D574";
const FILE: &[u8] = b"\x00\xff\x10\x0b";

struct Fixture {
    directory: tempfile::TempDir,
    router: Router,
    gateway: Arc<TcpBotGateway>,
    sessions: Arc<InMemorySessionRepository>,
    downloads: Arc<DownloadService>,
    tickets: Arc<SqliteTicketRepository>,
    execute: Arc<dyn ExecuteCommandUseCase>,
    crypto: Arc<CryptoAdapter>,
}

impl Fixture {
    fn new(file_port: u16, transaction_port: u16) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let denylist = path.join("blocked-events.json");
        std::fs::write(&denylist, r#"{"eventsNotAllowed":["select"]}"#).unwrap();
        let crypto = Arc::new(CryptoAdapter::new("1234567890123456"));
        let tcp = Arc::new(TcpCommunication::new(
            crypto.clone(),
            Arc::new(DeflatePackerAdapter),
            TcpSettings {
                socket_timeout: PEER_TIMEOUT,
                ..TcpSettings::default()
            },
        ));
        let gateway = Arc::new(TcpBotGateway::new(tcp.clone()));
        let sessions = Arc::new(InMemorySessionRepository::default());
        let tickets = Arc::new(SqliteTicketRepository::open(&path.join("tickets.sqlite")).unwrap());
        let downloads = Arc::new(DownloadService::new(
            Arc::new(
                LegacyDownloadStorage::new(
                    tcp.clone(),
                    gateway.clone(),
                    DownloadStorageSettings {
                        file_cache: path.join("files"),
                        image_cache: path.join("images"),
                        max_bytes: 64,
                        port: file_port,
                        nuone_service: false,
                        xor_key: 69,
                    },
                )
                .unwrap(),
            ),
            tickets.clone(),
            || (25, 11),
        ));
        let locks = Arc::new(InMemorySessionOperationLock::default());
        let disconnect = Arc::new(SessionLifecycleService::new(
            gateway.clone(),
            sessions.clone(),
            Arc::new(LegacyPingAgent::new(LegacyPingConfig::default())),
        ));
        let execute = Arc::new(ExecuteCommandService::new(
            gateway.clone(),
            sessions.clone(),
            locks.clone(),
            JsonToProtoAdapter,
            ProtoToJsonAdapter,
            disconnect,
            downloads.clone(),
        ));
        let router = transfer_router(TransferState {
            crypto: crypto.clone(),
            download: downloads.clone(),
            upload: Arc::new(UploadFileService::new(
                UploadDependencies {
                    transfer: Arc::new(LegacyFileTransfer::new(
                        tcp.clone(),
                        gateway.clone(),
                        file_port,
                        Duration::ZERO,
                    )),
                    gateway: gateway.clone(),
                    sessions: sessions.clone(),
                    locks,
                },
                ProtoToJsonAdapter,
                64,
                Duration::ZERO,
            )),
            transaction: Arc::new(TransactionService::new(
                Arc::new(TcpTransactionServer::new(
                    tcp,
                    HOST.to_owned(),
                    transaction_port,
                    Duration::ZERO,
                )),
                Arc::new(FileTransactionGuard(denylist)),
            )),
            development_mode: false,
            max_upload_bytes: 64,
        });
        Self {
            directory,
            router,
            gateway,
            sessions,
            downloads,
            tickets,
            execute,
            crypto,
        }
    }

    async fn interactive_session(&self) -> (Session, TcpStream) {
        let listener = TcpListener::bind((HOST, 0)).await.unwrap();
        let connection = self
            .gateway
            .connect(HOST, listener.local_addr().unwrap().port())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        self.gateway
            .bind_session(&connection, SESSION)
            .await
            .unwrap();
        let mut session = Session::new(SESSION);
        session.set_server_host(Some(HOST.to_owned()));
        session.mark_authenticated();
        session.mark_initialized();
        assert!(self.sessions.save_if_absent(session.clone()).unwrap());
        (session, stream)
    }

    async fn request(&self, request: Request<Body>) -> axum::response::Response {
        timeout(PEER_TIMEOUT * 2, self.router.clone().oneshot(request))
            .await
            .unwrap()
            .unwrap()
    }

    async fn post(&self, uri: &str, payload: Value) -> axum::response::Response {
        let encrypted = self.crypto.encrypt_http_body(&payload.to_string()).unwrap();
        self.request(
            Request::post(uri)
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(encrypted))
                .unwrap(),
        )
        .await
    }

    async fn get(&self, uri: &str) -> axum::response::Response {
        self.request(Request::get(uri).body(Body::empty()).unwrap())
            .await
    }
}

#[tokio::test]
#[ignore = "requires loopback TCP connections"]
async fn upload_uses_a_dedicated_socket_then_confirms_on_the_session() {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let fixture = Fixture::new(listener.local_addr().unwrap().port(), 1);
    let (_, mut session_stream) = fixture.interactive_session().await;
    let mock = tokio::spawn(async move {
        let (mut file_socket, _) = listener.accept().await.unwrap();
        let header = xor(b"SENDFILE test_file.bin D574 ");
        let expected = [header.as_slice(), FILE, b"HTTPEAS/"].concat();
        let mut bytes = vec![0; expected.len()];
        file_socket.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, expected);
        file_socket.write_all(&xor(b"OKHTTPEAS/")).await.unwrap();
        assert_eq!(
            file_socket.read(&mut [0]).await.unwrap(),
            0,
            "dedicated socket closed"
        );
        let confirm = read_until(
            &mut session_stream,
            &xor(&encode_proto_text(PROTO_FINALIZER)),
        )
        .await;
        assert_eq!(
            decode_proto_text(&xor(&confirm)),
            format!(
                "D574{PROTO_SEPARATOR}?0{PROTO_SEPARATOR}GETFILE{PROTO_SEPARATOR}test_file.bin{PROTO_FINALIZER}"
            )
        );
        send_proto(&mut session_stream, PROTO_GETFILE).await;
        let ack = read_until(
            &mut session_stream,
            &xor(&encode_proto_text(PROTO_FINALIZER)),
        )
        .await;
        assert_eq!(
            decode_proto_text(&xor(&ack)),
            format!("D574{PROTO_SEPARATOR}?0{PROTO_SEPARATOR}1{PROTO_FINALIZER}")
        );
        send_proto(&mut session_stream, CLIENT_ACK_OK).await;
    });
    let response = fixture.post("/upload", json!({
        "sessionID": SESSION,
        "command": { "GetFile": { "files": [{"filename":"test file.bin","content":"AP8QCw=="}] }}
    })).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let content: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 2048).await.unwrap()).unwrap();
    assert!(content["content"].is_object());
    timeout(PEER_TIMEOUT, mock).await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires loopback TCP connections"]
async fn command_links_deliver_binary_files_and_images_through_the_download_route() {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let file_port = listener.local_addr().unwrap().port();
    let fixture = Fixture::new(file_port, 1);
    let (session, mut session_stream) = fixture.interactive_session().await;
    let mock = tokio::spawn(async move {
        let sent = read_until(
            &mut session_stream,
            &xor(&encode_proto_text(PROTO_FINALIZER)),
        )
        .await;
        assert!(
            decode_proto_text(&xor(&sent))
                .starts_with(&format!("{SESSION}{PROTO_SEPARATOR}?0{PROTO_SEPARATOR}"))
        );
        let proto = format!(
            "7{PROTO_SEPARATOR}{PROTO_EVENT_FILE_TRANSFER}{PROTO_SEPARATOR}data/report.pdf{PROTO_ENDBLOCK}8{PROTO_SEPARATOR}{PROTO_EVENT_START_BROWSER}{PROTO_SEPARATOR}open.pdf{PROTO_ENDBLOCK}9{PROTO_SEPARATOR}{PROTO_ADD_HIPERLINK}{PROTO_SEPARATOR}Label{PROTO_SEPARATOR}Action{PROTO_SEPARATOR}a.png"
        );
        send_proto(&mut session_stream, &proto).await;
        for command in [
            b"GETFILE data/report.pdf".as_slice(),
            b"GETFILE open.pdf",
            b"GETIMAGE A.PNG?ID=D574",
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let bytes = read_until(&mut socket, b"HTTPEAS/").await;
            assert_eq!(bytes, [xor(command).as_slice(), b"HTTPEAS/"].concat());
            socket
                .write_all(&xor(&[FILE, b"HTTPEAS/"].concat()))
                .await
                .unwrap();
        }
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_until(&mut socket, b"\r\n\r\n").await;
        assert!(request.starts_with(b"GET /redirect HTTP/1.1\r\n"));
        socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "redirect must not be followed"
        );
    });
    let result = timeout(
        PEER_TIMEOUT * 2,
        fixture.execute.execute(ExecuteCommand {
            session_id: SESSION.to_owned(),
            command_json: json!({"command":{"menuitem":"3"}}).to_string(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let payload: Value = serde_json::from_str(&result.content_json).unwrap();
    let events = &payload["content"]["Event"];
    let url = events[0]["FileDownload"]["url"].as_str().unwrap();
    assert!(url.starts_with("/api/v1/download?ticket="));
    let response = fixture.get(url).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"report.pdf\""
    );
    assert_eq!(
        to_bytes(response.into_body(), 64).await.unwrap().as_ref(),
        FILE
    );

    let image_url = events[2]["Hiperlink"]["image"].as_str().unwrap();
    assert!(image_url.ends_with("&image=true"));
    let cached_image = json!({"content":{"Event":[{"Hiperlink":{"image":"a.png"}}]}});
    let cached = fixture
        .downloads
        .materialize(&session, "", cached_image.to_string())
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&cached).unwrap()["content"]["Event"][0]["Hiperlink"]["image"],
        image_url
    );
    let browser_url = events[1]["StartBrowser"]["url"].as_str().unwrap();
    assert!(browser_url.ends_with("&open=true"));
    assert_eq!(events[1]["StartBrowser"]["mimeType"], "application/pdf");
    assert_eq!(
        fixture.get(browser_url).await.headers()[header::CONTENT_DISPOSITION],
        "inline; \"open.pdf\""
    );
    assert_eq!(
        fixture
            .get("/api/v1/download?ticket=unknown&token=wrong")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let redirect_proto = format!(
        "99{PROTO_SEPARATOR}{PROTO_EVENT_FILE_TRANSFER}{PROTO_SEPARATOR}http://{HOST}:{file_port}/redirect"
    );
    assert!(matches!(
        fixture
            .downloads
            .materialize(&session, &redirect_proto, json!({"content":{}}).to_string())
            .await,
        Err(nuone_middleware::application::ports::download::DownloadError::RemoteStatus)
    ));
    timeout(PEER_TIMEOUT, mock).await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires loopback TCP connections"]
async fn transaction_blocks_denylisted_commands_before_connecting_and_preserves_tcp_framing() {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let fixture = Fixture::new(1, listener.local_addr().unwrap().port());
    let mut payload =
        json!({"transaction":"SELECT()","username":"user","password":"pass","customerId":"tenant"});
    let response = fixture.post("/transaction", payload.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );

    let mock = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let bytes = read_until(&mut socket, &xor(&encode_proto_text(PROTO_FINALIZER))).await;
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
        .join(PROTO_SEPARATOR);
        assert_eq!(
            decode_proto_text(&xor(&bytes)),
            format!("{expected}{PROTO_FINALIZER}")
        );
        send_proto(
            &mut socket,
            &format!("{CLIENT_ACK_OK}{PROTO_SEPARATOR}\u{00a4}bas{PROTO_SEPARATOR}OK?rest"),
        )
        .await;
        assert_eq!(
            socket.read(&mut [0]).await.unwrap(),
            0,
            "transaction socket closed"
        );
    });
    payload["transaction"] = json!("PAYMENT");
    let response = fixture.post("/transaction", payload).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 64).await.unwrap().as_ref(),
        b"OK"
    );
    timeout(PEER_TIMEOUT, mock).await.unwrap().unwrap();
}

#[tokio::test]
async fn download_route_checks_daily_token_cache_boundary_and_sends_binary() {
    let fixture = Fixture::new(1, 1);
    let root = fixture.directory.path();
    let document = root.join("files").join("report.pdf");
    std::fs::write(&document, FILE).unwrap();
    let document = document.canonicalize().unwrap();
    let ticket = fixture
        .tickets
        .get_or_create(SESSION, &document)
        .await
        .unwrap();

    assert_eq!(
        fixture
            .get(&format!("/api/v1/download?ticket={ticket}&token=wrong"))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        fixture
            .get("/api/v1/download?ticket=absent&token=314959")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let download_url = format!("/api/v1/download?ticket={ticket}&token=314959&open=true");
    let response = fixture.get(&download_url).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "inline; \"report.pdf\""
    );
    assert_eq!(
        to_bytes(response.into_body(), 64).await.unwrap().as_ref(),
        FILE
    );

    let outside = root.join("outside.bin");
    std::fs::write(&outside, FILE).unwrap();
    let token = fixture
        .tickets
        .get_or_create(SESSION, &outside.canonicalize().unwrap())
        .await
        .unwrap();
    assert_eq!(
        fixture
            .get(&format!("/api/v1/download?ticket={token}&token=314959"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn transaction_route_decrypts_and_returns_plain_text_for_blocked_requests() {
    let fixture = Fixture::new(1, 1);
    let response = fixture.post("/transaction", json!({
        "transaction":"SELECT()", "username":"user", "password":"pass", "customerId":"tenant"
    })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        to_bytes(response.into_body(), 128).await.unwrap().as_ref(),
        b"Potential SQL injection or unsafe transaction detected."
    );
}

fn xor(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|byte| byte ^ 69).collect()
}

async fn read_until(socket: &mut TcpStream, marker: &[u8]) -> Vec<u8> {
    timeout(PEER_TIMEOUT, async {
        let mut bytes = Vec::new();
        while !bytes.ends_with(marker) {
            bytes.push(socket.read_u8().await.unwrap());
            assert!(bytes.len() < 4096);
        }
        bytes
    })
    .await
    .unwrap()
}

async fn send_proto(socket: &mut TcpStream, reply: &str) {
    socket
        .write_all(&xor(&encode_proto_text(&format!(
            "{reply}{PROTO_FINALIZER}"
        ))))
        .await
        .unwrap();
}
