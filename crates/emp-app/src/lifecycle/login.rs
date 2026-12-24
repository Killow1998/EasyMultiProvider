use super::{Launch, ServerState};
use std::path::Path;

pub(super) struct LoginItem {
    #[cfg(unix)]
    path: std::path::PathBuf,
    contents: String,
}

impl LoginItem {
    pub(super) fn for_launch(launch: Launch, updating: bool, config: &Path) -> Option<Self> {
        if launch == Launch::Server
            || (launch == Launch::CustomDesktop && !updating)
            || !crate::tray::available()
            || std::env::var_os(emp_state::CONFIG_PATH_ENV).is_some()
        {
            return None;
        }
        let default = emp_state::config_path();
        if !default.is_absolute()
            || (updating && emp_state::config::resolve_user_path(&default) != config)
        {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let exe = exe.to_str()?;
        #[cfg(windows)]
        let contents = format!(r#""{exe}" --emp-resume"#);
        #[cfg(target_os = "linux")]
        let (path, contents) = {
            let path = default
                .parent()?
                .parent()?
                .join("autostart/easy-multi-provider-resume.desktop");
            if exe.contains(['\n', '\r']) {
                return None;
            }
            let exe = exe
                .replace('\\', r"\\")
                .replace('"', r#"\""#)
                .replace('$', r"\$")
                .replace('`', r"\`")
                .replace('\\', r"\\")
                .replace('%', "%%");
            let contents = format!(
                "[Desktop Entry]\nType=Application\nName=EMP\nExec=/usr/bin/env \"{exe}\" --emp-resume\nTerminal=false\n"
            );
            (path, contents)
        };
        #[cfg(target_os = "macos")]
        let (path, contents) = {
            let label = "io.github.Killow1998.EasyMultiProvider.resume";
            let path = std::path::PathBuf::from(std::env::var_os("HOME")?)
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist"));
            let exe = exe
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let contents = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>{exe}</string><string>--emp-resume</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
            );
            (path, contents)
        };
        Some(Self {
            #[cfg(unix)]
            path,
            contents,
        })
    }

    #[cfg(windows)]
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    #[cfg(windows)]
    const VALUE: &str = "EasyMultiProviderResume";

    pub(super) fn registered(&self) -> bool {
        #[cfg(unix)]
        let current = std::fs::read_to_string(&self.path);
        #[cfg(windows)]
        let current = windows_registry::CURRENT_USER
            .open(Self::RUN)
            .and_then(|key| key.get_string(Self::VALUE));
        current.is_ok_and(|value| value == self.contents)
    }

    pub(super) fn register(&self, state: &ServerState) {
        if self.registered() {
            return;
        }
        #[cfg(unix)]
        let result =
            emp_state::filesystem::atomic_write_config(&self.path, self.contents.as_bytes());
        #[cfg(windows)]
        let result = windows_registry::CURRENT_USER
            .create(Self::RUN)
            .and_then(|key| key.set_string(Self::VALUE, &self.contents));
        state.backend.diagnostics.journal.event(
            if result.is_ok() { "info" } else { "warning" },
            "desktop_login_resume",
            &serde_json::json!({"registered": result.is_ok()}),
        );
    }

    pub(super) fn remove(self) {
        if !self.registered() {
            return;
        }
        #[cfg(unix)]
        let result = std::fs::remove_file(self.path);
        #[cfg(windows)]
        let result = windows_registry::CURRENT_USER
            .options()
            .write()
            .open(Self::RUN)
            .and_then(|key| key.remove_value(Self::VALUE));
        if let Err(error) = result {
            eprintln!("EMP could not remove its login item: {error}");
        }
    }
}
