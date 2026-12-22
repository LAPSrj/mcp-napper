mod manifest;
mod protocol;
mod server;
mod sys;
mod watch;

use manifest::{Manifest, Source};
use std::ffi::OsString;
use std::process::exit;

const USAGE: &str = "\
Usage:
  mcp-napper <manifest.json>         serve the tools listed in a file
  mcp-napper -- <command> [args...]  serve the tools listed in a command's output";

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let source = match args.first().and_then(|a| a.to_str()) {
        Some("--version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return;
        }
        Some("--") if args.len() > 1 => {
            let mut words = args[1..].iter().map(|a| a.to_string_lossy().into_owned());
            Source::Command(words.next().unwrap(), words.collect())
        }
        _ if args.len() == 1 && args[0] != "--" => Source::File(args[0].clone()),
        _ => {
            eprintln!("{USAGE}");
            exit(2);
        }
    };
    let client_pid = sys::client_pid();
    sys::tie_children_to_this_process();
    let result = Manifest::load(&source, client_pid)
        .and_then(|m| server::Server::new(source, m, client_pid).map_err(|e| e.to_string()))
        .and_then(|mut s| s.run().map_err(|e| e.to_string()));
    if let Err(e) = result {
        eprintln!("mcp-napper: {e}");
        exit(1);
    }
}
