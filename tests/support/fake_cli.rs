//! A stand-in for a server's command, used by the tests.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("manifest") => {
            let me = std::env::current_exe().unwrap();
            let run = json!([{ "command": me, "args": ["call"] }]);
            println!("{}", manifest(run, json!({ "keepAliveMs": 60000 })));
        }
        Some("accounts") => accounts(std::path::Path::new(&args[1])),
        Some("call") => serve(),
        Some("sleep") => std::thread::sleep(Duration::from_secs(120)),
        _ => std::process::exit(2),
    }
}

/// A server with one tool per `tokens-<name>` file in `<dir>/config/app`, and one
/// named by the text in `<dir>/tool`. Notes the time of each run in `<dir>/runs`.
fn accounts(dir: &std::path::Path) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let mut runs = std::fs::File::options().create(true).append(true).open(dir.join("runs")).unwrap();
    // One write, so that lines from several processes don't mix.
    runs.write_all(format!("{}\n", now.as_millis()).as_bytes()).unwrap();
    let config = dir.join("config").join("app");
    let mut names: Vec<String> = std::fs::read_dir(&config)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.unwrap().file_name().to_str()?.strip_prefix("tokens-")?.to_string()))
        .collect();
    names.sort();
    names.extend(std::fs::read_to_string(dir.join("tool")).ok());
    if config.join("broken").exists() {
        eprintln!("broken config");
        std::process::exit(3);
    }
    if config.join("slow").exists() {
        std::fs::write(dir.join("slow-pid"), std::process::id().to_string()).unwrap();
        std::thread::sleep(Duration::from_secs(120));
    }
    let me = std::env::current_exe().unwrap();
    let extra = json!({ "keepAliveMs": 60000, "watch": [config, dir.join("tool")] });
    let mut m: Value = serde_json::from_str(&manifest(json!([{ "command": me, "args": ["call"] }]), extra)).unwrap();
    for name in names {
        let definition = json!({ "name": name, "inputSchema": { "type": "object" } });
        m["tools"].as_array_mut().unwrap().push(json!({ "definition": definition }));
    }
    println!("{m}");
}

pub fn manifest(run: Value, extra: Value) -> String {
    let tool = |name: &str, cancellable: bool| {
        let definition = json!({ "name": name, "description": "A  test \n tool", "inputSchema": { "type": "object" } });
        json!({ "definition": definition, "cancellable": cancellable })
    };
    let mut m = json!({
        "manifestVersion": 1,
        "serverInfo": { "name": "fake", "version": "9" },
        "instructions": "Use \"it\".",
        "run": run,
        "tools": [
            tool("echo", true),
            tool("wait", true),
            tool("wait_uncancellable", false),
            tool("child", true),
            tool("crash", true),
            tool("orphan", true),
            tool("noise", true),
            tool("big", true),
            tool("meta", true),
            tool("bad_encoding", true),
        ],
    });
    m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    serde_json::to_string_pretty(&m).unwrap()
}

fn serve() {
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let args = &request["arguments"];
        let mut result = json!({ "content": [] });
        match request["tool"].as_str().unwrap() {
            "echo" => {
                result["structuredContent"] = json!({
                    "arguments": request.get("arguments"),
                    "pid": std::process::id(),
                    "client": std::env::var("MCP_CLIENT_PID").unwrap(),
                    "cwd": std::env::current_dir().unwrap(),
                })
            }
            "wait" | "wait_uncancellable" => {
                write_file(&args["started"], std::process::id());
                std::thread::sleep(Duration::from_millis(args["ms"].as_u64().unwrap()));
                write_file(&args["finished"], 1);
            }
            "child" => {
                let me = std::env::current_exe().unwrap();
                let child = std::process::Command::new(me).arg("sleep").spawn().unwrap();
                write_file(&args["started"], child.id());
                std::thread::sleep(Duration::from_secs(120));
            }
            "crash" => {
                eprintln!("something broke");
                std::process::exit(7);
            }
            // Ends while a process it started still holds its output open.
            "orphan" => {
                let me = std::env::current_exe().unwrap();
                std::process::Command::new(me).arg("sleep").spawn().unwrap();
                std::process::exit(8);
            }
            "noise" => println!("a log line\n{{\"level\":\"info\"}}"),
            "big" => {
                let text = "x".repeat(args["size"].as_u64().unwrap() as usize);
                result["content"] = json!([{ "type": "text", "text": text }]);
            }
            "bad_encoding" => {
                std::io::stdout().write_all(b"{\"content\":[{\"type\":\"text\",\"text\":\"a\xffb\"}]}\n").unwrap();
                continue;
            }
            "meta" => result["_meta"] = json!({ "own": 1 }),
            other => result["content"] = json!([{ "type": "text", "text": format!("{other} was called") }]),
        }
        let mut out = std::io::stdout().lock();
        writeln!(out, "{result}").unwrap();
        out.flush().unwrap();
    }
}

fn write_file(path: &Value, value: u32) {
    if let Some(path) = path.as_str() {
        std::fs::write(path, value.to_string()).unwrap();
    }
}
