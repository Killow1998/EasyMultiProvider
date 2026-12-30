use super::{Connection, Path, PathBuf, Result, UsageError};
use rusqlite::{OpenFlags, backup::Backup, config::DbConfig};
use std::{fs, io, ops::Deref, sync::Arc, time::Duration};

pub const USAGE_DATABASE_NAME: &str = "usage.sqlite3";
pub const USAGE_DATABASE_COMPANIONS: [&str; 3] = [
    "usage.sqlite3-wal",
    "usage.sqlite3-shm",
    "usage.sqlite3-journal",
];

pub(super) struct Paths {
    pub main: PathBuf,
    wal: PathBuf,
    shm: PathBuf,
    journal: PathBuf,
}

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = std::time::SystemTime;

#[derive(PartialEq, Eq)]
pub(super) struct Files {
    pub main: Option<FileIdentity>,
    wal: Option<FileIdentity>,
    shm: Option<FileIdentity>,
}

impl Files {
    pub fn replaced_by(&self, current: &Self) -> bool {
        current.main.is_some()
            && self.main != current.main
            && (self.wal.is_none() || self.wal != current.wal)
            && (self.shm.is_none() || self.shm != current.shm)
    }
}

impl Paths {
    pub fn new(main: PathBuf) -> Self {
        let companion = |suffix: &str| {
            let mut path = main.as_os_str().to_owned();
            path.push(suffix);
            PathBuf::from(path)
        };
        Self {
            wal: companion("-wal"),
            shm: companion("-shm"),
            journal: companion("-journal"),
            main,
        }
    }

    pub fn inspect(&self) -> io::Result<Files> {
        let main = regular_file(&self.main)?;
        let wal = regular_file(&self.wal)?;
        let shm = regular_file(&self.shm)?;
        let journal = regular_file(&self.journal)?;
        if main.is_none() && (wal.is_some() || shm.is_some() || journal.is_some()) {
            return Err(io::Error::other(
                "Usage database is missing with recovery files present",
            ));
        }
        Ok(Files { main, wal, shm })
    }
}

fn regular_file(path: &Path) -> io::Result<Option<FileIdentity>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && !emp_files::filesystem::metadata_is_link_or_reparse(&metadata) =>
        {
            metadata
        }
        Ok(_) => return Err(io::Error::other("Expected a regular usage database file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other(
                "Usage database files must not be hard linked",
            ));
        }
        Ok(Some((metadata.dev(), metadata.ino())))
    }
    #[cfg(not(unix))]
    {
        metadata.created().map(Some)
    }
}

pub(super) fn private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn open(path: &Path, flags: OpenFlags) -> io::Result<Connection> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing database directory"))?;
    let directory = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Missing database filename"))?;
    let connection = Connection::open_with_flags(
        directory.canonicalize()?.join(name),
        flags | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(io::Error::other)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(io::Error::other)?;
    Ok(connection)
}

pub(super) struct Database {
    paths: Arc<Paths>,
    pub files: Files,
    pub connection: Connection,
}

impl Database {
    pub fn writer(
        paths: Arc<Paths>,
        initialize: impl FnOnce(&mut Connection) -> Result<()>,
    ) -> Result<Self> {
        let parent = paths.main.parent().ok_or(UsageError)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        fs::create_dir_all(parent)?;
        let mut connection = open(
            &paths.main,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        private(&paths.main)?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        set_journal(&connection, "WAL").map_err(|_| UsageError)?;
        initialize(&mut connection)?;
        let files = paths.inspect()?;
        Ok(Self {
            paths,
            files,
            connection,
        })
    }

    pub fn reader(&self) -> Result<Self> {
        let connection = open(&self.paths.main, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        let files = self.paths.inspect()?;
        if files != self.files {
            connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            return Err(UsageError);
        }
        Ok(Self {
            paths: self.paths.clone(),
            files,
            connection,
        })
    }
}

impl Deref for Database {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if self.paths.inspect().as_ref().ok() != Some(&self.files) {
            let _ = self
                .connection
                .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
    }
}

fn set_journal(connection: &Connection, mode: &str) -> io::Result<()> {
    let selected: String = connection
        .query_row(&format!("PRAGMA journal_mode={mode}"), [], |row| row.get(0))
        .map_err(io::Error::other)?;
    if !selected.eq_ignore_ascii_case(mode) {
        return Err(io::Error::other(
            "Could not set the usage database journal mode",
        ));
    }
    Ok(())
}

impl super::UsageLedger {
    pub fn compact_offline(path: &Path) -> Result<serde_json::Value> {
        let paths = Paths::new(path.to_owned());
        if paths.inspect()?.main.is_none() {
            return Err(UsageError);
        }
        let disk_bytes = || -> Result<u64> {
            let mut total = 0u64;
            for file in [&paths.main, &paths.wal, &paths.shm, &paths.journal] {
                if regular_file(file)?.is_some() {
                    total += fs::metadata(file)?.len();
                }
            }
            Ok(total)
        };
        let before_bytes = disk_bytes()?;
        let mut db = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        let check = |db: &Connection| -> Result<()> {
            if db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))? != "ok" {
                return Err(UsageError);
            }
            Ok(())
        };
        check(&db)?;
        super::sessions::compact(&mut db)?;
        db.execute_batch("VACUUM")?;
        check(&db)?;
        db.close().map_err(|_| UsageError)?;
        let after_bytes = disk_bytes()?;
        Ok(
            serde_json::json!({"before_bytes":before_bytes,"after_bytes":after_bytes,"reclaimed_bytes":before_bytes.saturating_sub(after_bytes)}),
        )
    }
}

pub fn backup_usage_database(source: &Path, target: &Path) -> io::Result<bool> {
    let paths = Paths::new(source.to_owned());
    if paths.inspect()?.main.is_none() {
        return Ok(false);
    }
    let original = open(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    backup(&original, target)?;
    Ok(true)
}

pub(super) fn backup(connection: &Connection, path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    drop(options.open(path)?);
    let result = (|| {
        let mut target = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let snapshot = Backup::new(connection, &mut target).map_err(io::Error::other)?;
        if !matches!(
            snapshot.step(-1).map_err(io::Error::other)?,
            rusqlite::backup::StepResult::Done
        ) {
            return Err(io::Error::other("Could not snapshot the usage database"));
        }
        drop(snapshot);
        set_journal(&target, "DELETE")
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}
