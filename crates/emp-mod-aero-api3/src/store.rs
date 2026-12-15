mod encoding;

pub use encoding::{digest, python_json, session_key};

use emp_files::{
    create_private_directory,
    filesystem::{metadata_is_link_or_reparse, open_regular, set_private_file_mode},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, ffi};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{sync::OwnedMutexGuard, task::JoinError};
use tokio_util::sync::CancellationToken;

const DATABASE: &str = "sessions.sqlite3";
const CREATE: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)";
const LOAD: &str = "SELECT state FROM sessions WHERE id = ?";
const SAVE: &str =
    "INSERT INTO sessions VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET state = excluded.state";
const READ: OpenFlags = OpenFlags::SQLITE_OPEN_READ_ONLY;
const WRITE: OpenFlags = OpenFlags::SQLITE_OPEN_READ_WRITE;

#[derive(Debug)]
pub enum StoreError {
    Corrupt,
    Sqlite(rusqlite::Error),
    Io(io::Error),
    Cancelled,
}

impl StoreError {
    pub fn activation_code(&self) -> i32 {
        match self {
            Self::Corrupt => -32010,
            Self::Sqlite(
                rusqlite::Error::SqliteFailure(error, _)
                | rusqlite::Error::SqlInputError { error, .. },
            ) if matches!(
                error.extended_code & 0xff,
                ffi::SQLITE_ERROR | ffi::SQLITE_CORRUPT | ffi::SQLITE_NOTADB
            ) =>
            {
                -32010
            }
            _ => -32011,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<JoinError> for StoreError {
    fn from(error: JoinError) -> Self {
        Self::Io(io::Error::other(error))
    }
}

#[derive(Clone)]
pub struct Store(Arc<Inner>);

struct Inner {
    directory: PathBuf,
    db: Mutex<Option<Connection>>,
    sessions: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    events: Mutex<()>,
}

pub struct Session {
    store: Store,
    key: String,
    cancelled: CancellationToken,
    _lock: OwnedMutexGuard<()>,
}

impl Store {
    pub fn check(directory: &Path) -> Result<Self, StoreError> {
        let directory = std::path::absolute(directory)?;
        match directory.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() || metadata_is_link_or_reparse(&metadata) => {
                return Err(io::Error::other("Aero state path is not a directory").into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let path = directory.join(DATABASE);
        if let Some((_, metadata)) = open_regular(&path).map_err(io::Error::from)? {
            if metadata.len() == 0 {
                return Err(StoreError::Corrupt);
            }
            let mut uri = url::Url::from_file_path(path)
                .map_err(|()| io::Error::from(io::ErrorKind::InvalidInput))?;
            uri.set_query(Some("immutable=1"));
            let db = Connection::open_with_flags(uri.as_str(), READ | OpenFlags::SQLITE_OPEN_URI)?;
            db.prepare(LOAD)?;
            db.prepare(SAVE)?;
            let has_primary_key: bool = db.query_row(
                "SELECT count(*) = 1 AND max(name) = 'id' FROM pragma_table_info('sessions') WHERE pk > 0",
                [],
                |row| row.get(0),
            )?;
            if !has_primary_key {
                return Err(StoreError::Corrupt);
            }
        }
        Ok(Self(Arc::new(Inner {
            directory,
            db: Mutex::default(),
            sessions: Mutex::default(),
            events: Mutex::default(),
        })))
    }

    pub async fn session(
        &self,
        key: String,
        cancelled: &CancellationToken,
    ) -> Result<Session, StoreError> {
        let lock = self
            .0
            .sessions
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .clone();
        tokio::select! {
            biased;
            () = cancelled.cancelled() => Err(StoreError::Cancelled),
            lock = lock.lock_owned() => Ok(Session {
                store: self.clone(),
                key,
                cancelled: cancelled.clone(),
                _lock: lock,
            }),
        }
    }

    pub async fn record_event(&self, event: &serde_json::Value) -> Result<(), StoreError> {
        let line = format!("{event}\n");
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.append_event(&line)).await?
    }

    fn append_event(&self, line: &str) -> Result<(), StoreError> {
        const MAX_BYTES: u64 = 10_000_000;
        const BACKUPS: u8 = 9;
        let _events = self.0.events.lock().unwrap();
        self.0.ensure_directory()?;
        let path = self.0.directory.join("events.jsonl");
        let size = open_regular(&path)
            .map_err(io::Error::from)?
            .map_or(0, |(_, metadata)| metadata.len());
        if size > 0 && size + line.chars().count() as u64 >= MAX_BYTES {
            let backup = |index| path.with_extension(format!("jsonl.{index}"));
            for index in (1..=BACKUPS).rev() {
                let source = if index == 1 {
                    path.clone()
                } else {
                    backup(index - 1)
                };
                match fs::rename(source, backup(index)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(line.as_bytes())?;
        Ok(())
    }
}

impl Inner {
    fn ensure_directory(&self) -> io::Result<()> {
        create_private_directory(&self.directory).map_err(io::Error::other)
    }

    fn existing<'a>(
        &self,
        db: &'a mut Option<Connection>,
    ) -> Result<Option<&'a mut Connection>, StoreError> {
        if db.is_none() {
            let path = self.directory.join(DATABASE);
            let Some((file, _)) = open_regular(&path).map_err(io::Error::from)? else {
                return Ok(None);
            };
            set_private_file_mode(&file, 0o600).map_err(io::Error::other)?;
            *db = Some(Connection::open_with_flags(path, WRITE)?);
        }
        Ok(db.as_mut())
    }
}

impl Session {
    pub async fn load(&self) -> Result<Option<String>, StoreError> {
        let store = self.store.clone();
        let key = self.key.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = store.0.db.lock().unwrap();
            let Some(db) = store.0.existing(&mut db)? else {
                return Ok(None);
            };
            Ok(db.query_row(LOAD, [&key], |row| row.get(0)).optional()?)
        })
        .await?
    }

    pub async fn commit(
        self,
        state: String,
        connection_lease: impl Send + 'static,
    ) -> Result<(), StoreError> {
        tokio::task::spawn_blocking(move || {
            let _connection_lease = connection_lease;
            self.commit_blocking(&state)
        })
        .await?
    }

    fn commit_blocking(self, state: &str) -> Result<(), StoreError> {
        let mut connection = self.store.0.db.lock().unwrap();
        if self.cancelled.is_cancelled() {
            return Err(StoreError::Cancelled);
        }
        let inner = &self.store.0;
        if inner.existing(&mut connection)?.is_none() {
            inner.ensure_directory()?;
            let path = inner.directory.join(DATABASE);
            let temporary = tempfile::NamedTempFile::new_in(&inner.directory)?;
            set_private_file_mode(temporary.as_file(), 0o600).map_err(io::Error::other)?;
            Connection::open_with_flags(temporary.path(), WRITE)?.execute_batch(CREATE)?;
            temporary
                .persist_noclobber(&path)
                .map_err(|error| error.error)?;
            *connection = Some(Connection::open_with_flags(&path, WRITE)?);
        }
        let transaction = connection.as_mut().unwrap().transaction()?;
        transaction.execute(SAVE, [&self.key, state])?;
        if self.cancelled.is_cancelled() {
            return Err(StoreError::Cancelled);
        }
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
