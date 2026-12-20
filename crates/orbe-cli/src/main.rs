//! Orbe command-line entry point.

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    if let Err(error) = orbe_cli::run() {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
        {
            return ExitCode::SUCCESS;
        }
        let _ = writeln!(io::stderr(), "orbe: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
