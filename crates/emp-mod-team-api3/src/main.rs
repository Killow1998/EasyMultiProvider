fn main() -> std::io::Result<()> {
    emp_mod_team_api3::run(std::io::BufReader::new(std::io::stdin()), std::io::stdout())
}
