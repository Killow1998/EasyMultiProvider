mod server;

fn main() -> std::process::ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let result = if arguments.is_empty() {
        emp_modules::worker(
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
        )
        .map_err(|error| error.to_string())
    } else {
        server::run(&arguments)
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
