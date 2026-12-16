fn main() -> std::process::ExitCode {
    if std::env::args_os().len() != 1 {
        eprintln!(
            "Team service commands moved to empt-server. Use the standalone server with the same arguments."
        );
        return std::process::ExitCode::FAILURE;
    }
    match emp_modules::worker(
        emp_modules::Module::Team,
        env!("CARGO_PKG_VERSION"),
        option_env!("EMP_LEGACY_CORE_VERSION"),
        concat!(
            "(()=>{const style=document.getElementById('emp_team_style')||document.head.appendChild(Object.assign(document.createElement('style'),{id:'emp_team_style'}));style.textContent=String.raw`",
            include_str!("../web/team.css"),
            include_str!("../../../modules/team/usage.css"),
            "`;})();\n",
            include_str!("../../../modules/team/usage.js"),
            "\n",
            include_str!("../web/team-workspace.js")
        ),
        emp_mod_team::handle,
    ) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
