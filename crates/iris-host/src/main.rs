//! Runs a host without a user interface.

use iris_host::cli::{Options, USAGE};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match Options::parse(std::env::args().skip(1))? {
        Some(options) => options.run(),
        None => {
            println!("{USAGE}");
            Ok(())
        }
    }
}
