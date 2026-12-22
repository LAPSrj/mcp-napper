#[allow(dead_code)]
#[path = "support/fake_cli.rs"]
mod fake_cli;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const STATELESS: &str = "2026-07-28";

/// The build folder, found from the running test because a Windows build made
/// on Linux has Linux paths compiled in.
fn build_dir() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    test.ancestors().find(|d| d.join("examples").is_dir()).expect("no build folder").to_path_buf()
}

fn exe(name: &str) -> PathBuf {
    build_dir().join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn fake() -> PathBuf {
    exe("examples/fake_cli")
}

fn scratch() -> PathBuf {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let dir = build_dir().join("test-files").join(format!("{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest_file(run: Value, extra: Value) -> PathBuf {
    let path = scratch().join("manifest.json");
    std::fs::write(&path, fake_cli::manifest(run, extra)).unwrap();
    path
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
}

impl Client {
    fn with_args(args: &[&Path]) -> Client {
        let mut child = Command::new(exe("mcp-napper"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let _ = sender.send(serde_json::from_str(&line.unwrap()).unwrap());
            }
        });
        Client { stdin: child.stdin.take(), child, messages }
    }

    fn new(extra: Value) -> Client {
        Client::with_args(&[&manifest_file(json!([{ "command": fake(), "args": ["call"] }]), extra)])
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn next(&self) -> Value {
        self.messages.recv_timeout(Duration::from_secs(20)).expect("no message")
    }

    fn assert_silent(&self, ms: u64) {
        if let Ok(m) = self.messages.recv_timeout(Duration::from_millis(ms)) {
            panic!("unexpected message: {m}");
        }
    }

    fn request(&mut self, id: impl Into<Value>, method: &str, params: Value) -> Value {
        self.send(json!({ "jsonrpc": "2.0", "id": id.into(), "method": method, "params": params }));
        self.next()
    }

    fn start(&mut self, id: impl Into<Value>, tool: &str, arguments: Value) {
        let params = json!({ "name": tool, "arguments": arguments });
        self.send(json!({ "jsonrpc": "2.0", "id": id.into(), "method": "tools/call", "params": params }));
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.start(1, tool, arguments);
        self.next()["result"].take()
    }

    fn pid(&mut self) -> u64 {
        self.call("echo", json!({}))["structuredContent"]["pid"].as_u64().unwrap()
    }

    fn cancel(&mut self, id: impl Into<Value>) {
        let params = json!({ "requestId": id.into(), "reason": "test" });
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": params }));
    }

    fn wait_for_exit(&mut self) -> std::process::ExitStatus {
        let mut status = None;
        eventually("the wrapper to exit", || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        status.unwrap()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn pid_from(file: &Path) -> u64 {
    let mut pid = None;
    eventually("the process ID file", || {
        pid = std::fs::read_to_string(file).ok().and_then(|s| s.parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

#[cfg(target_os = "linux")]
fn is_running(pid: u64) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rsplit(") ").next().is_some_and(|s| !s.is_empty() && !s.starts_with('Z'))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_running(pid: u64) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(windows)]
fn is_running(pid: u64) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid as u32);
        if handle.is_null() {
            return false;
        }
        let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        running
    }
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": STATELESS,
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

// --- protocol ---

#[test]
fn a_client_with_the_handshake_works() {
    let mut c = Client::new(json!({}));
    let init = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } });
    assert_eq!(
        c.request("a", "initialize", init)["result"],
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "fake", "version": "9" },
            "instructions": "Use \"it\".",
        })
    );
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    let list = c.request(2, "tools/list", json!({}));
    assert_eq!(list["id"], 2);
    assert_eq!(list["result"]["tools"][0]["description"], "A  test \n tool");
    assert_eq!(list["result"].as_object().unwrap().len(), 1);
    assert_eq!(c.request(3, "ping", json!({}))["result"], json!({}));
    assert_eq!(c.call("big", json!({ "size": 2 })), json!({ "content": [{ "type": "text", "text": "xx" }] }));
}

#[test]
fn an_unknown_handshake_version_gets_the_newest() {
    let mut c = Client::new(json!({}));
    let r = c.request(1, "initialize", json!({ "protocolVersion": "1999-01-01" }));
    assert_eq!(r["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn a_stateless_client_works() {
    let mut c = Client::new(json!({}));
    let info = json!({ "io.modelcontextprotocol/serverInfo": { "name": "fake", "version": "9" } });
    let d = c.request(1, "server/discover", json!({ "_meta": meta() }));
    assert_eq!(
        d["result"],
        json!({
            "resultType": "complete",
            "supportedVersions": [STATELESS],
            "capabilities": { "tools": {} },
            "instructions": "Use \"it\".",
            "ttlMs": 0,
            "cacheScope": "private",
            "_meta": info,
        })
    );
    let l = c.request(2, "tools/list", json!({ "_meta": meta() }));
    assert_eq!(l["result"]["resultType"], "complete");
    assert_eq!(l["result"]["ttlMs"], 0);
    assert_eq!(l["result"]["tools"][1]["name"], "wait");
    let r = c.request(3, "tools/call", json!({ "name": "big", "arguments": { "size": 1 }, "_meta": meta() }));
    let expected = json!({ "resultType": "complete", "content": [{ "type": "text", "text": "x" }], "_meta": info });
    assert_eq!(r["result"], expected);
    let r = c.request(4, "tools/call", json!({ "name": "meta", "_meta": meta() }));
    assert_eq!(r["result"]["_meta"]["own"], 1);
    assert_eq!(r["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "fake");
    let ack = c.request("s", "subscriptions/listen", json!({ "_meta": meta(), "notifications": { "toolsListChanged": true } }));
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(ack["params"], json!({ "_meta": { "io.modelcontextprotocol/subscriptionId": "s" }, "notifications": {} }));
}

#[test]
fn bad_requests_get_the_right_error() {
    let mut c = Client::new(json!({}));
    let mut version = meta();
    version["io.modelcontextprotocol/protocolVersion"] = json!("1900-01-01");
    let e = c.request(1, "tools/list", json!({ "_meta": version }))["error"].take();
    assert_eq!((&e["code"], &e["data"]), (&json!(-32022), &json!({ "supported": [STATELESS], "requested": "1900-01-01" })));
    let mut incomplete = meta();
    incomplete.as_object_mut().unwrap().remove("io.modelcontextprotocol/clientCapabilities");
    assert_eq!(c.request(2, "tools/list", json!({ "_meta": incomplete }))["error"]["code"], -32602);
    assert_eq!(c.request(3, "resources/list", json!({}))["error"]["code"], -32601);
    assert_eq!(c.request(4, "tools/call", json!({ "name": "nope" }))["error"]["message"], "Unknown tool: nope");
    assert_eq!(c.request(5, "tools/call", json!({}))["error"]["code"], -32602);
    writeln!(c.stdin.as_mut().unwrap(), "{{nope\n\n[]").unwrap();
    assert_eq!(c.next()["error"]["code"], -32700);
    assert_eq!(c.next()["error"]["code"], -32600);
    assert_eq!(c.request(6, "ping", json!({}))["id"], 6);
}

// --- calls ---

#[test]
fn a_call_gets_the_arguments_folder_and_client_id() {
    let mut c = Client::new(json!({}));
    let arguments = json!({ "a": [1.0, "é\n\u{1F600}", null], "b": { "c": 1e15 } });
    let r = c.call("echo", arguments.clone())["structuredContent"].take();
    assert_eq!(r["arguments"], arguments);
    assert_eq!(r["client"], std::process::id().to_string());
    assert_eq!(r["cwd"], json!(std::env::current_dir().unwrap()));
}

#[test]
fn a_process_is_reused_until_its_time_is_up() {
    let mut c = Client::new(json!({ "keepAliveMs": 300 }));
    let first = c.pid();
    assert_eq!(c.pid(), first);
    assert!(is_running(first));
    eventually("the process to stop", || !is_running(first));
    assert_ne!(c.pid(), first);
}

#[test]
fn a_process_can_be_used_for_one_call_only() {
    let mut c = Client::new(json!({ "keepAliveMs": 0 }));
    let first = c.pid();
    assert_ne!(c.pid(), first);
    eventually("the process to stop", || !is_running(first));
}

#[test]
fn calls_run_at_the_same_time_and_one_process_is_kept() {
    let mut c = Client::new(json!({}));
    let dir = scratch();
    let start = Instant::now();
    let files: Vec<PathBuf> = (0..4).map(|i| dir.join(i.to_string())).collect();
    for (i, f) in files.iter().enumerate() {
        c.start(i, "wait", json!({ "ms": 1000, "started": f }));
    }
    (0..4).for_each(|_| drop(c.next()));
    assert!(start.elapsed() < Duration::from_millis(2500), "{:?}", start.elapsed());
    let pids: Vec<u64> = files.iter().map(|f| pid_from(f)).collect();
    eventually("three processes to stop", || pids.iter().filter(|p| is_running(**p)).count() == 1);
}

#[test]
fn calls_wait_when_the_limit_is_reached() {
    let mut c = Client::new(json!({ "maxProcesses": 1 }));
    let start = Instant::now();
    (0..3).for_each(|i| c.start(i, "wait", json!({ "ms": 200 })));
    let ids: Vec<Value> = (0..3).map(|_| c.next()["id"].take()).collect();
    assert_eq!(ids, [0, 1, 2]);
    assert!(start.elapsed() >= Duration::from_millis(600));
}

#[test]
fn large_arguments_and_results_arrive_whole() {
    let mut c = Client::new(json!({}));
    let r = c.call("big", json!({ "size": 20_000_000 }));
    assert_eq!(r["content"][0]["text"].as_str().unwrap().len(), 20_000_000);
    let text = "y".repeat(5_000_000);
    assert_eq!(c.call("echo", json!({ "text": text }))["structuredContent"]["arguments"]["text"], text);
}

#[test]
fn stray_output_is_not_taken_for_the_result() {
    let mut c = Client::new(json!({}));
    assert_eq!(c.call("noise", json!({})), json!({ "content": [] }));
}

#[test]
fn a_result_with_a_broken_encoding_still_arrives() {
    let mut c = Client::new(json!({}));
    assert_eq!(c.call("bad_encoding", json!({}))["content"][0]["text"], "a\u{FFFD}b");
}

#[test]
fn a_crash_fails_only_its_own_call() {
    let mut c = Client::new(json!({}));
    c.start("slow", "wait", json!({ "ms": 1500 }));
    let r = c.call("crash", json!({}));
    let text = r["content"][0]["text"].as_str().unwrap();
    assert_eq!(r["isError"], true);
    assert!(text.starts_with("crash failed: its process ended (exit") && text.contains('7'), "{text}");
    assert!(text.ends_with("something broke"), "{text}");
    assert_eq!(c.call("echo", json!({}))["structuredContent"]["client"], std::process::id().to_string());
    assert_eq!(c.next()["id"], "slow");
}

#[test]
fn a_crash_is_noticed_while_another_process_holds_the_output() {
    let mut c = Client::new(json!({}));
    let r = c.call("orphan", json!({}));
    assert!(r["content"][0]["text"].as_str().unwrap().contains('8'), "{r}");
}

// --- cancelling ---

#[test]
fn cancelling_stops_the_whole_process_tree() {
    let mut c = Client::new(json!({}));
    let started = scratch().join("pid");
    c.start("x", "child", json!({ "started": started }));
    let grandchild = pid_from(&started);
    assert!(is_running(grandchild));
    c.cancel("x");
    eventually("the tree to stop", || !is_running(grandchild));
    c.assert_silent(300);
    c.pid();
}

#[test]
fn an_uncancellable_call_finishes_without_an_answer() {
    let mut c = Client::new(json!({}));
    let finished = scratch().join("done");
    c.start(7, "wait_uncancellable", json!({ "ms": 500, "finished": finished }));
    c.cancel(7);
    c.assert_silent(1000);
    assert!(finished.exists());
    c.pid();
}

#[test]
fn a_waiting_call_can_be_cancelled_before_it_starts() {
    let mut c = Client::new(json!({ "maxProcesses": 1 }));
    let started = scratch().join("pid");
    c.start(1, "wait", json!({ "ms": 500 }));
    c.start(2, "wait_uncancellable", json!({ "ms": 0, "started": started }));
    c.cancel(2);
    assert_eq!(c.next()["id"], 1);
    c.assert_silent(300);
    assert!(!started.exists());
}

#[test]
fn a_cancel_for_an_unknown_call_is_ignored() {
    let mut c = Client::new(json!({}));
    c.cancel(99);
    c.pid();
}

// --- the end of a session ---

fn with_a_running_child() -> (Client, u64) {
    let mut c = Client::new(json!({}));
    let started = scratch().join("pid");
    c.start(1, "child", json!({ "started": started }));
    let pid = pid_from(&started);
    (c, pid)
}

#[test]
fn closing_the_input_stops_everything() {
    let (mut c, grandchild) = with_a_running_child();
    let start = Instant::now();
    c.stdin = None;
    assert!(c.wait_for_exit().success());
    assert!(start.elapsed() < Duration::from_millis(450), "{:?}", start.elapsed());
    eventually("the tree to stop", || !is_running(grandchild));
}

#[cfg(unix)]
#[test]
fn a_signal_stops_everything() {
    for signal in ["-INT", "-TERM"] {
        let (mut c, grandchild) = with_a_running_child();
        Command::new("kill").args([signal, &c.child.id().to_string()]).status().unwrap();
        assert!(c.wait_for_exit().success());
        eventually("the tree to stop", || !is_running(grandchild));
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn killing_the_wrapper_stops_the_running_call() {
    let mut c = Client::new(json!({}));
    let started = scratch().join("pid");
    c.start(1, "wait", json!({ "ms": 60000, "started": started }));
    let pid = pid_from(&started);
    c.child.kill().unwrap();
    eventually("the process to stop", || !is_running(pid));
}

// --- tool changes ---

const CHANGE: Duration = Duration::from_secs(8);

/// A folder for the `accounts` command. It's in the system's temporary folder, so
/// that a Windows build started from WSL watches a Windows folder.
struct Accounts(PathBuf);

impl Accounts {
    fn new() -> Accounts {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mcp-napper-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join("config").join("app")).unwrap();
        Accounts(dir)
    }

    fn config(&self, name: &str) -> PathBuf {
        self.0.join("config").join("app").join(name)
    }

    fn add(&self, name: &str) {
        std::fs::write(self.config(name), "x").unwrap();
    }

    fn client(&self) -> Client {
        let mut c = Client::with_args(&[Path::new("--"), &fake(), Path::new("accounts"), &self.0]);
        let init = c.request("i", "initialize", json!({ "protocolVersion": "2025-11-25" }));
        assert_eq!(init["result"]["capabilities"], json!({ "tools": { "listChanged": true } }));
        c
    }

    fn runs(&self) -> Vec<u64> {
        std::fs::read_to_string(self.0.join("runs")).unwrap().lines().map(|l| l.parse().unwrap()).collect()
    }
}

impl Drop for Accounts {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Client {
    fn wait_for_change(&self) {
        let m = self.messages.recv_timeout(CHANGE).expect("no notification");
        assert_eq!(m, json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }));
    }

    fn has_tool(&mut self, name: &str) -> bool {
        let list = self.request("l", "tools/list", json!({}));
        list["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == name)
    }
}

#[test]
fn adding_and_removing_a_file_updates_the_tools() {
    let a = Accounts::new();
    let mut c = a.client();
    assert!(!c.has_tool("work"));
    a.add("tokens-work");
    c.wait_for_change();
    assert!(c.has_tool("work"));
    std::fs::remove_file(a.config("tokens-work")).unwrap();
    c.wait_for_change();
    assert!(!c.has_tool("work"));
}

#[test]
fn replacing_a_file_in_a_watched_folder_does_nothing() {
    let a = Accounts::new();
    a.add("tokens-work");
    let c = a.client();
    for _ in 0..20 {
        a.add("new");
        std::fs::rename(a.config("new"), a.config("tokens-work")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    c.assert_silent(3000);
    assert_eq!(a.runs().len(), 1);
}

#[test]
fn writing_a_watched_file_updates_the_tools() {
    let a = Accounts::new();
    let mut c = a.client();
    for name in ["first", "second"] {
        std::fs::write(a.0.join("tool"), name).unwrap();
        c.wait_for_change();
        assert!(c.has_tool(name));
    }
    assert!(!c.has_tool("first"));
}

#[test]
fn a_watched_folder_can_be_created_and_replaced_later() {
    let a = Accounts::new();
    std::fs::remove_dir_all(a.0.join("config")).unwrap();
    let mut c = a.client();
    for name in ["one", "two"] {
        std::fs::create_dir_all(a.config("")).unwrap();
        a.add(&format!("tokens-{name}"));
        c.wait_for_change();
        eventually("the tool", || c.has_tool(name));
        std::fs::remove_dir_all(a.0.join("config")).unwrap();
        c.wait_for_change();
        assert!(!c.has_tool(name));
    }
}

#[test]
fn the_client_is_told_only_if_the_tools_are_different() {
    let a = Accounts::new();
    let c = a.client();
    a.add("unrelated");
    c.assert_silent(3500);
    assert_eq!(a.runs().len(), 2);
}

#[test]
fn a_failed_command_keeps_the_tools() {
    let a = Accounts::new();
    a.add("tokens-work");
    let mut c = a.client();
    a.add("broken");
    eventually("the second run", || a.runs().len() == 2);
    c.assert_silent(500);
    assert!(c.has_tool("work"));
    a.add("tokens-other");
    std::fs::remove_file(a.config("broken")).unwrap();
    c.wait_for_change();
    assert!(c.has_tool("other"));
}

#[test]
fn a_change_replaces_kept_processes_and_not_running_calls() {
    let a = Accounts::new();
    let mut c = a.client();
    let before = c.pid();
    let started = a.0.join("started");
    c.start("w", "wait", json!({ "ms": 5000, "started": started }));
    assert_eq!(pid_from(&started), before);
    let idle = c.pid();
    assert_ne!(idle, before);
    a.add("tokens-work");
    c.wait_for_change();
    eventually("the idle process to stop", || !is_running(idle));
    assert!(is_running(before));
    assert_eq!(c.next()["id"], "w");
    eventually("the old process to stop", || !is_running(before));
    c.pid();
}

#[test]
fn a_stateless_client_hears_about_changes_while_subscribed() {
    let a = Accounts::new();
    let mut c = Client::with_args(&[Path::new("--"), &fake(), Path::new("accounts"), &a.0]);
    let listen = |c: &mut Client, id: &str, filter: Value| {
        c.request(id, "subscriptions/listen", json!({ "_meta": meta(), "notifications": filter }))["params"].take()
    };
    let agreed = listen(&mut c, "s", json!({ "toolsListChanged": true, "promptsListChanged": true }));
    assert_eq!(agreed["notifications"], json!({ "toolsListChanged": true }));
    assert_eq!(listen(&mut c, "other", json!({}))["notifications"], json!({}));
    a.add("tokens-work");
    let m = c.messages.recv_timeout(CHANGE).unwrap();
    assert_eq!(m["method"], "notifications/tools/list_changed");
    assert_eq!(m["params"], json!({ "_meta": { "io.modelcontextprotocol/subscriptionId": "s" } }));
    c.cancel("s");
    a.add("tokens-home");
    c.assert_silent(3500);
    assert!(c.has_tool("home"));
}

#[test]
fn sessions_do_not_all_react_at_once() {
    let a = Accounts::new();
    let clients: Vec<Client> = (0..8).map(|_| a.client()).collect();
    a.add("tokens-work");
    clients.iter().for_each(|c| c.wait_for_change());
    let runs = a.runs().split_off(8);
    let spread = runs.iter().max().unwrap() - runs.iter().min().unwrap();
    assert!(spread > 300, "all within {spread} ms");
}

#[test]
fn a_manifest_file_can_be_watched_too() {
    let a = Accounts::new();
    let file = a.0.join("manifest.json");
    let run = json!([{ "command": fake(), "args": ["call"] }]);
    let write = |version: &str| {
        let mut m: Value = serde_json::from_str(&fake_cli::manifest(run.clone(), json!({ "watch": ["${dir}/manifest.json"] }))).unwrap();
        m["tools"][0]["definition"]["name"] = json!(version);
        std::fs::write(&file, m.to_string()).unwrap();
    };
    write("old");
    let mut c = Client::with_args(&[&file]);
    c.request("i", "initialize", json!({ "protocolVersion": "2025-11-25" }));
    write("new");
    c.wait_for_change();
    assert!(c.has_tool("new") && !c.has_tool("old"));
}

#[test]
fn closing_the_input_stops_a_running_manifest_command() {
    let a = Accounts::new();
    let mut c = a.client();
    a.add("slow");
    let pid = pid_from(&a.0.join("slow-pid"));
    assert!(is_running(pid));
    c.stdin = None;
    assert!(c.wait_for_exit().success());
    eventually("the command to stop", || !is_running(pid));
}

// --- manifests ---

#[test]
fn a_command_can_print_the_manifest() {
    let mut c = Client::with_args(&[Path::new("--"), &fake(), Path::new("manifest")]);
    assert_eq!(c.request(1, "tools/list", json!({}))["result"]["tools"][0]["name"], "echo");
    c.pid();
}

#[test]
fn the_first_command_that_exists_runs() {
    let file = manifest_file(json!([{ "command": "no-such-program" }, { "command": "${dir}/fake", "args": ["call"] }]), json!({}));
    std::fs::copy(fake(), file.with_file_name(format!("fake{}", std::env::consts::EXE_SUFFIX))).unwrap();
    Client::with_args(&[&file]).pid();
}

#[test]
fn a_missing_program_is_reported_in_the_result() {
    let mut c = Client::with_args(&[&manifest_file(json!([{ "command": "nope-a" }, { "command": "nope-b" }]), json!({}))]);
    let r = c.call("echo", json!({}));
    assert_eq!(r["content"][0]["text"], "echo could not start: nope-a or nope-b was not found");
    assert_eq!(r["isError"], true);
}

#[test]
fn a_manifest_that_cannot_be_used_stops_the_start() {
    let bad = scratch().join("bad.json");
    std::fs::write(&bad, r#"{"manifestVersion":2,"serverInfo":{},"tools":[]}"#).unwrap();
    for (args, text) in [
        (vec![bad.as_path()], "manifestVersion 2"),
        (vec![Path::new("missing.json")], "missing.json"),
        (vec![Path::new("--"), &fake(), Path::new("unknown")], "failed"),
    ] {
        let out = Command::new(exe("mcp-napper")).args(args).stdin(Stdio::null()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr.contains(text), "{stderr}");
    }
}
