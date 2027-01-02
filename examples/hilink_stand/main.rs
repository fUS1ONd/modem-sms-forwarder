#![forbid(unsafe_code)]

#[path = "mod.rs"]
mod hilink_stand;

use std::{env, io, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mut stdin = io::stdin().lock();
    match hilink_stand::cli::run_with_stdin(&args, &mut stdin) {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
