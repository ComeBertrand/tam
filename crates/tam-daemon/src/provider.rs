use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use tam_proto::{AgentDetail, AgentError, AgentResponse, AgentState, DeniedTool, Pending};

use crate::background::AfterTurn;

/// Context window usage for an agent.
pub struct ContextUsage {
    pub used_tokens: u64,
    pub limit_tokens: u64,
}

impl ContextUsage {
    pub fn percent(&self) -> u8 {
        if self.limit_tokens == 0 {
            return 0;
        }
        let pct = (self.used_tokens as f64 / self.limit_tokens as f64 * 100.0).round() as u64;
        pct.min(100) as u8
    }
}

/// What the daemon keeps per agent from its hook events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookData {
    /// Reported to clients as `AgentInfo::detail`.
    pub detail: AgentDetail,
    /// The agent's session transcript (used for context usage).
    pub transcript_path: Option<PathBuf>,
    /// The last session the agent had a turn in (or was resumed into): one
    /// it can be resumed into later. A session nobody typed in has no
    /// transcript yet, and resuming it fails.
    pub resumable_session: Option<String>,
    /// The response that ended the agent's last turn, in full (`detail`
    /// keeps an excerpt for every `AgentInfo`); `None` while a turn runs.
    pub response: Option<AgentResponse>,
    /// The agent was started with a prompt that has not started its turn
    /// yet: a session that starts meanwhile is not at its prompt.
    pub prompt_pending: bool,
    /// The prompts of the wake-ups scheduled in the agent's session when its
    /// last turn ended (see `inbox::prompt_origin`).
    pub scheduled: Vec<String>,
    /// The agent's last turn is over and it started no other: the tools that
    /// still run are its subagents', which it left in the background.
    pub turn_over: bool,
    /// What went on when the last turn ended, to show while none runs.
    pub after_turn: AfterTurn,
    /// The subagent whose request `detail.pending` is, by its id; `None`:
    /// the agent's own.
    pub asked_by: Option<String>,
    /// How full the context is, as the last hook that said reported it,
    /// for the agent to keep (pi's extension; Claude's is read from its
    /// transcript).
    pub context_percent: Option<u8>,
    /// The size of the context window, in tokens, as the last hook that said
    /// reported it (Claude's).
    pub context_window: Option<u64>,
}

impl HookData {
    /// The state of the agent now that its turn is over, whatever its
    /// subagents do; `None` while a turn runs.
    pub fn at_rest(&self) -> Option<AgentState> {
        self.turn_over.then_some(match self.detail.error {
            Some(_) => AgentState::Error,
            None => AgentState::Ready,
        })
    }

    /// What the agent or its subagent waited on is over. Returns the state
    /// that leaves it in.
    pub fn request_over(&mut self) -> AgentState {
        self.detail.pending = None;
        self.at_rest().unwrap_or(AgentState::Working)
    }

    /// `subagent` (`None`: the agent itself) waits on the user.
    fn waits_on(&mut self, pending: Pending, subagent: Option<&str>) {
        self.detail.pending = Some(pending);
        self.asked_by = subagent.map(str::to_string);
    }

    fn waiting_subagent(&self) -> Option<&str> {
        self.detail.pending.as_ref().and(self.asked_by.as_deref())
    }

    /// Whether someone else than `subagent` (`None`: the agent itself) waits
    /// on the user: its request stays, whatever `subagent` does.
    fn another_waits(&self, subagent: Option<&str>) -> bool {
        self.detail.pending.is_some() && self.asked_by.as_deref() != subagent
    }
}

/// Outcome of a hook event for a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookResult {
    /// The provider doesn't know this event.
    Unknown,
    /// The event was handled; `state` is the new agent state, if it changes.
    Handled { state: Option<AgentState> },
}

/// How an agent is launched and how its state is known: Claude
/// (`ClaudeProvider`), and the plain programs tests run in its place
/// (`GenericProvider`).
///
/// Providers know how to launch the agent and how to detect its state.
/// Hook-based providers (e.g. Claude) return `None` from `detect_state_from_output`
/// and push state via hooks instead. PTY-heuristic providers analyze output directly.
pub trait Provider: Send + Sync {
    /// Unique name for this provider ("claude").
    fn name(&self) -> &str;

    /// Build the command to launch the agent in a directory.
    fn build_command(
        &self,
        dir: &Path,
        args: &[String],
        resume_session: Option<&str>,
        prompt: Option<&str>,
    ) -> Command;

    /// Analyze agent state from recent PTY output and time since last output.
    /// Returns `None` if this provider doesn't do output-based detection (e.g. uses hooks).
    fn detect_state_from_output(
        &self,
        recent_output: &[u8],
        idle_duration: Duration,
    ) -> Option<AgentState>;

    /// Apply a hook event (name + JSON input) to the agent's hook data and
    /// say which state it leads to. `current` is the agent's state before
    /// the event. Providers without hooks return `HookResult::Unknown`.
    fn handle_hook(
        &self,
        _event: &str,
        _payload: Option<&Value>,
        _current: AgentState,
        _data: &mut HookData,
    ) -> HookResult {
        HookResult::Unknown
    }

    /// For hook-based providers: how long a `working` agent's PTY may stay
    /// silent before it is taken as back at the prompt. Covers turns that
    /// end without a hook (user interrupt).
    fn silent_working_timeout(&self) -> Option<Duration> {
        None
    }

    /// Read context window usage for an agent. `transcript` is the session
    /// transcript and `window` the context window (in tokens) the agent's
    /// hooks reported, when known. Returns `None`
    /// if not supported or if the data isn't available.
    fn context_usage(
        &self,
        _pid: u32,
        _dir: &Path,
        _transcript: Option<&Path>,
        _window: Option<u64>,
    ) -> Option<ContextUsage> {
        None
    }

    /// Whether the agent can start in an existing session (`resume_session`
    /// of `build_command`).
    fn can_resume(&self) -> bool {
        false
    }

    /// Whether the agent reports the sessions it has turns in (through its
    /// hooks), so that tam knows which one to resume. Without it a member
    /// has no current session for this agent.
    fn reports_sessions(&self) -> bool {
        false
    }

    /// Whether `session` can still be resumed by an agent started in `dir`,
    /// as far as the provider can tell (`true` when it cannot).
    fn session_exists(&self, _dir: &Path, _session: &str) -> bool {
        true
    }

    /// Whether messages reach the agent, through its inbox hook (`tam
    /// inbox-wait`). Without it they wait for the member's next agent.
    fn inbox_hook(&self) -> bool {
        false
    }
}

/// Claude Code provider.
///
/// State detection uses hooks, injected at spawn time with `--settings`.
/// Each hook runs `hook_command` (`tam hook-notify`), which forwards the
/// hook's JSON input to the daemon. Output-based detection returns None.
pub struct ClaudeProvider {
    /// Shell command the injected hooks run. `None` disables injection.
    hook_command: Option<String>,
    /// Shell command the injected inbox hooks run (`tam inbox-wait`), with
    /// `hook_command`. `None`: messages are typed into the PTY instead.
    inbox_command: Option<String>,
    /// What the agent is given beyond the directory it runs in.
    access: Option<TaskAccess>,
    /// The directory of the plugin that has tam's skill (see `skill`).
    plugin: Option<PathBuf>,
}

/// How long a working Claude agent's PTY may stay silent before the turn is
/// taken as over. While a turn runs, Claude redraws its spinner continuously,
/// even during long silent tools; at the prompt it draws nothing.
const CLAUDE_SILENT_WORKING_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest text kept from a hook payload (last message, error message).
const MAX_MESSAGE_LEN: usize = 2000;
/// Longest one-line summary of a tool call or question.
const MAX_SUMMARY_LEN: usize = 200;
/// Longest response kept in full (`HookData::response`).
const MAX_RESPONSE_LEN: usize = 100_000;

impl ClaudeProvider {
    /// A provider whose hooks run `hook_command`.
    pub fn new(hook_command: Option<String>) -> Self {
        Self {
            hook_command,
            inbox_command: None,
            access: None,
            plugin: None,
        }
    }

    /// A provider whose hooks call back into this executable
    /// (`<current exe> hook-notify`), so they reach the daemon that spawned
    /// the agent whatever `tam` is on the PATH.
    pub fn with_current_exe() -> Self {
        let exe = std::env::current_exe()
            .ok()
            .map(|exe| shell_quote(&exe.to_string_lossy()));
        let command = exe.as_ref().map(|exe| format!("{exe} hook-notify"));
        Self::new(command).with_inbox(exe.map(|exe| format!("{exe} inbox-wait")))
    }

    /// Deliver messages through inbox hooks running `command`.
    pub fn with_inbox(mut self, command: Option<String>) -> Self {
        self.inbox_command = command;
        self
    }
}

/// Hook events tam registers for Claude, with their matcher.
const CLAUDE_HOOKS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("SessionEnd", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", Some("AskUserQuestion")),
    ("PostToolUse", None),
    ("PostToolUseFailure", None),
    ("PermissionRequest", None),
    ("PermissionDenied", None),
    ("Notification", Some("idle_prompt|elicitation_dialog")),
    ("Stop", None),
    ("StopFailure", None),
    ("SubagentStop", None),
];

/// The `--settings` JSON that registers tam's hooks, all running `command`.
pub fn claude_hook_settings(command: &str) -> String {
    let mut hooks = serde_json::Map::new();
    for &(event, matcher) in CLAUDE_HOOKS {
        let mut entry = serde_json::Map::new();
        if let Some(m) = matcher {
            entry.insert("matcher".into(), m.into());
        }
        let timeout = match event {
            "PermissionRequest" => CLAUDE_PERMISSION_TIMEOUT,
            _ => 5,
        };
        entry.insert(
            "hooks".into(),
            serde_json::json!([{ "type": "command", "command": command, "timeout": timeout }]),
        );
        hooks.insert(event.into(), Value::Array(vec![Value::Object(entry)]));
    }
    serde_json::json!({ "hooks": hooks }).to_string()
}

/// How long the `PermissionRequest` hook waits for an answer from a client
/// (seconds; see `crate::answer`). Claude's own dialog shows meanwhile and
/// stays when the hook is killed then, nothing approved.
pub(crate) const CLAUDE_PERMISSION_TIMEOUT: u64 = 24 * 3600;

/// Events whose firing arms an inbox hook: one waits for messages after the
/// session starts (or is resumed, cleared, compacted) and after each turn,
/// one that failed too: the message that started it used up the hook waiting
/// before. Claude's documentation says it ignores a `StopFailure` hook's exit
/// code; it does wake on an `asyncRewake` one's (checked with 2.1.358).
const CLAUDE_INBOX_HOOKS: &[&str] = &["SessionStart", "Stop", "StopFailure"];

/// How long an inbox hook waits (seconds). Claude kills it then, and only
/// the next session start or turn end arms another: an agent idle longer
/// gets its messages after its next turn.
const CLAUDE_INBOX_TIMEOUT: u64 = 7 * 24 * 3600;

/// The `--settings` JSON: tam's hooks (see [`claude_hook_settings`]) and,
/// with an `inbox_command`, the inbox hooks that deliver messages. An inbox
/// hook runs in the background (`asyncRewake`): exiting 2, it shows its
/// stderr to the model, waking an idle session. `rewakeSummary` and
/// `rewakeMessage` (the line the user sees, the prefix the model sees) are
/// undocumented; Claude ignores hook fields it does not know.
pub fn claude_settings(hook_command: &str, inbox_command: Option<&str>) -> String {
    let settings = claude_hook_settings(hook_command);
    let Some(inbox_command) = inbox_command else {
        return settings;
    };
    let mut settings: Value = serde_json::from_str(&settings).expect("hook settings are JSON");
    for event in CLAUDE_INBOX_HOOKS {
        let entry = serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": inbox_command,
                "asyncRewake": true,
                "timeout": CLAUDE_INBOX_TIMEOUT,
                "rewakeSummary": crate::inbox::REWAKE_SUMMARY,
                "rewakeMessage": crate::inbox::REWAKE_PREFIX,
            }]
        });
        match settings["hooks"][*event].as_array_mut() {
            Some(entries) => entries.push(entry),
            None => settings["hooks"][*event] = Value::Array(vec![entry]),
        }
    }
    settings.to_string()
}

/// Quote a string for `sh -c`.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl Provider for ClaudeProvider {
    fn name(&self) -> &str {
        "claude"
    }

    fn build_command(
        &self,
        dir: &Path,
        args: &[String],
        resume_session: Option<&str>,
        prompt: Option<&str>,
    ) -> Command {
        let mut cmd = Command::new("claude");
        cmd.current_dir(dir);
        let settings = self
            .hook_command
            .as_ref()
            .map(|hook_command| claude_settings(hook_command, self.inbox_command.as_deref()));
        if let Some(settings) = claude_access_settings(settings, self.access.as_ref()) {
            cmd.arg("--settings").arg(settings);
        }
        if let Some(plugin) = &self.plugin {
            // It takes one value: the prompt after it stays the prompt.
            cmd.arg("--plugin-dir").arg(plugin);
        }
        if let Some(id) = resume_session {
            cmd.arg("--resume").arg(id);
        }
        cmd.args(args);
        if let Some(text) = prompt {
            cmd.arg(text);
        }
        cmd
    }

    fn detect_state_from_output(
        &self,
        _recent_output: &[u8],
        _idle_duration: Duration,
    ) -> Option<AgentState> {
        // Claude uses hooks for state detection, not output parsing
        None
    }

    fn handle_hook(
        &self,
        event: &str,
        payload: Option<&Value>,
        current: AgentState,
        data: &mut HookData,
    ) -> HookResult {
        claude_handle_hook(event, payload.unwrap_or(&Value::Null), current, data)
    }

    fn silent_working_timeout(&self) -> Option<Duration> {
        Some(CLAUDE_SILENT_WORKING_TIMEOUT)
    }

    fn context_usage(
        &self,
        pid: u32,
        dir: &Path,
        transcript: Option<&Path>,
        window: Option<u64>,
    ) -> Option<ContextUsage> {
        claude_context_usage(pid, dir, transcript, window)
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn reports_sessions(&self) -> bool {
        true
    }

    fn session_exists(&self, _dir: &Path, session: &str) -> bool {
        // One reader of Claude's files: `sessions` (a chat reads them too).
        crate::sessions::claude_session_anywhere(session)
    }

    fn inbox_hook(&self) -> bool {
        self.hook_command.is_some() && self.inbox_command.is_some()
    }
}

// --- Claude hook handling ---

const ASK_USER_QUESTION: &str = "AskUserQuestion";

fn claude_handle_hook(
    event: &str,
    p: &Value,
    current: AgentState,
    data: &mut HookData,
) -> HookResult {
    if let Some(size) = claude_context_window(p) {
        data.context_window = Some(size);
    }
    let result = claude_event(event, p, current, data);
    if result != HookResult::Unknown {
        // A session can be resumed once it has a conversation: after a turn,
        // or when it was resumed. Not a new one (startup, /clear) yet.
        let resumable = match event {
            "SessionStart" => str_field(p, "source") == Some("resume"),
            // Claude runs subagents of its own, before any turn too.
            "SessionEnd" | "Notification" | "SubagentStop" => false,
            _ => true,
        };
        note_session(p, data, resumable);
    }
    result
}

/// What every event says of the agent's session: its id (it changes on
/// /clear, /resume…), its transcript, and, when `resumable`, that it can be
/// resumed.
fn note_session(p: &Value, data: &mut HookData, resumable: bool) {
    if let Some(id) = str_field(p, "session_id") {
        data.detail.session_id = Some(id.to_string());
        if resumable {
            data.resumable_session = Some(id.to_string());
        }
    }
    if let Some(path) = str_field(p, "transcript_path") {
        data.transcript_path = Some(PathBuf::from(path));
    }
}

/// A turn starts: what was shown of the previous one goes.
fn turn_started(data: &mut HookData) {
    let detail = &mut data.detail;
    detail.pending = None;
    detail.error = None;
    detail.denied = None;
    // Belongs to the previous turn (an interrupted turn has none)
    detail.last_message = None;
    data.response = None;
    data.prompt_pending = false;
    data.turn_over = false;
    data.after_turn.untold();
}

/// The state a Claude hook event leads to (see `claude_handle_hook`).
///
/// Subagents run the same hooks as the agent, with their id (`agent_id`).
/// They work beside it, by default in the background: one may still run
/// tools, or ask for a permission, once the agent's turn is over, or while
/// another waits on the user.
fn claude_event(event: &str, p: &Value, current: AgentState, data: &mut HookData) -> HookResult {
    let tool = str_field(p, "tool_name");
    let subagent = str_field(p, "agent_id");
    let state = match event {
        "SessionStart" => {
            // Another session has none of this one's wake-ups.
            if str_field(p, "source") != Some("compact") {
                data.scheduled.clear();
                data.after_turn.untold();
            }
            None
        }
        "SessionEnd" => None,
        "UserPromptSubmit" => {
            // The end of a subagent starts a turn too, with a prompt that
            // names it: what another one asks is still on the screen.
            let prompt = str_field(p, "prompt").unwrap_or_default();
            let waiting = data.waiting_subagent();
            let waits = waiting.is_some_and(|id| !prompt.contains(id));
            let request = data.detail.pending.take().filter(|_| waits);
            turn_started(data);
            data.detail.pending = request;
            (!waits).then_some(AgentState::Working)
        }
        // Registered for AskUserQuestion only: the question shows before
        // its PermissionRequest.
        "PreToolUse" if tool == Some(ASK_USER_QUESTION) => {
            data.waits_on(tool_pending(p), subagent);
            Some(AgentState::Question)
        }
        "PreToolUse" => None,
        // Also the way AskUserQuestion and plan approval (ExitPlanMode) wait.
        "PermissionRequest" => {
            data.waits_on(tool_pending(p), subagent);
            if tool == Some(ASK_USER_QUESTION) {
                Some(AgentState::Question)
            } else {
                Some(AgentState::Blocked)
            }
        }
        "PostToolUse" | "PostToolUseFailure" => {
            if subagent.is_none() {
                // After a `Stop`, a `Stop` hook of the user's made it go on.
                data.turn_over = false;
            }
            if data.another_waits(subagent) {
                None
            } else {
                Some(data.request_over())
            }
        }
        // Refused what it asked for, it ran no other tool.
        "SubagentStop" if subagent.is_some() && data.waiting_subagent() == subagent => {
            Some(data.request_over())
        }
        "SubagentStop" => None,
        "PermissionDenied" => {
            data.detail.denied = Some(DeniedTool {
                tool: tool.unwrap_or("?").to_string(),
                summary: p.get("tool_input").map(|i| tool_summary(tool, i)),
                reason: str_field(p, "reason").map(|r| truncate(r, MAX_SUMMARY_LEN)),
            });
            None
        }
        "Notification" => match str_field(p, "notification_type") {
            // Backstop for a turn that ended without Stop (its silence most
            // often made it ready before); leaves question, blocked and error
            // alone.
            Some("idle_prompt") if matches!(current, AgentState::Working | AgentState::Ready) => {
                data.turn_over = true;
                data.detail.pending = None;
                Some(AgentState::Ready)
            }
            Some("elicitation_dialog") => {
                let pending = Pending {
                    tool: None,
                    summary: one_line(str_field(p, "message").unwrap_or("input requested")),
                };
                data.waits_on(pending, subagent);
                Some(AgentState::Question)
            }
            _ => None,
        },
        "Stop" => {
            let now = crate::ledger::now();
            data.turn_over = true;
            data.after_turn = AfterTurn::new(p, &data.after_turn, now);
            data.detail.error = None;
            data.detail.last_message =
                str_field(p, "last_assistant_message").map(|m| truncate(m, MAX_MESSAGE_LEN));
            data.response = str_field(p, "last_assistant_message").map(|m| AgentResponse {
                text: truncate(m, MAX_RESPONSE_LEN),
                at: now,
            });
            data.scheduled = scheduled_prompts(p);
            // What a subagent asks stays while it runs: no hook tells of one
            // that was stopped.
            let waiting = data.waiting_subagent();
            if waiting.is_some_and(|id| data.after_turn.runs(id)) {
                None
            } else {
                Some(data.request_over())
            }
        }
        "StopFailure" => {
            data.turn_over = true;
            data.after_turn.untold();
            data.detail.pending = None;
            data.detail.error = Some(AgentError {
                kind: str_field(p, "error").unwrap_or("unknown").to_string(),
                message: str_field(p, "error_details")
                    .or_else(|| str_field(p, "last_assistant_message"))
                    .map(|m| truncate(m, MAX_MESSAGE_LEN)),
            });
            Some(AgentState::Error)
        }
        _ => return HookResult::Unknown,
    };
    HookResult::Handled { state }
}

/// The prompts of the wake-ups a `Stop` says are scheduled in the session
/// (`session_crons`: `ScheduleWakeup`, `CronCreate`, `/loop`).
fn scheduled_prompts(p: &Value) -> Vec<String> {
    p.get("session_crons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|cron| str_field(cron, "prompt").map(str::to_string))
        .collect()
}

pub(crate) fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str().filter(|s| !s.is_empty())
}

/// The pending action of a tool call waiting on the user.
fn tool_pending(p: &Value) -> Pending {
    let tool = str_field(p, "tool_name");
    Pending {
        tool: tool.map(str::to_string),
        summary: p
            .get("tool_input")
            .map(|i| tool_summary(tool, i))
            .unwrap_or_default(),
    }
}

/// One-line summary of a tool call: the command, path, question… it is about.
fn tool_summary(tool: Option<&str>, input: &Value) -> String {
    let text = match tool {
        Some(ASK_USER_QUESTION) => {
            let questions = input.get("questions").and_then(Value::as_array);
            let first = questions
                .and_then(|q| q.first())
                .and_then(|q| str_field(q, "question"));
            match (first, questions.map(Vec::len).unwrap_or(0)) {
                (Some(q), n) if n > 1 => format!("{q} (+{} more)", n - 1),
                (Some(q), _) => q.to_string(),
                (None, _) => "question".to_string(),
            }
        }
        Some("ExitPlanMode") => {
            let title = str_field(input, "plan").and_then(|plan| {
                plan.lines()
                    .map(|l| l.trim_matches(['#', ' ']))
                    .find(|l| !l.is_empty())
            });
            match title {
                Some(t) => format!("approve plan: {t}"),
                None => "approve plan".to_string(),
            }
        }
        _ => [
            "command",
            "file_path",
            "notebook_path",
            "url",
            "pattern",
            "query",
            // pi's read, edit and write.
            "path",
        ]
        .iter()
        .find_map(|k| str_field(input, k))
        .map(str::to_string)
        .unwrap_or_else(|| input.to_string()),
    };
    one_line(&text)
}

/// First line of `s`, trimmed and capped to a summary length.
pub(crate) fn one_line(s: &str) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let more = s.trim().lines().nth(1).is_some();
    let mut out = truncate(line, MAX_SUMMARY_LEN);
    if more && !out.ends_with('…') {
        out.push_str(" …");
    }
    out
}

/// Cap `s` to `max` characters, marking the cut with an ellipsis.
fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &s[..cut]),
        None => s.to_string(),
    }
}

// --- Claude context usage parsing ---

use serde::Deserialize;

#[derive(Deserialize)]
struct ClaudeSessionFile {
    #[serde(rename = "sessionId")]
    session_id: String,
}

#[derive(Deserialize)]
struct ClaudeJournalLine {
    #[serde(rename = "type")]
    line_type: Option<String>,
    message: Option<ClaudeJournalMessage>,
}

#[derive(Deserialize)]
struct ClaudeJournalMessage {
    model: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

impl ClaudeUsage {
    /// The context the request took.
    fn total(&self) -> u64 {
        self.input_tokens + self.cache_creation_input_tokens + self.cache_read_input_tokens
    }
}

/// Context window of a Claude session, in tokens, until one of its hooks
/// says what it is ([`claude_context_window`]): current models have 1M.
const CLAUDE_CONTEXT_LIMIT: u64 = 1_000_000;

fn claude_context_usage(
    pid: u32,
    dir: &Path,
    transcript: Option<&Path>,
    window: Option<u64>,
) -> Option<ContextUsage> {
    // The transcript reported by the hooks is authoritative; without it
    // (no hook seen yet), guess from the PID session file, then from the
    // most recently modified JSONL in the project directory.
    let jsonl_path = match transcript {
        Some(path) => path.to_path_buf(),
        None => claude_guess_transcript(pid, dir)?,
    };

    // Read JSONL, find last assistant message with usage
    let content = std::fs::read_to_string(&jsonl_path).ok()?;
    let (usage, _model) = find_last_usage(&content)?;

    Some(ContextUsage {
        used_tokens: usage.total(),
        limit_tokens: window.unwrap_or(CLAUDE_CONTEXT_LIMIT),
    })
}

/// The session's context window a hook's payload says, in tokens: Claude
/// 2.1.345 and later, at tool calls and at the end of a turn. Not a
/// subagent's, which may run another model.
fn claude_context_window(p: &Value) -> Option<u64> {
    if p.get("agent_id").is_some() {
        return None;
    }
    p.get("context_window")?
        .get("context_window_size")?
        .as_u64()
        .filter(|size| *size > 0)
}

fn claude_guess_transcript(pid: u32, dir: &Path) -> Option<PathBuf> {
    let claude_dir = crate::sessions::claude_dir()?;
    let project_dir = crate::sessions::project_dir(&claude_dir, dir);

    // Claude's sessionId in the PID file doesn't always match the JSONL filename
    // (e.g. when resuming a session, the JSONL keeps its original name).
    claude_session_jsonl_from_pid(pid, &claude_dir, &project_dir)
        .or_else(|| claude_most_recent_jsonl(&project_dir))
}

/// Try to resolve the JSONL path from the PID session file.
fn claude_session_jsonl_from_pid(
    pid: u32,
    claude_dir: &Path,
    project_dir: &Path,
) -> Option<PathBuf> {
    let session_path = claude_dir.join("sessions").join(format!("{pid}.json"));
    let session_content = std::fs::read_to_string(&session_path).ok()?;
    let session: ClaudeSessionFile = serde_json::from_str(&session_content).ok()?;
    let path = project_dir.join(format!("{}.jsonl", session.session_id));
    if path.exists() {
        Some(path)
    } else {
        None
    }
}

/// Fall back to the most recently modified JSONL in the project directory.
fn claude_most_recent_jsonl(project_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(project_dir).ok()?;
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
        .max_by_key(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        })
        .map(|e| e.path())
}

fn find_last_usage(content: &str) -> Option<(ClaudeUsage, Option<String>)> {
    for line in content.lines().rev() {
        let entry: ClaudeJournalLine = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.line_type.as_deref() != Some("assistant") {
            continue;
        }
        if let Some(msg) = entry.message {
            // Claude writes messages of its own (an API error, an
            // interrupted turn) with a usage of zeros: no request has none.
            if let Some(usage) = msg.usage.filter(|u| u.total() > 0) {
                return Some((usage, msg.model));
            }
        }
    }
    None
}

// --- pi ---

/// The extension tam writes for pi and loads with `--extension`.
const PI_EXTENSION: &str = include_str!("pi_extension.js");

/// The extension's flag naming the directories its agent may read but not
/// edit: a JSON array, one value (pi keeps the last of a repeated flag).
/// Only with the extension, which registers it: pi refuses to start on a
/// flag nothing registered.
const PI_READ_ONLY_FLAG: &str = "--tam-read-only";

/// How long a working pi agent's PTY may stay silent before it is taken as
/// back at the prompt: pi draws its spinner while a turn runs, nothing at
/// the prompt. Only a backstop for a report that never came (the extension
/// reports interrupts too), so longer than Claude's: a long tool call may
/// draw nothing for a while.
const PI_SILENT_WORKING_TIMEOUT: Duration = Duration::from_secs(30);

/// What a pi agent waits on while pi asks whether to trust its folder.
const PI_TRUST_QUESTION: &str = "Trust project folder?";

/// A `pi` agent (pi.dev). pi has no hooks of its own: tam writes an
/// extension (`PI_EXTENSION`) into its data directory and loads it at
/// every start. The extension forwards pi's events to the daemon in the
/// payload shape of Claude's hooks, which `claude_handle_hook` reads, so
/// state, sessions, peer notes and messages work as for Claude, and adds
/// events of pi's own (`Pi…`, see `handle_hook`). pi has no permission
/// requests, plan mode or question tool of its own: a pi agent waits on
/// the user when another extension opens a dialog (blocked during a tool
/// call, a question otherwise) or when pi asks whether to trust its
/// folder. Nothing of it is answered through tam (no `Ask`): the user
/// types into the agent. The context use comes with the extension's
/// reports (pi's session file has the tokens but not the model's limit).
/// An agent gets its `TaskAccess::read_only` as the extension's flag: pi
/// reaches any directory already, and the extension refuses its `edit` and
/// `write` tools there (its bash still writes there).
pub struct PiProvider {
    /// The executable the extension runs (`hook-notify`, `inbox-wait`).
    /// `None` (`current_exe` failed): no extension, so no hooks.
    program: Option<PathBuf>,
    /// The directory the extension is written in
    /// (`$XDG_DATA_HOME/tam/agents`).
    agents: Option<PathBuf>,
    /// Where its `edit` and `write` are refused (`TaskAccess::read_only`).
    read_only: Vec<PathBuf>,
    /// What one agent's start found on disk ([`PiProvider::prepare`]),
    /// before the daemon's state lock was taken: `build_command` reads no
    /// file.
    start: PiStart,
}

/// What a pi agent's start needs from the disk.
#[derive(Default)]
struct PiStart {
    /// The extension written for it: `None` when it could not be (or was
    /// not prepared), and the agent runs without hooks or messages.
    extension: Option<PathBuf>,
    /// The session it resumes, as looked for where pi keeps them.
    resume: Option<PiResume>,
}

struct PiResume {
    session: String,
    /// Its file, when found there.
    file: Option<PathBuf>,
    /// Where pi keeps its sessions was known: else nothing was looked in.
    looked: bool,
}

impl PiProvider {
    /// The provider of the agents a daemon starts: the extension calls back
    /// into this executable.
    pub fn with_current_exe() -> Self {
        Self {
            program: std::env::current_exe().ok(),
            agents: tam_worktree::xdg::data_home().map(|data| data.join("tam").join("agents")),
            read_only: Vec::new(),
            start: PiStart::default(),
        }
    }

    /// Prepare one agent's start in `dir`, resuming `resume_session`: write
    /// the extension and find the session's file. Files read and written,
    /// a directory of every project's sessions listed: done before the
    /// daemon's state lock is taken ([`Prepared`]).
    fn prepare(mut self, dir: &Path, resume_session: Option<&str>) -> Self {
        self.start = PiStart {
            extension: self.write_extension(),
            resume: resume_session.map(|session| {
                let sessions = crate::sessions::pi_sessions(dir);
                PiResume {
                    session: session.to_string(),
                    file: sessions.as_ref().and_then(|s| s.file(session)),
                    looked: sessions.is_some(),
                }
            }),
        };
        self
    }

    /// For tests: the extension goes to `agents`, not the data directory.
    #[cfg(test)]
    fn at(program: PathBuf, agents: PathBuf) -> Self {
        Self {
            program: Some(program),
            agents: Some(agents),
            read_only: Vec::new(),
            start: PiStart::default(),
        }
    }

    /// Write the extension (only when its file does not hold it yet) and
    /// return its path. `None` when it cannot be written: that agent gets no
    /// hooks, which the daemon's log says.
    fn write_extension(&self) -> Option<PathBuf> {
        let (Some(program), Some(agents)) = (self.program.as_ref(), self.agents.as_ref()) else {
            return None;
        };
        let js = PI_EXTENSION.replace("__TAM_PROGRAM__", &json_string(&program.to_string_lossy()));
        let path = pi_extension_path(agents, &js);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(js.as_str()) {
            if let Err(e) = write_atomically(&path, &js) {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "cannot write tam's pi extension: this agent gets no hooks"
                );
                return None;
            }
        }
        Some(path)
    }
}

impl Provider for PiProvider {
    fn name(&self) -> &str {
        "pi"
    }

    fn build_command(
        &self,
        dir: &Path,
        args: &[String],
        resume_session: Option<&str>,
        prompt: Option<&str>,
    ) -> Command {
        let mut cmd = Command::new("pi");
        cmd.current_dir(dir);
        if let Some(extension) = &self.start.extension {
            cmd.arg("--extension").arg(extension);
            if !self.read_only.is_empty() {
                let dirs: Vec<String> = self
                    .read_only
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect();
                cmd.arg(format!("{PI_READ_ONLY_FLAG}={}", serde_json::json!(dirs)));
            }
        }
        // On the main screen, as Claude draws: pi's default, fullscreen,
        // draws on the alternate screen, which keeps no history, so the
        // pane would scroll, nvim read and an attach replay one screen.
        // Before the client's arguments: pi keeps the last one given.
        cmd.arg("--tui-mode").arg("regular");
        if let Some(id) = resume_session {
            // By its file, found as the agent was prepared: pi opens it as
            // it is. Given an id, pi looks in every project, and one it
            // finds in another (this directory through a symlink, say) it
            // asks on the terminal whether to fork, before any extension
            // loads: the agent would wait there unseen. A file that is not
            // there, pi starts a new session in: an id tam cannot find here
            // is pi's to look for.
            let file = self.start.resume.as_ref().filter(|r| r.session == id);
            match file.and_then(|r| r.file.as_ref()) {
                Some(file) => cmd.arg("--session").arg(file),
                None => cmd.arg("--session").arg(id),
            };
        }
        cmd.args(args);
        if let Some(text) = prompt {
            // Options end here: a prompt may begin with `-`. pi takes an
            // argument that begins with `@` as a file to attach, even after
            // `--`: a space before it keeps it the text it is.
            let text = if text.starts_with('@') {
                format!(" {text}")
            } else {
                text.to_string()
            };
            cmd.arg("--").arg(text);
        }
        cmd
    }

    fn detect_state_from_output(
        &self,
        _recent_output: &[u8],
        _idle_duration: Duration,
    ) -> Option<AgentState> {
        // pi reports through the extension, as Claude through its hooks.
        None
    }

    fn handle_hook(
        &self,
        event: &str,
        payload: Option<&Value>,
        current: AgentState,
        data: &mut HookData,
    ) -> HookResult {
        let p = payload.unwrap_or(&Value::Null);
        if let Some(percent) = pi_context_percent(p) {
            data.context_percent = Some(percent);
        }
        let state = match event {
            // A run another extension's message started: no user turn.
            "PiRunStart" => {
                turn_started(data);
                Some(AgentState::Working)
            }
            // An interrupted run: back at the prompt, without a response.
            "PiAborted" => {
                data.turn_over = true;
                data.detail.pending = None;
                data.detail.last_message = None;
                data.response = None;
                Some(AgentState::Ready)
            }
            // Another extension's dialog: about the tool call it holds
            // (`tool_name`), or a question of its own.
            "PiDialogStart" => {
                let title = str_field(p, "title").map(flat);
                Some(match str_field(p, "tool_name") {
                    Some(tool) => {
                        let input = p.get("tool_input").unwrap_or(&Value::Null);
                        data.detail.pending = Some(Pending {
                            tool: Some(tool.to_string()),
                            summary: title.unwrap_or_else(|| tool_summary(Some(tool), input)),
                        });
                        AgentState::Blocked
                    }
                    None => {
                        data.detail.pending = Some(Pending {
                            tool: None,
                            summary: title.unwrap_or_else(|| "input requested".to_string()),
                        });
                        AgentState::Question
                    }
                })
            }
            "PiDialogEnd" => match current {
                AgentState::Blocked | AgentState::Question => {
                    data.detail.pending = None;
                    Some(pi_at_rest(p))
                }
                _ => None,
            },
            // Before its session starts; the `SessionStart` that follows
            // ends it.
            "PiTrust" => {
                data.detail.pending = Some(Pending {
                    tool: None,
                    summary: PI_TRUST_QUESTION.to_string(),
                });
                Some(AgentState::Question)
            }
            // The events tam's extension sends in Claude's shape.
            _ => {
                let result = claude_handle_hook(event, p, current, data);
                if event == "SessionStart" {
                    return HookResult::Handled {
                        state: pi_session_started(p, current, data),
                    };
                }
                return result;
            }
        };
        // pi's own events: none is a turn in the session (`PiRunStart`'s
        // run reports one when it ends).
        note_session(p, data, false);
        HookResult::Handled { state }
    }

    fn silent_working_timeout(&self) -> Option<Duration> {
        Some(PI_SILENT_WORKING_TIMEOUT)
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn reports_sessions(&self) -> bool {
        true
    }

    fn session_exists(&self, dir: &Path, session: &str) -> bool {
        // Where pi keeps them unknown: nothing to look in.
        match self.start.resume.as_ref().filter(|r| r.session == session) {
            Some(prepared) => !prepared.looked || prepared.file.is_some(),
            // One reader of pi's directories: `sessions` (a chat reads them
            // too).
            None => crate::sessions::pi_sessions(dir)
                .is_none_or(|sessions| sessions.file(session).is_some()),
        }
    }

    fn inbox_hook(&self) -> bool {
        // Only the extension waits on the inbox: without it, messages wait
        // for the member's next agent.
        self.start.extension.is_some()
    }
}

/// The state of a pi agent no longer waiting on a dialog: working, or at
/// its prompt when pi was idle (`idle` in the payload).
fn pi_at_rest(p: &Value) -> AgentState {
    if p.get("idle").and_then(Value::as_bool) == Some(true) {
        AgentState::Ready
    } else {
        AgentState::Working
    }
}

/// A pi session started (or a compaction made it anew): pi no longer asks
/// about trust, and is at its prompt when idle (`idle`), unless the agent
/// was started with a prompt pi has not taken yet.
fn pi_session_started(p: &Value, current: AgentState, data: &mut HookData) -> Option<AgentState> {
    let trust = current == AgentState::Question
        && data.detail.pending.as_ref().map(|q| q.summary.as_str()) == Some(PI_TRUST_QUESTION);
    if trust {
        data.detail.pending = None;
    }
    match pi_at_rest(p) {
        AgentState::Ready if !data.prompt_pending => {
            data.detail.pending = None;
            Some(AgentState::Ready)
        }
        _ if trust => Some(AgentState::Working),
        _ => None,
    }
}

/// The context use the extension reports (`context_tokens` of
/// `context_window`), as a percentage.
fn pi_context_percent(p: &Value) -> Option<u8> {
    // pi estimates what follows the last response: not always whole.
    let tokens = |key| p.get(key)?.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64);
    let limit = tokens("context_window").filter(|l| *l > 0)?;
    Some(
        ContextUsage {
            used_tokens: tokens("context_tokens")?,
            limit_tokens: limit,
        }
        .percent(),
    )
}

/// `s` on one line (every run of whitespace a space), capped to a summary.
fn flat(s: &str) -> String {
    truncate(
        &s.split_whitespace().collect::<Vec<_>>().join(" "),
        MAX_SUMMARY_LEN,
    )
}

/// Where tam writes the extension `js` its pi agents load, in `agents`: a
/// file named after what it holds (`pi-<hash>.js`). Every daemon (a release
/// and a development build, two versions while one upgrades) writes the
/// extension that calls back into its own program: each its own file, which
/// none writes again, where one shared file would change under the agents
/// of another as each daemon starts one.
fn pi_extension_path(agents: &Path, js: &str) -> PathBuf {
    agents.join(format!("pi-{:016x}.js", fnv(js.as_bytes())))
}

/// FNV-1a: stable from one build to the next, unlike std's hasher.
pub(crate) fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Write `contents` to `path` so that a reader sees the old file or the new
/// one, never half of either: another spawn's `pi` may load it meanwhile.
/// Through a temporary file of this writer's own, so that two writers (two
/// daemons) never write into one.
pub(crate) fn write_atomically(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = parent.join(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, contents)
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// `s` as a JavaScript string literal (JSON's escaping is JavaScript's).
fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Any program run as an agent: what tam's tests start in place of Claude
/// (`sleep`, `sh`). No client offers it. The provider's name is the
/// command; its state is guessed from the PTY's activity.
pub struct GenericProvider {
    command: String,
    idle_timeout: Duration,
}

impl GenericProvider {
    pub fn new(command: &str) -> Self {
        Self {
            command: command.to_string(),
            idle_timeout: Duration::from_secs(5),
        }
    }
}

impl Provider for GenericProvider {
    fn name(&self) -> &str {
        &self.command
    }

    fn build_command(
        &self,
        dir: &Path,
        args: &[String],
        _resume_session: Option<&str>,
        _prompt: Option<&str>,
    ) -> Command {
        let mut cmd = Command::new(&self.command);
        cmd.current_dir(dir);
        cmd.args(args);
        cmd
    }

    fn detect_state_from_output(
        &self,
        _recent_output: &[u8],
        idle_duration: Duration,
    ) -> Option<AgentState> {
        if idle_duration >= self.idle_timeout {
            Some(AgentState::Idle)
        } else {
            Some(AgentState::Working)
        }
    }
}

/// Resolve a provider name to a concrete provider.
pub fn resolve(name: &str) -> Box<dyn Provider> {
    match name {
        "claude" => Box::new(ClaudeProvider::with_current_exe()),
        "pi" => Box::new(PiProvider::with_current_exe()),
        other => Box::new(GenericProvider::new(other)),
    }
}

/// What an agent is given beyond the directory it runs in
/// (`daemon/access.rs`): other directories (a member: its task's, with brief
/// and scratch, and the other members' worktrees, read only; more in a
/// project), and its project's rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskAccess {
    /// Read, and written as the agent's permission mode allows.
    pub dirs: Vec<PathBuf>,
    /// Those of `dirs` written without asking.
    pub writable: Vec<PathBuf>,
    /// Read, never written.
    pub read_only: Vec<PathBuf>,
    /// What the user lets the agents of its project do without asking, as
    /// Claude's settings take it (`ProjectInfo::rules`).
    pub rules: Vec<String>,
}

impl TaskAccess {
    pub fn readable(&self) -> impl Iterator<Item = &PathBuf> {
        self.dirs.iter().chain(&self.read_only)
    }

    fn is_empty(&self) -> bool {
        self.readable().next().is_none() && self.rules.is_empty()
    }
}

/// The path of an `Edit` rule of Claude's for all that is below `dir`. Such a
/// rule holds for its file tools, and the file commands it recognises in Bash.
/// An absolute path has two slashes there: `//path`.
pub fn claude_below(dir: &Path) -> String {
    format!("/{}/**", dir.display())
}

/// Whether the agent `name` is given its `TaskAccess`: Claude, in its settings
/// (directories added, edits there allowed or denied, its project's rules),
/// and pi, to tam's extension (its `edit` and `write` tools refused in the
/// read-only directories). Not a test's plain program.
pub fn grants_access(name: &str) -> bool {
    matches!(name, "claude" | "pi")
}

/// An agent's start, prepared before the daemon's state lock is taken
/// (`handle_run_agent`, `handle_spawn`): what it does on disk is done here,
/// never under the lock. For a Claude agent, the plugin with tam's skill is
/// written; for a pi agent, its extension is written and the file of the
/// session it resumes is found. The access the agent gets is added at the
/// spawn ([`Prepared::provider`]: known under the lock), and touches no file.
pub struct Prepared {
    name: String,
    pi: Option<PiProvider>,
    plugin: Option<PathBuf>,
}

impl Prepared {
    /// `agents`: where tam keeps what it gives to Claude agents
    /// (`skill::agents_dir`).
    pub fn new(name: &str, dir: &Path, resume_session: Option<&str>, agents: &Path) -> Self {
        let plugin = (name == "claude").then(|| {
            crate::skill::written(agents).inspect_err(|e| {
                tracing::warn!(
                    path = %agents.display(),
                    error = %e,
                    "cannot write tam's skill: this agent does without"
                );
            })
        });
        Self {
            name: name.to_string(),
            pi: (name == "pi").then(|| PiProvider::with_current_exe().prepare(dir, resume_session)),
            plugin: plugin.and_then(Result::ok),
        }
    }

    /// [`Provider::session_exists`], from what was found for the session
    /// prepared.
    pub fn session_exists(&self, dir: &Path, session: &str) -> bool {
        match &self.pi {
            Some(pi) => pi.session_exists(dir, session),
            None => resolve(&self.name).session_exists(dir, session),
        }
    }

    /// The provider the agent runs with, given `access` if it takes it (see
    /// [`grants_access`]).
    pub fn provider(self, access: Option<TaskAccess>) -> Box<dyn Provider> {
        match (self.pi, self.name.as_str()) {
            (Some(pi), _) => Box::new(PiProvider {
                read_only: access.map(|a| a.read_only).unwrap_or_default(),
                ..pi
            }),
            (None, "claude") => Box::new(ClaudeProvider {
                access,
                plugin: self.plugin,
                ..ClaudeProvider::with_current_exe()
            }),
            (None, other) => resolve(other),
        }
    }
}

/// `settings` (the `--settings` JSON, if any) with `access` added: Claude's
/// additional working directories, which it reads without asking, and rules
/// that allow edits in the writable ones and deny them in the read-only ones,
/// then the project's.
pub fn claude_access_settings(
    settings: Option<String>,
    access: Option<&TaskAccess>,
) -> Option<String> {
    let Some(access) = access.filter(|a| !a.is_empty()) else {
        return settings;
    };
    let mut settings: Value = match settings {
        Some(json) => serde_json::from_str(&json).expect("settings are JSON"),
        None => serde_json::json!({}),
    };
    let dirs: Vec<String> = access.readable().map(|d| d.display().to_string()).collect();
    settings["permissions"] = serde_json::json!({ "additionalDirectories": dirs });
    let edits = |dirs: &[PathBuf]| -> Vec<String> {
        let rules = dirs.iter().map(|d| format!("Edit({})", claude_below(d)));
        rules.collect()
    };
    let allow = [edits(&access.writable), access.rules.clone()].concat();
    for (behavior, rules) in [("allow", allow), ("deny", edits(&access.read_only))] {
        if !rules.is_empty() {
            settings["permissions"][behavior] = serde_json::json!(rules);
        }
    }
    Some(settings.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn claude_provider_basics() {
        let p = ClaudeProvider::new(None);
        assert_eq!(p.name(), "claude");

        let cmd = p.build_command(&PathBuf::from("/tmp"), &["--verbose".into()], None, None);
        assert_eq!(cmd.get_program(), "claude");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp")));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, &["--verbose"]);
    }

    #[test]
    fn claude_resume_session() {
        let p = ClaudeProvider::new(None);
        let cmd = p.build_command(&PathBuf::from("/tmp"), &[], Some("abc-123"), None);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, &["--resume", "abc-123"]);
    }

    #[test]
    fn claude_prompt_arg() {
        let p = ClaudeProvider::new(None);
        let cmd = p.build_command(&PathBuf::from("/tmp"), &[], None, Some("fix the bug"));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, &["fix the bug"]);
    }

    #[test]
    fn claude_resume_session_and_prompt() {
        let p = ClaudeProvider::new(None);
        let cmd = p.build_command(
            &PathBuf::from("/tmp"),
            &[],
            Some("abc-123"),
            Some("fix the bug"),
        );
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, &["--resume", "abc-123", "fix the bug"]);
    }

    #[test]
    fn claude_returns_none_for_output_detection() {
        let p = ClaudeProvider::new(None);
        assert_eq!(
            p.detect_state_from_output(b"anything", Duration::from_secs(0)),
            None
        );
    }

    #[test]
    fn generic_provider_basics() {
        let p = GenericProvider::new("sh");
        assert_eq!(p.name(), "sh");

        let cmd = p.build_command(&PathBuf::from("/home"), &[], None, None);
        assert_eq!(cmd.get_program(), "sh");
    }

    #[test]
    fn generic_working_when_active() {
        let p = GenericProvider::new("test");
        let state = p.detect_state_from_output(b"output", Duration::from_secs(1));
        assert_eq!(state, Some(AgentState::Working));
    }

    #[test]
    fn generic_idle_after_timeout() {
        let p = GenericProvider::new("test");
        let state = p.detect_state_from_output(b"", Duration::from_secs(6));
        assert_eq!(state, Some(AgentState::Idle));
    }

    #[test]
    fn resolve_claude() {
        let p = resolve("claude");
        assert_eq!(p.name(), "claude");
    }

    #[test]
    fn resolve_pi() {
        let p = resolve("pi");
        assert_eq!(p.name(), "pi");
        // The read-only directories go to the extension (see
        // `pi_refuses_edits_in_the_read_only_directories`; preparing a start
        // here would write it into the data directory).
        assert!(grants_access("pi"));
        let (pi, _dir) = pi_provider();
        let prepared = Prepared {
            name: "pi".into(),
            pi: Some(pi.prepare(Path::new("/tmp"), None)),
            plugin: None,
        };
        let access = TaskAccess {
            read_only: vec![PathBuf::from("/w/web--feat")],
            // pi has no such rules.
            rules: vec!["Bash(git push)".into()],
            ..TaskAccess::default()
        };
        let p = prepared.provider(Some(access));
        assert_eq!(p.name(), "pi");
        let cmd = p.build_command(Path::new("/tmp"), &[], None, None);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        assert!(args.contains(&r#"--tam-read-only=["/w/web--feat"]"#.into()));
        assert!(!args.iter().any(|a| a.contains("git push")), "{args:?}");
    }

    fn pi_provider() -> (PiProvider, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (
            PiProvider::at(PathBuf::from("/opt/tam"), dir.path().to_path_buf()),
            dir,
        )
    }

    #[test]
    fn pi_provider_basics() {
        let (p, dir) = pi_provider();
        let p = p.prepare(Path::new("/tmp"), None);
        assert_eq!(p.name(), "pi");

        let cmd = p.build_command(Path::new("/tmp"), &["--model".into()], None, None);
        assert_eq!(cmd.get_program(), "pi");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp")));
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let extension = p.write_extension().unwrap();
        assert_eq!(extension.parent(), Some(dir.path()));
        assert_eq!(
            args,
            [
                "--extension".to_string(),
                extension.display().to_string(),
                "--tui-mode".to_string(),
                "regular".to_string(),
                "--model".to_string()
            ]
        );
        assert!(p.can_resume() && p.reports_sessions() && p.inbox_hook());
        assert!(p.silent_working_timeout().is_some());
        assert!(p
            .detect_state_from_output(b"Out?", Duration::from_secs(60))
            .is_none());
    }

    #[test]
    fn pi_resumes_a_session_and_takes_a_prompt_after_a_double_dash() {
        let (p, _dir) = pi_provider();
        let p = p.prepare(Path::new("/tmp"), Some("abc-123"));
        let cmd = p.build_command(Path::new("/tmp"), &[], Some("abc-123"), Some("-fix this"));
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.ends_with(&[
            "--session".to_string(),
            "abc-123".to_string(),
            "--".to_string(),
            "-fix this".to_string()
        ]));
        // Not a file to attach.
        let cmd = p.build_command(Path::new("/tmp"), &[], None, Some("@api look at this"));
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.ends_with(&["--".to_string(), " @api look at this".to_string()]));
    }

    #[test]
    fn pi_refuses_edits_in_the_read_only_directories() {
        let (p, _dir) = pi_provider();
        let p = PiProvider {
            read_only: vec![PathBuf::from("/w/web--feat"), PathBuf::from("/w/a \"b")],
            ..p
        }
        .prepare(Path::new("/tmp"), None);
        let cmd = p.build_command(Path::new("/tmp"), &["--model".into()], None, Some("go"));
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // One value, after the extension that registers it, before the rest.
        assert_eq!(args[2], r#"--tam-read-only=["/w/web--feat","/w/a \"b"]"#);
        assert_eq!(args[3..], ["--tui-mode", "regular", "--model", "--", "go"]);

        // Nothing read only, or no extension to register the flag: no flag.
        let (p, dir) = pi_provider();
        let cmd =
            p.prepare(Path::new("/tmp"), None)
                .build_command(Path::new("/tmp"), &[], None, None);
        assert!(!cmd
            .get_args()
            .any(|a| a.to_string_lossy().starts_with("--tam-read-only")));
        let p = PiProvider {
            program: None,
            read_only: vec![PathBuf::from("/w/web--feat")],
            ..PiProvider::at(PathBuf::new(), dir.path().to_path_buf())
        }
        .prepare(Path::new("/tmp"), None);
        assert_eq!(
            p.build_command(Path::new("/tmp"), &[], None, None)
                .get_args()
                .collect::<Vec<_>>(),
            ["--tui-mode", "regular"]
        );
    }

    #[test]
    fn pi_extension_calls_back_into_this_tam() {
        let (p, dir) = pi_provider();
        let path = p.write_extension().unwrap();
        let js = std::fs::read_to_string(&path).unwrap();
        assert!(js.contains(r#"const TAM = "/opt/tam";"#), "{js}");
        assert!(!js.contains("__TAM_PROGRAM__"));
        assert!(js.contains("\"hook-notify\"") && js.contains("\"inbox-wait\""));
        assert!(js.contains("sendUserMessage") && js.contains("tool_execution_end"));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("pi-") && name.ends_with(".js"), "{name}");
        // Written again only when it does not hold what it should.
        let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        let before = modified(&path);
        assert_eq!(p.write_extension().unwrap(), path);
        assert_eq!(modified(&path), before);
        std::fs::write(&path, "broken").unwrap();
        assert_eq!(p.write_extension().unwrap(), path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), js);

        // Another program's (another daemon's) is its own file: neither
        // changes the other's.
        let other = PiProvider::at(PathBuf::from("/opt/tam-dev"), dir.path().to_path_buf());
        let theirs = other.write_extension().unwrap();
        assert_ne!(theirs, path);
        assert!(std::fs::read_to_string(&theirs)
            .unwrap()
            .contains(r#"const TAM = "/opt/tam-dev";"#));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), js);
        // No temporary file left.
        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        files.sort();
        let mut expected = vec![
            path.file_name().unwrap().to_owned(),
            theirs.file_name().unwrap().to_owned(),
        ];
        expected.sort();
        assert_eq!(files, expected);
    }

    #[test]
    fn pi_without_its_extension_gets_no_messages() {
        let dir = tempfile::tempdir().unwrap();
        // Where the extension goes is a file: it cannot be written.
        let agents = dir.path().join("agents");
        std::fs::write(&agents, "").unwrap();
        let p = PiProvider::at(PathBuf::from("/opt/tam"), agents).prepare(dir.path(), None);
        let cmd = p.build_command(dir.path(), &[], None, None);
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["--tui-mode", "regular"]
        );
        assert!(!p.inbox_hook());
        // Nor one never prepared (the provider of no agent).
        assert!(!pi_provider().0.inbox_hook());
    }

    #[test]
    fn resolve_unknown_gives_generic() {
        let p = resolve("my-agent");
        assert_eq!(p.name(), "my-agent");
    }

    /// Feed a hook event to the Claude provider.
    fn hook(event: &str, payload: Value, current: AgentState, data: &mut HookData) -> HookResult {
        ClaudeProvider::new(None).handle_hook(event, Some(&payload), current, data)
    }

    fn handled(state: AgentState) -> HookResult {
        HookResult::Handled { state: Some(state) }
    }

    const NO_CHANGE: HookResult = HookResult::Handled { state: None };

    #[test]
    fn claude_session_start_records_session_and_transcript() {
        let mut d = HookData::default();
        let r = hook(
            "SessionStart",
            serde_json::json!({"session_id": "s1", "transcript_path": "/t/s1.jsonl", "source": "startup"}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, NO_CHANGE);
        assert_eq!(d.detail.session_id.as_deref(), Some("s1"));
        assert_eq!(d.transcript_path, Some(PathBuf::from("/t/s1.jsonl")));

        // /clear starts a new session
        hook(
            "SessionStart",
            serde_json::json!({"session_id": "s2", "transcript_path": "/t/s2.jsonl"}),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(d.detail.session_id.as_deref(), Some("s2"));
        assert_eq!(d.transcript_path, Some(PathBuf::from("/t/s2.jsonl")));
    }

    #[test]
    fn claude_permission_request_blocks_with_tool_summary() {
        let mut d = HookData::default();
        let r = hook(
            "PermissionRequest",
            serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "touch hello.txt", "description": "x"}}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, handled(AgentState::Blocked));
        let pending = d.detail.pending.clone().unwrap();
        assert_eq!(pending.tool.as_deref(), Some("Bash"));
        assert_eq!(pending.summary, "touch hello.txt");

        // The tool ran (permission granted): back to working, nothing pending
        let r = hook(
            "PostToolUse",
            serde_json::json!({"tool_name": "Bash"}),
            AgentState::Blocked,
            &mut d,
        );
        assert_eq!(r, handled(AgentState::Working));
        assert!(d.detail.pending.is_none());
    }

    #[test]
    fn claude_ask_user_question_is_a_question() {
        let input = serde_json::json!({
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [
                {"question": "Tea or coffee?", "options": []},
                {"question": "Sugar?", "options": []}
            ]}
        });
        let mut d = HookData::default();
        assert_eq!(
            hook("PreToolUse", input.clone(), AgentState::Working, &mut d),
            handled(AgentState::Question)
        );
        // AskUserQuestion then goes through PermissionRequest: stays a question
        assert_eq!(
            hook("PermissionRequest", input, AgentState::Question, &mut d),
            handled(AgentState::Question)
        );
        assert_eq!(
            d.detail.pending.unwrap().summary,
            "Tea or coffee? (+1 more)"
        );
    }

    #[test]
    fn claude_pre_tool_use_of_other_tools_changes_nothing() {
        let mut d = HookData::default();
        let r = hook(
            "PreToolUse",
            serde_json::json!({"tool_name": "Bash", "tool_input": {}}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, NO_CHANGE);
    }

    #[test]
    fn claude_plan_approval_is_blocked() {
        let mut d = HookData::default();
        let r = hook(
            "PermissionRequest",
            serde_json::json!({"tool_name": "ExitPlanMode", "tool_input": {"plan": "## Context\nCreate foo.txt"}}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, handled(AgentState::Blocked));
        assert_eq!(d.detail.pending.unwrap().summary, "approve plan: Context");
    }

    #[test]
    fn claude_stop_keeps_last_message() {
        let mut d = HookData::default();
        d.detail.pending = Some(Pending {
            tool: None,
            summary: "x".into(),
        });
        let r = hook(
            "Stop",
            serde_json::json!({"last_assistant_message": "All done."}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, handled(AgentState::Ready));
        assert_eq!(d.detail.last_message.as_deref(), Some("All done."));
        assert!(d.detail.pending.is_none());
    }

    #[test]
    fn a_subagents_tools_do_not_start_a_turn_that_is_over() {
        let mut d = HookData::default();
        let by = |agent: Option<&str>| {
            let mut tool =
                serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "make"}});
            if let Some(agent) = agent {
                tool["agent_id"] = agent.into();
                tool["agent_type"] = "general-purpose".into();
            }
            tool
        };
        let sub = || by(Some("af7dbc6b9d05749ba"));

        // During the turn, they are its work.
        hook("UserPromptSubmit", Value::Null, AgentState::Ready, &mut d);
        for event in ["PostToolUse", "PostToolUseFailure"] {
            let r = hook(event, sub(), AgentState::Working, &mut d);
            assert_eq!(r, handled(AgentState::Working), "{event}");
        }
        // Over: one still at it changes nothing.
        hook("Stop", Value::Null, AgentState::Working, &mut d);
        let r = hook("PostToolUse", sub(), AgentState::Ready, &mut d);
        assert_eq!(r, handled(AgentState::Ready));
        // The agent's own tool: a `Stop` hook of the user's made it go on.
        let r = hook("PostToolUse", by(None), AgentState::Ready, &mut d);
        assert_eq!(r, handled(AgentState::Working));
        let r = hook("PostToolUse", sub(), AgentState::Working, &mut d);
        assert_eq!(r, handled(AgentState::Working));
        // A turn that failed stays failed.
        let failure = serde_json::json!({"error": "server_error"});
        hook("StopFailure", failure, AgentState::Working, &mut d);
        let r = hook("PostToolUse", sub(), AgentState::Error, &mut d);
        assert_eq!(r, handled(AgentState::Error));
        // One the user interrupted has no `Stop`: Claude says it idles, most
        // often once its silence made it ready.
        for current in [AgentState::Working, AgentState::Ready] {
            hook("UserPromptSubmit", Value::Null, AgentState::Error, &mut d);
            let idle = serde_json::json!({"notification_type": "idle_prompt"});
            hook("Notification", idle, current, &mut d);
            let r = hook("PostToolUse", sub(), AgentState::Ready, &mut d);
            assert_eq!(r, handled(AgentState::Ready), "{current:?}");
        }
    }

    /// The input of a tool call's hooks: of subagent `agent`, else the agent.
    fn bash(agent: Option<&str>, command: &str) -> Value {
        let mut tool = serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}});
        if let Some(agent) = agent {
            tool["agent_id"] = agent.into();
        }
        tool
    }

    fn waits_for(d: &HookData) -> Option<&str> {
        d.detail.pending.as_ref().map(|p| p.summary.as_str())
    }

    #[test]
    fn a_request_is_over_when_who_asked_goes_on() {
        use AgentState::*;
        let mut d = HookData::default();

        // A subagent's, while the agent and another subagent go on.
        hook("UserPromptSubmit", Value::Null, Ready, &mut d);
        let asked = bash(Some("a1"), "make");
        let r = hook("PermissionRequest", asked.clone(), Working, &mut d);
        assert_eq!(r, handled(Blocked));
        for other in [None, Some("a2")] {
            let r = hook("PostToolUse", bash(other, "ls"), Blocked, &mut d);
            assert_eq!(r, NO_CHANGE, "{other:?}");
        }
        // Not when another one ends: Claude runs some of its own.
        for other in [serde_json::json!({}), serde_json::json!({"agent_id": "a2"})] {
            let r = hook("SubagentStop", other.clone(), Blocked, &mut d);
            assert_eq!(r, NO_CHANGE, "{other}");
        }
        assert_eq!(waits_for(&d), Some("make"));
        // Allowed.
        let r = hook("PostToolUse", asked.clone(), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Working), None));
        // Refused: it ends without another tool call.
        hook("PermissionRequest", asked, Working, &mut d);
        let ends = serde_json::json!({"agent_id": "a1"});
        let r = hook("SubagentStop", ends.clone(), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Working), None));

        // The agent's own, while its subagent goes on, and ends.
        hook("PermissionRequest", bash(None, "rm x"), Working, &mut d);
        let r = hook("PostToolUse", bash(Some("a1"), "ls"), Blocked, &mut d);
        assert_eq!(r, NO_CHANGE);
        assert_eq!(hook("SubagentStop", ends, Blocked, &mut d), NO_CHANGE);
        assert_eq!(waits_for(&d), Some("rm x"));
        let r = hook("PostToolUse", bash(None, "rm x"), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Working), None));
        // A new turn, or one that ends, ends it too.
        for (event, state) in [("UserPromptSubmit", Working), ("Stop", Ready)] {
            hook("PermissionRequest", bash(None, "rm x"), Working, &mut d);
            let r = hook(event, Value::Null, Blocked, &mut d);
            assert_eq!((r, waits_for(&d)), (handled(state), None), "{event}");
        }
    }

    #[test]
    fn what_a_subagent_asks_outlives_the_turns_of_its_agent() {
        use AgentState::*;
        let mut d = HookData::default();
        let stop = |running: &[&str]| {
            let tasks: Vec<Value> = running
                .iter()
                .map(|id| serde_json::json!({"id": id, "type": "subagent"}))
                .collect();
            serde_json::json!({"background_tasks": tasks, "last_assistant_message": "They run."})
        };
        let ended = |id: &str| {
            let told = format!("<task-notification>\n<task-id>{id}</task-id>\n…");
            serde_json::json!({ "prompt": told })
        };

        hook("UserPromptSubmit", Value::Null, Ready, &mut d);
        let asked = bash(Some("a1"), "make");
        hook("PermissionRequest", asked.clone(), Working, &mut d);
        let r = hook("Stop", stop(&["a1", "a2"]), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (NO_CHANGE, Some("make")));
        assert_eq!(d.detail.last_message.as_deref(), Some("They run."));
        assert_eq!(d.response.as_ref().unwrap().text, "They run.");
        // Another one ends: a turn of the agent's, with the dialog still there.
        let r = hook("UserPromptSubmit", ended("a2"), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (NO_CHANGE, Some("make")));
        assert_eq!(d.response, None);
        let r = hook("PostToolUse", bash(None, "ls"), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (NO_CHANGE, Some("make")));
        hook("Stop", stop(&["a1"]), Blocked, &mut d);
        // Allowed: the agent is at its prompt.
        let r = hook("PostToolUse", asked.clone(), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Ready), None));

        // One that was stopped has no hook: the agent's next prompt tells,
        // else the end of a turn it no longer runs after.
        hook("PermissionRequest", asked.clone(), Ready, &mut d);
        let r = hook("UserPromptSubmit", ended("a1"), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Working), None));
        hook("PermissionRequest", asked.clone(), Working, &mut d);
        let r = hook("Stop", stop(&["a2"]), Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Ready), None));
        // A turn that failed says so first.
        hook("PermissionRequest", asked, Working, &mut d);
        let r = hook("StopFailure", Value::Null, Blocked, &mut d);
        assert_eq!((r, waits_for(&d)), (handled(Error), None));
    }

    #[test]
    fn claude_stop_failure_is_an_error_with_cause() {
        let mut d = HookData::default();
        let r = hook(
            "StopFailure",
            serde_json::json!({"error": "model_not_found", "last_assistant_message": "There's an issue with the selected model"}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, handled(AgentState::Error));
        let err = d.detail.error.clone().unwrap();
        assert_eq!(err.kind, "model_not_found");
        assert_eq!(
            err.message.as_deref(),
            Some("There's an issue with the selected model")
        );

        // A new prompt clears the error and the previous turn's message
        d.detail.last_message = Some("old".into());
        let r = hook(
            "UserPromptSubmit",
            serde_json::json!({"prompt": "retry"}),
            AgentState::Error,
            &mut d,
        );
        assert_eq!(r, handled(AgentState::Working));
        assert!(d.detail.error.is_none());
        assert!(d.detail.last_message.is_none());
    }

    #[test]
    fn claude_permission_denied_is_recorded_without_state_change() {
        let mut d = HookData::default();
        let r = hook(
            "PermissionDenied",
            serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "rm -rf /"}, "reason": "destructive"}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(r, NO_CHANGE);
        let denied = d.detail.denied.unwrap();
        assert_eq!(denied.tool, "Bash");
        assert_eq!(denied.summary.as_deref(), Some("rm -rf /"));
        assert_eq!(denied.reason.as_deref(), Some("destructive"));
    }

    #[test]
    fn claude_notifications() {
        let mut d = HookData::default();
        let idle = serde_json::json!({"notification_type": "idle_prompt"});
        assert_eq!(
            hook("Notification", idle.clone(), AgentState::Working, &mut d),
            handled(AgentState::Ready)
        );
        // idle_prompt leaves an error (or a question) alone
        assert_eq!(
            hook("Notification", idle, AgentState::Error, &mut d),
            NO_CHANGE
        );
        // permission_prompt duplicates PermissionRequest (and also fires for
        // questions): no state change
        let perm = serde_json::json!({"notification_type": "permission_prompt"});
        assert_eq!(
            hook("Notification", perm, AgentState::Question, &mut d),
            NO_CHANGE
        );
        let elicit = serde_json::json!({"notification_type": "elicitation_dialog", "message": "Pick a repo"});
        assert_eq!(
            hook("Notification", elicit, AgentState::Working, &mut d),
            handled(AgentState::Question)
        );
        assert_eq!(d.detail.pending.unwrap().summary, "Pick a repo");
    }

    #[test]
    fn claude_unknown_event() {
        let mut d = HookData::default();
        assert_eq!(
            hook("Bogus", Value::Null, AgentState::Working, &mut d),
            HookResult::Unknown
        );
        // Legacy event names are not hook event names
        assert_eq!(
            hook("stop", Value::Null, AgentState::Working, &mut d),
            HookResult::Unknown
        );
    }

    #[test]
    fn claude_hook_without_payload() {
        let p = ClaudeProvider::new(None);
        let mut d = HookData::default();
        assert_eq!(
            p.handle_hook("Stop", None, AgentState::Working, &mut d),
            handled(AgentState::Ready)
        );
        assert!(d.detail.last_message.is_none());
    }

    #[test]
    fn summaries_are_one_line_and_capped() {
        assert_eq!(one_line("  first\nsecond"), "first …");
        let long = "x".repeat(500);
        let s = one_line(&long);
        assert_eq!(s.chars().count(), MAX_SUMMARY_LEN + 1);
        assert!(s.ends_with('…'));
        assert_eq!(
            tool_summary(
                Some("Edit"),
                &serde_json::json!({"file_path": "/a/b.rs", "old_string": "x"})
            ),
            "/a/b.rs"
        );
        assert_eq!(
            tool_summary(Some("Mcp"), &serde_json::json!({"a": 1})),
            r#"{"a":1}"#
        );
    }

    #[test]
    fn claude_is_given_tam_s_skill() {
        let ledger = tempfile::tempdir().unwrap();
        let agents = crate::skill::agents_dir(&ledger.path().join("ledger.jsonl"));
        let args = |name: &str, agents: &Path| -> Vec<String> {
            let prepared = Prepared::new(name, Path::new("/tmp"), Some("abc"), agents);
            let cmd = prepared.provider(None).build_command(
                Path::new("/tmp"),
                &[],
                Some("abc"),
                Some("go"),
            );
            let args = cmd.get_args();
            args.map(|a| a.to_string_lossy().into_owned()).collect()
        };
        let given = args("claude", &agents);
        assert_eq!((&*given[0], &*given[2]), ("--settings", "--plugin-dir"));
        assert_eq!(given[4..], ["--resume", "abc", "go"]);
        let plugin = Path::new(&given[3]);
        assert!(plugin.join(".claude-plugin/plugin.json").is_file());

        // It cannot be written: the agent starts all the same, without.
        let taken = ledger.path().join("file");
        std::fs::write(&taken, "").unwrap();
        assert_eq!(args("claude", &taken)[2..], ["--resume", "abc", "go"]);

        // Not a test's plain program.
        std::fs::remove_dir_all(&agents).unwrap();
        assert!(!args("sleep", &agents).contains(&"--plugin-dir".into()));
        assert!(!agents.exists());
    }

    #[test]
    fn claude_injects_hook_settings() {
        let p = ClaudeProvider::new(Some("'/bin/tam' hook-notify".into()));
        let cmd = p.build_command(&PathBuf::from("/tmp"), &[], Some("abc"), None);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "--settings");
        assert_eq!(&args[2..], &["--resume", "abc"]);
        let settings: Value = serde_json::from_str(&args[1]).unwrap();
        let hooks = settings["hooks"].as_object().unwrap();
        for (event, _) in CLAUDE_HOOKS {
            let entry = &hooks[*event][0];
            assert_eq!(
                entry["hooks"][0]["command"], "'/bin/tam' hook-notify",
                "{event}"
            );
        }
        assert_eq!(hooks["PreToolUse"][0]["matcher"], "AskUserQuestion");
        assert!(hooks["Stop"][0].get("matcher").is_none());
        // The permission hook waits for a client's answer; the others report
        // and are done.
        assert_eq!(hooks["PermissionRequest"][0]["hooks"][0]["timeout"], 86400);
        assert_eq!(hooks["Stop"][0]["hooks"][0]["timeout"], 5);
    }

    #[test]
    fn claude_hook_command_quotes_exe() {
        assert_eq!(shell_quote("/a b/it's"), r#"'/a b/it'\''s'"#);
        let p = ClaudeProvider::with_current_exe();
        assert!(p.hook_command.unwrap().ends_with("' hook-notify"));
    }

    #[test]
    fn only_hook_providers_have_silent_working_timeout() {
        assert!(ClaudeProvider::new(None).silent_working_timeout().is_some());
        assert!(resolve("pi").silent_working_timeout().is_some());
        assert!(GenericProvider::new("x").silent_working_timeout().is_none());
    }

    #[test]
    fn claude_context_from_transcript_path() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("s.jsonl");
        std::fs::write(&t, r#"{"type":"assistant","message":{"model":"m","usage":{"input_tokens":100000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#).unwrap();
        let u = ClaudeProvider::new(None)
            .context_usage(0, Path::new("/nonexistent"), Some(&t), None)
            .unwrap();
        assert_eq!(u.used_tokens, 100_000);
        assert_eq!(u.limit_tokens, 1_000_000);
        assert_eq!(u.percent(), 10);
        // The window the hooks reported.
        let u = ClaudeProvider::new(None)
            .context_usage(0, Path::new("/nonexistent"), Some(&t), Some(200_000))
            .unwrap();
        assert_eq!(u.percent(), 50);
    }

    #[test]
    fn claude_context_window_from_hooks() {
        let mut d = HookData::default();
        let window = |size: u64| serde_json::json!({"context_window_size": size});
        let working = AgentState::Working;
        hook("SessionStart", serde_json::json!({}), working, &mut d);
        assert_eq!(d.context_window, None);
        let stop = serde_json::json!({"context_window": window(200_000)});
        hook("Stop", stop, working, &mut d);
        assert_eq!(d.context_window, Some(200_000));
        // One that does not say keeps it; a subagent's is not the session's.
        hook("UserPromptSubmit", serde_json::json!({}), working, &mut d);
        let sub = serde_json::json!({"agent_id": "a1", "context_window": window(1_000_000)});
        hook("PostToolUse", sub, working, &mut d);
        assert_eq!(d.context_window, Some(200_000));
        // Another model.
        let tool = serde_json::json!({"context_window": window(1_000_000)});
        hook("PostToolUse", tool, working, &mut d);
        assert_eq!(d.context_window, Some(1_000_000));
    }

    #[test]
    fn generic_hook_is_unknown() {
        let p = GenericProvider::new("test");
        let mut d = HookData::default();
        assert_eq!(
            p.handle_hook("Stop", None, AgentState::Working, &mut d),
            HookResult::Unknown
        );
    }

    #[test]
    fn generic_context_usage_returns_none() {
        let p = GenericProvider::new("test");
        assert!(p
            .context_usage(1234, Path::new("/tmp"), None, None)
            .is_none());
    }

    #[test]
    fn context_usage_percent() {
        let cu = ContextUsage {
            used_tokens: 150_000,
            limit_tokens: 200_000,
        };
        assert_eq!(cu.percent(), 75);
    }

    #[test]
    fn context_usage_percent_zero_limit() {
        let cu = ContextUsage {
            used_tokens: 100,
            limit_tokens: 0,
        };
        assert_eq!(cu.percent(), 0);
    }

    #[test]
    fn context_usage_percent_clamped() {
        let cu = ContextUsage {
            used_tokens: 250_000,
            limit_tokens: 200_000,
        };
        assert_eq!(cu.percent(), 100);
    }

    #[test]
    fn find_last_usage_basic() {
        let jsonl = r#"{"type":"user","message":{"content":"hello"}}
{"type":"assistant","message":{"model":"claude-opus-4-6[1m]","usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":300}}}
{"type":"user","message":{"content":"bye"}}"#;
        let (usage, model) = find_last_usage(jsonl).unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.cache_creation_input_tokens, 200);
        assert_eq!(usage.cache_read_input_tokens, 300);
        assert_eq!(model.as_deref(), Some("claude-opus-4-6[1m]"));
    }

    #[test]
    fn find_last_usage_returns_last() {
        let jsonl = r#"{"type":"assistant","message":{"model":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}
{"type":"assistant","message":{"model":"m2","usage":{"input_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#;
        let (usage, model) = find_last_usage(jsonl).unwrap();
        assert_eq!(usage.input_tokens, 50);
        assert_eq!(model.as_deref(), Some("m2"));
    }

    #[test]
    fn find_last_usage_skips_claudes_own_messages() {
        // What Claude writes for a turn that failed, or was interrupted.
        let jsonl = r#"{"type":"assistant","message":{"model":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":5}}}
{"type":"assistant","isApiErrorMessage":true,"message":{"model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#;
        let (usage, model) = find_last_usage(jsonl).unwrap();
        assert_eq!((usage.input_tokens, usage.cache_read_input_tokens), (10, 5));
        assert_eq!(model.as_deref(), Some("m1"));
        let synthetic = jsonl.lines().last().unwrap();
        assert!(find_last_usage(synthetic).is_none());
    }

    #[test]
    fn find_last_usage_none_when_empty() {
        assert!(find_last_usage("").is_none());
    }

    #[test]
    fn find_last_usage_skips_malformed() {
        let jsonl = "not json\n{\"type\":\"assistant\",\"message\":{\"usage\":{\"input_tokens\":42,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}";
        let (usage, _) = find_last_usage(jsonl).unwrap();
        assert_eq!(usage.input_tokens, 42);
    }

    #[test]
    fn claude_session_is_resumable_after_a_turn() {
        let mut d = HookData::default();
        let start =
            |id: &str, source: &str| serde_json::json!({"session_id": id, "source": source});
        // A new session has no conversation yet.
        hook(
            "SessionStart",
            start("s1", "startup"),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(d.resumable_session, None);
        hook(
            "Notification",
            serde_json::json!({"session_id": "s1", "notification_type": "idle_prompt"}),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(d.resumable_session, None);
        let own = serde_json::json!({"session_id": "s1", "agent_id": "a1"});
        hook("SubagentStop", own, AgentState::Ready, &mut d);
        assert_eq!(d.resumable_session, None);
        hook(
            "UserPromptSubmit",
            serde_json::json!({"session_id": "s1"}),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(d.resumable_session.as_deref(), Some("s1"));

        // /clear: the previous session stays the resumable one until a turn.
        hook(
            "SessionStart",
            start("s2", "clear"),
            AgentState::Ready,
            &mut d,
        );
        hook(
            "SessionEnd",
            serde_json::json!({"session_id": "s2"}),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(d.detail.session_id.as_deref(), Some("s2"));
        assert_eq!(d.resumable_session.as_deref(), Some("s1"));
        hook(
            "Stop",
            serde_json::json!({"session_id": "s2", "last_assistant_message": "done"}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(d.resumable_session.as_deref(), Some("s2"));

        // A resumed session has a conversation.
        hook(
            "SessionStart",
            start("s0", "resume"),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(d.resumable_session.as_deref(), Some("s0"));
    }

    #[test]
    fn session_capabilities() {
        let claude = ClaudeProvider::new(None);
        assert!(claude.can_resume() && claude.reports_sessions());
        let generic = GenericProvider::new("sh");
        assert!(!generic.can_resume() && !generic.reports_sessions());
        assert!(generic.session_exists(Path::new("/tmp"), "anything"));
    }

    #[test]
    fn claude_injects_inbox_hooks() {
        let p = ClaudeProvider::new(Some("'/bin/tam' hook-notify".into()))
            .with_inbox(Some("'/bin/tam' inbox-wait".into()));
        assert!(p.inbox_hook());
        // A turn that fails ends without `Stop`.
        assert!(CLAUDE_INBOX_HOOKS.contains(&"StopFailure"));
        let cmd = p.build_command(&PathBuf::from("/tmp"), &[], None, None);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let settings: Value = serde_json::from_str(&args[1]).unwrap();
        let hooks = settings["hooks"].as_object().unwrap();
        for event in CLAUDE_INBOX_HOOKS {
            // After the event's hook-notify entry.
            assert_eq!(
                hooks[*event][0]["hooks"][0]["command"],
                "'/bin/tam' hook-notify"
            );
            let inbox = &hooks[*event][1]["hooks"][0];
            assert_eq!(inbox["command"], "'/bin/tam' inbox-wait", "{event}");
            assert_eq!(inbox["asyncRewake"], true);
            assert_eq!(inbox["timeout"], CLAUDE_INBOX_TIMEOUT);
            assert_eq!(inbox["rewakeSummary"], "tam message");
        }
        assert_eq!(hooks["UserPromptSubmit"].as_array().unwrap().len(), 1);
        // JavaScript timers overflow past 2^31 ms.
        assert!(CLAUDE_INBOX_TIMEOUT * 1000 < i32::MAX as u64);
    }

    #[test]
    fn inbox_hook_needs_both_commands() {
        assert!(!ClaudeProvider::new(None).inbox_hook());
        assert!(!ClaudeProvider::new(None)
            .with_inbox(Some("x".into()))
            .inbox_hook());
        assert!(!ClaudeProvider::new(Some("x".into())).inbox_hook());
        let p = ClaudeProvider::with_current_exe();
        assert!(p.inbox_hook());
        assert!(p.inbox_command.unwrap().ends_with("' inbox-wait"));
        assert!(!GenericProvider::new("x").inbox_hook());
    }

    #[test]
    fn claude_response_is_kept_in_full_until_the_next_prompt() {
        let mut d = HookData::default();
        let long = "x".repeat(MAX_MESSAGE_LEN * 3);
        hook(
            "Stop",
            serde_json::json!({"last_assistant_message": long}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(d.response.as_ref().unwrap().text, long);
        assert!(d.response.as_ref().unwrap().at > 0);
        // The excerpt every client gets stays short.
        assert!(d.detail.last_message.as_ref().unwrap().chars().count() <= MAX_MESSAGE_LEN + 1);

        // Hooks that are not about the turn keep it.
        hook(
            "SessionStart",
            serde_json::json!({"session_id": "s1", "source": "resume"}),
            AgentState::Ready,
            &mut d,
        );
        assert!(d.response.is_some());
        hook(
            "UserPromptSubmit",
            serde_json::json!({"prompt": "more"}),
            AgentState::Ready,
            &mut d,
        );
        assert!(d.response.is_none());
        // A failed turn has none.
        hook(
            "StopFailure",
            serde_json::json!({"error": "rate_limit", "last_assistant_message": "API Error"}),
            AgentState::Working,
            &mut d,
        );
        assert!(d.response.is_none());
    }

    #[test]
    fn claude_reaches_its_task_directory_and_reads_its_peers() {
        let access = TaskAccess {
            dirs: vec![PathBuf::from("/data/tasks/feat")],
            read_only: vec![PathBuf::from("/w/web--feat")],
            ..TaskAccess::default()
        };
        let p = ClaudeProvider {
            access: Some(access.clone()),
            ..ClaudeProvider::new(Some("'/bin/tam' hook-notify".into()))
        };
        // The prompt stays last: --add-dir would take it as a directory.
        let cmd = p.build_command(&PathBuf::from("/tmp"), &[], None, Some("go"));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.len(), 3, "{args:?}");
        assert_eq!((args[0].as_str(), args[2].as_str()), ("--settings", "go"));
        let settings: Value = serde_json::from_str(&args[1]).unwrap();
        assert!(settings["hooks"]["SessionStart"].is_array(), "{settings}");
        assert_eq!(
            settings["permissions"],
            serde_json::json!({
                "additionalDirectories": ["/data/tasks/feat", "/w/web--feat"],
                "deny": ["Edit(//w/web--feat/**)"],
            })
        );

        // Without hooks, the access alone; with nothing to reach, nothing.
        let alone = claude_access_settings(None, Some(&access)).unwrap();
        let alone: Value = serde_json::from_str(&alone).unwrap();
        assert!(alone.get("hooks").is_none());
        assert_eq!(
            alone["permissions"]["additionalDirectories"],
            serde_json::json!(["/data/tasks/feat", "/w/web--feat"])
        );
        let project = PathBuf::from("/data/projects/p-1");
        let supervisor = TaskAccess {
            dirs: vec![project.clone()],
            writable: vec![project],
            read_only: vec![PathBuf::from("/w/web--feat")],
            rules: vec!["Bash(gh pr merge *)".into()],
        };
        let settings = claude_access_settings(None, Some(&supervisor)).unwrap();
        let settings: Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(
            settings["permissions"],
            serde_json::json!({
                "additionalDirectories": ["/data/projects/p-1", "/w/web--feat"],
                "allow": ["Edit(//data/projects/p-1/**)", "Bash(gh pr merge *)"],
                "deny": ["Edit(//w/web--feat/**)"],
            })
        );
        assert_eq!(claude_access_settings(None, None), None);
        let none = TaskAccess::default();
        assert_eq!(
            claude_access_settings(Some("{}".into()), Some(&none)).as_deref(),
            Some("{}")
        );
        assert!(grants_access("claude"));
        assert!(!grants_access("sh"));
    }

    fn pi_hook(
        event: &str,
        payload: Value,
        current: AgentState,
        data: &mut HookData,
    ) -> HookResult {
        pi_provider()
            .0
            .handle_hook(event, Some(&payload), current, data)
    }

    #[test]
    fn pi_is_at_its_prompt_when_its_session_starts_idle() {
        let mut d = HookData::default();
        let start = serde_json::json!({"session_id": "s1", "source": "startup", "idle": true});
        assert_eq!(
            pi_hook("SessionStart", start.clone(), AgentState::Working, &mut d),
            handled(AgentState::Ready)
        );
        assert_eq!(d.detail.session_id.as_deref(), Some("s1"));
        assert_eq!(d.resumable_session, None);

        // Started with a prompt: pi takes it right after, still working.
        let mut d = HookData {
            prompt_pending: true,
            ..HookData::default()
        };
        assert_eq!(
            pi_hook("SessionStart", start.clone(), AgentState::Working, &mut d),
            NO_CHANGE
        );
        let prompt = serde_json::json!({"session_id": "s1", "prompt": "go"});
        pi_hook("UserPromptSubmit", prompt, AgentState::Working, &mut d);
        assert!(!d.prompt_pending);

        // A compaction while a run goes says nothing of the prompt.
        let compact = serde_json::json!({"session_id": "s1", "source": "compact"});
        assert_eq!(
            pi_hook("SessionStart", compact, AgentState::Working, &mut d),
            NO_CHANGE
        );
    }

    #[test]
    fn pi_dialog_during_a_tool_call_blocks_on_its_title() {
        let mut d = HookData::default();
        let gate = serde_json::json!({
            "session_id": "s1",
            "kind": "select",
            "title": "⚠️ Dangerous command:\n\n  rm -rf build\n\nAllow?",
            "tool_name": "bash",
            "tool_input": {"command": "rm -rf build"},
        });
        assert_eq!(
            pi_hook("PiDialogStart", gate, AgentState::Working, &mut d),
            handled(AgentState::Blocked)
        );
        assert_eq!(
            d.detail.pending,
            Some(Pending {
                tool: Some("bash".into()),
                summary: "⚠️ Dangerous command: rm -rf build Allow?".into(),
            })
        );
        // Not a turn: a session nobody typed in is no resumable one.
        assert_eq!(d.detail.session_id.as_deref(), Some("s1"));
        assert_eq!(d.resumable_session, None);

        let end = serde_json::json!({"session_id": "s1", "idle": false});
        assert_eq!(
            pi_hook("PiDialogEnd", end.clone(), AgentState::Blocked, &mut d),
            handled(AgentState::Working)
        );
        assert_eq!(d.detail.pending, None);
        // Over already (a tool call's end came first): nothing changes.
        assert_eq!(
            pi_hook("PiDialogEnd", end, AgentState::Working, &mut d),
            NO_CHANGE
        );

        // Without a title, the tool call it holds.
        let untitled = serde_json::json!({
            "kind": "confirm",
            "tool_name": "write",
            "tool_input": {"path": "src/main.rs", "content": "x"},
        });
        pi_hook("PiDialogStart", untitled, AgentState::Working, &mut d);
        assert_eq!(d.detail.pending.unwrap().summary, "src/main.rs");
    }

    #[test]
    fn pi_dialog_outside_a_tool_call_is_a_question() {
        let mut d = HookData::default();
        let ask = serde_json::json!({"kind": "input", "title": "Name of the release?"});
        assert_eq!(
            pi_hook("PiDialogStart", ask, AgentState::Ready, &mut d),
            handled(AgentState::Question)
        );
        assert_eq!(
            d.detail.pending,
            Some(Pending {
                tool: None,
                summary: "Name of the release?".into(),
            })
        );
        // Answered while idle: back at the prompt.
        let end = serde_json::json!({"idle": true});
        assert_eq!(
            pi_hook("PiDialogEnd", end, AgentState::Question, &mut d),
            handled(AgentState::Ready)
        );
        assert_eq!(d.detail.pending, None);
    }

    #[test]
    fn pi_trust_question_waits_until_its_session_starts() {
        let mut d = HookData {
            prompt_pending: true,
            ..HookData::default()
        };
        // Before the session: no session id.
        let trust = serde_json::json!({"cwd": "/w/app--feat"});
        assert_eq!(
            pi_hook("PiTrust", trust, AgentState::Working, &mut d),
            handled(AgentState::Question)
        );
        assert_eq!(
            d.detail.pending.as_ref().map(|p| p.summary.as_str()),
            Some(PI_TRUST_QUESTION)
        );
        assert_eq!(d.detail.session_id, None);

        // Trusted (or not): the prompt it was started with runs.
        let start = serde_json::json!({"session_id": "s1", "source": "startup", "idle": true});
        assert_eq!(
            pi_hook("SessionStart", start.clone(), AgentState::Question, &mut d),
            handled(AgentState::Working)
        );
        assert_eq!(d.detail.pending, None);

        // Without a prompt: at its prompt.
        let mut d = HookData::default();
        pi_hook(
            "PiTrust",
            serde_json::json!({}),
            AgentState::Working,
            &mut d,
        );
        assert_eq!(
            pi_hook("SessionStart", start, AgentState::Question, &mut d),
            handled(AgentState::Ready)
        );
        assert_eq!(d.detail.pending, None);
    }

    #[test]
    fn pi_interrupted_run_has_no_response() {
        let mut d = HookData::default();
        let s = |extra: Value| {
            let mut p = serde_json::json!({"session_id": "s1"});
            p.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            p
        };
        pi_hook(
            "Stop",
            s(serde_json::json!({"last_assistant_message": "Done."})),
            AgentState::Working,
            &mut d,
        );
        assert!(d.response.is_some());
        pi_hook(
            "UserPromptSubmit",
            s(serde_json::json!({"prompt": "again"})),
            AgentState::Ready,
            &mut d,
        );
        assert_eq!(
            pi_hook(
                "PiAborted",
                s(serde_json::json!({})),
                AgentState::Working,
                &mut d
            ),
            handled(AgentState::Ready)
        );
        assert_eq!(d.response, None);
        assert_eq!(d.detail.last_message, None);
    }

    #[test]
    fn pi_run_another_extension_started_is_working() {
        let mut d = HookData {
            prompt_pending: true,
            ..HookData::default()
        };
        d.detail.error = Some(AgentError {
            kind: "error".into(),
            message: None,
        });
        assert_eq!(
            pi_hook(
                "PiRunStart",
                serde_json::json!({"session_id": "s1"}),
                AgentState::Error,
                &mut d
            ),
            handled(AgentState::Working)
        );
        assert_eq!(d.detail.error, None);
        assert!(!d.prompt_pending);
        // Its run reports the turn when it ends.
        assert_eq!(d.resumable_session, None);
    }

    #[test]
    fn pi_reports_its_context_use() {
        let mut d = HookData::default();
        let stop = serde_json::json!({
            "session_id": "s1",
            "last_assistant_message": "Done.",
            "context_tokens": 25_000.5,
            "context_window": 100_000,
        });
        pi_hook("Stop", stop, AgentState::Working, &mut d);
        assert_eq!(d.context_percent, Some(25));

        // Unknown right after a compaction: none sent, nothing changes.
        let mut d = HookData::default();
        let compact = serde_json::json!({"session_id": "s1", "source": "compact"});
        pi_hook("SessionStart", compact, AgentState::Working, &mut d);
        assert_eq!(d.context_percent, None);
        let no_window = serde_json::json!({"context_tokens": 10, "context_window": 0});
        pi_hook("PostToolUse", no_window, AgentState::Working, &mut d);
        assert_eq!(d.context_percent, None);
    }

    #[test]
    fn summaries_name_pi_tools_paths_after_patterns() {
        assert_eq!(
            tool_summary(Some("read"), &serde_json::json!({"path": "src/lib.rs"})),
            "src/lib.rs"
        );
        assert_eq!(
            tool_summary(
                Some("Grep"),
                &serde_json::json!({"pattern": "fn main", "path": "src"})
            ),
            "fn main"
        );
    }

    #[test]
    fn unknown_events_leave_the_session_alone() {
        let mut d = HookData::default();
        let p = serde_json::json!({"session_id": "s1", "transcript_path": "/t.jsonl"});
        assert_eq!(
            hook("Bogus", p.clone(), AgentState::Working, &mut d),
            HookResult::Unknown
        );
        assert_eq!(
            pi_hook("PiBogus", p, AgentState::Working, &mut d),
            HookResult::Unknown
        );
        assert_eq!(d, HookData::default());
    }
}
