mod blackbox;
mod catalog;
mod credentials;
mod mcp;
mod media;

use std::io::{self, BufReader};
use std::process::ExitCode;
use std::time::Instant;

fn classify_stdio_error_code(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::BrokenPipe => "STDIO_BROKEN_PIPE",
        io::ErrorKind::UnexpectedEof => "STDIO_UNEXPECTED_EOF",
        io::ErrorKind::InvalidData => "STDIO_INVALID_DATA",
        io::ErrorKind::PermissionDenied => "STDIO_PERMISSION_DENIED",
        io::ErrorKind::Interrupted => "STDIO_INTERRUPTED",
        _ => "STDIO_IO_ERROR",
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let host = match args.as_slice() {
        [] | [_] => None,
        [cmd, flag, id] if (cmd == "serve" || cmd == "--self-check") && flag == "--host" => {
            let Some(host) = credentials::Host::parse(id) else {
                eprintln!("tm-media: unsupported host");
                return ExitCode::from(2);
            };
            Some(host)
        }
        _ => {
            eprintln!("Usage: tm-media [serve | --self-check] [--host grok|codex|claude|agy]");
            return ExitCode::from(2);
        }
    };
    match args.first().map(String::as_str) {
        None | Some("serve") => {
            let init_started = Instant::now();
            let runtime = match media::MediaRuntime::new(host) {
                Ok(rt) => rt,
                Err(e) => {
                    let mut ev =
                        blackbox::BlackboxEvent::new(host, "startup", "startup_init", false);
                    ev.op = Some("startup".to_string());
                    ev.error_class = Some("local_error".to_string());
                    ev.error_code = Some("RUNTIME_INIT_FAILED".to_string());
                    ev.elapsed_ms = init_started.elapsed().as_millis() as u64;
                    blackbox::record(ev);
                    eprintln!("tm-media: failed to initialize runtime: {e}");
                    return ExitCode::from(1);
                }
            };
            let stdin = io::stdin();
            let stdout = io::stdout();
            let reader = BufReader::new(stdin.lock());
            let stdio_started = Instant::now();
            if let Err(e) = mcp::run_stdio_server(reader, stdout.lock(), &runtime) {
                let mut ev = blackbox::BlackboxEvent::new(host, "stdio", "stdio_fatal", false);
                ev.op = Some("stdio".to_string());
                ev.error_class = Some("io_error".to_string());
                ev.error_code = Some(classify_stdio_error_code(e.kind()).to_string());
                ev.elapsed_ms = stdio_started.elapsed().as_millis() as u64;
                blackbox::record(ev);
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
            let creds = credentials::media_credentials(host);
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
