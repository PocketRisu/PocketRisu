#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use pocketrisu_backup::{inspect_file, roundtrip_file, Limits};

const USAGE: &str = "\
Usage:
  pocketrisu-backup inspect <INPUT>
  pocketrisu-backup roundtrip <INPUT> <OUTPUT>
";

fn run(args: Vec<OsString>) -> ExitCode {
    if args.is_empty() {
        let _ = io::stderr().write_all(USAGE.as_bytes());
        return ExitCode::from(2);
    }

    let cmd = args[0].to_str();
    match (cmd, args.len()) {
        (Some("-h" | "--help"), 1) => {
            let _ = io::stdout().write_all(USAGE.as_bytes());
            ExitCode::SUCCESS
        }
        (Some("inspect"), 2) => {
            let input = Path::new(&args[1]);
            match inspect_file(input, Limits::default()) {
                Ok(summary) => {
                    let mut out = io::stdout().lock();
                    if let Err(e) = summary.write_report(&mut out).and_then(|()| out.flush()) {
                        let _ =
                            writeln!(io::stderr(), "error: failed to write report ({})", e.kind());
                        return ExitCode::from(1);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    let _ = writeln!(io::stderr(), "error: {err}");
                    ExitCode::from(1)
                }
            }
        }
        (Some("roundtrip"), 3) => {
            let input = Path::new(&args[1]);
            let output = Path::new(&args[2]);
            match roundtrip_file(input, output, Limits::default()) {
                Ok(summary) => {
                    let mut out = io::stdout().lock();
                    if let Err(e) = summary.write_report(&mut out).and_then(|()| out.flush()) {
                        let _ =
                            writeln!(io::stderr(), "error: failed to write report ({})", e.kind());
                        return ExitCode::from(1);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    let _ = writeln!(io::stderr(), "error: {err}");
                    ExitCode::from(1)
                }
            }
        }
        _ => {
            let _ = io::stderr().write_all(USAGE.as_bytes());
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    run(args)
}
