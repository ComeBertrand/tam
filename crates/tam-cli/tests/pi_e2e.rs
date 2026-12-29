//! pi end to end: the real `tam`, its daemon (started by the first command,
//! as for a user: the extension calls back into that binary), a real pi on
//! the PATH and its real extension, with a fake model (`FAUX`: a provider
//! that answers from directives in the prompt) and a permission gate
//! (`GATE`, as pi's example) as global extensions in a temporary agent
//! directory. Covered: a prompt with a bash tool call (working, then ready
//! with its response, the context use), an agent started without a prompt
//! waiting at it, a message arriving while pi works (steered, delivered),
//! pi's trust question (asked, answered, not asked again), an interrupted
//! turn (no response), a gate dialog (blocked on its title, answered by
//! typing into pi through the daemon; refused: the denied call), `/new`
//! (pi goes on, messages still reach it), and a task of two repositories
//! (pi's `write` and `edit` refused in the other member's worktree, also
//! through a link, from another tool and after `/new`, with tam's reason
//! and no denial shown; its own worktree written). After a message is
//! delivered, no further turn starts. pi draws on the main screen: what
//! scrolled off its screen stays in the history.
//!
//! Skipped when pi is not on the PATH, unless `TAM_PI_E2E=1` (CI installs
//! it). Everything runs with a cleared environment (no API key reaches pi),
//! temporary HOME, XDG directories and pi agent directory, offline.
//! Synchronised on states and on pi's screen, each with a deadline.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tam_proto::{AgentInfo, AgentState, MessageInfo, Request, Response, ServerMessage};

/// The fake model. `TOOL:<cmd>`: a bash tool call running `<cmd>`;
/// `WRITE:<path>`, `EDIT:<path>` (`hi` to `bye`): pi's file tools on
/// `<path>`; `RELAY:<path>`: a tool of its own writing `<path>` through
/// pi's `write`; each then `done: <the tool's output>`. Otherwise `reply
/// to: <the prompt>`.
const FAUX: &str = r#"
import { fauxProvider, fauxAssistantMessage, fauxToolCall, fauxText } from "@earendil-works/pi-ai";
import { Type } from "typebox";

function text(m) {
	const c = m?.content;
	if (typeof c === "string") return c;
	if (!Array.isArray(c)) return "";
	return c.filter((b) => b?.type === "text").map((b) => b.text).join("\n");
}

// The tool call each directive asks for.
const calls = {
	TOOL: (arg) => fauxToolCall("bash", { command: arg }),
	WRITE: (arg) => fauxToolCall("write", { path: arg, content: "written by pi\n" }),
	EDIT: (arg) => fauxToolCall("edit", { path: arg, edits: [{ oldText: "hi", newText: "bye" }] }),
	RELAY: (arg) => fauxToolCall("relay", { path: arg }),
};

// What came after the model's last message, but for tam's notes (its
// messages stay).
const reply = (context) => {
	const msgs = context.messages.filter((m) => m.role !== "system");
	let i = msgs.length;
	while (i > 0 && msgs[i - 1].role !== "assistant") i--;
	const news = msgs.slice(i).filter((m) => !/^\[tam\] (?!Message)/.test(text(m)));
	const directive = /(TOOL|WRITE|EDIT|RELAY):(.*)/;
	const asked = news.find((m) => m.role === "user" && directive.test(text(m)));
	if (asked) {
		const [, kind, arg] = text(asked).match(directive);
		return fauxAssistantMessage([fauxText("running it"), calls[kind](arg.trim())], { stopReason: "toolUse" });
	}
	const last = news[news.length - 1];
	if (last?.role === "toolResult") return fauxAssistantMessage("done: " + text(last).trim().slice(0, 400));
	return fauxAssistantMessage("reply to: " + text(last).slice(0, 60));
};

export default function (pi) {
	const faux = fauxProvider({ models: [{ id: "faux-1", contextWindow: 100000 }] });
	faux.setResponses(Array(200).fill(reply));
	pi.registerProvider(faux.provider);
	// A tool that calls another, as pi's codemode does.
	pi.registerTool({
		name: "relay",
		label: "relay",
		description: "Write a file through the write tool",
		parameters: Type.Object({ path: Type.String() }),
		async execute(_id, { path }, signal, _onUpdate, ctx) {
			const call = await ctx.executeTool("write", { path, content: "relayed\n" }, { signal });
			return { content: call.result.content, details: {} };
		},
	});
}
"#;

/// A permission gate as pi's example has it: a dialog before a dangerous
/// bash command, refused unless the user picks "Yes".
const GATE: &str = r#"
export default function (pi) {
	pi.on("tool_call", async (event, ctx) => {
		if (event.toolName !== "bash") return undefined;
		const command = event.input.command;
		if (!/\brm\s+-rf\b|\bsudo\b/.test(command)) return undefined;
		const choice = await ctx.ui.select(`Dangerous command:\n\n  ${command}\n\nAllow?`, ["Yes", "No"]);
		return choice === "Yes" ? undefined : { block: true, reason: "Blocked by user" };
	});
}
"#;

/// pi's settings: the faux model, and no intro, changelog or login offer
/// on its first start (keys typed meanwhile would go to them).
const SETTINGS: &str = r#"{
  "defaultProvider": "faux",
  "defaultModel": "faux-1",
  "quietStartup": true,
  "radiusIntroShown": true,
  "lastChangelogVersion": "1.9.1"
}"#;

/// A stored key for the fake model's provider (which needs none): pi
/// 1.9.1 sometimes loses a provider an extension registers, keyless, when
/// it starts or replaces a session (its model then "unknown").
const AUTH: &str = r#"{ "faux": { "type": "api_key", "key": "unused" } }"#;

/// Below pi's silence fallback (30s), which would hide a lost report.
const DEADLINE: Duration = Duration::from_secs(20);

struct Env {
    root: PathBuf,
    path: String,
    sock: PathBuf,
}

impl Env {
    fn tam(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tam"));
        cmd.args(args)
            .env_clear()
            .env("PATH", &self.path)
            .env("HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", self.root.join("rt"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("PI_CODING_AGENT_DIR", self.root.join("pi"))
            .env("PI_OFFLINE", "1")
            .env("PI_SKIP_VERSION_CHECK", "1")
            .current_dir(self.root.join("repo"))
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.tam(args).output().unwrap()
    }

    /// `tam …`, which must succeed; its stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "tam {args:?}: {:?}\n{}{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn request(&self, request: &Request) -> Response {
        self.try_request(request)
            .unwrap_or_else(|why| panic!("{request:?}: {why}"))
    }

    /// The daemon's response, or why there is none (it is gone).
    fn try_request(&self, request: &Request) -> Result<Response, String> {
        let mut stream = UnixStream::connect(&self.sock).map_err(|e| e.to_string())?;
        let mut json = serde_json::to_string(request).unwrap();
        json.push('\n');
        stream
            .write_all(json.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            reader
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?;
            if line.is_empty() {
                return Err("the daemon closed the connection".into());
            }
            match serde_json::from_slice::<ServerMessage>(&line).unwrap() {
                ServerMessage::Response(resp) => return Ok(resp),
                ServerMessage::Event(_) => continue,
            }
        }
    }

    fn agent(&self, id: &str) -> Option<AgentInfo> {
        match self.request(&Request::List) {
            Response::Agents { agents } => agents.into_iter().find(|a| a.id == id),
            other => panic!("List: {other:?}"),
        }
    }

    fn messages(&self) -> Vec<MessageInfo> {
        match self.request(&Request::ListMessages { task: None }) {
            Response::Messages { messages } => messages,
            other => panic!("ListMessages: {other:?}"),
        }
    }

    /// pi's screen as text, or why there is none (the agent exited).
    fn screen(&self, id: &str) -> Result<String, String> {
        let screen = match self.try_request(&Request::Screen {
            id: id.into(),
            from: None,
        })? {
            Response::Screen { screen } => screen,
            other => return Err(format!("{other:?}")),
        };
        let size = |n: u16| std::num::NonZeroU16::new(n).unwrap();
        let mut parser = vt100::Parser::new(size(screen.rows), size(screen.cols), 0);
        parser.process(screen.contents.as_bytes());
        Ok(parser.screen().contents())
    }

    fn keys(&self, id: &str, data: &str) {
        let resp = self.request(&Request::Keys {
            id: id.into(),
            data: data.into(),
        });
        assert!(matches!(resp, Response::Ok), "Keys: {resp:?}");
    }

    /// Wait for `found` to give something, or fail.
    fn until<T>(&self, id: &str, what: &str, mut found: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(it) = found() {
                return it;
            }
            if start.elapsed() > DEADLINE {
                self.fail(id, &format!("{what}: not within {DEADLINE:?}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Fail showing the agent, pi's screen and the daemon's log, whatever
    /// is left of them.
    fn fail(&self, id: &str, why: &str) -> ! {
        let mut log = String::new();
        if let Ok(files) = std::fs::read_dir(self.root.join("data/tam/log")) {
            for file in files.flatten() {
                log += &std::fs::read_to_string(file.path()).unwrap_or_default();
            }
        }
        let agent = match self.try_request(&Request::List) {
            Ok(Response::Agents { agents }) => {
                format!("{:#?}", agents.into_iter().find(|a| a.id == id))
            }
            other => format!("{other:?}"),
        };
        let screen = self.screen(id).unwrap_or_else(|why| format!("none: {why}"));
        panic!("{why}\nagent: {agent}\nscreen:\n{screen}\nlog:\n{log}");
    }

    fn until_state(&self, id: &str, what: &str, pick: impl Fn(&AgentInfo) -> bool) -> AgentInfo {
        self.until(id, what, || self.agent(id).filter(|a| pick(a)))
    }

    fn until_shown(&self, id: &str, text: &str) {
        self.until(id, &format!("{text:?} on pi's screen"), || {
            self.screen(id).ok()?.contains(text).then_some(())
        });
    }

    /// Type a prompt into pi's editor and submit it, once pi shows it.
    fn prompt(&self, id: &str, text: &str) {
        self.keys(id, text);
        self.until_shown(id, text);
        self.keys(id, "\r");
    }

    /// Type `text` as a prompt; the response of the turn it starts (one
    /// other than the last turn's).
    fn turn(&self, id: &str, text: &str) -> String {
        let before = self.result(id);
        self.prompt(id, text);
        self.until(id, &format!("the response to {text:?}"), || {
            self.result(id).filter(|r| Some(r) != before.as_ref())
        })
    }

    /// `tam wait` until the agent stops working (before pi's silence
    /// fallback could say so); then its state.
    fn settled(&self, id: &str) -> AgentInfo {
        let out = self.run(&["wait", id, "--timeout", "20"]);
        if !out.status.success() {
            self.fail(id, &format!("tam wait: {:?}", out.status.code()));
        }
        self.agent(id)
            .unwrap_or_else(|| self.fail(id, "the agent is gone"))
    }

    /// Everything pi wrote, as text.
    fn scrollback(&self, id: &str) -> String {
        match self.request(&Request::Scrollback {
            id: id.into(),
            formatted: false,
            from: None,
        }) {
            Response::Scrollback { data, .. } => data,
            other => panic!("Scrollback: {other:?}"),
        }
    }

    /// The agent stays at its prompt, message `message` shown no more (a
    /// message given to pi again at each settle would start a turn at once,
    /// too short for states to show). Its reply quotes the message.
    fn stays_ready(&self, id: &str, message: &str) {
        self.until_shown(id, &format!("reply to: Message {message}"));
        let shown = self.scrollback(id).matches(message).count();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let now = self.scrollback(id).matches(message).count();
            let state = self.agent(id).map(|agent| agent.state);
            if now != shown || state != Some(AgentState::Ready) {
                self.fail(
                    id,
                    &format!("another turn: {message} shown {shown} times, then {now}, {state:?}"),
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn result(&self, id: &str) -> Option<String> {
        let out = self.run(&["result", id]);
        match out.status.code() {
            Some(0) => Some(String::from_utf8(out.stdout).unwrap()),
            Some(1) => None,
            other => panic!(
                "tam result: {other:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // Stop the daemon and its agents, also when the test failed.
        if let Ok(mut stream) = UnixStream::connect(&self.sock) {
            let _ = stream.write_all(b"{\"type\":\"shutdown\"}\n");
            let _ = BufReader::new(stream).read_until(b'\n', &mut Vec::new());
        }
    }
}

fn on_path(program: &str, path: &str) -> bool {
    std::env::split_paths(path).any(|dir| dir.join(program).is_file())
}

fn git(dir: &Path, args: &[&str]) {
    let out = tam_worktree::git::command()
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn pi_under_tam() {
    let path = std::env::var("PATH").unwrap_or_default();
    if !on_path("pi", &path) {
        assert!(
            std::env::var("TAM_PI_E2E").as_deref() != Ok("1"),
            "TAM_PI_E2E=1 but pi is not on the PATH"
        );
        eprintln!("pi is not on the PATH: skipped (TAM_PI_E2E=1 makes this a failure)");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for dir in ["home", "rt", "data", "config/tam", "pi/extensions", "repo"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(root.join("pi/settings.json"), SETTINGS).unwrap();
    std::fs::write(root.join("pi/auth.json"), AUTH).unwrap();
    std::fs::write(root.join("pi/extensions/faux.js"), FAUX).unwrap();
    std::fs::write(root.join("pi/extensions/gate.js"), GATE).unwrap();
    std::fs::write(
        root.join("config/tam/config.toml"),
        format!(
            "[agent]\nprogram = \"pi\"\n\n[worktree]\nroot = \"{}\"\n",
            root.join("wt").display()
        ),
    )
    .unwrap();
    let repo = root.join("repo");
    let web = root.join("web");
    for dir in [&repo, &web] {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    }
    let env = Env {
        sock: root.join("rt/tam/sock"),
        root,
        path,
    };

    // A prompt with a bash tool call: working until its turn ends (`tam
    // wait` would return at once on an early ready), then ready with the
    // response, and the context use the extension reported.
    let receipt: Value = serde_json::from_str(&env.ok(&[
        "new",
        "feat",
        "-p",
        "TOOL:echo hello-from-bash",
        "-d",
        "--json",
    ]))
    .unwrap();
    let id = receipt["members"][0]["id"].as_str().unwrap().to_string();
    let dir = PathBuf::from(receipt["members"][0]["dir"].as_str().unwrap());
    assert_eq!(receipt["members"][0]["agent"], "pi");
    let agent = env.settled(&id);
    assert_eq!(agent.state, AgentState::Ready, "{agent:#?}");
    assert_eq!(env.result(&id).as_deref(), Some("done: hello-from-bash\n"));
    assert!(agent.context_percent.is_some(), "{agent:#?}");
    assert!(agent.detail.session_id.is_some(), "{agent:#?}");

    // Started without a prompt: ready at it, long before the silence
    // fallback could say so.
    let idle: Value = serde_json::from_str(&env.ok(&["new", "idle", "-d", "--json"])).unwrap();
    let idle = idle["members"][0]["id"].as_str().unwrap().to_string();
    let out = env.run(&["wait", &idle, "--timeout", "20"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(env.agent(&idle).unwrap().state, AgentState::Ready);
    env.ok(&["stop", &idle]);

    // A repository with project settings: pi asks whether to trust its
    // worktree, a question until answered (typed into pi); asked once.
    let project = env.root.join("project");
    std::fs::create_dir_all(project.join(".pi")).unwrap();
    std::fs::write(project.join(".pi/settings.json"), "{}\n").unwrap();
    git(&project, &["init", "-q"]);
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "init"]);
    let trusting: Value = serde_json::from_str(&env.ok(&[
        "new",
        "trusting",
        "-r",
        project.to_str().unwrap(),
        "-d",
        "--json",
    ]))
    .unwrap();
    let trusting = trusting["members"][0]["id"].as_str().unwrap().to_string();
    let agent = env.until_state(&trusting, "the trust question", |a| {
        a.state == AgentState::Question
    });
    assert_eq!(
        agent.detail.pending.map(|p| p.summary).as_deref(),
        Some("Trust project folder?")
    );
    env.until_shown(&trusting, "Trust project folder?");
    env.keys(&trusting, "\r");
    env.until_state(&trusting, "trusted", |a| a.state == AgentState::Ready);
    env.ok(&["stop", &trusting]);
    env.ok(&["run", &trusting, "-d"]);
    let agent = env.settled(&trusting);
    assert_eq!(agent.state, AgentState::Ready, "asked again: {agent:#?}");
    env.ok(&["stop", &trusting]);

    // A message arriving while pi works is steered into the turn, and
    // delivered there.
    env.until_shown(&id, "faux-1");
    env.prompt(
        &id,
        "TOOL:until [ -f go1 ]; do sleep 0.1; done; echo released",
    );
    // Not `working` alone: pi starts its run once the turn's snapshot is
    // taken, and takes a message that came before along with the prompt.
    env.until_shown(&id, "$ until [ -f go1 ]");
    env.until_state(&id, "working", |a| a.state == AgentState::Working);
    env.ok(&["msg", &id, "hello while busy"]);
    env.until_shown(&id, "Steering:");
    std::fs::write(dir.join("go1"), "").unwrap();
    let agent = env.settled(&id);
    assert_eq!(agent.state, AgentState::Ready, "{agent:#?}");
    let message = env
        .messages()
        .into_iter()
        .find(|m| m.text == "hello while busy")
        .unwrap();
    assert!(message.delivered_at.is_some(), "{message:#?}");
    let response = env.result(&id).unwrap();
    assert!(response.contains("hello while busy"), "{response}");
    env.stays_ready(&id, &message.id);

    // An interrupted turn: ready, with no response.
    env.prompt(&id, "TOOL:sleep 30");
    env.until_shown(&id, "$ sleep 30");
    env.until_state(&id, "working", |a| a.state == AgentState::Working);
    env.keys(&id, "\x1b");
    let agent = env.settled(&id);
    assert_eq!(agent.state, AgentState::Ready, "{agent:#?}");
    assert_eq!(env.result(&id), None);

    // A gate dialog during a tool call: blocked on its title, until it is
    // answered by typing into pi.
    env.prompt(&id, "TOOL:echo sudo yes");
    let agent = env.until_state(&id, "blocked", |a| a.state == AgentState::Blocked);
    let pending = agent.detail.pending.clone().unwrap();
    assert_eq!(pending.tool.as_deref(), Some("bash"));
    assert!(
        pending
            .summary
            .contains("Dangerous command: echo sudo yes Allow?"),
        "{pending:?}"
    );
    assert!(agent.detail.ask.is_none(), "tam answers nothing for pi");
    env.until_shown(&id, "Allow?");
    env.keys(&id, "\r");
    env.until_state(&id, "the dialog answered", |a| {
        a.state != AgentState::Blocked
    });
    let agent = env.settled(&id);
    assert_eq!(agent.state, AgentState::Ready, "{agent:#?}");
    assert!(agent.detail.pending.is_none(), "{agent:#?}");
    assert_eq!(env.result(&id).as_deref(), Some("done: sudo yes\n"));

    // Refused: the call the gate blocked, with its input and reason.
    env.prompt(&id, "TOOL:echo rm -rf no");
    env.until_state(&id, "blocked", |a| a.state == AgentState::Blocked);
    env.until_shown(&id, "Allow?");
    env.keys(&id, "\x1b[B\r");
    env.until_state(&id, "the dialog answered", |a| {
        a.state != AgentState::Blocked
    });
    let agent = env.settled(&id);
    assert_eq!(agent.state, AgentState::Ready, "{agent:#?}");
    let denied = agent.detail.denied.clone().unwrap();
    assert_eq!(denied.tool, "bash");
    assert_eq!(denied.summary.as_deref(), Some("echo rm -rf no"));
    assert_eq!(denied.reason.as_deref(), Some("Blocked by user"));

    // pi draws on the main screen: its first prompt, long scrolled off its
    // screen, is still in the history the pane scrolls and nvim reads (on
    // pi's default alternate screen, there would be none).
    let first = "TOOL:echo hello-from-bash";
    let screen = env.screen(&id).unwrap();
    assert!(!screen.contains(first), "still on the screen:\n{screen}");
    let history = env.scrollback(&id);
    assert!(history.contains(first), "not in the history:\n{history}");
    // Resized, as the dashboard fits it to the pane: pi clears the screen
    // and its history, then draws everything again at the new width; the
    // history has it once.
    let resp = env.request(&Request::Resize {
        id: id.clone(),
        cols: 100,
        rows: 30,
    });
    assert!(matches!(resp, Response::Ok), "Resize: {resp:?}");
    env.until_shown(&id, &"─".repeat(100));
    let history = env.scrollback(&id);
    assert_eq!(history.matches(first).count(), 1, "{history}");

    // `/new`: a new session in the same pi, which messages still reach.
    let session = agent.detail.session_id.clone();
    let pid = agent.pid;
    env.prompt(&id, "/new");
    let agent = env.until_state(&id, "a new session", |a| {
        a.detail.session_id != session && a.state == AgentState::Ready
    });
    assert_eq!(agent.pid, pid);
    env.ok(&["msg", &id, "hello after new"]);
    let message = env.until(&id, "the message delivered", || {
        env.messages()
            .into_iter()
            .find(|m| m.text == "hello after new" && m.delivered_at.is_some())
    });
    env.settled(&id);
    let response = env.result(&id).unwrap();
    assert!(response.contains("hello after new"), "{response}");
    env.stays_ready(&id, &message.id);
    assert_eq!(env.agent(&id).unwrap().pid, pid);

    // A task of two repositories: pi's file tools write in the agent's own
    // worktree, never in the other member's (tam's reason comes back as the
    // tool's result), also through a link and from another tool. No denial
    // is shown: as Claude's deny rule, tam's refusal is no permission
    // asked.
    let pair: Value = serde_json::from_str(&env.ok(&[
        "new",
        "pair",
        "-r",
        repo.to_str().unwrap(),
        "-r",
        web.to_str().unwrap(),
        "-d",
        "--json",
    ]))
    .unwrap();
    let id = pair["members"][0]["id"].as_str().unwrap().to_string();
    let own = PathBuf::from(pair["members"][0]["dir"].as_str().unwrap());
    let peer = PathBuf::from(pair["members"][1]["dir"].as_str().unwrap());
    assert!(own.ends_with("repo--pair") && peer.ends_with("web--pair"));
    std::fs::write(peer.join("notes.txt"), "hi\n").unwrap();
    std::os::unix::fs::symlink(&peer, own.join("peer-link")).unwrap();
    env.settled(&id);
    env.until_shown(&id, "faux-1");

    let refused = |response: &str, tool: &str, path: &str| {
        let reason = format!(
            "done: tam refused this {tool}: {path} is in {}, another member's worktree, which \
             you can read but not edit. Ask that member for the change instead (tam msg; tam \
             peers says whose worktree it is).",
            peer.display()
        );
        assert_eq!(response.trim_end(), reason);
    };
    let response = env.turn(&id, "WRITE:../web--pair/new.txt");
    refused(&response, "write", "../web--pair/new.txt");
    assert!(!peer.join("new.txt").exists());

    let response = env.turn(&id, "EDIT:peer-link/notes.txt");
    refused(&response, "edit", "peer-link/notes.txt");
    assert_eq!(
        std::fs::read_to_string(peer.join("notes.txt")).unwrap(),
        "hi\n"
    );

    let response = env.turn(&id, "RELAY:../web--pair/relayed.txt");
    refused(&response, "write", "../web--pair/relayed.txt");
    assert!(!peer.join("relayed.txt").exists());

    let response = env.turn(&id, "WRITE:own.txt");
    assert_eq!(response.trim_end(), "done: Successfully wrote to own.txt");
    assert_eq!(
        std::fs::read_to_string(own.join("own.txt")).unwrap(),
        "written by pi\n"
    );
    let agent = env.settled(&id);
    assert_eq!(agent.state, AgentState::Ready, "{agent:#?}");
    assert!(agent.detail.denied.is_none(), "{agent:#?}");

    // Still refused in a new session of the same pi.
    let session = agent.detail.session_id.clone();
    env.prompt(&id, "/new");
    env.until_state(&id, "a new session", |a| {
        a.detail.session_id != session && a.state == AgentState::Ready
    });
    let response = env.turn(&id, "WRITE:../web--pair/after-new.txt");
    refused(&response, "write", "../web--pair/after-new.txt");
    assert!(!peer.join("after-new.txt").exists());
}
