use crate::manifest::{find_program, Manifest, Run, Source, Tool};
use crate::protocol::{self, CallParams, CancelParams, Message};
use crate::sys;
use crate::watch::Watch;
use mio::{Events, Interest, Poll, Token};
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

const STDIN: Token = Token(0);
const STDOUT: Token = Token(1);
const SIGNAL: Token = Token(2);
const WATCH: Token = Token(3);
const RELOAD_STDOUT: Token = Token(4);
const RELOAD_STDERR: Token = Token(5);
const FIRST_WORKER: usize = 6;
const PIPES: usize = 3;

/// How long a process may take to exit after its input is closed.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for the exit status of a process that closed its output.
const STATUS_GRACE: Duration = Duration::from_millis(500);
/// How often to check whether a running call's process is still there. Its
/// output can stay open after it dies, held by a process it started.
const LIVENESS_CHECK: Duration = Duration::from_secs(1);
const EXIT_CHECK: Duration = Duration::from_millis(10);
const STDERR_KEPT: usize = 2000;
/// How long the manifest command may take when it runs again.
const RELOAD_LIMIT: Duration = Duration::from_secs(30);

pub struct Server {
    source: Source,
    manifest: Manifest,
    watch: Option<Watch>,
    reload: Option<Reload>,
    /// Whether the client used the handshake, and so expects notifications
    /// without subscribing.
    handshake: bool,
    /// The IDs of the requests that subscribed to tool changes.
    subscriptions: Vec<String>,
    client_pid: u32,
    poll: Poll,
    stdin: sys::Stdin,
    input: Lines,
    stdout: sys::Stdout,
    output: Outgoing,
    workers: Vec<Option<Worker>>,
    queue: VecDeque<Call>,
}

/// The manifest command, running again.
struct Reload {
    process: sys::Process,
    stdout: sys::PipeReader,
    stderr: sys::PipeReader,
    output: Vec<u8>,
    closed: bool,
    until: Instant,
}

struct Call {
    id: String,
    stateless: bool,
    tool: Rc<Tool>,
    request: Vec<u8>,
    cancelled: bool,
}

struct Worker {
    run: Rc<Vec<Run>>,
    /// Started before the tools changed, so it's not used for another call.
    outdated: bool,
    process: sys::Process,
    stdin: Option<sys::PipeWriter>,
    stdout: sys::PipeReader,
    stderr: sys::PipeReader,
    outgoing: Outgoing,
    output: Lines,
    stderr_tail: Vec<u8>,
    state: State,
}

enum State {
    Busy(Call),
    /// Waiting for another call until the given time.
    Idle(Instant),
    /// Expected to exit by the given time, and killed after it.
    Ending(Option<Call>, Instant),
}

impl Server {
    pub fn new(source: Source, manifest: Manifest, client_pid: u32) -> io::Result<Server> {
        let poll = Poll::new()?;
        sys::watch_signals(poll.registry(), SIGNAL)?;
        let stdin = sys::Stdin::new(poll.registry(), STDIN)?;
        let stdout = sys::Stdout::new(poll.registry(), STDOUT)?;
        let mut watch = None;
        if !manifest.watch.is_empty() {
            match sys::Watcher::new(poll.registry(), WATCH, &stdin) {
                Ok(w) => watch = Some(Watch::new(w, manifest.watch.clone())),
                Err(e) => eprintln!("mcp-napper: can't watch for tool changes: {e}"),
            }
        }
        Ok(Server {
            source,
            manifest,
            watch,
            reload: None,
            handshake: false,
            subscriptions: Vec::new(),
            client_pid,
            poll,
            stdin,
            input: Lines::default(),
            stdout,
            output: Outgoing::default(),
            workers: Vec::new(),
            queue: VecDeque::new(),
        })
    }

    /// Serves until the client closes the input, sends a signal, or stops
    /// reading the output.
    pub fn run(&mut self) -> io::Result<()> {
        let result = self.serve();
        self.stop_everything();
        result
    }

    fn serve(&mut self) -> io::Result<()> {
        let mut events = Events::with_capacity(16);
        if self.read_input()? {
            return Ok(());
        }
        loop {
            match self.poll.poll(&mut events, self.next_check()) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => other?,
            }
            for event in &events {
                match event.token() {
                    STDIN => {
                        if self.read_input()? {
                            return Ok(());
                        }
                    }
                    // Handled below, after every kind of event.
                    STDOUT | WATCH => {}
                    SIGNAL => return Ok(()),
                    RELOAD_STDOUT | RELOAD_STDERR => self.read_reload(),
                    Token(t) => self.on_worker_event((t - FIRST_WORKER) / PIPES, (t - FIRST_WORKER) % PIPES),
                }
            }
            self.check_workers();
            self.check_manifest();
            self.output.flush(&mut self.stdout)?;
        }
    }

    /// Returns true when the client closed the input.
    fn read_input(&mut self) -> io::Result<bool> {
        let closed = self.stdin.read(&mut self.input.buf)?;
        while let Some(line) = self.input.next() {
            if !line.trim_ascii().is_empty() {
                self.on_message(&line);
            }
        }
        self.output.flush(&mut self.stdout)?;
        Ok(closed)
    }

    fn send(&mut self, message: &str) {
        self.output.push(message.as_bytes());
    }

    fn on_message(&mut self, line: &[u8]) {
        let message: Message = match serde_json::from_slice(line) {
            Ok(m) => m,
            Err(e) => {
                let code = if e.is_data() { protocol::INVALID_REQUEST } else { protocol::PARSE_ERROR };
                return self.send(&protocol::error("null", code, &e.to_string()));
            }
        };
        let Some(method) = message.method else { return };
        let Some(id) = message.id.map(|i| i.get()) else {
            if method == "notifications/cancelled" {
                if let Some(Ok(p)) = message.params.map(|p| serde_json::from_str::<CancelParams>(p.get())) {
                    self.cancel(p.request_id.get());
                }
            }
            return;
        };
        let stateless = match protocol::is_stateless(id, message.params) {
            Ok(s) => s,
            Err(reply) => return self.send(&reply),
        };
        let result = match (method.as_str(), stateless) {
            ("tools/call", _) => match serde_json::from_str::<CallParams>(message.params.map_or("null", |p| p.get())) {
                Ok(params) => return self.call(id, stateless, params),
                Err(e) => Err((protocol::INVALID_PARAMS, format!("Invalid params: {e}"))),
            },
            ("tools/list", _) => Ok(protocol::list_tools(&self.manifest, stateless)),
            ("initialize", false) => {
                self.handshake = true;
                protocol::initialize(&self.manifest, self.watch.is_some(), message.params)
                    .map_err(|e| (protocol::INVALID_PARAMS, e))
            }
            ("ping", false) => Ok("{}".to_string()),
            ("server/discover", true) => Ok(protocol::discover(&self.manifest, self.watch.is_some())),
            ("server/discover", false) => {
                Err((protocol::INVALID_PARAMS, "_meta is missing io.modelcontextprotocol/protocolVersion".to_string()))
            }
            ("subscriptions/listen", true) => {
                let tools = self.watch.is_some() && protocol::wants_tool_changes(message.params);
                if tools {
                    self.subscriptions.push(id.to_string());
                }
                return self.send(&protocol::acknowledge_subscription(id, tools));
            }
            _ => Err((protocol::METHOD_NOT_FOUND, "Method not found".to_string())),
        };
        let reply = match result {
            Ok(r) => protocol::reply(&self.manifest, id, stateless, &r),
            Err((code, text)) => protocol::error(id, code, &text),
        };
        self.send(&reply);
    }

    fn call(&mut self, id: &str, stateless: bool, params: CallParams) {
        let Some(tool) = self.manifest.tools.iter().find(|t| t.name == params.name).cloned() else {
            let text = format!("Unknown tool: {}", params.name);
            return self.send(&protocol::error(id, protocol::INVALID_PARAMS, &text));
        };
        let arguments = params.arguments.map_or(String::new(), |a| format!(r#","arguments":{}"#, a.get()));
        let request = format!(r#"{{"tool":{}{arguments}}}"#, protocol::quote(&params.name)).into_bytes();
        self.queue.push_back(Call { id: id.to_string(), stateless, tool, request, cancelled: false });
        self.start_queued();
    }

    fn answer(&mut self, call: &Call, result: &str) {
        if !call.cancelled {
            let reply = protocol::reply(&self.manifest, &call.id, call.stateless, result);
            self.send(&reply);
        }
    }

    fn cancel(&mut self, id: &str) {
        self.subscriptions.retain(|s| s != id);
        if let Some(i) = self.queue.iter().position(|c| c.id == id) {
            self.queue.remove(i);
            return;
        }
        for slot in 0..self.workers.len() {
            let Some(w) = &mut self.workers[slot] else { continue };
            let (State::Busy(call) | State::Ending(Some(call), _)) = &mut w.state else { continue };
            if call.id != id || call.cancelled {
                continue;
            }
            call.cancelled = true;
            if call.tool.cancellable {
                self.remove(slot);
                self.start_queued();
            }
            return;
        }
    }

    // --- processes ---

    fn start_queued(&mut self) {
        while let Some(call) = self.queue.front() {
            let run = call.tool.run.clone();
            let slot = match self.find_idle(|w| w.run == run) {
                Some(slot) => slot,
                None => {
                    if self.active() >= self.manifest.max_processes {
                        let Some(other) = self.find_idle(|_| true) else { return };
                        self.close(other);
                    }
                    match self.spawn(run) {
                        Ok(slot) => slot,
                        Err(e) => {
                            let call = self.queue.pop_front().unwrap();
                            let text = format!("{} could not start: {e}", call.tool.name);
                            self.answer(&call, &protocol::tool_error(&text));
                            continue;
                        }
                    }
                }
            };
            let mut call = self.queue.pop_front().unwrap();
            let w = self.workers[slot].as_mut().unwrap();
            w.outgoing.push(&std::mem::take(&mut call.request));
            w.state = State::Busy(call);
            w.stderr_tail.clear();
            w.flush();
        }
    }

    fn active(&self) -> usize {
        self.workers.iter().flatten().filter(|w| !matches!(w.state, State::Ending(..))).count()
    }

    fn find_idle(&self, wanted: impl Fn(&Worker) -> bool) -> Option<usize> {
        self.workers.iter().position(|w| w.as_ref().is_some_and(|w| matches!(w.state, State::Idle(_)) && wanted(w)))
    }

    fn spawn(&mut self, run: Rc<Vec<Run>>) -> io::Result<usize> {
        let Some((program, args)) = run.iter().find_map(|r| Some((find_program(&r.command)?, &r.args))) else {
            let names: Vec<&str> = run.iter().map(|r| r.command.as_str()).collect();
            return Err(io::Error::new(ErrorKind::NotFound, format!("{} was not found", names.join(" or "))));
        };
        let mut spawned = sys::spawn(&program, args, self.client_pid)?;
        let slot = self.workers.iter().position(|w| w.is_none()).unwrap_or_else(|| {
            self.workers.push(None);
            self.workers.len() - 1
        });
        let token = |pipe: usize| Token(FIRST_WORKER + slot * PIPES + pipe);
        let registry = self.poll.registry();
        registry.register(&mut spawned.stdin, token(0), Interest::WRITABLE)?;
        registry.register(&mut spawned.stdout, token(1), Interest::READABLE)?;
        registry.register(&mut spawned.stderr, token(2), Interest::READABLE)?;
        self.workers[slot] = Some(Worker {
            run,
            outdated: false,
            process: spawned.process,
            stdin: Some(spawned.stdin),
            stdout: spawned.stdout,
            stderr: spawned.stderr,
            outgoing: Outgoing::default(),
            output: Lines::default(),
            stderr_tail: Vec::new(),
            state: State::Idle(Instant::now()),
        });
        Ok(slot)
    }

    fn on_worker_event(&mut self, slot: usize, pipe: usize) {
        let Some(w) = self.workers.get_mut(slot).and_then(|w| w.as_mut()) else { return };
        match pipe {
            0 => w.flush(),
            1 => self.read_output(slot),
            _ => w.read_stderr(),
        }
    }

    fn read_output(&mut self, slot: usize) {
        let w = self.workers[slot].as_mut().unwrap();
        let closed = read_available(&mut w.stdout, &mut w.output.buf);
        while let Some(line) = self.workers[slot].as_mut().and_then(|w| w.output.next()) {
            self.on_output(slot, &line);
        }
        let Some(w) = &mut self.workers[slot] else { return };
        if closed && !matches!(w.state, State::Ending(..)) {
            w.expect_exit(STATUS_GRACE);
        }
    }

    fn on_output(&mut self, slot: usize, line: &[u8]) {
        let w = self.workers[slot].as_mut().unwrap();
        let line = String::from_utf8_lossy(line);
        if !matches!(w.state, State::Busy(_)) || !protocol::is_tool_result(&line) {
            let _ = writeln!(io::stderr(), "{line}");
            return;
        }
        let State::Busy(call) = std::mem::replace(&mut w.state, State::Idle(Instant::now())) else { unreachable!() };
        w.state = State::Idle(Instant::now() + call.tool.keep_alive);
        if w.outdated {
            self.close(slot);
        }
        self.answer(&call, &line);
        self.start_queued();

        let w = self.workers[slot].as_ref().unwrap();
        if let State::Idle(until) = w.state {
            let others = self.workers.iter().flatten().filter(|o| o.run == w.run && matches!(o.state, State::Idle(_)));
            if until <= Instant::now() || others.count() > 1 {
                self.close(slot);
            }
        }
    }

    /// Closes a process's input, which tells it to exit.
    fn close(&mut self, slot: usize) {
        let w = self.workers[slot].as_mut().unwrap();
        w.stdin = None;
        w.expect_exit(EXIT_GRACE);
    }

    /// Kills whatever is left of a process and everything it started.
    fn remove(&mut self, slot: usize) -> Option<(Worker, io::Result<std::process::ExitStatus>)> {
        let mut w = self.workers[slot].take()?;
        w.process.kill_tree();
        let status = w.process.wait();
        w.read_stderr();
        Some((w, status))
    }

    fn next_check(&self) -> Option<Duration> {
        let now = Instant::now();
        let workers = self.workers.iter().flatten().map(|w| match w.state {
            State::Busy(_) => LIVENESS_CHECK,
            State::Idle(until) => until.saturating_duration_since(now),
            State::Ending(..) => EXIT_CHECK,
        });
        let manifest = match &self.reload {
            Some(r) if r.closed => Some(EXIT_CHECK),
            Some(r) => Some(r.until.saturating_duration_since(now)),
            None => self.watch.as_ref().and_then(|w| w.due()).map(|d| d.saturating_duration_since(now)),
        };
        workers.chain(manifest).min()
    }

    fn check_workers(&mut self) {
        for slot in 0..self.workers.len() {
            let Some(w) = &mut self.workers[slot] else { continue };
            match w.state {
                State::Idle(until) if until <= Instant::now() => self.close(slot),
                State::Idle(_) => {}
                State::Busy(_) => {
                    if w.process.has_exited() {
                        self.read_output(slot);
                        let Some(w) = &mut self.workers[slot] else { continue };
                        if matches!(w.state, State::Busy(_)) {
                            w.expect_exit(STATUS_GRACE);
                        }
                    }
                }
                State::Ending(_, until) => {
                    let exited = w.process.has_exited();
                    if !exited && until > Instant::now() {
                        continue;
                    }
                    let Some((mut w, status)) = self.remove(slot) else { continue };
                    if let State::Ending(Some(call), _) = std::mem::replace(&mut w.state, State::Idle(Instant::now())) {
                        let how = match status {
                            Ok(s) if exited => format!("its process ended ({s})"),
                            _ => "its process closed its output".to_string(),
                        };
                        let text = format!("{} failed: {how}.\n{}", call.tool.name, String::from_utf8_lossy(&w.stderr_tail));
                        self.answer(&call, &protocol::tool_error(text.trim_end()));
                    }
                    self.start_queued();
                }
            }
        }
    }

    // --- tool changes ---

    fn check_manifest(&mut self) {
        let Some(watch) = &mut self.watch else { return };
        watch.on_wake();
        if let Some(r) = &mut self.reload {
            let exited = r.closed && r.process.has_exited();
            if exited || r.until <= Instant::now() {
                self.finish_reload(exited);
            }
        } else if watch.take_due() {
            if let Err(e) = self.start_reload() {
                keep_tools(&e);
            }
        }
    }

    fn start_reload(&mut self) -> Result<(), String> {
        let Source::Command(command, args) = &self.source else {
            let manifest = Manifest::load(&self.source, self.client_pid)?;
            self.replace_manifest(manifest);
            return Ok(());
        };
        let describe = |e: io::Error| format!("{command}: {e}");
        let program = find_program(command).ok_or_else(|| format!("{command} was not found"))?;
        let mut spawned = sys::spawn(&program, args, self.client_pid).map_err(describe)?;
        let registry = self.poll.registry();
        registry.register(&mut spawned.stdout, RELOAD_STDOUT, Interest::READABLE).map_err(describe)?;
        registry.register(&mut spawned.stderr, RELOAD_STDERR, Interest::READABLE).map_err(describe)?;
        self.reload = Some(Reload {
            process: spawned.process,
            stdout: spawned.stdout,
            stderr: spawned.stderr,
            output: Vec::new(),
            closed: false,
            until: Instant::now() + RELOAD_LIMIT,
        });
        Ok(())
    }

    fn read_reload(&mut self) {
        let Some(r) = &mut self.reload else { return };
        r.closed |= read_available(&mut r.stdout, &mut r.output);
        r.forward_stderr();
    }

    fn finish_reload(&mut self, exited: bool) {
        let Some(mut r) = self.reload.take() else { return };
        r.process.kill_tree();
        let status = r.process.wait();
        r.forward_stderr();
        let Source::Command(command, _) = &self.source else { return };
        let manifest = match status {
            Ok(s) if exited && s.success() => Manifest::from_output(command, &r.output),
            Ok(s) if exited => Err(format!("the manifest command {command} failed ({s})")),
            _ => Err(format!("the manifest command {command} didn't finish in time")),
        };
        match manifest {
            Ok(m) => self.replace_manifest(m),
            Err(e) => keep_tools(&e),
        }
    }

    fn replace_manifest(&mut self, new: Manifest) {
        if let Some(watch) = &mut self.watch {
            watch.set_paths(&new.watch);
        }
        if new == self.manifest {
            return;
        }
        let announce = !new.same_definitions(&self.manifest);
        self.manifest = new;
        for slot in 0..self.workers.len() {
            match &mut self.workers[slot] {
                Some(Worker { state: State::Idle(_), .. }) => self.close(slot),
                Some(w) => w.outdated = true,
                None => {}
            }
        }
        if !announce {
            return;
        }
        if self.handshake {
            self.send(&protocol::tools_changed(None));
        }
        for i in 0..self.subscriptions.len() {
            let message = protocol::tools_changed(Some(&self.subscriptions[i]));
            self.send(&message);
        }
    }

    // --- the end of a session ---

    /// Asks every process to stop, and kills the ones that haven't after the
    /// time the client leaves before it kills the wrapper.
    fn stop_everything(&mut self) {
        let _ = self.output.flush(&mut self.stdout);
        if let Some(r) = &mut self.reload {
            r.process.kill_tree();
            let _ = r.process.wait();
        }
        for w in self.workers.iter_mut().flatten() {
            w.stdin = None;
            w.process.terminate_tree();
        }
        let deadline = Instant::now() + sys::SHUTDOWN_GRACE;
        while Instant::now() < deadline && self.workers.iter_mut().flatten().any(|w| !w.process.has_exited()) {
            std::thread::sleep(Duration::from_millis(5));
        }
        for slot in 0..self.workers.len() {
            self.remove(slot);
        }
    }
}

fn keep_tools(error: &str) {
    eprintln!("mcp-napper: kept the current tools, because reading the manifest again failed: {error}");
}

impl Reload {
    fn forward_stderr(&mut self) {
        let mut chunk = Vec::new();
        read_available(&mut self.stderr, &mut chunk);
        let _ = io::stderr().write_all(&chunk);
    }
}

impl Worker {
    fn flush(&mut self) {
        if let Some(pipe) = &mut self.stdin {
            // A broken pipe means the process ended, which its output reports.
            let _ = self.outgoing.flush(pipe);
        }
    }

    fn read_stderr(&mut self) {
        let mut chunk = Vec::new();
        read_available(&mut self.stderr, &mut chunk);
        let _ = io::stderr().write_all(&chunk);
        self.stderr_tail.extend_from_slice(&chunk);
        let extra = self.stderr_tail.len().saturating_sub(STDERR_KEPT);
        self.stderr_tail.drain(..extra);
    }

    fn expect_exit(&mut self, within: Duration) {
        let until = Instant::now() + within;
        self.state = match std::mem::replace(&mut self.state, State::Idle(until)) {
            State::Busy(call) => State::Ending(Some(call), until),
            State::Ending(call, _) => State::Ending(call, until),
            State::Idle(_) => State::Ending(None, until),
        };
    }
}

/// Reads until there's nothing left for now. Returns true at the end of the stream.
fn read_available(pipe: &mut impl Read, buf: &mut Vec<u8>) -> bool {
    match pipe.read_to_end(buf) {
        Ok(_) => true,
        Err(e) => e.kind() != ErrorKind::WouldBlock,
    }
}

/// Splits incoming bytes into lines.
#[derive(Default)]
struct Lines {
    buf: Vec<u8>,
    searched: usize,
}

impl Lines {
    fn next(&mut self) -> Option<Vec<u8>> {
        let Some(i) = self.buf[self.searched..].iter().position(|b| *b == b'\n') else {
            self.searched = self.buf.len();
            return None;
        };
        let rest = self.buf.split_off(self.searched + i + 1);
        let mut line = std::mem::replace(&mut self.buf, rest);
        self.searched = 0;
        line.pop();
        Some(line)
    }
}

/// Bytes waiting for a pipe that can't take them yet.
#[derive(Default)]
struct Outgoing {
    buf: Vec<u8>,
    sent: usize,
}

impl Outgoing {
    fn push(&mut self, line: &[u8]) {
        self.buf.reserve_exact(line.len() + 1);
        self.buf.extend_from_slice(line);
        self.buf.push(b'\n');
    }

    fn flush(&mut self, pipe: &mut impl Write) -> io::Result<()> {
        while self.sent < self.buf.len() {
            match pipe.write(&self.buf[self.sent..]) {
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        *self = Outgoing::default();
        Ok(())
    }
}
