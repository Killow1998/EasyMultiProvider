pub use emp_files::filesystem::{
    FileTransaction, FilesystemError, MAX_ENCRYPTED_FILE_BYTES, MAX_TRANSACTION_FILE_BYTES,
    OpenRegularError, atomic_write_config, atomic_write_private_state, create_private_directory,
    create_private_subdirectories, ensure_managed_write_path, expand_user,
    metadata_is_link_or_reparse, open_regular, read_file_limited, read_to_limit,
    set_private_file_mode, with_file_transaction, write_catalog_json, write_new_private_file,
};
pub use emp_storage::{MASTER_KEY_ENV, MASTER_KEY_FILE_ENV, VaultStore};

#[cfg(feature = "test-support")]
pub use emp_files::filesystem::count_commits;
