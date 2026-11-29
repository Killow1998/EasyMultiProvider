use std::process::ExitCode;

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|_| eprintln!("Team worker panicked")));
    match emp_mod_team_api3::run(std::io::BufReader::new(std::io::stdin()), std::io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Team worker failed: {:?}", error.kind());
            ExitCode::FAILURE
        }
    }
}
