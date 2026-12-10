//! Keep the old application's process handle open throughout an update.
use crate::Result;
use crate::package::{KillOnDrop, http};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) struct Parent {
    process: KillOnDrop,
    pub(super) session: String,
    port: u16,
    pub(super) identity: serde_json::Value,
}

pub(super) fn environment(command: &mut Command, root: &Path, config: &Path) {
    command
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("APPDATA", root.join("appdata"))
        .env("LOCALAPPDATA", root.join("local-appdata"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_CACHE_HOME", root.join("xdg-cache"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("CODEX_HOME", root.join("codex-home"))
        .env("EASY_MULTI_PROVIDER_CONFIG", config)
        .env("EASY_MULTI_PROVIDER_MASTER_KEY", "")
        .env(
            "EASY_MULTI_PROVIDER_MASTER_KEY_FILE",
            root.join("master.key"),
        )
        .env_remove("EMP_UPDATE_READY")
        .env_remove("EMP_UPDATE_RESULT")
        .stdin(Stdio::null());
    command
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("all_proxy", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, 0x0800_0000);
}

impl Parent {
    pub(super) fn start(binary: &Path, root: &Path, config: &Path, port: u16) -> Result<Self> {
        let log_path = root.join("old-emp-output.txt");
        let log = fs::File::create(&log_path).map_err(|error| error.to_string())?;
        let mut command = Command::new(binary);
        environment(&mut command, root, config);
        command
            .args(["serve", "--config"])
            .arg(config)
            .args(["--port", &port.to_string()])
            .stdout(log.try_clone().map_err(|error| error.to_string())?)
            .stderr(log);
        let mut process = KillOnDrop(command.spawn().map_err(|error| error.to_string())?);
        let pid = process.0.id();
        let created = emp_updater::created(pid).ok_or("old EMP birth time unavailable")?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let bootstrap = loop {
            if process
                .0
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_some()
            {
                return Err("old EMP exited before the update".into());
            }
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            if let Some(token) = log
                .lines()
                .find_map(|line| line.strip_prefix("Open in browser: "))
                .and_then(|url| url.split_once("bootstrap=").map(|(_, token)| token.trim()))
            {
                break token.to_owned();
            }
            if Instant::now() >= deadline {
                return Err("old EMP did not start".into());
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "旧 EMP 通过启动日志报告地址，以固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(100));
        };
        let (status, body) = http(
            port,
            "POST",
            "/api/session",
            &[("X-EMP-Bootstrap", &bootstrap)],
        )?;
        let session = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value["session"].as_str().map(str::to_owned))
            .filter(|_| status == 200)
            .ok_or("old EMP session unavailable")?;
        Ok(Self {
            process,
            session,
            port,
            identity: serde_json::json!({"pid":pid,"created":created}),
        })
    }

    pub(super) fn quit(&mut self) -> Result {
        let (status, _) = http(
            self.port,
            "POST",
            "/api/quit",
            &[("X-EMP-Session", &self.session)],
        )?;
        if status != 200 {
            return Err(format!("old EMP quit returned {status}"));
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self
                .process
                .0
                .try_wait()
                .map_err(|error| error.to_string())?
            {
                if !status.success() {
                    return Err(format!("old EMP exited with {status}"));
                }
                break;
            }
            if Instant::now() >= deadline {
                return Err("old EMP did not exit".into());
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }
}

pub(super) fn poll<T>(seconds: u64, mut probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(value) = probe()? {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out after {seconds}s"));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "验收轮询文件回执和原生子进程状态"
        )]
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn stop_restarted(profile: &Path, port: u16) -> Result {
    let running = fs::read_dir(profile.join("state/logs"))
        .into_iter()
        .flatten()
        .flatten()
        .find_map(|file| {
            let journal = fs::read_to_string(file.path()).ok()?;
            let first: Value = serde_json::from_str(journal.lines().next()?).ok()?;
            let pid = u32::try_from(first["fields"]["pid"].as_u64()?).ok()?;
            (first["event"] == "process_start").then_some((pid, emp_updater::created(pid)?))
        });
    let Some((pid, created)) = running else {
        return Ok(());
    };
    if let Ok(session) = super::legacy::read_json(&profile.join("state/web-session.json"))
        && let Some(token) = session["token"].as_str()
    {
        let _ = http(port, "POST", "/api/quit", &[("X-EMP-Session", token)]);
    }
    let exited = || Ok((emp_updater::created(pid) != Some(created)).then_some(()));
    if poll(10, exited).is_err() && exited()?.is_none() {
        #[cfg(windows)]
        let mut stop = Command::new("taskkill");
        #[cfg(windows)]
        stop.args(["/PID", &pid.to_string(), "/T", "/F"]);
        #[cfg(unix)]
        let mut stop = Command::new("kill");
        #[cfg(unix)]
        stop.args(["-KILL", &pid.to_string()]);
        let _ = stop.status();
        poll(5, exited).map_err(|error| format!("stop restarted PID {pid}: {error}"))?;
    }
    Ok(())
}
