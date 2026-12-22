use serde::Deserialize;
use serde_json::value::RawValue;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

/// Set in every process the wrapper starts. A server that used its parent's
/// process ID to find the session reads this instead.
pub const CLIENT_PID_VAR: &str = "MCP_CLIENT_PID";

const DIR_VAR: &str = "${dir}";
const DEFAULT_KEEP_ALIVE_MS: u64 = 10_000;
const DEFAULT_MAX_PROCESSES: usize = 8;

pub enum Source {
    File(OsString),
    Command(String, Vec<String>),
}

#[derive(PartialEq)]
pub struct Manifest {
    pub server_info: String,
    pub instructions: Option<String>,
    pub tools: Vec<Rc<Tool>>,
    pub max_processes: usize,
    /// Files and folders whose changes mean that the tools may have changed.
    pub watch: Vec<PathBuf>,
}

#[derive(PartialEq)]
pub struct Tool {
    pub name: String,
    pub definition: String,
    pub cancellable: bool,
    pub keep_alive: Duration,
    /// Tools with equal lists share processes.
    pub run: Rc<Vec<Run>>,
}

#[derive(Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawManifest {
    manifest_version: u32,
    server_info: Box<RawValue>,
    instructions: Option<String>,
    #[serde(default)]
    run: Vec<Run>,
    keep_alive_ms: Option<u64>,
    max_processes: Option<usize>,
    #[serde(default)]
    watch: Vec<String>,
    tools: Vec<RawTool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawTool {
    definition: Box<RawValue>,
    #[serde(default)]
    cancellable: bool,
    run: Option<Vec<Run>>,
    keep_alive_ms: Option<u64>,
}

#[derive(Deserialize)]
struct ToolName {
    name: String,
}

impl Manifest {
    /// Reads the manifest, waiting for the command if it comes from one.
    pub fn load(source: &Source, client_pid: u32) -> Result<Manifest, String> {
        match source {
            Source::File(path) => {
                let label = path.to_string_lossy().into_owned();
                let full = std::path::absolute(path).map_err(|e| format!("{label}: {e}"))?;
                let text = std::fs::read_to_string(&full).map_err(|e| format!("{label}: {e}"))?;
                let dir = full.parent().unwrap_or(Path::new("")).to_string_lossy().into_owned();
                Manifest::parse(&text, Some(&dir)).map_err(|e| format!("{label}: {e}"))
            }
            Source::Command(command, args) => {
                let program = find_program(command).ok_or_else(|| format!("{command} was not found"))?;
                let out = Command::new(program)
                    .args(args)
                    .env(CLIENT_PID_VAR, client_pid.to_string())
                    .stdin(Stdio::null())
                    .stderr(Stdio::inherit())
                    .output()
                    .map_err(|e| format!("{command}: {e}"))?;
                if !out.status.success() {
                    return Err(format!("the manifest command {command} failed ({})", out.status));
                }
                Manifest::from_output(command, &out.stdout)
            }
        }
    }

    pub fn from_output(command: &str, output: &[u8]) -> Result<Manifest, String> {
        let text = std::str::from_utf8(output).map_err(|e| format!("the output of {command}: {e}"))?;
        Manifest::parse(text, None).map_err(|e| format!("the output of {command}: {e}"))
    }

    pub fn same_definitions(&self, other: &Manifest) -> bool {
        self.tools.iter().map(|t| &t.definition).eq(other.tools.iter().map(|t| &t.definition))
    }

    fn parse(text: &str, dir: Option<&str>) -> Result<Manifest, String> {
        let raw: RawManifest = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if raw.manifest_version != 1 {
            return Err(format!("manifestVersion {} is not supported (expected 1)", raw.manifest_version));
        }
        let expand = |s: &mut String| {
            if s.contains(DIR_VAR) {
                let dir = dir.ok_or("${dir} works only in a manifest file; a manifest command has to print full paths")?;
                *s = s.replace(DIR_VAR, dir);
            }
            Ok::<(), String>(())
        };
        let mut tools: Vec<Rc<Tool>> = Vec::new();
        for t in raw.tools {
            let ToolName { name } =
                serde_json::from_str(t.definition.get()).map_err(|e| format!("a tool definition: {e}"))?;
            if tools.iter().any(|x| x.name == name) {
                return Err(format!("the tool {name} is listed twice"));
            }
            let mut run = t.run.unwrap_or_else(|| raw.run.clone());
            if run.is_empty() {
                return Err(format!("the tool {name} has nothing to run: set run on it or on the manifest"));
            }
            for r in &mut run {
                std::iter::once(&mut r.command).chain(&mut r.args).try_for_each(expand)?;
            }
            // Equal lists share one copy.
            let run = tools.iter().map(|t| &t.run).find(|r| ***r == run).cloned().unwrap_or_else(|| Rc::new(run));
            tools.push(Rc::new(Tool {
                name,
                definition: compact(t.definition.get()),
                cancellable: t.cancellable,
                keep_alive: Duration::from_millis(t.keep_alive_ms.or(raw.keep_alive_ms).unwrap_or(DEFAULT_KEEP_ALIVE_MS)),
                run,
            }));
        }
        let mut watch = Vec::new();
        for mut path in raw.watch {
            expand(&mut path)?;
            if !Path::new(&path).is_absolute() {
                return Err(format!("watch: {path} is not a full path"));
            }
            watch.push(PathBuf::from(path));
        }
        Ok(Manifest {
            server_info: compact(raw.server_info.get()),
            instructions: raw.instructions,
            tools,
            max_processes: raw.max_processes.unwrap_or(DEFAULT_MAX_PROCESSES).max(1),
            watch,
        })
    }
}

/// Removes whitespace outside strings. A message can't contain a line break,
/// and a manifest can be indented.
fn compact(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for c in json.chars() {
        if in_string {
            in_string = escaped || c != '"';
            escaped = !escaped && c == '\\';
        } else if c.is_ascii_whitespace() {
            continue;
        } else {
            in_string = c == '"';
        }
        out.push(c);
    }
    out
}

/// Resolves a command to a file: a path is used as it is, and a bare name is
/// looked up in PATH.
pub fn find_program(command: &str) -> Option<PathBuf> {
    let candidates = |base: PathBuf| {
        let mut list = vec![base.clone()];
        if cfg!(windows) && base.extension().is_none() {
            list = vec![base.with_extension("exe")];
        }
        list
    };
    let bare = !command.contains('/') && !(cfg!(windows) && command.contains('\\'));
    if !bare {
        return candidates(PathBuf::from(command)).into_iter().find(|p| is_program(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?).flat_map(|d| candidates(d.join(command))).find(|p| is_program(p))
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_program(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_keeps_strings() {
        assert_eq!(compact("{ \"a b\" : [ 1 ,\n \"x\\\" y\\\\\" , 2 ] }"), r#"{"a b":[1,"x\" y\\",2]}"#);
    }

    fn parse(extra: &str) -> Result<Manifest, String> {
        Manifest::parse(
            &format!(r#"{{"manifestVersion":1,"serverInfo":{{"name":"x","version":"1"}},"run":[{{"command":"${{dir}}/x"}}],{extra}}}"#),
            Some("/d"),
        )
    }

    #[test]
    fn a_misspelled_field_is_an_error() {
        let e = parse(r#""tools":[{"definition":{"name":"a"},"cancelable":true}]"#).err().unwrap();
        assert!(e.contains("cancelable"), "{e}");
    }

    #[test]
    fn a_tool_uses_the_manifest_values_unless_it_sets_its_own() {
        let m = parse(
            r#""keepAliveMs":5,"tools":[{"definition":{"name":"a"}},{"definition":{"name":"b"},"keepAliveMs":7,"cancellable":true},{"definition":{"name":"c"},"run":[{"command":"y"}]}]"#,
        )
        .unwrap();
        assert_eq!((m.tools[0].keep_alive.as_millis(), m.tools[0].cancellable), (5, false));
        assert_eq!((m.tools[1].keep_alive.as_millis(), m.tools[1].cancellable), (7, true));
        assert_eq!(m.tools[0].run[0].command, "/d/x");
        assert!(Rc::ptr_eq(&m.tools[0].run, &m.tools[1].run));
        assert_eq!(m.tools[2].run[0].command, "y");
    }

    #[test]
    fn watched_paths_have_to_be_full_paths() {
        assert!(parse(r#""watch":["config"],"tools":[]"#).err().unwrap().contains("not a full path"));
        if cfg!(unix) {
            assert_eq!(parse(r#""watch":["${dir}/config"],"tools":[]"#).unwrap().watch, [PathBuf::from("/d/config")]);
        }
    }

    #[test]
    fn duplicate_tools_are_an_error() {
        assert!(parse(r#""tools":[{"definition":{"name":"a"}},{"definition":{"name":"a"}}]"#).is_err());
    }
}
