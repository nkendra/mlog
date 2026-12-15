//! Code plugins (`docs/plugins.md`, `docs/architecture.md` section 8.5): programs declared in
//! packs that mlog starts and talks to with JSON-RPC 2.0, one message per line, over the
//! program's stdin and stdout, in both directions.
//!
//! mlog asks a plugin to run an analyzer on a file; while it runs, the plugin calls back into
//! mlog's indexes through the host API (`lines.read`, `search.run`, `mo.find`, `mo.table`,
//! `findings.add`, ...), so it never reads the big file itself.
//!
//! **Trust.** A plugin or tool runs only once the user has trusted its command. The trust
//! covers the command and the contents of the files it names in the pack's folder, so after a
//! `git pull` that changes a script, mlog asks again.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::findings::Kind;
use crate::pack::{AnalyzerDecl, DecoderDecl, Pack, PluginDecl, ToolDecl};
use crate::query::{NewFinding, SearchArgs, Workspace};

/// The protocol version mlog speaks.
pub const PROTOCOL: u32 = 1;
/// The Python helper library, written next to plugins' other files when they start.
pub const PYTHON_HELPER: &str = include_str!("../plugins/mlog_plugin.py");
/// Output of a tool that is kept.
const MAX_TOOL_OUTPUT: usize = 1 << 20;
/// Plugin stderr that is kept, for error messages.
const MAX_STDERR: usize = 16 * 1024;

// ---------------------------------------------------------------------------------------------
// Trust

/// What the user has allowed to run: `trusted-plugins.toml` in mlog's data folder.
#[derive(Clone, Debug)]
pub struct Trust {
    path: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    trusted: Vec<TrustEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct TrustEntry {
    pack: String,
    id: String,
    command: Vec<String>,
    fingerprint: String,
}

/// A plugin or tool, as trust sees it.
pub struct Runnable<'a> {
    pub pack: &'a str,
    pub id: &'a str,
    pub command: &'a [String],
    pub dir: &'a Path,
}

impl<'a> Runnable<'a> {
    pub fn plugin(pack: &'a Pack, plugin: &'a PluginDecl) -> Runnable<'a> {
        Runnable {
            pack: &pack.id,
            id: &plugin.id,
            command: &plugin.command,
            dir: &plugin.dir,
        }
    }

    pub fn tool(pack: &'a Pack, tool: &'a ToolDecl) -> Runnable<'a> {
        Runnable {
            pack: &pack.id,
            id: &tool.id,
            command: &tool.command,
            dir: &tool.dir,
        }
    }

    pub fn decoder(pack: &'a Pack, decoder: &'a DecoderDecl) -> Runnable<'a> {
        Runnable {
            pack: &pack.id,
            id: &decoder.id,
            command: &decoder.command,
            dir: &decoder.dir,
        }
    }

    /// A hash of the command and of the files in the pack folder it names.
    pub fn fingerprint(&self) -> String {
        let mut bytes = Vec::new();
        for arg in self.command {
            bytes.extend_from_slice(arg.as_bytes());
            bytes.push(0);
            let path = self.dir.join(arg);
            if !arg.contains('{')
                && path.starts_with(self.dir)
                && path.is_file()
                && let Ok(content) = std::fs::read(&path)
            {
                bytes.extend_from_slice(&content);
                bytes.push(0);
            }
        }
        format!("{:016x}", crate::objects::fnv(&bytes))
    }

    /// The command as the user should see it.
    pub fn describe(&self) -> String {
        format!("{} (in {})", self.command.join(" "), self.dir.display())
    }
}

impl Trust {
    pub fn new(path: PathBuf) -> Trust {
        Trust { path }
    }

    fn load(&self) -> TrustFile {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn is_trusted(&self, r: &Runnable) -> bool {
        let fingerprint = r.fingerprint();
        self.load()
            .trusted
            .iter()
            .any(|e| e.pack == r.pack && e.id == r.id && e.fingerprint == fingerprint)
    }

    /// Trusts `r` as it is now, replacing an older trust of the same plugin or tool.
    pub fn trust(&self, r: &Runnable) -> io::Result<()> {
        let mut file = self.load();
        file.trusted.retain(|e| !(e.pack == r.pack && e.id == r.id));
        file.trusted.push(TrustEntry {
            pack: r.pack.to_string(),
            id: r.id.to_string(),
            command: r.command.to_vec(),
            fingerprint: r.fingerprint(),
        });
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(&file).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)
    }
}

// ---------------------------------------------------------------------------------------------
// Finding what a pack offers

/// An analyzer and the plugin and pack it comes from.
#[derive(Clone, Debug)]
pub struct Analyzer {
    pub pack: Arc<Pack>,
    pub plugin: PluginDecl,
    pub analyzer: AnalyzerDecl,
}

/// The analyzers a pack offers.
pub fn analyzers(pack: &Arc<Pack>) -> Vec<Analyzer> {
    pack.plugins
        .iter()
        .flat_map(|p| {
            p.analyzers.iter().map(|a| Analyzer {
                pack: pack.clone(),
                plugin: p.clone(),
                analyzer: a.clone(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Running

/// Something a running plugin reports.
#[derive(Clone, Debug)]
pub enum Event {
    Progress {
        message: String,
        fraction: Option<f64>,
    },
    Log(String),
}

/// How an analyzer run ended.
#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    /// The plugin's own summary.
    pub summary: String,
    /// Findings it added.
    pub findings: u64,
    /// Host calls it made, and the time mlog took to answer them.
    pub calls: u64,
    pub host_seconds: f64,
    pub seconds: f64,
}

/// What a plugin can call. `WorkspaceHost` answers from mlog's indexes.
pub trait Host: Sync {
    fn call(&self, method: &str, params: Value) -> Result<Value, String>;
}

/// Starts `plugin` and runs `analyzer` on `file`, answering its calls with `host`. Stops it
/// when `cancel` is set. Errors are messages for the user.
pub fn run_analyzer(
    plugin: &PluginDecl,
    analyzer: &str,
    file: &Path,
    host: &dyn Host,
    events: &(dyn Fn(Event) + Sync),
    cancel: &AtomicBool,
) -> Result<Outcome, String> {
    let started = Instant::now();
    let mut process = Process::start(&plugin.command, &plugin.dir)
        .map_err(|e| format!("Can't start plugin {}: {e}", plugin.id))?;
    let calls = AtomicU64::new(0);
    let host_micros = AtomicU64::new(0);
    let host = &TimedHost {
        inner: host,
        micros: &host_micros,
    };
    let result = (|| {
        let init = process.request(
            "initialize",
            json!({ "protocol": PROTOCOL, "mlog": crate::VERSION }),
            host,
            events,
            &calls,
            cancel,
        )?;
        let protocol = init.get("protocol").and_then(Value::as_u64).unwrap_or(0);
        if protocol != u64::from(PROTOCOL) {
            return Err(format!(
                "plugin {} speaks protocol {protocol}; this mlog speaks {PROTOCOL}",
                plugin.id
            ));
        }
        process.request(
            "analyze",
            json!({ "analyzer": analyzer, "file": file }),
            host,
            events,
            &calls,
            cancel,
        )
    })();
    let stderr = process.finish();
    let result = result.map_err(|e| {
        if stderr.trim().is_empty() {
            e
        } else {
            format!("{e}\n{}", stderr.trim_end())
        }
    })?;
    let summary = match &result {
        Value::String(s) => s.clone(),
        v => v
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    };
    Ok(Outcome {
        summary,
        findings: 0,
        calls: calls.load(Ordering::Relaxed),
        host_seconds: host_micros.load(Ordering::Relaxed) as f64 / 1e6,
        seconds: started.elapsed().as_secs_f64(),
    })
}

/// Times the calls a host answers.
struct TimedHost<'a> {
    inner: &'a dyn Host,
    micros: &'a AtomicU64,
}

impl Host for TimedHost<'_> {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let started = Instant::now();
        let result = self.inner.call(method, params);
        self.micros
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        result
    }
}

/// A running plugin.
struct Process {
    child: Arc<Mutex<Child>>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    next_id: u64,
}

impl Process {
    fn start(command: &[String], dir: &Path) -> io::Result<Process> {
        let (program, args) = command
            .split_first()
            .ok_or_else(|| io::Error::other("empty command"))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The Python helper, importable as `mlog_plugin`.
        if let Some(lib) = python_helper_dir() {
            let mut path = std::ffi::OsString::from(&lib);
            if let Some(old) = std::env::var_os("PYTHONPATH") {
                path.push(if cfg!(windows) { ";" } else { ":" });
                path.push(old);
            }
            cmd.env("PYTHONPATH", path).env("MLOG_PLUGIN_LIB", lib);
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        let stderr_pipe = child.stderr.take().expect("piped");
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let keep = stderr.clone();
        std::thread::spawn(move || {
            let mut pipe = stderr_pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut kept = keep.lock().unwrap();
                kept.extend(&buf[..n]);
                while kept.len() > MAX_STDERR {
                    kept.pop_front();
                }
            }
        });
        Ok(Process {
            child: Arc::new(Mutex::new(child)),
            stdin,
            stdout,
            stderr,
            next_id: 1,
        })
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("the plugin's input is closed")?;
        let mut line = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .and_then(|()| stdin.flush())
            .map_err(|_| "the plugin stopped".to_string())
    }

    /// Sends a request and answers the plugin's calls until its response comes.
    fn request(
        &mut self,
        method: &str,
        params: Value,
        host: &dyn Host,
        events: &(dyn Fn(Event) + Sync),
        calls: &AtomicU64,
        cancel: &AtomicBool,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        // Stop the plugin if cancelled while it works.
        let done = AtomicBool::new(false);
        let child = self.child.clone();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    if cancel.load(Ordering::Relaxed) {
                        let _ = child.lock().unwrap().kill();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let result = self.answer_until(id, host, events, calls, cancel);
            done.store(true, Ordering::Relaxed);
            result
        })
    }

    fn answer_until(
        &mut self,
        id: u64,
        host: &dyn Host,
        events: &(dyn Fn(Event) + Sync),
        calls: &AtomicU64,
        cancel: &AtomicBool,
    ) -> Result<Value, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| format!("can't read from the plugin: {e}"))?;
            if cancel.load(Ordering::Relaxed) {
                return Err("Stopped".into());
            }
            if n == 0 {
                return Err("the plugin stopped before answering".into());
            }
            if line.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(&line).map_err(|e| {
                format!(
                    "the plugin wrote something that isn't JSON-RPC ({e}): {}",
                    line.trim().chars().take(200).collect::<String>()
                )
            })?;
            match (
                message.get("method").and_then(Value::as_str),
                message.get("id"),
            ) {
                (Some(method), Some(call_id)) => {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    let reply = match host.call(method, params) {
                        Ok(result) => json!({ "jsonrpc": "2.0", "id": call_id, "result": result }),
                        Err(message) => json!({
                            "jsonrpc": "2.0",
                            "id": call_id,
                            "error": { "code": -32000, "message": message },
                        }),
                    };
                    self.send(&reply)?;
                }
                (Some(method), None) => {
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    let text = |key: &str| {
                        params
                            .get(key)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    };
                    match method {
                        "progress" => events(Event::Progress {
                            message: text("message"),
                            fraction: params.get("fraction").and_then(Value::as_f64),
                        }),
                        "log" => events(Event::Log(text("message"))),
                        _ => {}
                    }
                }
                (None, Some(reply_id)) if reply_id.as_u64() == Some(id) => {
                    if let Some(error) = message.get("error") {
                        let text = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("failed");
                        return Err(text.to_string());
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                _ => {}
            }
        }
    }

    /// Asks the plugin to exit, waits briefly, and returns what it wrote to stderr.
    fn finish(mut self) -> String {
        let _ = self.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut child = self.child.lock().unwrap();
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Ok(None) => {}
            }
            drop(child);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(20));
        let kept = self.stderr.lock().unwrap();
        String::from_utf8_lossy(&kept.iter().copied().collect::<Vec<u8>>()).into_owned()
    }
}

/// Writes the Python helper to a folder of its own, once per version, and returns the folder.
fn python_helper_dir() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("mlog-plugin-lib-{}", crate::VERSION));
    let file = dir.join("mlog_plugin.py");
    if std::fs::read_to_string(&file).ok().as_deref() != Some(PYTHON_HELPER) {
        std::fs::create_dir_all(&dir).ok()?;
        let tmp = dir.join(format!("mlog_plugin.py.{}", std::process::id()));
        std::fs::write(&tmp, PYTHON_HELPER).ok()?;
        std::fs::rename(&tmp, &file).ok()?;
    }
    Some(dir)
}

/// Runs `tool` on `file`, with `{line}` (from 1) and `{object}` filled in, and returns its
/// output (stdout, then stderr), cut at 1 MiB. Stops it when `cancel` is set.
pub fn run_tool(
    tool: &ToolDecl,
    file: &Path,
    line: Option<u64>,
    object: Option<&str>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let args: Vec<String> = tool
        .command
        .iter()
        .map(|a| {
            a.replace("{file}", &file.to_string_lossy())
                .replace("{line}", &line.map_or(String::new(), |l| l.to_string()))
                .replace("{object}", object.unwrap_or(""))
        })
        .collect();
    let (program, rest) = args.split_first().ok_or("the tool has no command")?;
    let mut child = Command::new(program)
        .args(rest)
        .current_dir(&tool.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Can't start {program}: {e}"))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p
                    .by_ref()
                    .take(MAX_TOOL_OUTPUT as u64)
                    .read_to_end(&mut out);
                let _ = io::copy(&mut p, &mut io::sink());
            }
            out
        })
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Stopped".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let mut out = stdout.join().unwrap_or_default();
    let err = stderr.join().unwrap_or_default();
    if !err.is_empty() {
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(&err);
    }
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !status.success() {
        text.push_str(&format!("\n[{program} exited with {status}]"));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------------------------
// The host API

/// Answers a plugin's calls about one file from a workspace (made with no redaction and large
/// limits; see `Workspace::for_plugins`). Findings it adds are marked with the plugin's id.
pub struct WorkspaceHost<'a> {
    pub workspace: &'a Workspace,
    pub file: String,
    pub source: String,
    pub findings: AtomicU64,
}

impl<'a> WorkspaceHost<'a> {
    pub fn new(workspace: &'a Workspace, file: &Path, source: &str) -> WorkspaceHost<'a> {
        WorkspaceHost {
            workspace,
            file: file.to_string_lossy().into_owned(),
            source: source.to_string(),
            findings: AtomicU64::new(0),
        }
    }
}

#[derive(Deserialize)]
struct LinesParams {
    first: u64,
    #[serde(default = "default_count")]
    count: u64,
}

#[derive(Deserialize)]
struct SearchParams {
    #[serde(flatten)]
    args: SearchArgs,
    #[serde(default)]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Deserialize)]
struct FindParams {
    pattern: String,
    #[serde(default)]
    anchored: bool,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Deserialize)]
struct ObjectParams {
    path: String,
    #[serde(default)]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Deserialize)]
struct TableParams {
    class: String,
    #[serde(default)]
    attributes: Vec<String>,
    #[serde(default)]
    after: Option<u32>,
    #[serde(default = "default_page")]
    limit: usize,
}

fn default_count() -> u64 {
    100
}
fn default_limit() -> u64 {
    1_000
}
fn default_page() -> usize {
    10_000
}

fn params<T: for<'de> Deserialize<'de>>(method: &str, value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| format!("{method}: {e}"))
}

fn to_value<T: Serialize>(answer: Result<T, String>) -> Result<Value, String> {
    answer.and_then(|a| serde_json::to_value(a).map_err(|e| e.to_string()))
}

impl Host for WorkspaceHost<'_> {
    fn call(&self, method: &str, p: Value) -> Result<Value, String> {
        let ws = self.workspace;
        let file = self.file.as_str();
        match method {
            "file.info" => to_value(ws.file_info(file)),
            "lines.read" => {
                let p: LinesParams = params(method, p)?;
                to_value(ws.read_lines(file, p.first, p.count))
            }
            "search.run" => {
                let p: SearchParams = params(method, p)?;
                to_value(ws.search(file, &p.args, p.offset, p.limit))
            }
            "mo.classes" => to_value(ws.object_classes(file, 100_000)),
            "mo.find" => {
                let p: FindParams = params(method, p)?;
                to_value(ws.find_objects(
                    file,
                    &p.pattern,
                    p.anchored,
                    p.ignore_case,
                    p.offset,
                    p.limit,
                ))
            }
            "mo.get" => {
                let p: ObjectParams = params(method, p)?;
                to_value(ws.get_object(file, &p.path))
            }
            "mo.attributes" => {
                let p: ObjectParams = params(method, p)?;
                to_value(ws.attributes_of(file, &p.path))
            }
            "mo.children" => {
                let p: ObjectParams = params(method, p)?;
                to_value(ws.object_children(file, &p.path, p.offset, p.limit))
            }
            "mo.references" => {
                let p: ObjectParams = params(method, p)?;
                to_value(ws.object_references(file, &p.path, p.offset, p.limit))
            }
            "mo.table" => {
                let p: TableParams = params(method, p)?;
                to_value(ws.object_table(file, &p.class, &p.attributes, p.after, p.limit))
            }
            "findings.add" => {
                let p: NewFinding = params(method, p)?;
                let f = ws.add_finding_from(file, p, Kind::Finding, &self.source)?;
                self.findings.fetch_add(1, Ordering::Relaxed);
                Ok(json!({ "id": f.id }))
            }
            "marks.add" => {
                let p: LinesParams = params(method, p)?;
                let new = NewFinding {
                    title: String::new(),
                    detail: String::new(),
                    severity: Default::default(),
                    line: Some(p.first),
                    object: None,
                };
                ws.add_finding_from(file, new, Kind::Mark, &self.source)?;
                Ok(Value::Null)
            }
            _ => Err(format!("mlog has no method {method:?}")),
        }
    }
}

/// Runs an analyzer on `file` with `workspace` as its host, and returns how it went with the
/// number of findings it added.
pub fn analyze(
    workspace: &Workspace,
    analyzer: &Analyzer,
    file: &Path,
    events: &(dyn Fn(Event) + Sync),
    cancel: &AtomicBool,
) -> Result<Outcome, String> {
    let host = WorkspaceHost::new(workspace, file, &analyzer.plugin.id);
    let mut outcome = run_analyzer(
        &analyzer.plugin,
        &analyzer.analyzer.name,
        file,
        &host,
        events,
        cancel,
    )?;
    outcome.findings = host.findings.load(Ordering::Relaxed);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::findings;
    use crate::pack::Packs;
    use crate::query::{Limits, Options};

    fn python() -> bool {
        Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// A plugin written with the Python helper, against a small XML file.
    #[test]
    fn a_python_plugin_uses_the_host_api() {
        if !python() {
            eprintln!("python3 not found; skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pack_dir = dir.path().join("pack");
        std::fs::create_dir_all(pack_dir.join("tools")).unwrap();
        std::fs::write(
            pack_dir.join("tools/plugin.py"),
            r#"
import mlog_plugin

plugin = mlog_plugin.Plugin()

@plugin.analyzer("high-power")
def high_power(host, file):
    rows = list(host.table("Cell", ["power"], page=2))
    host.progress("checked cells", 1.0)
    high = [r for r in rows if r["power"] is not None and float(r["power"]) > 40]
    for r in high:
        host.finding("Power " + r["power"], line=r["line"], object=r["path"], severity="warning")
    first = host.lines(1, 1)[0]
    return f"{len(rows)} cells, {len(high)} high; first line {first!r}"

@plugin.analyzer("broken")
def broken(host, file):
    host.call("no.such.method")

plugin.run()
"#,
        )
        .unwrap();
        let xml = dir.path().join("cells.xml");
        let mut text = String::from("<inventory>\n");
        for (i, power) in [20, 45, 30, 41, 10].iter().enumerate() {
            text.push_str(&format!(
                "  <Cell id=\"C{i}\">\n    <power>{power}</power>\n  </Cell>\n"
            ));
        }
        text.push_str("</inventory>\n");
        std::fs::write(&xml, text).unwrap();

        let store = findings::Store::new(dir.path().join("findings"));
        let ws = Workspace::new(Options {
            packs: Packs::default(),
            objects_cache: dir.path().join("cache"),
            findings: store.clone(),
            redact: crate::redact::RedactSettings::none(),
            limits: Limits::for_plugins(),
            index_wait: Duration::from_secs(10),
            known_files: Vec::new(),
        })
        .unwrap();
        let plugin = PluginDecl {
            id: "test-plugin".into(),
            command: vec!["python3".into(), "tools/plugin.py".into()],
            analyzers: Vec::new(),
            dir: pack_dir.clone(),
        };
        let progress = Mutex::new(Vec::new());
        let events = |e: Event| progress.lock().unwrap().push(format!("{e:?}"));
        let host = WorkspaceHost::new(&ws, &xml, "test-plugin");
        let outcome = run_analyzer(
            &plugin,
            "high-power",
            &xml,
            &host,
            &events,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(outcome.summary, "5 cells, 2 high; first line '<inventory>'");
        assert_eq!(host.findings.load(Ordering::Relaxed), 2);
        assert!(progress.lock().unwrap()[0].contains("checked cells"));
        let canonical = std::fs::canonicalize(&xml).unwrap();
        let saved = store.list(&canonical).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].title, "Power 45");
        assert_eq!(saved[0].line, Some(4));
        assert_eq!(saved[0].object.as_deref(), Some("Cell=C1"));
        assert_eq!(saved[0].source, "test-plugin");

        // A failing call comes back as the plugin's error, with what it wrote to stderr.
        let err = run_analyzer(
            &plugin,
            "broken",
            &xml,
            &host,
            &events,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("no method \"no.such.method\""), "{err}");

        // Trust covers the script's content.
        let pack = Pack {
            id: "p".into(),
            ..Default::default()
        };
        let trust = Trust::new(dir.path().join("trusted.toml"));
        let r = Runnable::plugin(&pack, &plugin);
        assert!(!trust.is_trusted(&r));
        trust.trust(&r).unwrap();
        assert!(trust.is_trusted(&r));
        std::fs::write(pack_dir.join("tools/plugin.py"), "# changed\n").unwrap();
        assert!(!trust.is_trusted(&Runnable::plugin(&pack, &plugin)));
    }

    #[test]
    fn tools_get_the_file_and_line() {
        let dir = tempfile::tempdir().unwrap();
        let tool = ToolDecl {
            id: "echo".into(),
            title: "Echo".into(),
            command: if cfg!(windows) {
                vec!["cmd".into(), "/C".into(), "echo {file} {line}".into()]
            } else {
                vec!["echo".into(), "{file}".into(), "line={line}".into()]
            },
            dir: dir.path().to_path_buf(),
        };
        let out = run_tool(
            &tool,
            Path::new("/x/app.log"),
            Some(7),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(out.contains("/x/app.log") && out.contains("7"), "{out}");
    }
}
