use std::io::{self, Read, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    let mut exit_code: u8 = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--help" => {
                println!("linux-e2e demo binary");
                return ExitCode::SUCCESS;
            }
            "--uname" => {
                let info = linux_e2e::uname().expect("uname");
                println!("{} {} {}", info.sysname, info.release, info.machine);
            }
            "--echo-stdin" => {
                let mut buf = Vec::new();
                io::stdin().read_to_end(&mut buf).expect("read stdin");
                io::stdout().write_all(&buf).expect("write stdout");
            }
            "--stderr" => {
                i += 1;
                if let Some(msg) = args.get(i) {
                    eprintln!("{msg}");
                }
            }
            "--env" => {
                i += 1;
                if let Some(key) = args.get(i) {
                    println!("{}={}", key, std::env::var(key).unwrap_or_default());
                }
            }
            "--write" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    std::fs::write(path, "written-inside-unkernel\n").expect("write file");
                }
            }
            "--exit" => {
                i += 1;
                if let Some(raw) = args.get(i) {
                    exit_code = raw.parse().unwrap_or(1);
                }
            }
            other => {
                println!("arg:{other}");
            }
        }
        i += 1;
    }

    ExitCode::from(exit_code)
}
