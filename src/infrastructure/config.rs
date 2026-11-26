use std::{
    env,
    net::{AddrParseError, SocketAddr},
    path::PathBuf,
    str::FromStr,
    time::Duration,
};

use crate::adapters::tcp::{DownloadStorageSettings, LegacyPingConfig, TcpSettings};
use crate::domain::protocol::XOR_KEY;

#[derive(Debug, thiserror::Error)]
pub enum ConfigurationError {
    #[error("required environment variable `cipher` is missing or empty")]
    MissingCipher,
    #[error("environment variable `cipher` must encode to 16, 24, or 32 bytes")]
    InvalidCipherKeyLength,
    #[error("invalid value for `NUONE_HTTP_BIND`")]
    InvalidHttpBind(#[source] AddrParseError),
    #[error("invalid value for environment variable `{0}`")]
    InvalidValue(&'static str),
}

pub struct Settings {
    pub http_bind: SocketAddr,
    pub cipher_key: String,
    pub bot_version: String,
    pub mode_suffix: String,
    pub development_mode: bool,
    pub init_loop_timeout: Duration,
    pub tcp: TcpSettings,
    pub legacy_ping: LegacyPingConfig,
    pub transfer: TransferSettings,
}

pub struct TransferSettings {
    pub download: DownloadStorageSettings,
    pub max_upload_bytes: usize,
    pub upload_confirmation_delay: Duration,
    pub transaction_host: String,
    pub transaction_port: u16,
    pub transaction_delay: Duration,
    pub denylist_path: PathBuf,
    pub database_path: PathBuf,
}

impl TransferSettings {
    fn from_env() -> Result<Self, ConfigurationError> {
        let xor_key = match env::var("pattern") {
            Ok(value) if !value.trim().is_empty() => value
                .parse::<i8>()
                .map_err(|_| ConfigurationError::InvalidValue("pattern"))?
                as u8,
            Ok(_) | Err(env::VarError::NotPresent) => XOR_KEY,
            Err(_) => return Err(ConfigurationError::InvalidValue("pattern")),
        };
        Ok(Self {
            download: DownloadStorageSettings {
                file_cache: non_blank("NUONE_DOWNLOAD_FILE_CACHE_DIR", "./data/download")?.into(),
                image_cache: non_blank("NUONE_DOWNLOAD_IMAGE_CACHE_DIR", "./data/image")?.into(),
                max_bytes: parse_positive("NUONE_DOWNLOAD_MAX_BYTES", 52_428_800usize)?,
                port: parse_positive("NUONE_FILE_TRANSFER_PORT", 4_081u16)?,
                nuone_service: parse_env("NUONE_DOWNLOAD_NUONE_SERVICE", false)?,
                xor_key,
            },
            max_upload_bytes: parse_positive("NUONE_UPLOAD_MAX_BYTES", 52_428_800usize)?,
            upload_confirmation_delay: Duration::from_millis(parse_env(
                "NUONE_UPLOAD_CONFIRMATION_DELAY_MS",
                5_000u64,
            )?),
            transaction_host: non_blank("NUONE_TRANSACTION_SERVER_HOST", "srv4.newfocus.com.br")?,
            transaction_port: parse_positive("NUONE_TRANSACTION_SERVER_PORT", 3_361u16)?,
            transaction_delay: Duration::from_millis(parse_env(
                "NUONE_TRANSACTION_SLEEP_MS",
                100u64,
            )?),
            denylist_path: non_blank("NUONE_SQL_DENYLIST_PATH", "./blocked-events.json")?.into(),
            database_path: non_blank("NUONE_DB_PATH", "./data/nuone-middleware.sqlite")?.into(),
        })
    }
}

fn non_blank(name: &'static str, default: &str) -> Result<String, ConfigurationError> {
    let value = parse_env(name, default.to_owned())?;
    if value.trim().is_empty() {
        return Err(ConfigurationError::InvalidValue(name));
    }
    Ok(value)
}

impl Settings {
    pub fn from_env() -> Result<Self, ConfigurationError> {
        let cipher_key = env::var("cipher").unwrap_or_default();
        if cipher_key.is_empty() {
            return Err(ConfigurationError::MissingCipher);
        }
        if !matches!(cipher_key.len(), 16 | 24 | 32) {
            return Err(ConfigurationError::InvalidCipherKeyLength);
        }

        let bind = env::var("NUONE_HTTP_BIND").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
        let http_bind = bind.parse().map_err(ConfigurationError::InvalidHttpBind)?;

        let tcp_linger = parse_env("NUONE_TCP_LINGER", false)?;
        let linger_seconds: u64 = parse_env("NUONE_TCP_LINGER_DURATION_SECONDS", 10)?;
        let tcp = TcpSettings {
            connect_timeout: Duration::from_millis(parse_positive(
                "NUONE_TCP_CONNECT_TIMEOUT_MS",
                5_000u64,
            )?),
            socket_timeout: Duration::from_millis(parse_positive(
                "NUONE_TCP_SOCKET_TIMEOUT_MS",
                60_000u64,
            )?),
            send_buffer_size: parse_positive("NUONE_TCP_SEND_BUFFER_SIZE", 4_096u32)?,
            receive_buffer_size: parse_positive("NUONE_TCP_RECEIVE_BUFFER_SIZE", 4_096usize)?,
            keep_alive: parse_env("NUONE_TCP_KEEP_ALIVE", true)?,
            tcp_no_delay: parse_env("NUONE_TCP_NO_DELAY", true)?,
            traffic_class: parse_env("NUONE_TCP_TRAFFIC_CLASS", 8u32)?,
            linger: tcp_linger.then(|| Duration::from_secs(linger_seconds)),
        };
        let legacy_ping = LegacyPingConfig {
            enabled: parse_env("NUONE_LEGACY_PING_ENABLED", true)?,
            port: parse_positive("NUONE_LEGACY_PING_PORT", 4_081u16)?,
            interval: Duration::from_millis(parse_positive(
                "NUONE_LEGACY_PING_INTERVAL_MS",
                60_000u64,
            )?),
            connect_timeout: Duration::from_millis(parse_positive(
                "NUONE_LEGACY_PING_CONNECT_TIMEOUT_MS",
                5_000u64,
            )?),
            read_timeout: Duration::from_millis(parse_positive(
                "NUONE_LEGACY_PING_READ_TIMEOUT_MS",
                5_000u64,
            )?),
        };

        Ok(Self {
            http_bind,
            cipher_key,
            bot_version: env::var("NUONE_BOT_VERSION").unwrap_or_else(|_| "7000".to_owned()),
            mode_suffix: env::var("NUONE_MODE_SUFFIX").unwrap_or_default(),
            development_mode: parse_env("NUONE_DEVELOPMENT_MODE", false)?,
            init_loop_timeout: Duration::from_millis(parse_positive(
                "NUONE_INIT_LOOP_TIMEOUT_MS",
                30_000u64,
            )?),
            tcp,
            legacy_ping,
            transfer: TransferSettings::from_env()?,
        })
    }
}

fn parse_env<T: FromStr>(name: &'static str, default: T) -> Result<T, ConfigurationError> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|_| ConfigurationError::InvalidValue(name)),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(env::VarError::NotUnicode(_)) => Err(ConfigurationError::InvalidValue(name)),
    }
}

fn parse_positive<T>(name: &'static str, default: T) -> Result<T, ConfigurationError>
where
    T: FromStr + PartialOrd + From<u8>,
{
    let value = parse_env(name, default)?;
    if value < T::from(1) {
        return Err(ConfigurationError::InvalidValue(name));
    }
    Ok(value)
}
