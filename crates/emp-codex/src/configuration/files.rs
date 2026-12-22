use super::IntegrationError;
use std::path::{Path, PathBuf};

pub(crate) fn absolute(path: &Path) -> Result<PathBuf, IntegrationError> {
    std::path::absolute(path).map_err(|_| IntegrationError("integration path is invalid"))
}

pub(super) fn targets_config(recorded: &str, config: &Path) -> Result<bool, IntegrationError> {
    let path = Path::new(recorded);
    let config = absolute(config)?;
    if path == config {
        return Ok(true);
    }
    if path.is_absolute()
        && path.file_name() == config.file_name()
        && let (Some(old), Some(new)) = (path.parent(), config.parent())
        && let (Ok(old), Ok(new)) = (old.canonicalize(), new.canonicalize())
    {
        return Ok(old == new);
    }
    Ok(false)
}

pub(crate) const MAX_CODEX_CONFIG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_LEASE_BYTES: usize = 1024 * 1024;

pub(crate) fn read_text_limited(path: &Path, limit: usize) -> std::io::Result<String> {
    String::from_utf8(emp_state::read_file_limited(path, limit)?)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), IntegrationError> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::PermissionsExt;
        let mode = path
            .metadata()
            .map_or(0o600, |metadata| metadata.permissions().mode() & 0o777);
        emp_files::filesystem::atomic_write(path, bytes, mode, false)
    };
    #[cfg(not(unix))]
    let result = emp_state::filesystem::atomic_write_config(path, bytes);
    result.map_err(|_| IntegrationError("unable to write integration state"))
}

pub(super) struct CodexToml {
    pub body: toml_edit::DocumentMut,
    header: String,
    newline: &'static str,
    trailing_newline: bool,
}

impl CodexToml {
    pub fn read(path: &Path) -> Result<Self, IntegrationError> {
        if path.is_symlink() {
            return Err(IntegrationError(
                "Codex configuration must not be a symlink",
            ));
        }
        let source = match read_text_limited(path, MAX_CODEX_CONFIG_BYTES) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => return Err(IntegrationError("unable to read Codex configuration")),
        };
        Self::parse(&source)
    }

    pub fn parse(source: &str) -> Result<Self, IntegrationError> {
        let text = source.strip_prefix('\u{feff}').unwrap_or(source);
        let comments: usize = text
            .split_inclusive('\n')
            .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            .map(str::len)
            .sum();
        let body = &text[comments..];
        let newline = match source.split_once('\n') {
            Some((line, _)) if line.ends_with('\r') => "\r\n",
            _ => "\n",
        };
        let mut header = source[..source.len() - body.len()].to_owned();
        if comments > 0 && !header.ends_with('\n') {
            header.push_str(newline);
        }
        Ok(Self {
            body: body
                .parse()
                .map_err(|_| IntegrationError("unable to parse Codex TOML config"))?,
            header,
            newline,
            trailing_newline: text.is_empty() || text.ends_with('\n'),
        })
    }

    pub fn render(self) -> String {
        let mut output = self.header;
        let body = self.body.to_string();
        if self.newline == "\r\n" {
            output.push_str(&body.replace('\n', "\r\n"));
        } else {
            output.push_str(&body);
        }
        if !self.trailing_newline && output.ends_with(self.newline) {
            output.truncate(output.len() - self.newline.len());
        }
        output
    }

    pub fn save(self, path: &Path) -> Result<(), IntegrationError> {
        atomic_write(path, self.render().as_bytes())
    }
}
