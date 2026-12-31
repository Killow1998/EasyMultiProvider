use super::*;
use std::{fs, io};

const FORMAT: &str = "emp-team-backup-v1";
const COMPRESSED: &str = "emp-team-backup-v2";
const V1_BYTES: u64 = 64 * 1024 * 1024;
use emp_modules::team_host::MAX_BACKUP_WIRE_BYTES;

#[derive(Serialize, Deserialize)]
struct Backup {
    format: String,
    salt: String,
    data: String,
}

fn io_error(_: io::Error) -> Failure {
    Failure(503, "workspace_backup_io_failed")
}

impl Workspace {
    pub(super) fn backup(&self, who: &Identity) -> Result<Value> {
        if who.role != Role::VpsAdmin {
            return Err(forbidden());
        }
        as_json(snapshot(&self.db, &self.key, true)?)
    }
}

fn snapshot(db: &Connection, key: &FernetKey, web: bool) -> Result<Backup> {
    let temp = tempfile::tempdir().map_err(io_error)?;
    emp_state::filesystem::create_private_directory(temp.path())
        .map_err(|_| io_error(io::Error::other("private snapshot")))?;
    let snapshot = temp.path().join("workspace.sqlite3");
    db.execute("VACUUM INTO ?", [snapshot.to_str().ok_or_else(invalid)?])?;
    let copy = Connection::open(&snapshot)?;
    copy.execute_batch(
        "PRAGMA journal_mode=DELETE;
            PRAGMA secure_delete=ON;
            BEGIN;
            DELETE FROM sessions;
            DELETE FROM join_invites;
            DELETE FROM login_limits;
            DELETE FROM join_limits;
            COMMIT;",
    )?;
    let (salt, check): (Vec<u8>, Vec<u8>) =
        copy.query_row("SELECT salt,check_key FROM workspace", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    decode_vault(key, &check)
        .map_err(|_| Failure(401, "incorrect_workspace_encryption_password"))?;
    drop(copy);
    let source = fs::File::open(snapshot).map_err(io_error)?;
    let (format, data) = if source.metadata().map_err(io_error)?.len() > V1_BYTES {
        let encoder = zstd::stream::read::Encoder::new(source, 3).map_err(io_error)?;
        let mut bytes = Vec::new();
        let max = if web {
            MAX_BACKUP_WIRE_BYTES as u64 + 1
        } else {
            u64::MAX
        };
        encoder
            .take(max)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if web && bytes.len() > MAX_BACKUP_WIRE_BYTES {
            return Err(Failure(413, "workspace_backup_too_large"));
        }
        (COMPRESSED, bytes)
    } else {
        let mut bytes = Vec::new();
        source
            .take(V1_BYTES)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        (FORMAT, bytes)
    };
    let encoded = encode_vault(key, &data);
    drop(data);
    let mut result = Backup {
        format: format.into(),
        salt: URL_SAFE.encode(salt),
        data: String::new(),
    };
    if web && serde_json::to_vec(&result)?.len() + encoded.len() + 1 > MAX_BACKUP_WIRE_BYTES {
        return Err(Failure(413, "workspace_backup_too_large"));
    }
    result.data = String::from_utf8(encoded).expect("ASCII vault format");
    Ok(result)
}

pub(super) fn export(state: &Path, path: &Path, password: &str) -> Result<()> {
    if path.try_exists().map_err(io_error)? {
        return Err(Failure(409, "workspace_backup_destination_exists"));
    }
    let db = Connection::open_with_flags(
        state.join("workspace.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let (salt, check): (Vec<u8>, Vec<u8>) =
        db.query_row("SELECT salt,check_key FROM workspace", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let key = FernetKey::from_encoded(&URL_SAFE.encode(derive(password, &salt)))
        .expect("Fernet key from scrypt");
    decode_vault(&key, &check)
        .map_err(|_| Failure(401, "incorrect_workspace_encryption_password"))?;
    let backup = snapshot(&db, &key, false)?;
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    serde_json::to_writer(&mut file, &backup)
        .map_err(|_| Failure(503, "workspace_backup_io_failed"))?;
    file.as_file().sync_all().map_err(io_error)?;
    file.persist_noclobber(path)
        .map_err(|err| io_error(err.error))?;
    Ok(())
}

pub(super) fn restore(state: &Path, path: &Path, password: &str) -> Result<()> {
    let file = fs::File::open(path).map_err(io_error)?;
    let backup: Backup =
        serde_json::from_reader(io::BufReader::new(file)).map_err(|_| invalid())?;
    let salt = URL_SAFE.decode(backup.salt).map_err(|_| invalid())?;
    if !matches!(backup.format.as_str(), FORMAT | COMPRESSED) || salt.len() != 16 {
        return Err(invalid());
    }
    let key = FernetKey::from_encoded(&URL_SAFE.encode(derive(password, &salt)))
        .expect("Fernet key from scrypt");
    let database = decode_vault(&key, backup.data.as_bytes())
        .map_err(|_| Failure(401, "incorrect_workspace_encryption_password"))?;
    drop(backup.data);
    if backup.format == FORMAT && database.len() as u64 > V1_BYTES {
        return Err(Failure(413, "workspace_backup_too_large"));
    }
    let _owner = lock_state(state)?;
    for name in [
        "workspace.sqlite3",
        "workspace.sqlite3-wal",
        "workspace.sqlite3-shm",
    ] {
        match fs::symlink_metadata(state.join(name)) {
            Ok(_) => return Err(Failure(409, "workspace_restore_destination_exists")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    let temp = tempfile::tempdir_in(state).map_err(io_error)?;
    let snapshot = temp.path().join("workspace.sqlite3");
    if backup.format == COMPRESSED {
        let mut output = tempfile::NamedTempFile::new_in(temp.path()).map_err(io_error)?;
        zstd::stream::copy_decode(database.as_slice(), &mut output).map_err(io_error)?;
        output.as_file().sync_all().map_err(io_error)?;
        output
            .persist_noclobber(&snapshot)
            .map_err(|err| io_error(err.error))?;
    } else {
        emp_state::atomic_write_private_state(&snapshot, &database)
            .map_err(|_| Failure(503, "workspace_backup_io_failed"))?;
    }
    drop(database);
    let copy = Connection::open_with_flags(&snapshot, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: Vec<u8> = copy.query_row(
        "SELECT check_key FROM workspace WHERE salt=?",
        [salt],
        |row| row.get(0),
    )?;
    decode_vault(&key, &check).map_err(|_| invalid())?;
    let valid: String = copy.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if valid != "ok" {
        return Err(invalid());
    }
    drop(copy);
    fs::rename(snapshot, state.join("workspace.sqlite3")).map_err(io_error)
}
