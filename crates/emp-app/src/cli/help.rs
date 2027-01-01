pub(super) fn text(command: Option<&str>) -> String {
    if let Some(operation) = command.and_then(super::management::Operation::named) {
        let json = if operation == super::management::Operation::Session {
            "--json"
        } else {
            "[--json]"
        };
        return format!(
            "usage: EMP {} [--config CONFIG] [--port PORT] {json}\n\n{}\nQueries a running local EMP. Does not start a server or open the browser.\n",
            operation.command(),
            operation.description()
        );
    }
    match command {
        Some("compact-ledger") => "usage: EMP compact-ledger [--config CONFIG] [--json]\n\nCompact the existing local usage ledger without deleting usage or Team reports. Quit this EMP instance first.\n".to_owned(),
        Some("uninstall") => "usage: EMP uninstall [--config CONFIG] [--json] [--apply [--discard-team-reports COUNT] [--remove-program]]\n\nPreview this instance's local files and pending Team reports. Quit EMP, then use --apply to restore native Codex and remove verified EMP-owned local data and its matching login item.\nUnreported Team usage blocks removal unless the current count is explicitly discarded. Program removal instructions are shown separately.\n".to_owned(),
        Some("skill") => crate::skill::ENTRY.to_owned(),
        Some("migrate-history") => "usage: EMP migrate-history --thread-id THREAD_ID [--json]\n\nMigrate one closed legacy EMP conversation for direct native Codex resume.\nKeeps a verified backup until the conversion is committed; does not change Codex configuration or other conversations.\nOnly converts EMP-owned checkpoints; cannot decrypt native encrypted agent messages.\n".to_owned(),
        Some("serve") => "usage: EMP serve [-h] [--config CONFIG] [--host HOST] [--port PORT] [--shared] [--open-browser]\n\noptions:\n  -h, --help       show this help message and exit\n  --config CONFIG  EMP JSON configuration path\n  --host HOST      override the local listen host\n  --port PORT      override the local listen port\n  --shared         reuse a matching service; do not newly enable Codex or print a sign-in URL\n  --open-browser   open the management page in the default browser\n".to_owned(),
        Some(name @ ("doctor" | "restore")) => {
            let description = if name == "restore" {
                "Restore native Codex fields and convert coordinated idle EMP history with backups.\nBusy or unverified history stays unchanged. No model requests are made."
            } else { "Read Codex integration status without changing configuration or history." };
            format!("usage: EMP {name} [-h] [--state-dir STATE_DIR] [--json]\n\n{description}\n\noptions:\n  -h, --help            show this help message and exit\n  --state-dir STATE_DIR\n                        EMP local state directory (default: CODEX_HOME/easy-\n                        multi-provider/integration; relative explicit values\n                        resolve from cwd)\n  --json                print the operation result as JSON\n")
        },
        _ => "usage: EMP [-h] [--version] COMMAND ...\n\nEMP Runtime Control Plane commands\n\npositional arguments:\n  COMMAND\n    help skill       read the bundled agent guide offline (also GET /skill/SKILL.md)\n    serve     run the local EMP service without opening a browser\n    status    identify the running local EMP and its management API\n    session --json    obtain a secret session for a trusted local client\n    providers list   list configured services\n    models list      list models and availability\n    accounts list    list subscription accounts\n    quota     show cached quota without refreshing\n    usage     show usage totals for the last 24 hours\n    modules list     list installed and available modules\n    doctor    read Codex integration status without starting a service\n    restore   restore native Codex fields without starting a service\n    compact-ledger  reclaim unused space in the local usage database\n    uninstall  preview or remove EMP-owned files from this device\n    migrate-history  migrate one closed legacy conversation for native resume\n\noptions:\n  -h, --help  show this help message and exit\n  --version   show program's version number and exit\n".to_owned(),
    }
}
