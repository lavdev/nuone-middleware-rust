use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    application::ports::download::{
        DownloadError, DownloadFile, DownloadKind, DownloadRequest, DownloadStorage,
        TicketRepository,
    },
    domain::{
        model::{Session, day_code},
        protocol::{
            PROTO_ENDBLOCK, PROTO_EVENT_FILE_TRANSFER, PROTO_EVENT_START_BROWSER,
            PROTO_EVENT_START_EDITOR, PROTO_FINALIZER, PROTO_PUTFILE, PROTO_SEPARATOR,
        },
    },
};

#[async_trait]
pub trait DownloadUseCase: Send + Sync {
    async fn find(&self, ticket: &str, token: &str) -> Result<DownloadFile, DownloadError>;
}

#[async_trait]
pub trait MaterializeDownloadLinks: Send + Sync {
    async fn materialize(
        &self,
        session: &Session,
        raw_response: &str,
        content_json: String,
    ) -> Result<String, DownloadError>;
}

pub struct DownloadService {
    storage: Arc<dyn DownloadStorage>,
    tickets: Arc<dyn TicketRepository>,
    date: fn() -> (u32, u32),
}

impl DownloadService {
    pub fn new(
        storage: Arc<dyn DownloadStorage>,
        tickets: Arc<dyn TicketRepository>,
        date: fn() -> (u32, u32),
    ) -> Self {
        Self {
            storage,
            tickets,
            date,
        }
    }

    fn token(&self) -> String {
        let (day, month) = (self.date)();
        day_code(day, month)
    }

    async fn create_link(
        &self,
        session: &Session,
        request: DownloadRequest<'_>,
        open: bool,
    ) -> Result<DownloadLink, DownloadError> {
        let image = request.kind == DownloadKind::Image;
        let path = self.storage.download(session, request).await?;
        let ticket = self
            .tickets
            .get_or_create(session.session_id(), &path)
            .await?;
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(DownloadError::Storage)?;
        let mut url = format!("/api/v1/download?ticket={ticket}&token={}", self.token());
        if open {
            url.push_str("&open=true");
        }
        if image {
            url.push_str("&image=true");
        }
        Ok(DownloadLink {
            url,
            filename: filename.to_owned(),
        })
    }
}

struct DownloadLink {
    url: String,
    filename: String,
}

#[async_trait]
impl DownloadUseCase for DownloadService {
    async fn find(&self, ticket: &str, token: &str) -> Result<DownloadFile, DownloadError> {
        if token != self.token() {
            return Err(DownloadError::Unauthorized);
        }
        if ticket.trim().is_empty() {
            return Err(DownloadError::InvalidTicket);
        }
        let path = self
            .tickets
            .find_path(ticket)
            .await?
            .ok_or(DownloadError::TicketNotFound)?;
        self.storage.open(path).await
    }
}

#[async_trait]
impl MaterializeDownloadLinks for DownloadService {
    async fn materialize(
        &self,
        session: &Session,
        raw_response: &str,
        content_json: String,
    ) -> Result<String, DownloadError> {
        let mut root: Value =
            serde_json::from_str(&content_json).map_err(|_| DownloadError::InvalidResponse)?;
        let content = root
            .as_object_mut()
            .ok_or(DownloadError::InvalidResponse)?
            .entry("content")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or(DownloadError::InvalidResponse)?;
        let events = content
            .entry("Event")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or(DownloadError::InvalidResponse)?;

        let normalized = raw_response
            .replace(PROTO_FINALIZER, "")
            .replace("\u{fffd}\u{fffd}\u{fffd}", "");
        for block in normalized.split(PROTO_ENDBLOCK) {
            let mut fields = block.split(PROTO_SEPARATOR);
            let id = fields.next().unwrap_or_default();
            let header = fields.next().unwrap_or_default();
            let browser = header == PROTO_EVENT_START_BROWSER;
            if !browser
                && !matches!(
                    header,
                    PROTO_EVENT_FILE_TRANSFER | PROTO_EVENT_START_EDITOR | PROTO_PUTFILE
                )
            {
                continue;
            }
            let remote_path = fields.next().unwrap_or_default();
            let real_filename = (header == PROTO_PUTFILE).then(|| fields.next()).flatten();
            let link = self
                .create_link(
                    session,
                    DownloadRequest {
                        remote_path,
                        real_filename,
                        kind: DownloadKind::File,
                    },
                    browser,
                )
                .await?;
            if browser {
                let mime_type = self.storage.mime_type(&link.filename);
                upsert_event(
                    events,
                    "StartBrowser",
                    id,
                    json!({
                        "id": id, "url": link.url, "filename": link.filename, "mimeType": mime_type,
                    }),
                );
            } else {
                let filename = real_filename
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| remote_path.split('?').next().unwrap_or_default());
                let filename = filename.rsplit(['/', '\\']).next().unwrap_or_default();
                upsert_event(
                    events,
                    "FileDownload",
                    id,
                    json!({
                        "id": id, "url": link.url, "filename": filename,
                    }),
                );
            }
        }

        for event in events {
            if let Some(refresh) = event.get_mut("refresh").and_then(Value::as_array_mut) {
                for item in refresh {
                    if let Some(value) = item.get_mut("value") {
                        if let Some(remote_path) = value
                            .as_str()
                            .filter(|s| s.to_ascii_lowercase().contains("?id="))
                        {
                            let link = self
                                .create_link(
                                    session,
                                    DownloadRequest {
                                        remote_path,
                                        real_filename: None,
                                        kind: DownloadKind::Image,
                                    },
                                    false,
                                )
                                .await?;
                            *value = json!(link.url);
                        }
                    }
                }
            }

            if let Some(image) = event
                .get_mut("Hiperlink")
                .and_then(|event| event.get_mut("image"))
            {
                if let Some(remote_path) = image.as_str().filter(|s| !s.trim().is_empty()) {
                    let path = if remote_path.contains("?id=") {
                        remote_path.to_owned()
                    } else {
                        format!("{remote_path}?id={}", session.session_id())
                    };
                    let link = self
                        .create_link(
                            session,
                            DownloadRequest {
                                remote_path: &path,
                                real_filename: None,
                                kind: DownloadKind::Image,
                            },
                            false,
                        )
                        .await?;
                    *image = json!(link.url);
                }
            }
        }

        serde_json::to_string(&root).map_err(|_| DownloadError::InvalidResponse)
    }
}

fn upsert_event(events: &mut Vec<Value>, name: &str, id: &str, data: Value) {
    if let Some(event) = events
        .iter_mut()
        .find(|event| event[name]["id"].as_str() == Some(id))
    {
        event[name] = data;
    } else {
        events.push(json!({ (name): data }));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use super::*;

    type FetchedFile = (String, Option<String>, bool);

    #[derive(Default)]
    struct FakeStorage(Mutex<Vec<FetchedFile>>);

    #[async_trait]
    impl DownloadStorage for FakeStorage {
        async fn download(
            &self,
            _: &Session,
            request: DownloadRequest<'_>,
        ) -> Result<PathBuf, DownloadError> {
            self.0.lock().unwrap().push((
                request.remote_path.to_owned(),
                request.real_filename.map(str::to_owned),
                request.kind == DownloadKind::Image,
            ));
            Ok(PathBuf::from(
                request.remote_path.split('?').next().unwrap(),
            ))
        }

        async fn open(&self, _: PathBuf) -> Result<DownloadFile, DownloadError> {
            Err(DownloadError::FileNotFound)
        }

        fn mime_type(&self, _: &str) -> String {
            "application/pdf".to_owned()
        }
    }

    struct FakeTickets;

    #[async_trait]
    impl TicketRepository for FakeTickets {
        async fn get_or_create(&self, _: &str, path: &Path) -> Result<String, DownloadError> {
            Ok(path.file_stem().unwrap().to_str().unwrap().to_owned())
        }

        async fn find_path(&self, _: &str) -> Result<Option<PathBuf>, DownloadError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn rewrites_existing_events_and_adds_editor_and_putfile_downloads() {
        let storage = Arc::new(FakeStorage::default());
        let service = DownloadService::new(storage.clone(), Arc::new(FakeTickets), || (25, 11));
        let session = Session::new("S42");
        let fields = [
            ["7", PROTO_EVENT_FILE_TRANSFER, "a.pdf"].join(PROTO_SEPARATOR),
            ["8", PROTO_EVENT_START_BROWSER, "b.pdf"].join(PROTO_SEPARATOR),
            ["9", PROTO_EVENT_START_EDITOR, "c.txt"].join(PROTO_SEPARATOR),
            ["10", PROTO_PUTFILE, "d", "export.csv"].join(PROTO_SEPARATOR),
        ];
        let proto = fields.join(PROTO_ENDBLOCK) + PROTO_FINALIZER;
        let content = json!({"content":{"Event":[
            {"FileDownload":{"id":"7","url":"a.pdf"}},
            {"StartBrowser":{"id":"8","url":"b.pdf"}},
            {"refresh":[{"value":"logo.png?id=S42"},{"value":"unchanged"}]},
            {"Hiperlink":{"image":"icon.png"}}
        ]}});
        let result = service
            .materialize(&session, &proto, content.to_string())
            .await
            .unwrap();
        let result: Value = serde_json::from_str(&result).unwrap();
        let events = result["content"]["Event"].as_array().unwrap();

        assert_eq!(events.len(), 6);
        assert_eq!(
            events[0]["FileDownload"]["url"],
            "/api/v1/download?ticket=a&token=314959"
        );
        assert_eq!(
            events[1]["StartBrowser"]["url"],
            "/api/v1/download?ticket=b&token=314959&open=true"
        );
        assert_eq!(events[1]["StartBrowser"]["mimeType"], "application/pdf");
        assert_eq!(
            events[2]["refresh"][0]["value"],
            "/api/v1/download?ticket=logo&token=314959&image=true"
        );
        assert_eq!(events[2]["refresh"][1]["value"], "unchanged");
        assert_eq!(
            events[3]["Hiperlink"]["image"],
            "/api/v1/download?ticket=icon&token=314959&image=true"
        );
        assert_eq!(events[4]["FileDownload"]["filename"], "c.txt");
        assert_eq!(events[5]["FileDownload"]["filename"], "export.csv");
        let requests = storage.0.lock().unwrap();
        assert_eq!(requests[3], ("d".into(), Some("export.csv".into()), false));
        assert_eq!(requests[5], ("icon.png?id=S42".into(), None, true));
    }
}
