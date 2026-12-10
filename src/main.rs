use std::process::ExitCode;

use cargo_unkernel::cli::{ParsedCommand, parse_from};
use cargo_unkernel::runner::{run_binary, run_cache, run_exec, run_warm};

fn main() -> ExitCode {
    let command = match parse_from(std::env::args()) {
        Ok(cmd) => cmd,
        Err(err) => {
            let code = err.exit_code();
            let _ = err.print();
            return ExitCode::from((code & 0xff) as u8);
        }
    };

    let result = match command {
        ParsedCommand::Run { opts, binary, args } => run_binary(&opts, &binary, &args),
        ParsedCommand::Warm(vm) => run_warm(&vm),
        ParsedCommand::Cache(action) => run_cache(&action),
        ParsedCommand::Exec {
            opts,
            program,
            args,
        } => run_exec(&opts, &program, &args),
    };

    match result {
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(err) => {
            eprintln!("cargo-unkernel: {err:#}");
            ExitCode::FAILURE
        }
    }
}
