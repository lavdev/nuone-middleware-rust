use std::error::Error;
use std::sync::Arc;

use chrono::{Datelike, Local};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use crate::{
    adapters::{
        crypto::CryptoAdapter,
        http::{self, HttpState, TransferState},
        persistence::{
            FileTransactionGuard, InMemorySessionOperationLock, InMemorySessionRepository,
            SqliteTicketRepository,
        },
        protocol::{DeflatePackerAdapter, JsonToProtoAdapter, ProtoToJsonAdapter},
        tcp::{
            LegacyDownloadStorage, LegacyFileTransfer, LegacyPingAgent, TcpBotGateway,
            TcpCommunication, TcpTransactionServer,
        },
    },
    application::{
        ports::{crypto::CryptoPort, packer::PackerPort},
        use_cases::{
            agent_status::{AgentStatusService, AgentStatusUseCase},
            authentication::{AuthenticateUseCase, AuthenticationService},
            download::DownloadService,
            execute_command::{ExecuteCommandService, ExecuteCommandUseCase},
            health_check::HealthCheckService,
            init_erp::{InitErpService, InitErpUseCase},
            menu_navigation::{MenuNavigationService, MenuNavigationUseCase},
            session_lifecycle::{
                DisconnectSessionUseCase, ForceCloseSessionUseCase, SessionLifecycleService,
            },
            transaction::TransactionService,
            upload_file::{UploadDependencies, UploadFileService},
        },
    },
    infrastructure::config::Settings,
};

pub async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    match dotenvy::dotenv() {
        Ok(_) => {}
        Err(error) if error.not_found() => {}
        Err(error) => return Err(Box::new(error)),
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .try_init()?;

    let settings = Settings::from_env()?;
    let listener = TcpListener::bind(settings.http_bind).await?;

    let crypto = Arc::new(CryptoAdapter::new(&settings.cipher_key));
    let crypto_port: Arc<dyn CryptoPort> = crypto.clone();
    let packer: Arc<dyn PackerPort> = Arc::new(DeflatePackerAdapter);
    let tcp = Arc::new(TcpCommunication::new(
        crypto_port.clone(),
        packer,
        settings.tcp,
    ));
    let gateway = Arc::new(TcpBotGateway::new(tcp.clone()));
    let sessions = Arc::new(InMemorySessionRepository::default());
    let session_locks = Arc::new(InMemorySessionOperationLock::default());
    let keep_alive = Arc::new(LegacyPingAgent::new(settings.legacy_ping));

    let authenticate: Arc<dyn AuthenticateUseCase> = Arc::new(AuthenticationService::new(
        gateway.clone(),
        sessions.clone(),
        keep_alive.clone(),
    ));
    let lifecycle = Arc::new(SessionLifecycleService::new(
        gateway.clone(),
        sessions.clone(),
        keep_alive.clone(),
    ));
    let disconnect: Arc<dyn DisconnectSessionUseCase> = lifecycle.clone();
    let force_close: Arc<dyn ForceCloseSessionUseCase> = lifecycle;
    let agent_status: Arc<dyn AgentStatusUseCase> = Arc::new(AgentStatusService::new(
        sessions.clone(),
        keep_alive.clone(),
    ));
    let proto_to_json = ProtoToJsonAdapter;
    let init: Arc<dyn InitErpUseCase> = Arc::new(InitErpService::new(
        gateway.clone(),
        sessions.clone(),
        session_locks.clone(),
        proto_to_json,
        settings.init_loop_timeout,
    ));
    let menu: Arc<dyn MenuNavigationUseCase> = Arc::new(MenuNavigationService::new(
        gateway.clone(),
        sessions.clone(),
        session_locks.clone(),
        ProtoToJsonAdapter,
        settings.init_loop_timeout,
    ));
    let transfer = settings.transfer;
    let upload_transfer = Arc::new(LegacyFileTransfer::new(
        tcp.clone(),
        gateway.clone(),
        transfer.download.port,
        transfer.transaction_delay,
    ));
    let downloads = Arc::new(DownloadService::new(
        Arc::new(LegacyDownloadStorage::new(
            tcp.clone(),
            gateway.clone(),
            transfer.download,
        )?),
        Arc::new(SqliteTicketRepository::open(&transfer.database_path)?),
        local_day_month,
    ));
    let transfer_state = TransferState {
        crypto: crypto_port.clone(),
        upload: Arc::new(UploadFileService::new(
            UploadDependencies {
                transfer: upload_transfer,
                gateway: gateway.clone(),
                sessions: sessions.clone(),
                locks: session_locks.clone(),
            },
            ProtoToJsonAdapter,
            transfer.max_upload_bytes,
            transfer.upload_confirmation_delay,
        )),
        download: downloads.clone(),
        transaction: Arc::new(TransactionService::new(
            Arc::new(TcpTransactionServer::new(
                tcp,
                transfer.transaction_host,
                transfer.transaction_port,
                transfer.transaction_delay,
            )),
            Arc::new(FileTransactionGuard(transfer.denylist_path)),
        )),
        development_mode: settings.development_mode,
        max_upload_bytes: transfer.max_upload_bytes,
    };
    let execute_command: Arc<dyn ExecuteCommandUseCase> = Arc::new(ExecuteCommandService::new(
        gateway.clone(),
        sessions.clone(),
        session_locks,
        JsonToProtoAdapter,
        ProtoToJsonAdapter,
        disconnect.clone(),
        downloads,
    ));
    let status = HttpState {
        crypto: crypto_port,
        authenticate,
        execute_command,
        init,
        menu,
        disconnect,
        force_close,
        agent_status,
        health: HealthCheckService::new(settings.bot_version, settings.mode_suffix),
        development_mode: settings.development_mode,
    };

    let router = http::router(status).merge(http::transfer_router(transfer_state));
    tracing::info!(address = %settings.http_bind, "Nuone Middleware HTTP server started");
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                tracing::warn!(%error, "failed to listen for shutdown signal");
            }
        })
        .await?;
    Ok(())
}

fn local_day_month() -> (u32, u32) {
    let now = Local::now();
    (now.day(), now.month())
}
