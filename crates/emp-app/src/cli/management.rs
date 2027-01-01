use super::local::{Error, LocalCore};
use serde_json::{Value, json};
use std::{path::PathBuf, process::ExitCode};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum Operation {
    Status,
    Session,
    Providers,
    Models,
    Accounts,
    Quota,
    Usage,
    Modules,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Query {
    operation: Operation,
    config: Option<PathBuf>,
    port: Option<u16>,
    json: bool,
}

impl Operation {
    pub(super) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "status" => Self::Status,
            "session" => Self::Session,
            "providers" => Self::Providers,
            "models" => Self::Models,
            "accounts" => Self::Accounts,
            "quota" => Self::Quota,
            "usage" => Self::Usage,
            "modules" => Self::Modules,
            _ => return None,
        })
    }

    pub(super) fn command(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Session => "session",
            Self::Providers => "providers list",
            Self::Models => "models list",
            Self::Accounts => "accounts list",
            Self::Quota => "quota",
            Self::Usage => "usage",
            Self::Modules => "modules list",
        }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::Status => "Identify the running local EMP and its management API.",
            Self::Session => {
                "Return the local origin, session credential and remaining lifetime for a trusted same-user client. Treat the output as a secret."
            }
            Self::Providers => "List configured services.",
            Self::Models => "List models and their availability.",
            Self::Accounts => "List subscription accounts without credentials.",
            Self::Quota => "Show cached quota windows without refreshing.",
            Self::Usage => "Show usage totals for the last 24 hours.",
            Self::Modules => "List installed and available modules.",
        }
    }

    pub(super) fn parse(self, mut args: impl Iterator<Item = String>) -> Result<Query, String> {
        if matches!(
            self,
            Self::Providers | Self::Models | Self::Accounts | Self::Modules
        ) && args.next().as_deref() != Some("list")
        {
            return Err(format!("expected EMP {}", self.command()));
        }
        let mut query = Query {
            operation: self,
            config: None,
            port: None,
            json: false,
        };
        while let Some(arg) = args.next() {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
            let mut value = || {
                inline
                    .map(str::to_owned)
                    .or_else(|| args.next())
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{name} requires a value"))
            };
            match name {
                "--config" => query.config = Some(value()?.into()),
                "--port" => {
                    query.port = Some(
                        value()?
                            .parse::<u16>()
                            .ok()
                            .filter(|port| *port != 0)
                            .ok_or("expected a port from 1 to 65535")?,
                    )
                }
                "--json" if inline.is_none() => query.json = true,
                _ => return Err(format!("unknown option for EMP {}", self.command())),
            }
        }
        if self == Self::Session && !query.json {
            return Err("usage: EMP session --json [--config CONFIG] [--port PORT]".into());
        }
        Ok(query)
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Status => "/api/instance",
            Self::Session => unreachable!("sessions are read locally"),
            Self::Providers => "/api/management/v1/services",
            Self::Models => "/api/management/v1/models",
            Self::Accounts | Self::Quota => "/api/accounts",
            Self::Usage => "/api/usage",
            Self::Modules => "/api/modules",
        }
    }
}

impl Query {
    pub(super) fn run(self) -> Result<ExitCode, String> {
        match self.read() {
            Ok(report) => {
                if self.json {
                    println!("{report}");
                } else {
                    display(self.operation, &report);
                }
                Ok(ExitCode::SUCCESS)
            }
            Err(error) if self.json => {
                let code = match error {
                    Error::Configuration => "configuration_invalid",
                    Error::Unavailable => "service_unavailable",
                    Error::WrongInstance => "instance_mismatch",
                    Error::Session => "session_required",
                    Error::InvalidReply => "invalid_response",
                    Error::Http(404) => "unsupported_api",
                    Error::Http(_) => "request_failed",
                };
                println!(
                    "{}",
                    json!({"error":{"code":code,"message":error.message()}})
                );
                Ok(ExitCode::FAILURE)
            }
            Err(error) => Err(error.message()),
        }
    }

    fn read(&self) -> Result<Value, Error> {
        let config = self.config.clone().unwrap_or_else(emp_state::config_path);
        let config = emp_state::config::resolve_user_path(&config);
        let port = match self.port {
            Some(port) => port,
            None => emp_state::load_configuration(Some(&config))
                .map_err(|_| Error::Configuration)?["port"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n != 0)
                .ok_or(Error::Configuration)?,
        };
        let core = LocalCore::connect(&config, port)?;
        let op = self.operation;
        if op == Operation::Session {
            return core.session(&config);
        }
        let data = core.get(
            op.endpoint(),
            (op != Operation::Status).then_some(config.as_path()),
        )?;
        let rows = |field: &str| data[field].as_array().ok_or(Error::InvalidReply);
        match op {
            Operation::Status
                if data["product"] == "EMP"
                    && data["version"].is_string()
                    && data["management"]["version"].is_number() =>
            {
                let mut status = json!({"product":"EMP","version":data["version"],"port":port,"management":data["management"]});
                if let Some(path) = data["skill"].as_str() {
                    status["skill"] = json!(path);
                }
                Ok(status)
            }
            Operation::Providers => Ok(json!({"services":rows("services")?})),
            Operation::Models => Ok(json!({"models":rows("models")?})),
            Operation::Accounts | Operation::Quota => {
                let accounts = std::iter::once(&data["native_account"]).chain(rows("accounts")?);
                if op == Operation::Quota {
                    Ok(quotas(&data, accounts))
                } else {
                    let entries: Vec<_> = accounts
                        .map(|account| {
                            select(
                                account,
                                &[
                                    "id",
                                    "name",
                                    "auth_mode",
                                    "credential_set",
                                    "credential_status",
                                    "enabled",
                                ],
                            )
                        })
                        .collect();
                    Ok(json!({"accounts":entries}))
                }
            }
            Operation::Modules => {
                let modules: Vec<_> = rows("modules")?
                    .iter()
                    .map(|m| {
                        select(
                            m,
                            &[
                                "id",
                                "active",
                                "enabled",
                                "installed_version",
                                "restart_required",
                            ],
                        )
                    })
                    .collect();
                Ok(json!({"modules":modules}))
            }
            Operation::Usage if data["totals"]["requests"].is_number() => Ok(select(
                &data,
                &["start", "end", "currency", "totals", "write_error"],
            )),
            _ => Err(Error::InvalidReply),
        }
    }
}

fn select(row: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&key| row.get(key).map(|v| (key.to_owned(), v.clone())))
            .collect(),
    )
}

fn quotas<'a>(data: &'a Value, accounts: impl Iterator<Item = &'a Value>) -> Value {
    let mut rows = Vec::new();
    let mut push =
        |id: &str, quota: &Value, error: &Value| {
            let windows: Vec<_> = emp_codex::quota_history::snapshot_rows(quota)
            .into_iter()
            .map(|window| json!({
                "limit": window.limit_id, "period": window.window_kind,
                "window_minutes": window.window_minutes, "used_percent": window.used_percent,
                "resets_at": window.resets_at
            }))
            .collect();
            rows.push(json!({"id":id,"error_code":error.as_str(),"windows":windows}));
        };
    for account in accounts {
        if let Some(id) = account["id"].as_str() {
            push(id, &account["quota"], &data["refresh_errors"][id]);
        }
    }
    if let Some(providers) = data["provider_quotas"].as_object() {
        for (id, provider) in providers {
            let sample = &provider["observation"];
            push(id, &sample["quota"], &sample["error_code"]);
        }
    }
    if data["claude_quota"].is_object() {
        push("@claude", &data["claude_quota"], &Value::Null);
    }
    json!({"quota":rows})
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::String(text) => text.replace(char::is_control, " "),
        _ => value.to_string(),
    }
}

fn display(op: Operation, data: &Value) {
    let (rows, columns): (_, &[&str]) = match op {
        Operation::Session => unreachable!("a session requires explicit JSON output"),
        Operation::Status => {
            println!(
                "EMP {} running on 127.0.0.1:{} (management API v{})",
                cell(&data["version"]),
                data["port"],
                data["management"]["version"]
            );
            return;
        }
        Operation::Usage => {
            println!("Last 24 hours");
            if data["write_error"] == true {
                println!("Warning: some usage could not be recorded.");
            }
            if let Some(amount) = data["totals"]["cost_nanos"].as_f64() {
                println!(
                    "Estimated cost for priced requests: {:.6} {}",
                    amount / 1_000_000_000.0,
                    cell(&data["currency"])
                );
            }
            for key in [
                "requests",
                "input_tokens",
                "cached_input_tokens",
                "output_tokens",
                "unpriced_requests",
            ] {
                println!("{key}: {}", cell(&data["totals"][key]));
            }
            return;
        }
        Operation::Quota => {
            for row in data["quota"].as_array().into_iter().flatten() {
                let id = cell(&row["id"]);
                if row["error_code"].is_string() {
                    println!("{id}\t{}", cell(&row["error_code"]));
                }
                if let Some(windows) = row["windows"].as_array() {
                    if windows.is_empty() && row["error_code"].is_null() {
                        println!("{id}\tno cached quota");
                    }
                    for window in windows {
                        let used = window["used_percent"]
                            .as_f64()
                            .map_or_else(|| "unknown".to_owned(), |p| format!("{p}% used"));
                        println!(
                            "{id}\t{} {}\t{} min\t{used}",
                            cell(&window["limit"]),
                            cell(&window["period"]),
                            cell(&window["window_minutes"])
                        );
                    }
                }
            }
            return;
        }
        Operation::Providers => (&data["services"], &["id", "name", "kind", "status"]),
        Operation::Models => (&data["models"], &["id", "service_id", "available"]),
        Operation::Accounts => (
            &data["accounts"],
            &["id", "name", "credential_set", "credential_status"],
        ),
        Operation::Modules => (
            &data["modules"],
            &["id", "installed_version", "active", "restart_required"],
        ),
    };
    println!("{}", columns.join("\t"));
    for row in rows.as_array().into_iter().flatten() {
        println!(
            "{}",
            columns
                .iter()
                .map(|key| cell(&row[key]))
                .collect::<Vec<_>>()
                .join("\t")
        );
    }
}
