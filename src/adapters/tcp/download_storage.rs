use std::{
    fs::{self, File},
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use flate2::read::DeflateDecoder;
use percent_encoding::percent_decode_str;
use reqwest::{Client, Url, redirect::Policy};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

use crate::{
    application::ports::download::{
        DownloadError, DownloadFile, DownloadKind, DownloadRequest, DownloadStorage,
    },
    domain::{
        model::Session,
        protocol::{PACK_END, PACK_START, encode_proto_text},
    },
};

use super::{TcpBotGateway, TcpCommunication, file_transfer::FILE_FINALIZER};

pub struct DownloadStorageSettings {
    pub file_cache: PathBuf,
    pub image_cache: PathBuf,
    pub max_bytes: usize,
    pub port: u16,
    pub nuone_service: bool,
    pub xor_key: u8,
}

pub struct LegacyDownloadStorage {
    tcp: Arc<TcpCommunication>,
    gateway: Arc<TcpBotGateway>,
    settings: DownloadStorageSettings,
}

impl LegacyDownloadStorage {
    pub fn new(
        tcp: Arc<TcpCommunication>,
        gateway: Arc<TcpBotGateway>,
        mut settings: DownloadStorageSettings,
    ) -> std::io::Result<Self> {
        for root in [&mut settings.file_cache, &mut settings.image_cache] {
            fs::create_dir_all(&*root)?;
            *root = root.canonicalize()?;
        }
        Ok(Self {
            tcp,
            gateway,
            settings,
        })
    }

    async fn fetch_url(&self, url: Url, peer: SocketAddr) -> Result<Vec<u8>, DownloadError> {
        let host = url.host_str().ok_or(DownloadError::ForbiddenDestination)?;
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(self.tcp.settings.connect_timeout)
            .timeout(self.tcp.settings.socket_timeout);
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            if ip != peer.ip() {
                return Err(DownloadError::ForbiddenDestination);
            }
        } else {
            builder = builder.resolve(host, peer);
        }
        let client = builder.build().map_err(|_| DownloadError::Network)?;
        let mut response = client
            .get(url)
            .send()
            .await
            .map_err(|_| DownloadError::Network)?;
        if !response.status().is_success() {
            return Err(DownloadError::RemoteStatus);
        }
        let limit = self.settings.max_bytes;
        if response
            .content_length()
            .is_some_and(|size| size > limit as u64)
        {
            return Err(DownloadError::TooLarge);
        }
        let mut result = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| DownloadError::Network)? {
            if chunk.len() > limit.saturating_sub(result.len()) {
                return Err(DownloadError::TooLarge);
            }
            result.extend_from_slice(&chunk);
        }
        Ok(result)
    }

    async fn fetch_tcp(
        &self,
        peer: SocketAddr,
        request: &DownloadRequest<'_>,
    ) -> Result<Vec<u8>, DownloadError> {
        let mut stream = self
            .tcp
            .connect(peer)
            .await
            .map_err(|_| DownloadError::Network)?;
        let command = if self.settings.nuone_service {
            request.remote_path.to_owned()
        } else if request.kind == DownloadKind::Image {
            format!("GETIMAGE {}", request.remote_path).to_uppercase()
        } else {
            format!("GETFILE {}", request.remote_path)
        };
        let key = self.settings.xor_key;
        let encrypted: Vec<_> = encode_proto_text(&command)
            .into_iter()
            .map(|byte| byte ^ key)
            .collect();
        let mut response = Vec::new();
        let mut buffer = [0; 8192];
        // Allow room for framing and compression overhead, then enforce the
        // configured ceiling against the decoded payload as well.
        let wire_limit = self
            .settings
            .max_bytes
            .saturating_add(64 * 1024)
            .saturating_add(self.settings.max_bytes / 100);
        timeout(self.tcp.settings.socket_timeout, async {
            stream
                .write_all(&encrypted)
                .await
                .map_err(|_| DownloadError::Network)?;
            stream
                .write_all(FILE_FINALIZER)
                .await
                .map_err(|_| DownloadError::Network)?;
            stream.flush().await.map_err(|_| DownloadError::Network)?;
            loop {
                let count = stream
                    .read(&mut buffer)
                    .await
                    .map_err(|_| DownloadError::Network)?;
                if count == 0 {
                    return Ok(());
                }
                if count > wire_limit.saturating_sub(response.len()) {
                    return Err(DownloadError::TooLarge);
                }
                response.extend(buffer[..count].iter().map(|byte| byte ^ key));
            }
        })
        .await
        .map_err(|_| DownloadError::Network)??;
        unpack_download(response, self.settings.max_bytes)
    }
}

#[async_trait]
impl DownloadStorage for LegacyDownloadStorage {
    async fn download(
        &self,
        session: &Session,
        request: DownloadRequest<'_>,
    ) -> Result<PathBuf, DownloadError> {
        let host = session
            .server_host()
            .ok_or(DownloadError::ForbiddenDestination)?;
        validate_path(request.remote_path)?;
        let url = validate_url(request.remote_path, host, self.settings.port)?;
        let peer = self
            .gateway
            .session_peer(session.session_id())
            .await
            .map_err(|_| DownloadError::Network)?;
        let peer = SocketAddr::new(peer.ip(), self.settings.port);

        let filename = cache_filename(&request);
        let image = request.kind == DownloadKind::Image;
        let root = if image {
            &self.settings.image_cache
        } else {
            &self.settings.file_cache
        };
        let identity = Sha256::digest(format!(
            "{}\0{peer}\0{host}\0{}\0{filename}",
            session.session_id(),
            request.remote_path
        ));
        let folder = root.join(format!("{identity:x}"));
        let path = folder.join(filename);
        if image {
            match self.open(path.clone()).await {
                Ok(_) => return Ok(path),
                Err(DownloadError::FileNotFound) => {}
                Err(err) => return Err(err),
            }
        }
        let bytes = if let Some(url) = url {
            self.fetch_url(url, peer).await?
        } else {
            self.fetch_tcp(peer, &request).await?
        };
        let root = root.clone();
        tokio::task::spawn_blocking(move || write_cache(&root, &folder, &path, &bytes))
            .await
            .map_err(|_| DownloadError::Storage)?
    }

    async fn open(&self, path: PathBuf) -> Result<DownloadFile, DownloadError> {
        let roots = [
            self.settings.file_cache.clone(),
            self.settings.image_cache.clone(),
        ];
        let limit = self.settings.max_bytes as u64;
        tokio::task::spawn_blocking(move || open_cache(&roots, &path, limit))
            .await
            .map_err(|_| DownloadError::Storage)?
    }

    fn mime_type(&self, filename: &str) -> String {
        mime_guess::from_path(filename)
            .first_or_octet_stream()
            .to_string()
    }
}

fn validate_url(input: &str, host: &str, port: u16) -> Result<Option<Url>, DownloadError> {
    let Some((scheme, rest)) = input.split_once("://") else {
        // Relative ERP paths and Windows drive letters go over dedicated TCP.
        return Ok(None);
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || authority.is_empty()
        || authority.contains(['@', '\\'])
    {
        return Err(DownloadError::ForbiddenDestination);
    }
    let url = Url::parse(input).map_err(|_| DownloadError::ForbiddenDestination)?;
    let explicit_port = authority
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok());
    if explicit_port != Some(port)
        || url.port_or_known_default() != Some(port)
        || !url.host_str().is_some_and(|actual| {
            actual
                .trim_matches(['[', ']'])
                .eq_ignore_ascii_case(host.trim_matches(['[', ']']))
        })
        || url.fragment().is_some()
    {
        return Err(DownloadError::ForbiddenDestination);
    }
    Ok(Some(url))
}

fn validate_path(input: &str) -> Result<(), DownloadError> {
    let path = input.split('?').next().unwrap_or_default();
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    if path.trim().is_empty()
        || input.chars().any(char::is_control)
        || decoded.chars().any(char::is_control)
        || decoded
            .split(['/', '\\'])
            .any(|part| matches!(part.trim_end_matches(' '), "." | ".."))
    {
        return Err(DownloadError::InvalidPath);
    }
    Ok(())
}

fn cache_filename(request: &DownloadRequest<'_>) -> String {
    let source = request.remote_path.split('?').next().unwrap_or_default();
    let basename = source.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut filename = percent_decode_str(basename)
        .decode_utf8_lossy()
        .into_owned();
    if !filename.contains('.') {
        if let Some(ext) = request
            .real_filename
            .and_then(|file| file.rsplit(['/', '\\']).next())
            .and_then(|file| file.rsplit_once('.').map(|(_, ext)| ext))
            .filter(|ext| !ext.is_empty())
        {
            filename.push('.');
            filename.push_str(ext);
        }
    }
    let stem = filename
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if device
        || filename.is_empty()
        || filename.len() > 200
        || filename.ends_with(['.', ' '])
        || filename.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        || filename.chars().any(char::is_control)
    {
        return "download.bin".to_owned();
    }
    filename
}

fn unpack_download(mut response: Vec<u8>, limit: usize) -> Result<Vec<u8>, DownloadError> {
    let packed = response
        .windows(PACK_START.len())
        .position(|bytes| bytes == PACK_START.as_bytes())
        .and_then(|start| {
            let payload = &response[start + PACK_START.len()..];
            payload
                .windows(PACK_END.len())
                .rposition(|bytes| bytes == PACK_END.as_bytes())
                .map(|end| &payload[..end])
        });
    if let Some(compressed) = packed {
        let mut unpacked = Vec::new();
        DeflateDecoder::new(compressed)
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut unpacked)
            .map_err(|_| DownloadError::Unpack)?;
        response = unpacked;
    } else if response.starts_with(PACK_START.as_bytes()) {
        return Err(DownloadError::Unpack);
    } else if response.ends_with(FILE_FINALIZER) {
        response.truncate(response.len() - FILE_FINALIZER.len());
    }
    if response.starts_with(b"HTTPEAS/0")
        || response.starts_with(b"Arquivo nao encontrado no SERVER")
    {
        return Err(DownloadError::RemoteNotFound);
    }
    if response.len() > limit {
        return Err(DownloadError::TooLarge);
    }
    Ok(response)
}

fn write_cache(
    root: &Path,
    folder: &Path,
    path: &Path,
    bytes: &[u8],
) -> Result<PathBuf, DownloadError> {
    match fs::create_dir(folder) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(DownloadError::Storage),
    }
    if folder.canonicalize().map_err(|_| DownloadError::Storage)? != folder
        || folder.parent() != Some(root)
    {
        return Err(DownloadError::InvalidPath);
    }
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(|_| DownloadError::Storage)?;
    file.write_all(bytes).map_err(|_| DownloadError::Storage)?;
    file.persist(path).map_err(|_| DownloadError::Storage)?;
    Ok(path.to_owned())
}

fn open_cache(roots: &[PathBuf], path: &Path, limit: u64) -> Result<DownloadFile, DownloadError> {
    let canonical = path
        .canonicalize()
        .map_err(|_| DownloadError::FileNotFound)?;
    if !roots.iter().any(|root| canonical.starts_with(root)) || canonical != path {
        return Err(DownloadError::FileNotFound);
    }
    let metadata = canonical
        .metadata()
        .map_err(|_| DownloadError::FileNotFound)?;
    if !metadata.is_file() {
        return Err(DownloadError::FileNotFound);
    }
    let file = File::open(&canonical).map_err(|_| DownloadError::FileNotFound)?;
    let length = file
        .metadata()
        .map_err(|_| DownloadError::FileNotFound)?
        .len();
    if length > limit {
        return Err(DownloadError::TooLarge);
    }
    let filename = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(DownloadError::FileNotFound)?;
    Ok(DownloadFile {
        filename: filename.to_owned(),
        length,
        file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};

    #[test]
    fn rejects_traversal_and_destinations_outside_the_authenticated_erp() {
        for path in [
            "../file",
            "D:\\temp\\..\\file",
            "http://erp:4081/a/%2e%2e/file",
            "file\nname",
        ] {
            assert!(matches!(
                validate_path(path),
                Err(DownloadError::InvalidPath)
            ));
        }
        for url in [
            "http://other:4081/file",
            "http://erp:4082/file",
            "http://erp/file",
            "http://@erp:4081/file",
            "http://erp:4081/file#part",
            "ftp://erp:4081/file",
        ] {
            assert!(matches!(
                validate_url(url, "erp", 4081),
                Err(DownloadError::ForbiddenDestination)
            ));
        }
        assert!(
            validate_url("https://ERP:4081/file", "erp", 4081)
                .unwrap()
                .is_some()
        );
        assert!(
            validate_url("D:\\data\\file", "erp", 4081)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn keeps_binary_bytes_and_caps_inflated_responses() {
        let file = b"\0\xffHTTPEAS/\n";
        assert_eq!(
            unpack_download([file.as_slice(), FILE_FINALIZER].concat(), file.len()).unwrap(),
            file
        );
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(file).unwrap();
        let packed = [
            PACK_START.as_bytes(),
            &encoder.finish().unwrap(),
            PACK_END.as_bytes(),
        ]
        .concat();
        assert_eq!(unpack_download(packed.clone(), file.len()).unwrap(), file);
        let framed = [b"HTTPEAS/1".as_slice(), packed.as_slice()].concat();
        assert_eq!(unpack_download(framed, file.len()).unwrap(), file);
        assert!(matches!(
            unpack_download(packed, file.len() - 1),
            Err(DownloadError::TooLarge)
        ));
        assert!(matches!(
            unpack_download(b"HTTPEAS/0".to_vec(), 32),
            Err(DownloadError::RemoteNotFound)
        ));
    }
}
