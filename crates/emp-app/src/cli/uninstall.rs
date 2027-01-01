use crate::services::storage::{Context, Disposal, checked_usage_database, safe_path};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Uninstall {
    config: Option<PathBuf>,
    apply: bool,
    remove_program: bool,
    discard: Option<u64>,
    json: bool,
}

impl Uninstall {
    pub(super) fn parse(
        mut args: impl Iterator<Item = String>,
        compact: bool,
    ) -> Result<Self, String> {
        let mut options = Self {
            config: None,
            apply: false,
            remove_program: false,
            discard: None,
            json: false,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config" => {
                    options.config = Some(PathBuf::from(
                        args.next().ok_or("--config requires a value")?,
                    ))
                }
                "--apply" if !compact => options.apply = true,
                "--remove-program" if !compact => options.remove_program = true,
                "--json" => options.json = true,
                "--discard-team-reports" if !compact => {
                    let count = args
                        .next()
                        .ok_or("--discard-team-reports requires the current count")?;
                    options.discard = Some(
                        count
                            .parse()
                            .map_err(|_| "--discard-team-reports requires the current count")?,
                    );
                }
                _ => {
                    return Err(format!(
                        "unknown {} option: {arg}",
                        if compact {
                            "compact-ledger"
                        } else {
                            "uninstall"
                        }
                    ));
                }
            }
        }
        if options.remove_program && !options.apply {
            return Err("--remove-program requires --apply".to_owned());
        }
        if options.discard.is_some() && !options.apply {
            return Err("--discard-team-reports requires --apply".to_owned());
        }
        Ok(options)
    }

    pub(super) fn compact_ledger(self) -> Result<ExitCode, String> {
        let config = self.config_path()?;
        let state = config.with_file_name("state");
        let path = checked_usage_database(&config)
            .map_err(|error| error.to_string())?
            .ok_or("EMP has no local usage ledger at this configuration path")?;
        let _owner = emp_storage::diagnostics::ServiceOwner::acquire(&state).map_err(
            |_| "Quit this EMP instance first. Its service ownership lock is not available.",
        )?;
        let result = emp_storage::usage::ledger::UsageLedger::compact_offline(&path)
            .map_err(|error| format!("Could not compact the usage ledger: {error}"))?;
        if self.json {
            println!(
                "{}",
                serde_json::to_string(&result).map_err(|error| error.to_string())?
            );
        } else {
            println!(
                "Usage ledger: {} → {} bytes; reclaimed {} bytes.",
                result.before_bytes, result.after_bytes, result.reclaimed_bytes
            );
        }
        Ok(ExitCode::SUCCESS)
    }

    fn config_path(&self) -> Result<PathBuf, String> {
        let config = self.config.clone().unwrap_or_else(emp_state::config_path);
        std::path::absolute(emp_state::filesystem::expand_user(&config))
            .map_err(|error| error.to_string())
    }

    pub(super) fn run(self) -> Result<ExitCode, String> {
        let config = self.config_path()?;
        let home = std::path::absolute(emp_state::config::configured_codex_home())
            .map_err(|error| error.to_string())?;
        safe_path(&home.join("config.toml"))
            .map_err(|_| "The Codex home or config.toml is not a regular, direct path")?;
        let context = Context::new(config, home);
        if self.apply {
            let disposal = self
                .discard
                .map_or(Disposal::AfterReporting, Disposal::Discard);
            let outcome = context
                .apply(disposal, self.remove_program)
                .map_err(|error| error.to_string())?;
            if self.json {
                println!(
                    "{}",
                    serde_json::to_string(&outcome).map_err(|error| error.to_string())?
                );
            } else {
                println!(
                    "Removed {} EMP files ({} bytes). Discarded Team usage records: {}. Unverified repair files retained: {}.",
                    outcome.removed.files,
                    outcome.removed.bytes,
                    outcome.discarded_team_reports,
                    outcome.retained_repair_files
                );
                if outcome.program_removed {
                    println!("The Linux user installation was also removed.");
                } else {
                    program_instructions(&outcome.executable, outcome.program_removal);
                }
            }
        } else {
            let plan = context.plan().map_err(|error| error.to_string())?;
            if self.json {
                println!(
                    "{}",
                    serde_json::to_string(&plan).map_err(|error| error.to_string())?
                );
            } else {
                println!(
                    "Preview only. No local files were removed.\nEMP configuration: {}\nCodex home: {}\nEMP files identified: {} ({} bytes)\nPending Team usage records: {}",
                    plan.config.display(),
                    plan.codex_home.display(),
                    plan.local_data.files,
                    plan.local_data.bytes,
                    plan.pending_team_reports
                );
                for (category, size) in plan.categories {
                    println!(
                        "  {}: {} files ({} bytes)",
                        category.replace('_', " "),
                        size.files,
                        size.bytes
                    );
                }
                if !plan.integration_owned {
                    println!(
                        "No Codex integration ownership was recorded for this instance. Unrecognized Codex integration files are not removed."
                    );
                }
                if plan.pending_team_reports > 0 {
                    println!(
                        "Keep EMP running with Team signed in until reporting finishes, or explicitly forgo these records with --apply --discard-team-reports {}.",
                        plan.pending_team_reports
                    );
                }
                println!(
                    "When ready, quit EMP, then rerun this command with --apply. Codex sessions, user exports, generated images and unrelated files are retained."
                );
                program_instructions(&plan.executable, plan.program_removal);
            }
        }
        Ok(ExitCode::SUCCESS)
    }
}

fn program_instructions(executable: &Path, method: &str) {
    println!("Program file: {}", executable.display());
    match method {
        "linux_user_install" => println!(
            "To also remove the installed EMP executable, shell launcher and application-menu entry, add --remove-program in the same --apply run."
        ),
        "macos_application" => println!(
            "After local removal, move the EMP app that contains this executable to Trash. For a standalone executable, remove only the file shown."
        ),
        "windows_executable" => println!(
            "After this command exits, remove the EMP.exe file shown and any shortcuts you created. If it was installed by a package manager, use that package manager instead."
        ),
        _ => println!(
            "After local removal, remove only the executable shown if you installed it manually. For install-user.sh, also remove its EMP shell launcher and application-menu entry if they still point to this installation. If installed as a Debian package, use the package manager."
        ),
    }
}
