use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::application::ports::download::{DownloadError, TicketRepository};

pub struct SqliteTicketRepository(Arc<Mutex<Connection>>);

impl SqliteTicketRepository {
    pub fn open(path: &Path) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS tickets (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                uuid TEXT NOT NULL UNIQUE,
                filename TEXT NOT NULL,
                session_id TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_tickets_uuid ON tickets (uuid);
            CREATE INDEX IF NOT EXISTS idx_tickets_session_id ON tickets (session_id);
            CREATE INDEX IF NOT EXISTS idx_tickets_filename ON tickets (filename);",
        )?;
        Ok(Self(Arc::new(Mutex::new(connection))))
    }

    async fn query<T, F>(&self, operation: F) -> Result<T, DownloadError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let connection = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = connection.lock().map_err(|_| DownloadError::Repository)?;
            operation(&mut connection).map_err(|_| DownloadError::Repository)
        })
        .await
        .map_err(|_| DownloadError::Repository)?
    }
}

#[async_trait]
impl TicketRepository for SqliteTicketRepository {
    async fn get_or_create(&self, session_id: &str, path: &Path) -> Result<String, DownloadError> {
        let path = path.to_str().ok_or(DownloadError::Storage)?.to_owned();
        let session_id = session_id.to_owned();
        self.query(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<String> = tx.query_row(
                "SELECT uuid FROM tickets WHERE session_id = ?1 AND filename = ?2 ORDER BY id LIMIT 1",
                params![session_id, path], |row| row.get(0),
            ).optional()?;
            let ticket = match existing {
                Some(ticket) => ticket,
                None => {
                    let ticket = Uuid::new_v4().to_string();
                    tx.execute("INSERT INTO tickets (uuid, filename, session_id) VALUES (?1, ?2, ?3)",
                        params![ticket, path, session_id])?;
                    ticket
                }
            };
            tx.commit()?;
            Ok(ticket)
        }).await
    }

    async fn find_path(&self, uuid: &str) -> Result<Option<PathBuf>, DownloadError> {
        let uuid = uuid.to_owned();
        self.query(move |connection| {
            connection
                .query_row(
                    "SELECT filename FROM tickets WHERE uuid = ?1",
                    [uuid],
                    |row| row.get::<_, String>(0).map(PathBuf::from),
                )
                .optional()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ticket_creation_is_serialized_and_survives_repository_restart() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("tickets.sqlite");
        let file = temp.path().join("file.bin");
        let repository = SqliteTicketRepository::open(&db).unwrap();
        let (first, parallel) = tokio::join!(
            repository.get_or_create("session", &file),
            repository.get_or_create("session", &file)
        );
        let first = first.unwrap();
        assert_eq!(first, parallel.unwrap());
        assert_ne!(
            first,
            repository
                .get_or_create("other-session", &file)
                .await
                .unwrap()
        );
        drop(repository);
        assert_eq!(
            SqliteTicketRepository::open(&db)
                .unwrap()
                .find_path(&first)
                .await
                .unwrap(),
            Some(file)
        );
    }
}
