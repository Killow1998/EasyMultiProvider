use std::{io, path::PathBuf};

pub(super) struct Program {
    pub(super) executable: PathBuf,
    pub(super) method: &'static str,
    files: Vec<PathBuf>,
}

impl Program {
    pub(super) fn detect() -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        let method = if cfg!(target_os = "macos") {
            "macos_application"
        } else if cfg!(windows) {
            "windows_executable"
        } else {
            "linux_installation"
        };
        #[cfg(target_os = "linux")]
        if let Ok(Some(files)) = linux_user_files(&executable) {
            return Ok(Self {
                executable,
                method: "linux_user_install",
                files,
            });
        }
        Ok(Self {
            executable,
            method,
            files: Vec::new(),
        })
    }

    pub(super) fn supports_removal(&self) -> bool {
        !self.files.is_empty()
    }

    pub(super) fn remove(self) -> io::Result<()> {
        for file in self.files {
            super::uninstall::remove_file(&file)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn linux_user_files(executable: &std::path::Path) -> io::Result<Option<Vec<PathBuf>>> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    else {
        return Ok(None);
    };
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|root| !root.is_empty())
        .map_or_else(|| home.join(".local/share"), PathBuf::from);
    let install = data.join("easy-multi-provider");
    if executable != install.join("EMP") {
        return Ok(None);
    }
    let Some(executable_name) = executable.to_str() else {
        return Ok(None);
    };
    let launcher = home.join(".local/bin/EMP");
    let Some(launcher_name) = launcher.to_str() else {
        return Ok(None);
    };
    let shell_path = executable_name.replace('\'', "'\\''");
    let desktop_path = launcher_name
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$")
        .replace('%', "%%");
    let icon = install.join("easy-multi-provider.svg");
    let shell = format!("#!/bin/sh\nexec '{shell_path}' \"$@\"\n");
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=EMP\nComment=Local multi-provider control plane for Codex\nExec=\"{desktop_path}\"\nIcon={}\nTerminal=false\nCategories=Development;\nStartupNotify=false\n",
        icon.display()
    );
    let desktop = data.join("applications/easy-multi-provider-user.desktop");
    let embedded_icon =
        include_bytes!("../../../../../assets/branding/easy-multi-provider-icon.svg");
    let mut files = Vec::new();
    for (path, expected) in [
        (launcher, shell.as_bytes()),
        (desktop.clone(), entry.as_bytes()),
        (icon, embedded_icon.as_slice()),
    ] {
        super::safe_path(&path)?;
        let is_desktop = path == desktop;
        let limit = expected.len() + usize::from(is_desktop) * 4096;
        match emp_state::read_file_limited(&path, limit) {
            Ok(bytes) if bytes == expected || is_desktop && current_icon_entry(&bytes, &entry) => {
                files.push(path);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(io::Error::other(
                    "The Linux launcher, menu entry, or icon has been modified. Leave program removal to the installer or remove the program manually.",
                ));
            }
        }
    }
    if files
        .iter()
        .all(|path| path == &install.join("easy-multi-provider.svg"))
    {
        return Ok(None);
    }
    super::safe_path(executable)?;
    files.push(executable.to_owned());
    Ok(Some(files))
}

#[cfg(target_os = "linux")]
fn current_icon_entry(actual: &[u8], expected: &str) -> bool {
    let Ok(actual) = std::str::from_utf8(actual) else {
        return false;
    };
    let Some(icon) = actual.lines().find_map(|line| line.strip_prefix("Icon=")) else {
        return false;
    };
    let root = emp_state::config_path().with_file_name("state/app-icons");
    let Some(name) = super::strip(std::path::Path::new(icon), &root) else {
        return false;
    };
    let Some(version) = name.strip_suffix(".png") else {
        return false;
    };
    version.len() == 64
        && version.bytes().all(|byte| byte.is_ascii_hexdigit())
        && actual.lines().count() == expected.lines().count()
        && actual
            .lines()
            .zip(expected.lines())
            .all(|(actual, expected)| {
                actual == expected || actual.starts_with("Icon=") && expected.starts_with("Icon=")
            })
}
