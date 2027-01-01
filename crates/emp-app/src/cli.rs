use crate::VERSION;
use crate::error::AppError;
use crate::lifecycle::{Launch, run_server};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::ExitCode;
mod control;
pub(crate) mod desktop;
mod help;
mod history_migration;
mod image_mcp;
mod local;
mod management;
mod migrate;
mod uninstall;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cli {
    Version,
    Help(Option<String>),
    Control(control::Control),
    Management(management::Query),
    Uninstall(uninstall::Uninstall),
    CompactLedger(uninstall::Uninstall),
    MigrateHistory {
        thread_id: String,
        json: bool,
    },
    ApplyUpdate(PathBuf),
    ClaudeTurnComplete(PathBuf),
    PreviewCatalog,
    Resume,
    ImageMcp {
        base_url: String,
        key_file: PathBuf,
    },
    MigrateConfig {
        source: PathBuf,
        target: PathBuf,
    },
    Serve {
        config: Option<PathBuf>,
        host: Option<String>,
        port: Option<u16>,
        open_browser: bool,
        shared: bool,
    },
}

pub(crate) fn parse_cli<I>(arguments: I) -> Result<Cli, String>
where
    I: IntoIterator<Item = String>,
{
    let mut arguments = arguments.into_iter();
    let Some(command) = arguments.next() else {
        return Ok(Cli::Serve {
            config: None,
            host: None,
            port: None,
            open_browser: true,
            shared: false,
        });
    };
    if command == "--emp-resume" {
        if arguments.next().is_some() {
            return Err("--emp-resume takes no arguments".into());
        }
        return Ok(Cli::Resume);
    }
    if command == "--emp-preview-catalog" {
        if arguments.next().is_some() {
            return Err("Catalog preview reads one JSON object from stdin".into());
        }
        return Ok(Cli::PreviewCatalog);
    }
    if command == "--emp-image-mcp" {
        let (Some(base_url), Some(key_file), None) =
            (arguments.next(), arguments.next(), arguments.next())
        else {
            return Err("--emp-image-mcp requires a gateway URL and key file".into());
        };
        return Ok(Cli::ImageMcp {
            base_url,
            key_file: PathBuf::from(key_file),
        });
    }
    if command == "--version" {
        return Ok(Cli::Version);
    }
    if command == "--emp-claude-complete" {
        let path = arguments
            .next()
            .ok_or("Claude completion hook requires a path")?;
        if arguments.next().is_some() {
            return Err("Claude completion hook requires one path".into());
        }
        return Ok(Cli::ClaudeTurnComplete(PathBuf::from(path)));
    }
    if command == "--emp-apply-update" {
        let path = arguments
            .next()
            .ok_or("--emp-apply-update requires a plan")?;
        if arguments.next().is_some() {
            return Err("--emp-apply-update requires one plan".into());
        }
        return Ok(Cli::ApplyUpdate(PathBuf::from(path)));
    }
    if command == "--emp-migrate-config" {
        let (Some(source), Some(target), None) =
            (arguments.next(), arguments.next(), arguments.next())
        else {
            return Err(
                "--emp-migrate-config requires SOURCE and TARGET configuration paths".into(),
            );
        };
        return Ok(Cli::MigrateConfig {
            source: PathBuf::from(source),
            target: PathBuf::from(target),
        });
    }
    if matches!(command.as_str(), "--help" | "-h") {
        return Ok(Cli::Help(None));
    }
    let arguments = arguments.collect::<Vec<_>>();
    if command == "help" {
        return match arguments.as_slice() {
            [] => Ok(Cli::Help(None)),
            [topic]
                if topic == "skill"
                    || management::Operation::named(topic).is_some()
                    || matches!(
                        topic.as_str(),
                        "serve"
                            | "doctor"
                            | "restore"
                            | "migrate-history"
                            | "uninstall"
                            | "compact-ledger"
                    ) =>
            {
                Ok(Cli::Help(Some(topic.clone())))
            }
            _ => Err("usage: EMP help [skill | COMMAND]".to_owned()),
        };
    }
    let operation = management::Operation::named(&command);
    if (operation.is_some()
        || matches!(
            command.as_str(),
            "serve" | "doctor" | "restore" | "migrate-history" | "uninstall" | "compact-ledger"
        ))
        && arguments
            .iter()
            .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        return Ok(Cli::Help(Some(command)));
    }
    if let Some(operation) = operation {
        return operation.parse(arguments.into_iter()).map(Cli::Management);
    }
    if matches!(command.as_str(), "doctor" | "restore") {
        return control::Control::parse(&command, arguments.into_iter()).map(Cli::Control);
    }
    if command == "uninstall" {
        return uninstall::Uninstall::parse(arguments.into_iter(), false).map(Cli::Uninstall);
    }
    if command == "compact-ledger" {
        return uninstall::Uninstall::parse(arguments.into_iter(), true).map(Cli::CompactLedger);
    }
    if command == "migrate-history" {
        return history_migration::parse(arguments.into_iter());
    }
    if command != "serve" {
        return Err(format!("unknown command: {command}"));
    }
    let mut config = None;
    let mut host = None;
    let mut port = None;
    let mut open_browser = false;
    let mut shared = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let (name, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(name, value)| {
                (name, Some(value.to_owned()))
            });
        let mut next_value = || {
            inline
                .clone()
                .or_else(|| arguments.next())
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match name {
            "--config" => config = Some(PathBuf::from(next_value()?)),
            "--host" => host = Some(next_value()?),
            "--port" => {
                let raw = next_value()?;
                port = Some(
                    raw.parse::<u16>()
                        .map_err(|_| format!("invalid port: {raw}"))?,
                );
            }
            "--open-browser" if inline.is_none() => open_browser = true,
            "--shared" if inline.is_none() => shared = true,
            _ => return Err(format!("unknown serve option: {argument}")),
        }
    }
    Ok(Cli::Serve {
        config,
        host,
        port,
        open_browser,
        shared,
    })
}

pub(crate) fn is_loopback(host: IpAddr) -> bool {
    host == IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn serve(
    config: Option<PathBuf>,
    host: Option<String>,
    port: Option<u16>,
    launch: Launch,
) -> Result<(), AppError> {
    let config = config.unwrap_or_else(emp_state::config_path);
    let config =
        emp_state::config::resolve_user_path(config.parent().unwrap_or(std::path::Path::new(".")))
            .join(config.file_name().ok_or(AppError::ServerStopped)?);
    loop {
        let configured =
            emp_state::load_configuration(Some(&config)).unwrap_or_else(|_| serde_json::json!({}));
        let host = host
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| configured["host"].as_str().unwrap_or("127.0.0.1"));
        if host != "127.0.0.1" {
            let error = AppError::HostNotLoopback;
            crate::lifecycle::startup_diagnostic::record(&config, launch, false, &error);
            return Err(error);
        }
        let selected_port =
            port.unwrap_or_else(|| configured["port"].as_u64().unwrap_or(4200) as u16);
        let error = match run_server(
            Some(&config),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            selected_port,
            launch,
        ) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if launch == Launch::Login
            || launch.shared()
            || !crate::startup_recovery::recoverable(&error)
        {
            return Err(error);
        }
        let external_key = crate::startup_recovery::external_key();
        if external_key {
            eprintln!(
                "EMP uses an external master key override. Correct EASY_MULTI_PROVIDER_MASTER_KEY or EASY_MULTI_PROVIDER_MASTER_KEY_FILE before restarting. Local settings were not reset."
            );
            return Err(error);
        }
        if !crate::startup_recovery::run(&config, &error, launch.opens_browser(), external_key)? {
            return Ok(());
        }
    }
}

fn codex_home() -> Result<PathBuf, String> {
    emp_state::config::resolve_codex_home(&emp_state::config::configured_codex_home())
        .ok_or_else(|| AppError::CodexHomeUnavailable.to_string())
}

fn serve_error(error: &AppError, english: bool) -> String {
    use emp_state::LockError;
    match error {
        AppError::ServiceLock(lock) => {
            let (chinese, english_message) = match lock {
                LockError::PathUnsafe => (
                    "EMP 的状态目录或服务锁不是普通目录或文件。请检查链接或移走误放的文件／目录，再启动。",
                    "The EMP state directory or service lock is not a regular directory or file. Check for links or misplaced files or folders, then start EMP again.",
                ),
                LockError::OpenFailed => (
                    "无法打开 EMP 的服务锁。请检查状态目录的读写权限、磁盘和安全软件，再启动。",
                    "EMP could not open its service lock. Check state-directory permissions, disk availability and security software, then start EMP again.",
                ),
                _ => (
                    "无法锁定 EMP 状态目录。请检查文件系统是否支持文件锁，并将配置放在本机可写磁盘。",
                    "EMP could not lock its state directory. Check filesystem locking support or move the configuration to a writable local drive.",
                ),
            };
            return if english { english_message } else { chinese }.to_owned();
        }
        AppError::ServiceOwned => {
            return if english {
                "another EMP service owns this configuration. Open the existing EMP window. If you just chose Quit, wait for EMP to finish closing and try again."
            } else {
                "已有 EMP 进程占用此配置。如果刚点过「退出」，请等 EMP 完全退出后重试。若仍在使用，请打开已有窗口，或退出原进程后再启动。"
            }
            .to_owned();
        }
        AppError::CodexHomeUnavailable => return error.to_string(),
        AppError::Io(error) => {
            let hint = match error.kind() {
                std::io::ErrorKind::AddrInUse if !english => {
                    return "其他进程正在使用 EMP 的端口。请退出占用端口的程序，或给 EMP 改用其他端口后再启动。".to_owned();
                }
                std::io::ErrorKind::AddrInUse => {
                    "another process is using the configured port; stop that process or choose another EMP port before restarting"
                }
                std::io::ErrorKind::PermissionDenied => {
                    "access was denied; check file permissions, port restrictions and security software"
                }
                _ => "check the startup I/O error below",
            };
            return format!(
                "EMP could not start: {hint} (kind={:?}, OS error={:?})",
                error.kind(),
                error.raw_os_error()
            );
        }
        AppError::Filesystem(error) => return format!("EMP state setup failed: {error}"),
        _ => {}
    }
    match error {
        AppError::Config(_) | AppError::HostNotLoopback => "EMP configuration is invalid",
        _ => "EMP integration operation failed",
    }
    .to_owned()
}

pub(crate) fn run() -> Result<ExitCode, String> {
    #[cfg(target_os = "linux")]
    if std::env::args_os().len() == 1
        && crate::tray::available()
        && std::env::var_os("EMP_UPDATE_READY").is_none()
        && std::env::var_os("EMP_UPDATE_RESULT").is_none()
    {
        desktop::detach_service().map_err(|error| {
            let error = AppError::Io(error);
            crate::lifecycle::startup_diagnostic::record(
                &emp_state::config_path(),
                Launch::Desktop,
                false,
                &error,
            );
            crate::tray::startup_error(&serve_error(&error, false), false);
            serve_error(&error, true)
        })?;
        return Ok(ExitCode::SUCCESS);
    }
    let parsed = parse_cli(std::env::args().skip(1));
    #[cfg(windows)]
    if !matches!(
        &parsed,
        Ok(Cli::Resume
            | Cli::Serve {
                open_browser: true,
                shared: false,
                ..
            })
    ) {
        // SAFETY: ATTACH_PARENT_PROCESS is a valid console selector and the call takes no pointers.
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
    let command = match parsed {
        Ok(command) => command,
        Err(error) => {
            eprintln!("usage: EMP [-h] [--version] COMMAND ...\nEMP: error: {error}");
            return Ok(ExitCode::from(2));
        }
    };
    match command {
        Cli::Version => print!("EMP {VERSION}{}", if cfg!(windows) { "\r\n" } else { "\n" }),
        Cli::Help(command) => {
            let message = help::text(command.as_deref());
            if cfg!(windows) && command.as_deref() != Some("skill") {
                print!("{}", message.replace('\n', "\r\n"));
            } else {
                print!("{message}");
            }
        }
        Cli::Resume => {
            serve(None, None, None, Launch::Login).map_err(|error| serve_error(&error, true))?
        }
        Cli::Control(command) => return command.run(),
        Cli::Management(query) => return query.run(),
        Cli::Uninstall(command) => return command.run(),
        Cli::CompactLedger(command) => return command.compact_ledger(),
        Cli::ImageMcp { base_url, key_file } => image_mcp::run(&base_url, &key_file)?,
        Cli::ClaudeTurnComplete(path) => {
            std::fs::write(path, b"complete").map_err(|error| error.to_string())?;
        }
        Cli::PreviewCatalog => {
            let input: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())
                .map_err(|error| error.to_string())?;
            let mut config = emp_state::normalize_configuration(Some(&input["config"]))
                .map_err(|error| error.to_string())?;
            for field in ["catalog_models", "catalog_families"] {
                config[field] = input["config"][field].clone();
            }
            serde_json::to_writer(
                std::io::stdout().lock(),
                &emp_codex::management_views::aggregate_views(&config, &input["catalog"]),
            )
            .map_err(|error| error.to_string())?;
        }
        Cli::MigrateHistory { thread_id, json } => return history_migration::run(&thread_id, json),
        Cli::ApplyUpdate(path) => {
            return emp_updater::worker::run(&path)
                .map(ExitCode::from)
                .map_err(|error| error.to_string());
        }
        Cli::MigrateConfig { source, target } => {
            let backup = migrate::migrate(&source, &target)
                .map_err(|error| format!("configuration migration failed: {error}"))?;
            if let Some(backup) = backup {
                println!("{}", backup.display());
            }
        }
        Cli::Serve {
            config,
            host,
            port,
            open_browser,
            shared,
        } => {
            let path = config.clone().unwrap_or_else(emp_state::config_path);
            let launch = if shared {
                Launch::Shared { open_browser }
            } else if !open_browser {
                Launch::Server
            } else if config.is_none() && host.is_none() && port.is_none() {
                Launch::Desktop
            } else {
                Launch::CustomDesktop
            };
            if let Err(error) = serve(config, host, port, launch) {
                let message = serve_error(&error, true);
                if open_browser && !shared && crate::tray::available() {
                    let english = emp_state::load_configuration(Some(&path))
                        .is_ok_and(|config| config["language"] == "en");
                    crate::tray::startup_error(&serve_error(&error, english), english);
                }
                return Err(message);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
