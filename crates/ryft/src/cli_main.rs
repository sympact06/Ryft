//! The `ryft` command for Windows terminals. Ryft's own executable uses the
//! GUI subsystem there, so a terminal neither shows its output nor waits for
//! it; this console executable runs the same commands and opens the app for
//! anything else.

use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().collect();
    match ryft::cli::run(&arguments) {
        Some(code) => code,
        None => ryft::cli::open_app(arguments.get(1..).unwrap_or_default()),
    }
}
