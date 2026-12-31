mod catalog;
mod credentials;
mod mcp;
mod media;

use std::io::{self, BufReader};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => {
            let runtime = match media::MediaRuntime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("tm-media: failed to initialize runtime: {e}");
                    return ExitCode::from(1);
                }
            };
            let stdin = io::stdin();
            let stdout = io::stdout();
            let reader = BufReader::new(stdin.lock());
            if let Err(e) = mcp::run_stdio_server(reader, stdout.lock(), &runtime) {
                eprintln!("tm-media: stdio server error: {e}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        Some("--version" | "-V") => {
            println!("tm-media {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--self-check") => {
            let creds = credentials::resolve_credentials();
            let summary = creds.self_check_json();
            match serde_json::to_string(&summary) {
                Ok(s) => {
                    println!("{s}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("tm-media: failed to serialize self-check JSON: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some(other) => {
            eprintln!("Usage: tm-media [serve | --version | -V | --self-check] (unknown arg: {other})");
            ExitCode::from(2)
        }
    }
}
