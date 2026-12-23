//! The user's own `claude` or `codex`, run without a window and without any
//! tool of its own. It gets text and pictures and writes text.
//!
//! Both read words from the screen, and both can run commands when left at
//! their defaults. So the tools are switched off, the process sits in an
//! empty folder, and if one shows up anyway the run ends.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

use super::http::anthropic_message;
use super::{Message, PlanError, Reply, Role, Sink};
use crate::config::find_program;

/// Everything in `codex` that is or brings a tool. Which of them a version
/// knows is asked, because it refuses names that it does not know.
const CODEX_TOOLS: &[&str] = &[
    "apps",
    "browser_use",
    "browser_use_external",
    "code_mode_host",
    "computer_use",
    "goals",
    "hooks",
    "image_generation",
    "in_app_browser",
    "memories",
    "multi_agent",
    "plugins",
    "remote_plugin",
    "shell_tool",
    "sleep_tool",
    "tool_suggest",
    "unified_exec",
    "view_image",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Claude,
    Codex,
}

pub(crate) struct Cli {
    tool: Tool,
    program: PathBuf,
    model: Option<String>,
    system: String,
    /// Empty, for the process to sit in, and gone after the run.
    dir: Arc<tempfile::TempDir>,
    /// A process that is up and waits for its message.
    ready: Option<Running>,
    /// The switches that turn every tool of `codex` off.
    switches: Arc<OnceLock<Vec<String>>>,
}

/// A process and what it started, ended together when this is dropped.
struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Both tools are wrappers that start the real program.
        if let Some(pid) = self.child.id() {
            #[cfg(unix)]
            // SAFETY: the process was started as the leader of its own group
            // and has not been waited for, so the number is still its own.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            #[cfg(windows)]
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        let _ = self.child.start_kill();
    }
}

fn failed(tool: Tool) -> PlanError {
    let (name, command) = match tool {
        Tool::Claude => ("Claude Code", "claude"),
        Tool::Codex => ("Codex", "codex"),
    };
    PlanError(format!(
        "{name} did not answer. Run `{command}` in a terminal once to check that it is up to date and signed in."
    ))
}

fn has_tools(name: &str) -> PlanError {
    PlanError(format!(
        "This version of {name} cannot be run without its own tools, so it was not used. Update it, or pick another model."
    ))
}

impl Cli {
    pub fn claude(
        path: Option<&Path>,
        model: Option<String>,
        system: String,
    ) -> Result<Cli, PlanError> {
        Cli::new(Tool::Claude, path, model, system)
    }

    pub fn codex(
        path: Option<&Path>,
        model: Option<String>,
        system: String,
    ) -> Result<Cli, PlanError> {
        Cli::new(Tool::Codex, path, model, system)
    }

    fn new(
        tool: Tool,
        path: Option<&Path>,
        model: Option<String>,
        system: String,
    ) -> Result<Cli, PlanError> {
        let (name, title) = match tool {
            Tool::Claude => ("claude", "Claude Code"),
            Tool::Codex => ("codex", "Codex"),
        };
        let program = match path {
            Some(path) => path.is_file().then(|| path.to_path_buf()),
            None => find_program(name),
        }
        .ok_or_else(|| PlanError(format!("{title} was not found on this computer.")))?;
        let dir = tempfile::Builder::new()
            .prefix("clipy-act-")
            .tempdir()
            .map_err(|_| PlanError("No temporary folder could be made.".into()))?;
        let _ = std::fs::create_dir(dir.path().join("empty"));
        std::fs::write(dir.path().join("system.txt"), &system)
            .map_err(|_| PlanError("The temporary folder cannot be written.".into()))?;
        Ok(Cli {
            tool,
            program,
            model,
            system,
            dir: Arc::new(dir),
            ready: None,
            switches: Arc::default(),
        })
    }

    pub fn warm(&mut self) {
        if self.tool == Tool::Claude && self.ready.is_none() {
            self.ready = self.start_claude().ok();
        }
    }

    fn start_claude(&self) -> std::io::Result<Running> {
        let mut args: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--verbose",
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--safe-mode",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--system-prompt-file",
        ]
        .map(String::from)
        .to_vec();
        args.push(self.dir.path().join("system.txt").display().to_string());
        if let Some(model) = &self.model {
            args.extend(["--model".into(), model.clone()]);
        }
        start(&self.program, &args, self.dir.path())
    }

    pub fn ask(&mut self, messages: Vec<Message>) -> Reply {
        match self.tool {
            Tool::Claude => {
                let running = match self.ready.take() {
                    Some(running) => Ok(running),
                    None => self.start_claude(),
                };
                let line = json!({"type": "user", "message": anthropic_message(&flat(messages))});
                let dir = Arc::clone(&self.dir);
                Reply::spawn(true, move |sink| async move {
                    let _dir = dir;
                    let running = running.map_err(|_| failed(Tool::Claude))?;
                    claude(running, line.to_string(), sink).await
                })
            }
            Tool::Codex => {
                let mut message = flat(messages);
                message.text = format!("{}\n\n{}", self.system, message.text);
                let turn = Codex {
                    program: self.program.clone(),
                    model: self.model.clone(),
                    dir: Arc::clone(&self.dir),
                    switches: Arc::clone(&self.switches),
                };
                Reply::spawn(
                    false,
                    move |sink| async move { turn.run(message, sink).await },
                )
            }
        }
    }
}

/// Neither tool takes a finished conversation, so it goes in as one message.
fn flat(messages: Vec<Message>) -> Message {
    let last = messages.len().saturating_sub(1);
    let mut all = Message {
        role: Role::Person,
        text: String::new(),
        images: Vec::new(),
    };
    for (i, m) in messages.into_iter().enumerate() {
        if m.role == Role::Model {
            all.text += &format!("[You answered:]\n{}\n\n", m.text.trim());
        } else {
            if i > 0 && i == last {
                all.text += "[Now:]\n";
            }
            all.text += &format!("{}\n\n", m.text.trim());
        }
        all.images.extend(m.images);
    }
    all
}

fn start(program: &Path, args: &[String], dir: &Path) -> std::io::Result<Running> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir.join("empty"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Kept out of errors: it can hold what was sent.
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // One click or one line at a time needs no long thought. Older versions
    // do not know the variable and go on as before.
    command.env("CLAUDE_CODE_EFFORT_LEVEL", "low");
    // The script needs the `node` that is installed beside it.
    if let Some(beside) = program.parent() {
        let rest = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(beside.to_path_buf()).chain(std::env::split_paths(&rest));
        if let Ok(path) = std::env::join_paths(dirs) {
            command.env("PATH", path);
        }
    }
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // no console window
    let mut child = command.spawn()?;
    let stdin = child.stdin.take();
    Ok(Running { child, stdin })
}

async fn claude(mut running: Running, line: String, sink: Sink) -> Result<(), PlanError> {
    let gone = || failed(Tool::Claude);
    let mut stdin = running.stdin.take().ok_or_else(gone)?;
    let out = running.child.stdout.take().ok_or_else(gone)?;
    stdin.write_all(line.as_bytes()).await.map_err(|_| gone())?;
    stdin.write_all(b"\n").await.map_err(|_| gone())?;
    drop(stdin);
    let mut lines = BufReader::new(out).lines();
    let mut said = false;
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match event["type"].as_str() {
            Some("system") if event["subtype"] == "init" => {
                let none = |list: &Value| list.as_array().is_some_and(Vec::is_empty);
                if !none(&event["tools"]) || !none(&event["mcp_servers"]) {
                    return Err(has_tools("Claude Code"));
                }
            }
            Some("stream_event") => {
                let event = &event["event"];
                if event["content_block"]["type"] == "tool_use" {
                    return Err(has_tools("Claude Code"));
                }
                if let Some(text) = event["delta"]["text"].as_str() {
                    said = true;
                    sink.text(text);
                }
                match event["delta"]["stop_reason"].as_str() {
                    // It goes on to tidy up for seconds; nobody waits for that.
                    Some("end_turn" | "stop_sequence") => return Ok(()),
                    Some("max_tokens") => {
                        return Err(PlanError("The model's answer was cut off.".into()))
                    }
                    Some("refusal") => {
                        return Err(PlanError(
                            "The model did not want to help with this.".into(),
                        ))
                    }
                    _ => {}
                }
            }
            Some("result") => {
                if event["is_error"].as_bool() != Some(false) {
                    return Err(gone());
                }
                if !said {
                    sink.text(event["result"].as_str().unwrap_or(""));
                }
                return Ok(());
            }
            _ => {}
        }
    }
    Err(gone())
}

struct Codex {
    program: PathBuf,
    model: Option<String>,
    dir: Arc<tempfile::TempDir>,
    switches: Arc<OnceLock<Vec<String>>>,
}

impl Codex {
    /// Every tool this version knows, switched off. An answer that does not
    /// even list the shell means that nothing is known about it.
    async fn switches(&self) -> Result<Vec<String>, PlanError> {
        if let Some(known) = self.switches.get() {
            return Ok(known.clone());
        }
        let gone = || failed(Tool::Codex);
        let args = ["features".to_string(), "list".to_string()];
        let mut running = start(&self.program, &args, self.dir.path()).map_err(|_| gone())?;
        drop(running.stdin.take());
        let out = running.child.stdout.take().ok_or_else(gone)?;
        let mut lines = BufReader::new(out).lines();
        let mut names = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            names.extend(line.split_whitespace().next().map(str::to_string));
        }
        if !names.iter().any(|n| n == "shell_tool") {
            return Err(has_tools("Codex"));
        }
        let switches: Vec<String> = CODEX_TOOLS
            .iter()
            .filter(|t| names.iter().any(|n| n == *t))
            .flat_map(|t| ["-c".to_string(), format!("features.{t}=false")])
            .collect();
        Ok(self.switches.get_or_init(|| switches).clone())
    }

    async fn run(self, message: Message, sink: Sink) -> Result<(), PlanError> {
        let gone = || failed(Tool::Codex);
        let mut args: Vec<String> = [
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--ephemeral",
            // The user's file can add tool servers. The sign-in is elsewhere.
            "--ignore-user-config",
            "--ignore-rules",
            "--sandbox",
            "read-only",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "web_search=\"disabled\"",
        ]
        .map(String::from)
        .to_vec();
        args.extend(self.switches().await?);
        if let Some(model) = &self.model {
            args.extend(["--model".into(), model.clone()]);
        }
        let mut files = Vec::new();
        for png in &message.images {
            let file = tempfile::Builder::new()
                .suffix(".png")
                .tempfile_in(self.dir.path())
                .map_err(|_| gone())?;
            std::fs::write(file.path(), png).map_err(|_| gone())?;
            args.extend(["-i".into(), file.path().display().to_string()]);
            files.push(file);
        }
        args.extend(["--".into(), "-".into()]);
        let mut running = start(&self.program, &args, self.dir.path()).map_err(|_| gone())?;
        let mut stdin = running.stdin.take().ok_or_else(gone)?;
        let out = running.child.stdout.take().ok_or_else(gone)?;
        let text = message.text;
        // Beside the reading, so that neither side waits on a full pipe.
        let write = tokio::spawn(async move { stdin.write_all(text.as_bytes()).await });
        let mut lines = BufReader::new(out).lines();
        let mut answer: Option<String> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match event["type"].as_str() {
                Some("turn.completed") => {
                    write.abort();
                    sink.text(&answer.ok_or_else(gone)?);
                    return Ok(());
                }
                Some("turn.failed" | "error") => return Err(gone()),
                Some(kind) if kind.starts_with("item.") => {
                    let item = &event["item"];
                    match item["type"].as_str() {
                        Some("agent_message") => {
                            answer = item["text"].as_str().map(String::from);
                        }
                        Some("reasoning" | "error") => {}
                        // It tried something of its own. That was switched
                        // off, and an answer built on it is not wanted.
                        _ => return Err(has_tools("Codex")),
                    }
                }
                _ => {}
            }
        }
        Err(gone())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn tool(script: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        crate::folder::make_executable(&path).unwrap();
        (dir, path)
    }

    fn ask() -> Vec<Message> {
        let m = |role, text: &str| Message {
            role,
            text: text.into(),
            images: vec![],
        };
        vec![
            m(Role::Person, "the task"),
            m(Role::Model, "press #1"),
            m(Role::Person, "the window"),
        ]
    }

    async fn collect(mut reply: Reply) -> Result<String, PlanError> {
        let mut out = String::new();
        while let Some(piece) = reply.next().await {
            out += &piece?;
        }
        Ok(out)
    }

    const INIT: &str = r#"echo '{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}'"#;

    #[tokio::test]
    async fn claude_streams_and_is_not_waited_for() {
        let (_dir, path) = tool(&format!(
            r##"read -r line; printf '%s' "$line" > "$0.in"; printf '%s\n' "$@" > "$0.args"
{INIT}
printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"press #1\n"}}}}}}'
printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_delta","delta":{{"stop_reason":"end_turn"}}}}}}'
sleep 30"##
        ));
        let mut cli = Cli::claude(Some(&path), None, "the rules".into()).unwrap();
        cli.warm();
        let start = std::time::Instant::now();
        assert_eq!(collect(cli.ask(ask())).await.unwrap(), "press #1\n");
        assert!(start.elapsed() < Duration::from_secs(10));
        let sent = std::fs::read_to_string(path.with_extension("in")).unwrap();
        assert!(sent.contains("[You answered:]\\npress #1\\n\\n[Now:]\\nthe window"));
        let args = std::fs::read_to_string(path.with_extension("args")).unwrap();
        assert!(args.contains("--tools\n\n--strict-mcp-config\n--setting-sources\n\n"));
    }

    #[tokio::test]
    async fn claude_with_a_tool_is_not_used() {
        let (_dir, path) = tool(
            r#"read -r line; echo '{"type":"system","subtype":"init","tools":["Bash"],"mcp_servers":[]}'
echo '{"type":"result","is_error":false,"result":"press #1"}'"#,
        );
        let mut cli = Cli::claude(Some(&path), None, String::new()).unwrap();
        let error = collect(cli.ask(ask())).await.unwrap_err();
        assert!(error.0.contains("its own tools"));
    }

    const CODEX: &str = r##"if [ "$1" = features ]; then
echo 'shell_tool stable true'; echo 'apps stable true'; echo 'other stable true'; exit; fi
cat > "$0.in"; printf '%s\n' "$@" > "$0.args"
"##;

    #[tokio::test]
    async fn codex_runs_with_every_tool_it_knows_switched_off() {
        let (_dir, path) = tool(&format!(
            r##"{CODEX}
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"wait 200"}}}}'
echo '{{"type":"turn.completed"}}'"##
        ));
        let mut cli = Cli::codex(Some(&path), Some("m".into()), "the rules".into()).unwrap();
        assert_eq!(collect(cli.ask(ask())).await.unwrap(), "wait 200");
        let args = std::fs::read_to_string(path.with_extension("args")).unwrap();
        assert!(args.contains("features.shell_tool=false") && args.contains("features.apps=false"));
        assert!(!args.contains("features.hooks") && args.contains("read-only"));
        assert!(std::fs::read_to_string(path.with_extension("in"))
            .unwrap()
            .starts_with("the rules"));
    }

    #[tokio::test]
    async fn codex_that_uses_a_tool_or_cannot_say_is_not_used() {
        for script in [
            format!(
                r##"{CODEX}
echo '{{"type":"item.started","item":{{"type":"command_execution"}}}}'
echo '{{"type":"turn.completed"}}'"##
            ),
            "echo unknown command; exit 2".to_string(),
        ] {
            let (_dir, path) = tool(&script);
            let mut cli = Cli::codex(Some(&path), None, String::new()).unwrap();
            let error = collect(cli.ask(ask())).await.unwrap_err();
            assert!(error.0.contains("its own tools"), "{error}");
        }
    }

    #[tokio::test]
    async fn dropping_the_answer_ends_the_whole_process_tree() {
        let (_dir, path) = tool(r#"sleep 60 & echo $! > "$0.pid"; wait"#);
        let mut cli = Cli::claude(Some(&path), None, String::new()).unwrap();
        let reply = cli.ask(ask());
        let pid_file = path.with_extension("pid");
        for _ in 0..200 {
            if std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(reply);
        for _ in 0..100 {
            // Gone, or dead and not collected yet.
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            if state.is_empty() || state.contains(") Z ") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if cfg!(target_os = "linux") {
            panic!("still running");
        }
    }
}
