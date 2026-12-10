use std::process::ExitCode;

use cargo_unkernel::cargo_wrap::{run_cargo_wrapper, run_doctor, run_init};
use cargo_unkernel::cli::{ParsedCommand, parse_from};
use cargo_unkernel::runner::{run_binary, run_cache, run_exec, run_warm};

/// Distinct exit code for `cargo-unkernel` infrastructure failures (124 = timeout, 125 = runner error).
const RUNNER_ERROR_EXIT_CODE: u8 = 125;

fn clamp_exit_code(code: i32) -> ExitCode {
    if code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = match std::env::args_os()
        .map(|os| os.into_string())
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(args) => args,
        Err(bad) => {
            eprintln!(
                "cargo-unkernel: argument is not valid UTF-8: {:?}",
                bad.to_string_lossy()
            );
            return ExitCode::from(RUNNER_ERROR_EXIT_CODE);
        }
    };

    let command = match parse_from(raw_args) {
        Ok(cmd) => cmd,
        Err(err) => {
            let code = err.exit_code();
            let _ = err.print();
            return clamp_exit_code(code);
        }
    };

    let result = match command {
        ParsedCommand::RunBinary { opts, binary, args } => run_binary(&opts, &binary, &args),
        ParsedCommand::CargoWrap {
            kind,
            opts,
            forwarded_runner_args,
            cargo_args,
        } => run_cargo_wrapper(kind, &opts, &forwarded_runner_args, &cargo_args),
        ParsedCommand::Warm(vm) => run_warm(&vm),
        ParsedCommand::Cache(action) => run_cache(&action),
        ParsedCommand::Exec {
            opts,
            program,
            args,
        } => run_exec(&opts, &program, &args),
        ParsedCommand::Init {
            write,
            force,
            glibc,
        } => run_init(write, force, glibc),
        ParsedCommand::Doctor { cache_dir } => run_doctor(cache_dir.as_deref()),
    };

    match result {
        Ok(code) => clamp_exit_code(code),
        Err(err) => {
            eprintln!("cargo-unkernel: {err:#}");
            ExitCode::from(RUNNER_ERROR_EXIT_CODE)
        }
    }
}
