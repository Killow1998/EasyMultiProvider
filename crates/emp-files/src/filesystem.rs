use atomic_write_file::AtomicWriteFile;
use serde_json::Value;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf, absolute};
use std::sync::{LazyLock, Mutex};
use zeroize::Zeroizing;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt as StdOpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as StdOpenOptionsExt;

pub const MAX_TRANSACTION_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound for one encrypted vault file (credentials and provider keys).
pub const MAX_ENCRYPTED_FILE_BYTES: usize = 16 * 1024 * 1024;
const CONFIG_FILE_MODE: u32 = 0o600;

static FILE_TRANSACTION_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub fn expand_user(path: &Path) -> PathBuf {
    let Some(rest) = path
        .to_str()
        .and_then(|text| text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")))
    else {
        return path.to_path_buf();
    };
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| path.to_path_buf(), |home| PathBuf::from(home).join(rest))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemError {
    ManagedFileUnavailable,
    ManagedFileNotRegular,
    ManagedFileTooLarge,
    ManagedFileRollbackFailed,
    KeyDirectoryUnavailable,
    KeyDirectoryNotRegular,
    KeyFileUnavailable,
    KeyFileNotRegular,
    KeyFileNotOwned,
    KeyFileNotPrivate,
    EnvironmentKeyInvalid,
    KeyFileInvalid,
    KeyFileCannotCreate,
    CredentialFileUnavailable,
    UnsupportedCredentialFormat,
    CredentialDecryptFailed,
    InvalidJson,
    InvalidText,
    CredentialFileTooLarge,
}

impl fmt::Display for FilesystemError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManagedFileUnavailable => formatter.write_str("managed file is unavailable"),
            Self::ManagedFileNotRegular => {
                formatter.write_str("managed file is not a regular file")
            }
            Self::ManagedFileTooLarge => {
                formatter.write_str("managed file is too large for an atomic update")
            }
            Self::ManagedFileRollbackFailed => formatter.write_str("managed file rollback failed"),
            Self::KeyDirectoryUnavailable => {
                formatter.write_str("master key directory is unavailable")
            }
            Self::KeyDirectoryNotRegular => {
                formatter.write_str("master key directory is not a regular directory")
            }
            Self::KeyFileUnavailable => formatter.write_str("master key file is unavailable"),
            Self::KeyFileNotRegular => formatter.write_str("master key file is not a regular file"),
            Self::KeyFileNotOwned => {
                formatter.write_str("master key file is not owned by the current user")
            }
            Self::KeyFileNotPrivate => formatter.write_str("master key file must be private"),
            Self::EnvironmentKeyInvalid => {
                formatter.write_str("EASY_MULTI_PROVIDER_MASTER_KEY is not a valid Fernet key")
            }
            Self::KeyFileInvalid => {
                formatter.write_str("master key file is not a valid Fernet key")
            }
            Self::KeyFileCannotCreate => formatter.write_str("master key file cannot be created"),
            Self::CredentialFileUnavailable => {
                formatter.write_str("encrypted credential file is unavailable")
            }
            Self::UnsupportedCredentialFormat => {
                formatter.write_str("credential file is not encrypted with the supported format")
            }
            Self::CredentialDecryptFailed => formatter
                .write_str("credential file cannot be decrypted with the current master key"),
            Self::InvalidJson => {
                formatter.write_str("encrypted credential content is invalid JSON")
            }
            Self::InvalidText => {
                formatter.write_str("encrypted credential content is not valid text")
            }
            Self::CredentialFileTooLarge => {
                formatter.write_str("encrypted credential file is too large")
            }
        }
    }
}

impl std::error::Error for FilesystemError {}

/// Read at most `limit` bytes, returning `ErrorKind::FileTooLarge` for longer input.
pub fn read_to_limit(reader: &mut impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("file exceeds the {limit}-byte limit"),
        ));
    }
    Ok(data)
}

/// Read a bounded file; oversized inputs fail with `FileTooLarge`, other error kinds are preserved.
pub fn read_file_limited(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    if file.metadata()?.len() > limit as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("file exceeds the {limit}-byte limit"),
        ));
    }
    read_to_limit(&mut file, limit)
}

#[derive(Debug)]
pub enum OpenRegularError {
    NotRegular,
    Io(std::io::Error),
}

impl From<OpenRegularError> for std::io::Error {
    fn from(error: OpenRegularError) -> Self {
        match error {
            OpenRegularError::NotRegular => Self::other(FilesystemError::ManagedFileNotRegular),
            OpenRegularError::Io(error) => error,
        }
    }
}

pub fn open_regular(path: &Path) -> Result<Option<(fs::File, fs::Metadata)>, OpenRegularError> {
    open_existing_regular(path, false)
}

pub fn open_regular_for_update(path: &Path) -> Result<Option<fs::File>, OpenRegularError> {
    Ok(open_existing_regular(path, true)?.map(|(file, _)| file))
}

fn open_existing_regular(
    path: &Path,
    writable: bool,
) -> Result<Option<(fs::File, fs::Metadata)>, OpenRegularError> {
    let regular =
        |metadata: &fs::Metadata| metadata.is_file() && !metadata_is_link_or_reparse(metadata);
    match fs::symlink_metadata(path) {
        Ok(metadata) if !regular(&metadata) => return Err(OpenRegularError::NotRegular),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(OpenRegularError::Io(error)),
        Ok(_) => {}
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path).map_err(OpenRegularError::Io)?;
    let metadata = file.metadata().map_err(OpenRegularError::Io)?;
    if !regular(&metadata) {
        return Err(OpenRegularError::NotRegular);
    }
    Ok(Some((file, metadata)))
}

/// Create a real directory with mode 0700 on Unix or a protected current-user DACL on Windows.
/// Ancestors may be links because system paths such as macOS `/var` and `/tmp` use them.
pub fn create_private_directory(path: &Path) -> Result<(), FilesystemError> {
    let candidate = absolute(path).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    fs::create_dir_all(&candidate).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    let metadata =
        fs::symlink_metadata(&candidate).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    if metadata_is_link_or_reparse(&metadata) || !metadata.is_dir() {
        return Err(FilesystemError::ManagedFileNotRegular);
    }
    set_private_directory(&candidate).map_err(|_| FilesystemError::ManagedFileUnavailable)
}

pub fn create_private_subdirectories(
    root: &Path,
    relative: &Path,
) -> Result<PathBuf, FilesystemError> {
    let mut directory = root.to_owned();
    create_private_directory(&directory)?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(FilesystemError::ManagedFileNotRegular);
        };
        directory.push(name);
        create_private_directory(&directory)?;
    }
    Ok(directory)
}

/// Create a file exclusively with mode 0600 or a protected current-user DACL, then write `data`.
/// Existing paths are never replaced or followed; partial writes are removed.
pub fn write_new_private_file(path: &Path, data: &[u8]) -> Result<(), FilesystemError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    let mut file = options
        .open(path)
        .map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    let result = set_private_file_mode(&file, 0o600).and_then(|()| {
        file.write_all(data)
            .and_then(|()| file.sync_all())
            .map_err(|_| FilesystemError::ManagedFileUnavailable)
    });
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(windows)]
#[doc(hidden)]
pub fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink() || crate::private_windows::metadata_is_reparse(metadata)
}

#[cfg(not(windows))]
#[doc(hidden)]
pub fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Reject existing links/reparse points in every target component before atomic replacement,
/// rechecking missing components after their parent directories are created.
#[doc(hidden)]
pub fn ensure_managed_write_path(path: &Path) -> Result<(), FilesystemError> {
    let candidate = absolute(path).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    for parent in candidate.ancestors().skip(1) {
        match fs::symlink_metadata(parent) {
            Ok(metadata) if metadata_is_link_or_reparse(&metadata) || !metadata.is_dir() => {
                return Err(FilesystemError::ManagedFileNotRegular);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(FilesystemError::ManagedFileUnavailable),
        }
    }
    match fs::symlink_metadata(&candidate) {
        Ok(metadata) if metadata_is_link_or_reparse(&metadata) || !metadata.is_file() => {
            Err(FilesystemError::ManagedFileNotRegular)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(FilesystemError::ManagedFileUnavailable),
    }
}

#[cfg(unix)]
#[doc(hidden)]
pub fn validate_private_key_file(
    _: &fs::File,
    metadata: &fs::Metadata,
) -> Result<(), FilesystemError> {
    // SAFETY: getuid has no preconditions and does not dereference pointers.
    let current_uid = unsafe { libc::getuid() };
    if metadata.uid() != 0 && metadata.uid() != current_uid {
        return Err(FilesystemError::KeyFileNotOwned);
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(FilesystemError::KeyFileNotPrivate);
    }
    Ok(())
}

#[cfg(windows)]
#[doc(hidden)]
pub fn validate_private_key_file(file: &fs::File, _: &fs::Metadata) -> Result<(), FilesystemError> {
    crate::private_windows::validate_private_key_file(file)
}

#[cfg(not(any(unix, windows)))]
#[doc(hidden)]
pub fn validate_private_key_file(_: &fs::File, _: &fs::Metadata) -> Result<(), FilesystemError> {
    Ok(())
}

#[cfg(unix)]
#[doc(hidden)]
pub fn set_private_directory(path: &Path) -> Result<(), FilesystemError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| FilesystemError::KeyDirectoryUnavailable)
}

#[cfg(windows)]
#[doc(hidden)]
pub fn set_private_directory(path: &Path) -> Result<(), FilesystemError> {
    crate::private_windows::set_private_directory(path)
}

#[cfg(not(any(unix, windows)))]
#[doc(hidden)]
pub fn set_private_directory(_: &Path) -> Result<(), FilesystemError> {
    Ok(())
}

/// Atomically replace private configuration without changing caller-owned parent permissions.
pub fn atomic_write_config(path: &Path, data: &[u8]) -> Result<(), FilesystemError> {
    atomic_write(path, data, CONFIG_FILE_MODE, false)
}

/// Persist EMP-owned state with a private file and a private parent directory.
pub fn atomic_write_private_state(path: &Path, data: &[u8]) -> Result<(), FilesystemError> {
    atomic_write(path, data, CONFIG_FILE_MODE, true)
}

pub fn write_catalog_json(path: &Path, value: &Value) -> Result<(), FilesystemError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|_| FilesystemError::InvalidJson)?;
    bytes.push(b'\n');
    ensure_managed_write_path(path)?;
    let parent = path
        .parent()
        .ok_or(FilesystemError::ManagedFileUnavailable)?;
    if !parent.is_dir() {
        if let Err(error) = fs::create_dir(parent)
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(FilesystemError::ManagedFileUnavailable);
        }
        ensure_managed_write_path(path)?;
    }
    replace_file(path, &bytes, CONFIG_FILE_MODE)
}

#[doc(hidden)]
pub fn atomic_write(
    path: &Path,
    data: &[u8],
    mode: u32,
    private_parent: bool,
) -> Result<(), FilesystemError> {
    ensure_managed_write_path(path)?;
    let parent = path
        .parent()
        .ok_or(FilesystemError::ManagedFileUnavailable)?;
    fs::create_dir_all(parent).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    ensure_managed_write_path(path)?;
    if private_parent {
        set_private_directory(parent).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    }
    replace_file(path, data, mode)
}

fn replace_file(path: &Path, data: &[u8], mode: u32) -> Result<(), FilesystemError> {
    let mut file =
        AtomicWriteFile::open(path).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    set_private_file_mode(file.as_file(), mode)?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    #[cfg(all(feature = "test-support", target_os = "linux"))]
    test_commits::before_commit(path)?;
    file.commit()
        .map_err(|_| FilesystemError::ManagedFileUnavailable)?;
    #[cfg(feature = "test-support")]
    test_commits::record(path);
    Ok(())
}

#[cfg(feature = "test-support")]
pub use test_commits::count_commits;

#[cfg(feature = "test-support")]
mod test_commits {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::Mutex,
    };

    static COUNTERS: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

    type DropCheck = fn(Result<(), &'static str>, &str) -> Option<()>;

    pub struct CommitCount {
        path: PathBuf,
        check_drop: DropCheck,
    }

    impl CommitCount {
        pub fn get(&self) -> usize {
            COUNTERS.lock().unwrap()[&self.path]
        }
    }

    impl Drop for CommitCount {
        fn drop(&mut self) {
            let cleanup = COUNTERS
                .lock()
                .map(|mut counters| {
                    counters.remove(&self.path);
                })
                .map_err(|_| "commit counter lock poisoned");
            (self.check_drop)(cleanup, "remove file commit counter");
        }
    }

    pub fn count_commits(path: &Path, check_drop: DropCheck) -> CommitCount {
        let previous = COUNTERS.lock().unwrap().insert(path.to_owned(), 0);
        assert!(previous.is_none());
        CommitCount {
            path: path.to_owned(),
            check_drop,
        }
    }

    pub(super) fn record(path: &Path) {
        if let Some(commits) = COUNTERS.lock().unwrap().get_mut(path) {
            *commits += 1;
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn before_commit(path: &Path) -> Result<(), super::FilesystemError> {
        use super::{FilesystemError, Write, fs};
        if std::env::var_os("EMP_TEST_FAIL_FILE_COMMIT").as_deref() != Some(path.as_os_str()) {
            return Ok(());
        }
        if std::env::var_os("EMP_TEST_FAIL_FILE_COMMIT_MUTATE").is_some() {
            fs::OpenOptions::new()
                .append(true)
                .open(path)
                .and_then(|mut file| file.write_all(b"\n"))
                .expect("mutate fixture before failed replacement");
        }
        Err(FilesystemError::ManagedFileUnavailable)
    }
}

#[cfg(unix)]
#[doc(hidden)]
pub fn set_private_file_mode(file: &fs::File, mode: u32) -> Result<(), FilesystemError> {
    file.set_permissions(fs::Permissions::from_mode(if mode == 0 {
        0o600
    } else {
        mode
    }))
    .map_err(|_| FilesystemError::ManagedFileUnavailable)
}

#[cfg(windows)]
#[doc(hidden)]
pub fn set_private_file_mode(file: &fs::File, _: u32) -> Result<(), FilesystemError> {
    crate::private_windows::set_private_file(file)
}

#[cfg(not(any(unix, windows)))]
#[doc(hidden)]
pub fn set_private_file_mode(_: &fs::File, _: u32) -> Result<(), FilesystemError> {
    Ok(())
}

struct Snapshot {
    path: PathBuf,
    data: Option<Zeroizing<Vec<u8>>>,
    mode: u32,
}

/// A bounded transaction whose uncommitted drop restores files in reverse order as panic-safe best effort.
pub struct FileTransaction {
    snapshots: Vec<Snapshot>,
    active: bool,
}

impl FileTransaction {
    pub fn new() -> Self {
        Self {
            snapshots: Vec::new(),
            active: true,
        }
    }

    pub fn remember(&mut self, path: &Path) -> Result<(), FilesystemError> {
        let path = absolute(path).map_err(|_| FilesystemError::ManagedFileUnavailable)?;
        if self.snapshots.iter().any(|snapshot| snapshot.path == path) {
            return Ok(());
        }
        let snapshot = match open_regular(&path) {
            Ok(Some((mut file, metadata))) => {
                if metadata.len() > MAX_TRANSACTION_FILE_BYTES as u64 {
                    return Err(FilesystemError::ManagedFileTooLarge);
                }
                let data =
                    read_to_limit(&mut file, MAX_TRANSACTION_FILE_BYTES).map_err(|error| {
                        if error.kind() == std::io::ErrorKind::FileTooLarge {
                            FilesystemError::ManagedFileTooLarge
                        } else {
                            FilesystemError::ManagedFileUnavailable
                        }
                    })?;
                Snapshot {
                    path,
                    data: Some(Zeroizing::new(data)),
                    mode: file_mode(&metadata),
                }
            }
            Ok(None) => Snapshot {
                path,
                data: None,
                mode: 0o600,
            },
            Err(OpenRegularError::NotRegular) => {
                return Err(FilesystemError::ManagedFileNotRegular);
            }
            Err(OpenRegularError::Io(_)) => return Err(FilesystemError::ManagedFileUnavailable),
        };
        self.snapshots.push(snapshot);
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<(), FilesystemError> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        for snapshot in self.snapshots.iter().rev() {
            let result = match &snapshot.data {
                Some(data) => atomic_write(&snapshot.path, data, snapshot.mode, false),
                None => match fs::remove_file(&snapshot.path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(_) => Err(FilesystemError::ManagedFileRollbackFailed),
                },
            };
            if result.is_err() {
                return Err(FilesystemError::ManagedFileRollbackFailed);
            }
        }
        self.snapshots.clear();
        Ok(())
    }

    pub fn commit(&mut self) {
        self.active = false;
        self.snapshots.clear();
    }
}

impl Default for FileTransaction {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FileTransaction {
    fn drop(&mut self) {
        if self.active {
            let _ = self.rollback();
        }
    }
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> u32 {
    metadata.permissions().mode()
}

#[cfg(not(unix))]
fn file_mode(_: &fs::Metadata) -> u32 {
    0o600
}

/// Serialize in-process transactions and roll back on error, preserving higher-level failure types.
pub fn with_file_transaction<T, E>(
    operation: impl FnOnce(&mut FileTransaction) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<FilesystemError>,
{
    let _guard = FILE_TRANSACTION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut transaction = FileTransaction::new();
    match operation(&mut transaction) {
        Ok(value) => {
            transaction.commit();
            Ok(value)
        }
        Err(error) => {
            transaction.rollback().map_err(E::from)?;
            Err(error)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn catalog_refresh_cannot_recreate_a_disconnected_profile() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let home = fixture.path().join("profile");
        let catalog = home.join("easy-multi-provider/native-catalog.json");
        let snapshot = serde_json::json!({"models":[]});
        fs::create_dir(&home).unwrap();
        write_catalog_json(&catalog, &snapshot).unwrap();
        fs::rename(&home, fixture.path().join("offline")).unwrap();
        assert!(write_catalog_json(&catalog, &snapshot).is_err());
        assert!(!home.exists());
    }

    #[test]
    fn private_subdirectories_reject_links_at_ancestor_and_leaf() {
        for linked in ["api3", "api3/gateway"] {
            let fixture = emp_test_support::fixture_dir().unwrap();
            let root = fixture.path().join("modules");
            let outside = fixture.path().join("outside");
            let link = root.join(linked);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            fs::create_dir(&outside).unwrap();
            symlink(&outside, &link).unwrap();
            assert_eq!(
                create_private_subdirectories(&root, Path::new("api3/gateway")),
                Err(FilesystemError::ManagedFileNotRegular),
                "{linked}",
            );
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        }
    }
    #[test]
    fn regular_read_reports_open_failure_after_successful_metadata() {
        use std::os::unix::fs::PermissionsExt;

        let dir = emp_test_support::fixture_dir().unwrap();
        let path = dir.path().join("regular");
        fs::write(&path, b"fixture").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(path.symlink_metadata().unwrap().is_file());
        if fs::File::open(&path).is_ok() {
            eprintln!(
                "skipping regular file open permission assertion: current identity can bypass file permissions (CAP_DAC_OVERRIDE)"
            );
            return;
        }
        assert!(matches!(
            open_regular(&path),
            Err(OpenRegularError::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn regular_read_distinguishes_missing_unsafe_and_io_errors() {
        let dir = emp_test_support::fixture_dir().unwrap();
        let root = dir.path();
        let regular = root.join("regular");
        fs::write(&regular, b"fixture").unwrap();
        assert!(open_regular(&regular).unwrap().is_some());
        assert!(open_regular(&root.join("missing")).unwrap().is_none());
        let link = root.join("link");
        symlink(&regular, &link).unwrap();
        assert!(matches!(
            open_regular(&link),
            Err(OpenRegularError::NotRegular)
        ));
        let fifo = root.join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(
            open_regular(&fifo),
            Err(OpenRegularError::NotRegular)
        ));
        assert!(matches!(
            open_regular(&regular.join("child")),
            Err(OpenRegularError::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory
        ));
    }
}
