use emp_modules::peer::{Peer, Side};
use std::io::{self, BufReader};

fn main() -> io::Result<()> {
    Peer::connect(
        Side::Module,
        BufReader::new(io::stdin()),
        io::stdout(),
        emp_mod_gateway_api3::handlers(),
    )?
    .wait()
}
