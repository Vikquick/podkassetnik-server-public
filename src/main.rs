use std::process::ExitCode;

use clap::Parser;
use podkassetnik_server::cli::{Cli, run};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Ошибка: {error:#}");
            ExitCode::FAILURE
        }
    }
}
