//! Claude's session files, read for chats: a session's title and last
//! prompt, and the sessions of a repository's main checkout (its history,
//! what a chat can be made from).
//!
//! Claude writes a session to `<claude dir>/projects/<project>/<id>.jsonl`,
//! `<project>` being the directory it runs in, every character but ASCII
//! letters and digits made a `-` (cut at 200, plus a hash, when longer:
//! [`project_name`]). The format is Claude's own and undocumented; this
//! module is the only one that reads it, and a file it cannot read gives
//! nothing, never an error. A file is one JSON object per line; the lines
//! read here (as Claude 2.1 writes them):
//!
//! - `{"type":"ai-title","aiTitle":…,"sessionId":…}`: the title Claude
//!   generates, written again as the conversation moves;
//! - `{"type":"custom-title","customTitle":…,"sessionId":…}`: the name the
//!   user gave the session in Claude (`/rename`, or the desktop app's
//!   rename); an empty one takes it back;
//! - `{"type":"last-prompt","lastPrompt":…,"leafUuid":…,"sessionId":…}`:
//!   the latest prompt typed, on one line, cut at 200 characters.
//!
//! The latest line of each kind wins, and Claude shows the user's name
//! before its own title. A file can be tens of megabytes: Claude writes
//! these lines again at its end every 32 KiB it appends, and reads them
//! from the last 64 KiB, then the first 64 KiB. So does this module
//! ([`WINDOW`]).
//!
//! pi's are read too, for its agents and chats: `<timestamp>_<id>.jsonl` in
//! the directory pi decides on at its start for the directory it runs in
//! ([`PiEnv::sessions`]): by default `<pi dir>/sessions/<project>`,
//! `<project>` the directory with `/`, `\` and `:` made `-` between `--`
//! ([`pi_project_name`]), or one directory for every project that an
//! environment variable or a setting names. A file's first line is the
//! header (`id`, `cwd`: where it ran, which says whose it is); the lines
//! read here are `{"type":"session_info","name":…}` (the name the user gave
//! the session) and its `{"type":"message","message":{"role":"user",…}}`,
//! the prompts, but those that are tam's deliveries
//! ([`crate::inbox::is_delivery`]). pi generates no title: its own list
//! shows the name, else the first prompt, and so does this module. pi
//! appends like Claude, so the same window is read; the first prompt is
//! looked for further from the start (`FIRST_PROMPT_SCAN`).
//!
//! Known limit, as for transcripts elsewhere in the daemon: the files are
//! looked for under the daemon's own `HOME`/`CLAUDE_CONFIG_DIR`/
//! `PI_CODING_AGENT_DIR`/`PI_CODING_AGENT_SESSION_DIR`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tam_proto::SessionInfo;

/// How much of a file's end (and, for what is not there, of its start) is
/// read: what Claude reads for its own session list.
pub const WINDOW: u64 = 64 * 1024;

/// Longest title or prompt kept, in characters (Claude's own cut for a
/// prompt).
const MAX_TEXT: usize = 200;

/// Longest project name before Claude cuts it and adds a hash.
const MAX_PROJECT_NAME: usize = 200;

/// Claude's data directory: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude")),
    }
}

/// The directory of Claude's sessions run in `dir`.
pub fn project_dir(claude_dir: &Path, dir: &Path) -> PathBuf {
    claude_dir.join("projects").join(project_name(dir))
}

/// How Claude names the project of `dir`: every UTF-16 unit but ASCII
/// letters and digits made a `-`; past 200, cut there and followed by `-`
/// and a hash of the path (base 36).
pub fn project_name(dir: &Path) -> String {
    let path = dir.to_string_lossy();
    let mut name = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else {
            name.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    if name.len() <= MAX_PROJECT_NAME {
        return name;
    }
    // ASCII only by now: bytes are characters.
    name.truncate(MAX_PROJECT_NAME);
    format!("{name}-{}", base36(path_hash(&path).unsigned_abs().into()))
}

/// The 32-bit string hash Claude takes of a long project path
/// (`h = h * 31 + unit`, over UTF-16 units).
fn path_hash(path: &str) -> i32 {
    path.encode_utf16()
        .fold(0i32, |h, unit| h.wrapping_mul(31).wrapping_add(unit.into()))
}

fn base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII digits")
}

/// The file of session `session` run in `dir`, whether it exists or not.
/// `None` for what cannot be a session id (empty, a path).
pub fn claude_session_file(claude_dir: &Path, dir: &Path, session: &str) -> Option<PathBuf> {
    if !valid_session(session) {
        return None;
    }
    Some(project_dir(claude_dir, dir).join(format!("{session}.jsonl")))
}

/// What Claude's file of a session says of it: its title (the user's name
/// for it, else Claude's), its latest prompt, and when it was last written.
/// `None` when it cannot be read.
pub fn claude_session(file: &Path) -> Option<SessionInfo> {
    let id = file
        .file_name()?
        .to_str()?
        .strip_suffix(".jsonl")
        .filter(|id| !id.is_empty() && !id.starts_with('.'))?;
    let (mut f, len, modified_at) = open_session(file)?;
    let start = len.saturating_sub(WINDOW);
    let mut found = Found::default();
    found.scan(&read_at(&mut f, start, len - start)?, start > 0, id);
    // A file the end did not hold all of: what is missing may be at its
    // start, as Claude looks for it.
    if start > 0 && !found.complete() {
        let mut head = Found::default();
        head.scan(&read_at(&mut f, 0, WINDOW.min(start))?, false, id);
        found.fill_from(head);
    }
    Some(SessionInfo {
        id: id.to_string(),
        title: found.title(),
        last_prompt: found.last_prompt.as_deref().and_then(clean),
        modified_at,
    })
}

/// Claude's sessions of `dir` (a repository's main checkout), newest first.
pub fn claude_history(claude_dir: &Path, dir: &Path) -> Vec<SessionInfo> {
    newest_first(
        jsonl_files(&project_dir(claude_dir, dir))
            .iter()
            .filter_map(|file| claude_session(file))
            .collect(),
    )
}

/// The session files under `dir`, in no order.
fn jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
        .collect()
}

/// The sessions to list, newest first. A session nobody typed in says
/// nothing worth listing (a new chat's, before its first turn).
fn newest_first(mut sessions: Vec<SessionInfo>) -> Vec<SessionInfo> {
    sessions.retain(|session| session.title.is_some() || session.last_prompt.is_some());
    sessions.sort_by(|a, b| {
        b.modified_at
            .cmp(&a.modified_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    sessions
}

/// A session's file, open, with its length and when it was last written
/// (Unix seconds). `None` when it cannot be read.
fn open_session(file: &Path) -> Option<(File, u64, u64)> {
    let f = File::open(file).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Some((f, meta.len(), modified_at))
}

// --- pi ---

/// What pi reads from its environment to find its files: the daemon's own
/// (see the known limit above), or a test's.
#[derive(Debug, Clone, Default)]
pub struct PiEnv {
    /// `$HOME`, for `~`.
    home: Option<PathBuf>,
    /// `$PI_CODING_AGENT_DIR`: pi's agent directory (settings, sessions).
    agent_dir: Option<PathBuf>,
    /// `$PI_CODING_AGENT_SESSION_DIR`: one directory for every project's
    /// sessions.
    session_dir: Option<PathBuf>,
}

impl PiEnv {
    /// The daemon's (an empty variable is unset, as pi takes it).
    pub fn from_process() -> Self {
        let var = |name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            home: var("HOME"),
            agent_dir: var("PI_CODING_AGENT_DIR"),
            session_dir: var("PI_CODING_AGENT_SESSION_DIR"),
        }
    }

    /// Where pi keeps the sessions it runs in `cwd`, as pi decides at its
    /// start: `$PI_CODING_AGENT_SESSION_DIR`, else the `sessionDir` of the
    /// project's settings (`<cwd>/.pi/settings.json`), else of pi's own
    /// (`<agent dir>/settings.json`), else `<agent dir>/sessions/<project>`
    /// ([`pi_project_name`]). `None` when that needs a home directory there
    /// is none of. pi's `--session-dir` (in an agent's arguments) is not
    /// looked at.
    pub fn sessions(&self, cwd: &Path) -> Option<PiSessions> {
        // pi works in `process.cwd()`: the directory, resolved.
        let cwd = tam_worktree::worktree::resolve_path(cwd);
        let agent_dir = match &self.agent_dir {
            Some(dir) => self.path(dir, &cwd),
            None => self
                .home
                .as_ref()
                .map(|home| home.join(".pi").join("agent")),
        };
        let custom = match &self.session_dir {
            Some(dir) => Some(dir.clone()),
            // The project's setting wins, even an empty one (none, then),
            // trusted or not: pi reads it for the sessions' directory
            // before it asks about trust (`main.js`, 1.9.1).
            None => pi_session_dir_setting(&cwd.join(".pi").join("settings.json"))
                .or_else(|| pi_session_dir_setting(&agent_dir.as_ref()?.join("settings.json")))
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        };
        let dir = match custom {
            Some(dir) => self.path(&dir, &cwd)?,
            None => agent_dir?.join("sessions").join(pi_project_name(&cwd)),
        };
        Some(PiSessions { dir, cwd })
    }

    /// `path` as pi takes it: a leading `~` is the home directory, and a
    /// relative path is relative to where pi runs (`cwd`), `..` taken as
    /// written (Node's `path.resolve`). `None` for `~` without a home
    /// directory.
    fn path(&self, path: &Path, cwd: &Path) -> Option<PathBuf> {
        let path = match path.strip_prefix("~") {
            Ok(rest) => self.home.as_ref()?.join(rest),
            Err(_) => path.to_path_buf(),
        };
        let mut resolved = PathBuf::new();
        for part in cwd.join(path).components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                part => resolved.push(part),
            }
        }
        Some(resolved)
    }
}

/// The `sessionDir` of pi's settings file `file`, as written (`~` and a
/// relative path are the caller's), when it has one.
fn pi_session_dir_setting(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let settings: serde_json::Value =
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()?;
    settings.get("sessionDir")?.as_str().map(str::to_string)
}

/// Where pi keeps the sessions it runs in `cwd`, under the daemon's
/// environment (see [`PiEnv::sessions`]).
pub fn pi_sessions(cwd: &Path) -> Option<PiSessions> {
    PiEnv::from_process().sessions(cwd)
}

/// Where pi keeps the sessions it runs in a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessions {
    /// The directory of their files: the project's own under pi's agent
    /// directory, or one a setting or `$PI_CODING_AGENT_SESSION_DIR` names,
    /// which every project shares.
    pub dir: PathBuf,
    /// Where they ran, resolved.
    cwd: PathBuf,
}

impl PiSessions {
    /// The sessions run there that have a title or a prompt, newest first:
    /// what a chat can be made from.
    pub fn history(&self) -> Vec<SessionInfo> {
        newest_first(
            jsonl_files(&self.dir)
                .iter()
                // The header first: a directory of every project's sessions
                // holds many run elsewhere, not read further.
                .filter(|file| {
                    pi_header_of(file).is_some_and(|(_, cwd)| self.ran_here(cwd.as_deref()))
                })
                .filter_map(|file| pi_session(file))
                .collect(),
        )
    }

    /// The file of session `session` run there, when it is there: pi names
    /// its files `<timestamp>_<session id>.jsonl`, and their header says
    /// which session they hold and where it ran (given a file, pi works
    /// there).
    pub fn file(&self, session: &str) -> Option<PathBuf> {
        if !valid_session(session) {
            return None;
        }
        let suffix = format!("_{session}.jsonl");
        jsonl_files(&self.dir).into_iter().find(|file| {
            names_session(file, &suffix)
                && pi_header_of(file)
                    .is_some_and(|(id, cwd)| id == session && self.ran_here(cwd.as_deref()))
        })
    }

    /// Whether a session whose header says `cwd` ran there.
    fn ran_here(&self, cwd: Option<&Path>) -> bool {
        cwd.is_some_and(|cwd| tam_worktree::worktree::same_path(cwd, &self.cwd))
    }
}

/// How pi names the directory of the sessions run in `dir`: one leading
/// separator dropped, `/`, `\` and `:` made `-`, between `--`
/// (`--Users-me-app--`).
pub fn pi_project_name(dir: &Path) -> String {
    let path = dir.to_string_lossy();
    let stripped = path.strip_prefix(['/', '\\']).unwrap_or(path.as_ref());
    let name: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            c => c,
        })
        .collect();
    format!("--{name}--")
}

/// The header of pi's session file (its first line): the session's id and
/// the directory it runs in.
fn pi_header(bytes: &[u8]) -> Option<(String, Option<PathBuf>)> {
    #[derive(Deserialize)]
    struct Header {
        #[serde(rename = "type")]
        kind: String,
        id: Option<String>,
        cwd: Option<String>,
    }
    let line = lines(bytes).next()?;
    let header: Header = serde_json::from_slice(line).ok()?;
    if header.kind != "session" {
        return None;
    }
    Some((header.id?, header.cwd.map(PathBuf::from)))
}

/// How much of pi's file its header (one line) is read from.
const HEAD: u64 = 4 * 1024;

/// The header of the session in `file`.
fn pi_header_of(file: &Path) -> Option<(String, Option<PathBuf>)> {
    let mut f = File::open(file).ok()?;
    pi_header(&read_at(&mut f, 0, HEAD)?)
}

/// What pi's file of a session says of it: its title, as pi's own session
/// list shows it (the name the user gave it, `/name`, else its first
/// prompt: pi generates no title), the latest prompt typed, and when it was
/// last written. `None` when it cannot be read.
pub fn pi_session(file: &Path) -> Option<SessionInfo> {
    let (mut f, len, modified_at) = open_session(file)?;
    let (id, _) = pi_header(&read_at(&mut f, 0, HEAD.min(len))?)?;
    // pi appends, so the end holds the latest name and prompt; a name set
    // long ago (or a turn that wrote more than a window) may be only at the
    // start.
    let start = len.saturating_sub(WINDOW);
    let mut found = PiFound::default();
    found.scan(&read_at(&mut f, start, len - start)?, start > 0);
    if start > 0 {
        // The end's first prompt is not the session's.
        found.first = None;
        if !found.complete() {
            let mut earlier = PiFound::default();
            earlier.scan(&read_at(&mut f, 0, WINDOW)?, false);
            found.fill_from(earlier);
        }
        // Past the start's window (a long line before it).
        if found.title().is_none() && found.first.is_none() {
            found.first = pi_first_prompt(&mut f);
        }
    }
    Some(SessionInfo {
        id,
        title: found.title(),
        last_prompt: found.prompt.as_deref().and_then(clean),
        modified_at,
    })
}

/// How far into pi's file its first prompt is looked for: a line before it
/// (a long system prompt, files attached to it) can be longer than a
/// window.
const FIRST_PROMPT_SCAN: u64 = 4 * 1024 * 1024;

/// The first prompt typed in pi's file, line by line from its start, in its
/// first [`FIRST_PROMPT_SCAN`] bytes.
fn pi_first_prompt(f: &mut File) -> Option<String> {
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut lines = BufReader::new(f.take(FIRST_PROMPT_SCAN));
    let mut line = Vec::new();
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        let mut found = PiFound::default();
        found.scan(&line, false);
        if found.first.is_some() {
            return found.first;
        }
    }
}

/// Whether `file` is the file of the session whose file name ends `suffix`
/// (`_<id>.jsonl`).
fn names_session(file: &Path, suffix: &str) -> bool {
    file.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(suffix))
}

/// Whether `claude` holds a transcript of session `session`, in any of its
/// project directories (the encoding of a directory is Claude's).
fn claude_has_session(claude: &Path, session: &str) -> bool {
    if !valid_session(session) {
        return false;
    }
    let file = format!("{session}.jsonl");
    let Ok(projects) = std::fs::read_dir(claude.join("projects")) else {
        return false;
    };
    projects
        .filter_map(|e| e.ok())
        .any(|project| project.path().join(&file).is_file())
}

/// Whether Claude has a transcript of session `session` anywhere it keeps
/// them. `true` when Claude's directory is unknown (nothing to look in).
pub fn claude_session_anywhere(session: &str) -> bool {
    match claude_dir() {
        Some(claude) => claude_has_session(&claude, session),
        None => true,
    }
}

/// What pi's lines say of a session (see [`pi_session`]): the latest
/// `session_info`, and the first and the last prompts typed (user messages
/// but tam's deliveries: [`crate::inbox::is_delivery`]).
#[derive(Default)]
struct PiFound {
    name: Option<String>,
    /// Whether a `session_info` was seen: a name taken back is not one an
    /// earlier line gives again.
    named: bool,
    /// The first prompt in what was read: the session's first only when
    /// that started at the file's start.
    first: Option<String>,
    prompt: Option<String>,
}

impl PiFound {
    /// Read `bytes`, a part of the file. `mid_line`: it starts inside a
    /// line, which is skipped. A line cut at the end does not parse, and is
    /// skipped too.
    fn scan(&mut self, bytes: &[u8], mid_line: bool) {
        #[derive(Deserialize)]
        struct Line {
            #[serde(rename = "type")]
            kind: String,
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            message: Option<Message>,
        }
        #[derive(Deserialize)]
        struct Message {
            #[serde(default)]
            role: Option<String>,
            #[serde(default)]
            content: Option<serde_json::Value>,
        }

        let mut lines = lines(bytes);
        if mid_line {
            lines.next();
        }
        for line in lines {
            // Most lines are neither: no JSON parsed for them.
            if !contains(line, b"session_info") && !contains(line, b"\"user\"") {
                continue;
            }
            let Ok(line) = serde_json::from_slice::<Line>(line) else {
                continue;
            };
            match line.kind.as_str() {
                "session_info" => {
                    self.named = true;
                    self.name = line.name;
                }
                "message" => {
                    let Some(message) = line.message else {
                        continue;
                    };
                    if message.role.as_deref() != Some("user") {
                        continue;
                    }
                    let Some(text) = message.content.as_ref().and_then(text_of) else {
                        continue;
                    };
                    if text.trim().is_empty() || crate::inbox::is_delivery(&text) {
                        continue;
                    }
                    if self.first.is_none() {
                        self.first = Some(text.clone());
                    }
                    self.prompt = Some(text);
                }
                _ => {}
            }
        }
    }

    fn complete(&self) -> bool {
        self.named && self.prompt.is_some()
    }

    /// Take from `earlier` (the start of the file) what this has not.
    fn fill_from(&mut self, earlier: PiFound) {
        if !self.named {
            self.name = earlier.name;
            self.named = earlier.named;
        }
        self.first = earlier.first;
        self.prompt = self.prompt.take().or(earlier.prompt);
    }

    /// pi's own label for the session: its name, else its first prompt.
    fn title(&self) -> Option<String> {
        self.name
            .as_deref()
            .and_then(clean)
            .or_else(|| self.first.as_deref().and_then(clean))
    }
}

/// The text of a pi message's content: a string, or its text blocks.
fn text_of(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

// --- the agents' files, as chats read them ---

/// Whether tam reads the session files of `agent` (`claude`, `pi`).
pub fn reads(agent: &str) -> bool {
    matches!(agent, "claude" | "pi")
}

/// What a session's file says of it, in the files of `agent` (`claude` or
/// `pi`): its title, its latest prompt, and when it was last written.
/// `None` for an agent whose files tam does not read.
pub fn read(agent: &str, file: &Path) -> Option<SessionInfo> {
    match agent {
        "claude" => claude_session(file),
        "pi" => pi_session(file),
        _ => None,
    }
}

/// What [`read`] gave for files read in passes (the chats' sessions, every
/// 10s), each read again only once its modification time or size changed:
/// an unnamed pi session with no prompt near its start is read up to
/// `FIRST_PROMPT_SCAN` in. A pass keeps only the files it read.
#[derive(Default)]
pub struct Reads {
    /// The files of this pass, then of the one before.
    now: HashMap<PathBuf, (FileStamp, Option<SessionInfo>)>,
    before: HashMap<PathBuf, (FileStamp, Option<SessionInfo>)>,
}

/// A file's modification time and size.
type FileStamp = (SystemTime, u64);

impl Reads {
    /// [`read`], unless the file was read unchanged in this pass or the one
    /// before.
    pub fn read(&mut self, agent: &str, file: &Path) -> Option<SessionInfo> {
        // Taken before the read: what is appended meanwhile is read next
        // time.
        let stamp = std::fs::metadata(file)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())))?;
        let kept = self
            .now
            .get(file)
            .cloned()
            .or_else(|| self.before.remove(file));
        let session = match kept {
            Some((seen, session)) if seen == stamp => session,
            _ => read(agent, file),
        };
        self.now
            .insert(file.to_path_buf(), (stamp, session.clone()));
        session
    }

    /// End a pass: the files it did not read are forgotten.
    pub fn pass_done(&mut self) {
        self.before = std::mem::take(&mut self.now);
    }
}

/// The sessions of `agent` run in `dir` (a repository's main checkout) that
/// have a title or a prompt, newest first: what a chat can be made from.
/// None for an agent whose files tam does not read.
pub fn history(agent: &str, dir: &Path) -> Vec<SessionInfo> {
    match agent {
        "claude" => claude_dir()
            .map(|claude| claude_history(&claude, dir))
            .unwrap_or_default(),
        "pi" => pi_sessions(dir)
            .map(|sessions| sessions.history())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The file of session `session` run in `dir` by `agent`, when it is there,
/// for an agent whose files tam reads.
pub fn session_file(agent: &str, dir: &Path, session: &str) -> Option<PathBuf> {
    match agent {
        "claude" => {
            let claude = claude_dir()?;
            claude_session_file(&claude, dir, session).filter(|file| file.is_file())
        }
        "pi" => pi_sessions(dir)?.file(session),
        _ => None,
    }
}

/// The directory where `agent` keeps the sessions run in `dir`, to say
/// where a session was looked for. `None` when it is unknown (no home
/// directory), or for an agent whose files tam does not read.
pub fn sessions_dir(agent: &str, dir: &Path) -> Option<PathBuf> {
    match agent {
        "claude" => Some(project_dir(&claude_dir()?, dir)),
        "pi" => Some(pi_sessions(dir)?.dir),
        _ => None,
    }
}

/// Whether `session` can name a session: not empty, not a path.
fn valid_session(session: &str) -> bool {
    !session.is_empty() && !session.contains(['/', '\\']) && !session.starts_with('.')
}

/// `len` bytes of `f` from `start` (fewer if it shrank meanwhile).
fn read_at(f: &mut File, start: u64, len: u64) -> Option<Vec<u8>> {
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity(len as usize);
    f.take(len).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// The lines this module reads; any other field is left alone.
#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "aiTitle")]
    ai_title: Option<String>,
    #[serde(rename = "customTitle")]
    custom_title: Option<String>,
    #[serde(rename = "lastPrompt")]
    last_prompt: Option<String>,
}

/// The latest of each kind of line in a part of a file, as written (an
/// empty custom title is found: it takes the name back).
#[derive(Default)]
struct Found {
    custom_title: Option<String>,
    ai_title: Option<String>,
    last_prompt: Option<String>,
}

impl Found {
    /// Read `bytes`, a part of the file of session `id`. `mid_line`: it
    /// starts inside a line, which is skipped. A line cut at the end does
    /// not parse, and is skipped too.
    fn scan(&mut self, bytes: &[u8], mid_line: bool, id: &str) {
        let mut lines = lines(bytes);
        if mid_line {
            lines.next();
        }
        for line in lines {
            // Most lines are not these: no JSON parsed for them.
            if !contains(line, b"-title") && !contains(line, b"last-prompt") {
                continue;
            }
            let Ok(line) = serde_json::from_slice::<Line>(line) else {
                continue;
            };
            if line.session_id.as_deref().is_some_and(|s| s != id) {
                continue;
            }
            match line.kind.as_str() {
                "custom-title" if line.custom_title.is_some() => {
                    self.custom_title = line.custom_title
                }
                "ai-title" if line.ai_title.is_some() => self.ai_title = line.ai_title,
                "last-prompt" if line.last_prompt.is_some() => self.last_prompt = line.last_prompt,
                _ => {}
            }
        }
    }

    fn complete(&self) -> bool {
        self.custom_title.is_some() && self.ai_title.is_some() && self.last_prompt.is_some()
    }

    /// Take from `earlier` (the start of the file) what this has not.
    fn fill_from(&mut self, earlier: Found) {
        self.custom_title = self.custom_title.take().or(earlier.custom_title);
        self.ai_title = self.ai_title.take().or(earlier.ai_title);
        self.last_prompt = self.last_prompt.take().or(earlier.last_prompt);
    }

    /// The user's name for the session, else Claude's title.
    fn title(&self) -> Option<String> {
        self.custom_title
            .as_deref()
            .and_then(clean)
            .or_else(|| self.ai_title.as_deref().and_then(clean))
    }
}

/// Whether `needle` is in `haystack` (SIMD, as [`lines`]).
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

/// The lines of `bytes`, as `split` on `\n` gives them, found with SIMD:
/// a repository's history reads two 64 KiB windows of every session.
fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = 0;
    memchr::memchr_iter(b'\n', bytes)
        .chain(std::iter::once(bytes.len()))
        .map(move |end| {
            let line = &bytes[start..end];
            start = end + 1;
            line
        })
}

/// `text` fit to show on one line: control characters made spaces, runs
/// of whitespace one space, trimmed, cut at [`MAX_TEXT`] characters (with
/// `…`). `None` when nothing is left.
fn clean(text: &str) -> Option<String> {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    let line = words.join(" ");
    if line.is_empty() {
        return None;
    }
    match line.char_indices().nth(MAX_TEXT) {
        Some((cut, _)) => Some(format!("{}…", line[..cut].trim_end())),
        None => Some(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    const S1: &str = "0b7a8f9e-0000-4000-8000-000000000001";

    #[test]
    fn lines_split_as_split_does() {
        for bytes in [&b""[..], b"\n", b"a", b"a\n", b"a\nb", b"\n\na\n\nbc\n"] {
            let split: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
            assert_eq!(lines(bytes).collect::<Vec<_>>(), split, "{bytes:?}");
        }
    }

    fn ai(session: &str, title: &str) -> String {
        serde_json::json!({"type": "ai-title", "aiTitle": title, "sessionId": session}).to_string()
    }

    fn custom(session: &str, title: &str) -> String {
        serde_json::json!({"type": "custom-title", "customTitle": title, "sessionId": session})
            .to_string()
    }

    fn prompt(session: &str, text: &str) -> String {
        serde_json::json!({
            "type": "last-prompt",
            "lastPrompt": text,
            "leafUuid": "00000000-0000-4000-8000-0000000000aa",
            "sessionId": session,
        })
        .to_string()
    }

    /// A conversation line, as large as wanted (a tool's output).
    fn filler(session: &str, bytes: usize) -> String {
        serde_json::json!({
            "type": "assistant",
            "sessionId": session,
            "message": {"role": "assistant", "content": "x".repeat(bytes)},
        })
        .to_string()
    }

    fn write(file: &Path, lines: &[String]) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut f = File::create(file).unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
    }

    fn set_mtime(file: &Path, secs: u64) {
        File::options()
            .append(true)
            .open(file)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    fn session(dir: &Path, id: &str, lines: &[String]) -> SessionInfo {
        let file = dir.join(format!("{id}.jsonl"));
        write(&file, lines);
        claude_session(&file).unwrap()
    }

    #[test]
    fn project_names_are_claudes() {
        assert_eq!(
            project_name(Path::new("/home/user/Workspace/tam")),
            "-home-user-Workspace-tam"
        );
        assert_eq!(project_name(Path::new("/")), "-");
        // Dots, underscores, spaces: all `-` (a hidden directory doubles it).
        assert_eq!(
            project_name(Path::new("/home/u/.local/a_b c/tam")),
            "-home-u--local-a-b-c-tam"
        );
        // One `-` per UTF-16 unit: two for a character outside the BMP.
        assert_eq!(project_name(Path::new("/w/é/🦀/x")), "-w------x");
        // Longer than 200: cut, then a hash of the path. The expected
        // values are computed as Claude's JavaScript computes them.
        let long = format!("/home/user/{}repo", "very-long-directory-name/".repeat(9));
        let name = project_name(Path::new(&long));
        assert_eq!(name.len(), 207);
        assert!(name.ends_with("-very-long-dire-lwzqcn"), "{name}");
        assert_eq!(path_hash(&long), -1325204519);
        let accented = format!("/srv/é/{}", "x".repeat(210));
        assert_eq!(path_hash(&accented), -1887427027);
        assert!(project_name(Path::new(&accented)).ends_with("xxxxx-v7q40j"));
        assert_eq!(base36(0), "0");
        assert_eq!(base36(i32::MIN.unsigned_abs().into()), "zik0zk");
    }

    #[test]
    fn session_files_are_in_the_project_of_their_directory() {
        let claude = Path::new("/c");
        assert_eq!(
            claude_session_file(claude, Path::new("/src/api"), S1),
            Some(PathBuf::from(format!("/c/projects/-src-api/{S1}.jsonl")))
        );
        for bad in ["", "../x", "a/b", ".hidden", "a\\b"] {
            assert_eq!(
                claude_session_file(claude, Path::new("/src/api"), bad),
                None
            );
        }
    }

    #[test]
    fn the_latest_title_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let s = session(
            tmp.path(),
            S1,
            &[
                prompt(S1, "find the leak"),
                ai(S1, "Investigate a leak"),
                filler(S1, 100),
                prompt(S1, "and fix it"),
                ai(S1, "Fix the connection pool leak"),
            ],
        );
        assert_eq!(s.id, S1);
        assert_eq!(s.title.as_deref(), Some("Fix the connection pool leak"));
        assert_eq!(s.last_prompt.as_deref(), Some("and fix it"));
    }

    #[test]
    fn a_file_without_a_title_has_its_prompt_only() {
        let tmp = tempfile::tempdir().unwrap();
        let s = session(tmp.path(), S1, &[prompt(S1, "hello"), filler(S1, 10)]);
        assert_eq!(s.title, None);
        assert_eq!(s.last_prompt.as_deref(), Some("hello"));
        // Nothing at all: nothing, not an error.
        let s = session(tmp.path(), "empty", &[filler("empty", 10)]);
        assert_eq!((s.title, s.last_prompt), (None, None));
        // A last-prompt line without its prompt (Claude writes some) keeps
        // the earlier one.
        let bare = serde_json::json!({"type": "last-prompt", "leafUuid": "x", "sessionId": S1});
        let s = session(tmp.path(), S1, &[prompt(S1, "first"), bare.to_string()]);
        assert_eq!(s.last_prompt.as_deref(), Some("first"));
    }

    #[test]
    fn the_users_name_wins_over_claudes_title_until_taken_back() {
        let tmp = tempfile::tempdir().unwrap();
        // Even an older name wins over a newer generated title.
        let named = [
            ai(S1, "Generated"),
            custom(S1, "deploy friday"),
            ai(S1, "Generated again"),
        ];
        let s = session(tmp.path(), S1, &named);
        assert_eq!(s.title.as_deref(), Some("deploy friday"));
        // An empty name takes it back: Claude's title shows again.
        let mut cleared = named.to_vec();
        cleared.push(custom(S1, ""));
        let s = session(tmp.path(), S1, &cleared);
        assert_eq!(s.title.as_deref(), Some("Generated again"));
    }

    #[test]
    fn a_large_file_is_read_from_its_end_then_its_start() {
        let tmp = tempfile::tempdir().unwrap();
        let big = (2 * WINDOW) as usize;
        // Claude wrote its lines again near the end: the end's win.
        let s = session(
            tmp.path(),
            S1,
            &[
                custom(S1, "old name"),
                ai(S1, "Old title"),
                prompt(S1, "old prompt"),
                filler(S1, big),
                filler(S1, big),
                custom(S1, "new name"),
                ai(S1, "New title"),
                prompt(S1, "new prompt"),
                filler(S1, 1000),
            ],
        );
        assert_eq!(s.title.as_deref(), Some("new name"));
        assert_eq!(s.last_prompt.as_deref(), Some("new prompt"));
        // Not at the end: found at the start, as Claude finds it. A name
        // at the start still wins over a title at the end.
        let s = session(
            tmp.path(),
            S1,
            &[
                custom(S1, "named early"),
                prompt(S1, "early prompt"),
                filler(S1, big),
                ai(S1, "Late title"),
            ],
        );
        assert_eq!(s.title.as_deref(), Some("named early"));
        assert_eq!(s.last_prompt.as_deref(), Some("early prompt"));
        // In the middle only: not read (Claude would not show it either).
        let s = session(
            tmp.path(),
            S1,
            &[
                filler(S1, big),
                ai(S1, "Lost in the middle"),
                filler(S1, big),
            ],
        );
        assert_eq!(s.title, None);
    }

    #[test]
    fn a_window_starting_inside_a_line_skips_it() {
        let tmp = tempfile::tempdir().unwrap();
        // A line ending in what reads as a title line, the window starting
        // right where it does: it is no line of its own.
        let inner = ai(S1, "Not a title");
        let junk = format!("{}{inner}", "y".repeat(100));
        // Lines after it fill the window up from there.
        let overhead = filler(S1, 0).len();
        let rest = filler(S1, WINDOW as usize - inner.len() - 2 - overhead);
        let lines = [ai(S1, "Real"), junk, rest];
        let file = tmp.path().join(format!("{S1}.jsonl"));
        write(&file, &lines);
        let len = std::fs::metadata(&file).unwrap().len();
        let start = (len - WINDOW) as usize;
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            bytes[start..].starts_with(inner.as_bytes()),
            "window misplaced"
        );
        assert_eq!(
            claude_session(&file).unwrap().title.as_deref(),
            Some("Real")
        );
    }

    #[test]
    fn lines_of_another_session_and_broken_lines_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let s = session(
            tmp.path(),
            S1,
            &[
                ai(S1, "Mine"),
                ai("other-session", "Not mine"),
                "{\"type\":\"ai-title\",\"aiTitle\":".into(),
                "{\"type\":\"ai-title\",\"aiTitle\":42}".into(),
                "not json -title".into(),
            ],
        );
        assert_eq!(s.title.as_deref(), Some("Mine"));
        assert_eq!(claude_session(&tmp.path().join("missing.jsonl")), None);
        std::fs::create_dir(tmp.path().join("dir.jsonl")).unwrap();
        assert_eq!(claude_session(&tmp.path().join("dir.jsonl")), None);
    }

    #[test]
    fn text_is_made_one_short_line() {
        assert_eq!(
            clean("  a\n\tb\u{1b}[31m  c\u{7} "),
            Some("a b [31m c".into())
        );
        assert_eq!(clean(" \n "), None);
        let long = "é".repeat(MAX_TEXT + 5);
        let cut = clean(&long).unwrap();
        assert_eq!(cut.chars().count(), MAX_TEXT + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(
            clean(&"é".repeat(MAX_TEXT)).unwrap().chars().count(),
            MAX_TEXT
        );
    }

    #[test]
    fn history_lists_a_directorys_sessions_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path();
        let repo = Path::new("/src/api");
        let project = project_dir(claude, repo);
        let file = |id: &str| project.join(format!("{id}.jsonl"));
        write(
            &file("old"),
            &[prompt("old", "first try"), ai("old", "Old")],
        );
        write(&file("new"), &[prompt("new", "second try")]);
        write(&file("named"), &[custom("named", "mine")]);
        // Nobody typed in it: not listed.
        write(&file("blank"), &[filler("blank", 10)]);
        // Not sessions.
        write(&project.join("notes.txt"), &[ai("notes", "x")]);
        std::fs::create_dir_all(project.join("old").join("subagents")).unwrap();
        write(
            &project.join("old").join("subagents").join("agent-1.jsonl"),
            &[ai("old", "Subagent")],
        );
        // Another directory's.
        write(
            &project_dir(claude, Path::new("/src/web")).join("web.jsonl"),
            &[ai("web", "Web")],
        );
        set_mtime(&file("old"), 1_000);
        set_mtime(&file("new"), 3_000);
        set_mtime(&file("named"), 2_000);
        set_mtime(&file("blank"), 4_000);

        let history = claude_history(claude, repo);
        let ids: Vec<&str> = history.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["new", "named", "old"]);
        assert_eq!(
            history[2],
            SessionInfo {
                id: "old".into(),
                title: Some("Old".into()),
                last_prompt: Some("first try".into()),
                modified_at: 1_000,
            }
        );
        assert!(super::claude_history(claude, Path::new("/src/none")).is_empty());
    }

    // --- pi ---

    const PI_ID: &str = "0f9c1b7e-3a2d-4c5e-8b6a-1d2e3f4a5b6c";

    fn pi_header_line(id: &str, cwd: &Path) -> String {
        serde_json::json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": "2024-12-03T14:00:00.000Z",
            "cwd": cwd,
        })
        .to_string()
    }

    fn pi_name(name: &str) -> String {
        serde_json::json!({"type": "session_info", "id": "n1", "parentId": null,
                           "timestamp": "2024-12-03T14:00:00.000Z", "name": name})
        .to_string()
    }

    fn pi_nameless() -> String {
        serde_json::json!({"type": "session_info", "id": "n2", "parentId": "n1",
                           "timestamp": "2024-12-03T14:00:00.000Z", "name": null})
        .to_string()
    }

    fn pi_user(text: &str) -> String {
        serde_json::json!({"type": "message", "id": "m1", "parentId": null,
                           "timestamp": "2024-12-03T14:00:01.000Z",
                           "message": {"role": "user", "content": text, "timestamp": 1}})
        .to_string()
    }

    fn pi_user_blocks(text: &str) -> String {
        serde_json::json!({"type": "message", "id": "m2", "parentId": "m1",
                           "timestamp": "2024-12-03T14:00:01.000Z",
                           "message": {"role": "user",
                                       "content": [{"type": "text", "text": text}],
                                       "timestamp": 1}})
        .to_string()
    }

    fn pi_assistant(text: &str) -> String {
        serde_json::json!({"type": "message", "id": "m3", "parentId": "m2",
                           "timestamp": "2024-12-03T14:00:02.000Z",
                           "message": {"role": "assistant",
                                       "content": [{"type": "text", "text": text}],
                                       "stopReason": "stop", "timestamp": 2}})
        .to_string()
    }

    /// A pi session file in `dir`, as pi names it.
    fn pi_file(dir: &Path, id: &str, lines: &[String]) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let file = dir.join(format!("2024-12-03T14-25-00-000Z_{id}.jsonl"));
        write(&file, lines);
        file
    }

    #[test]
    fn a_file_is_read_again_only_once_it_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/src/app");
        let file = pi_file(
            tmp.path(),
            PI_ID,
            &[pi_header_line(PI_ID, cwd), pi_user("first prompt")],
        );
        let title = |reads: &mut Reads| reads.read("pi", &file).and_then(|s| s.title);
        let mut reads = Reads::default();
        assert_eq!(title(&mut reads).as_deref(), Some("first prompt"));
        reads.pass_done();

        // Other text of the same size, its time put back: not read again.
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        write(
            &file,
            &[pi_header_line(PI_ID, cwd), pi_user("other prompt")],
        );
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(title(&mut reads).as_deref(), Some("first prompt"));
        reads.pass_done();
        // Grown: read again.
        write(
            &file,
            &[pi_header_line(PI_ID, cwd), pi_user("a longer prompt")],
        );
        assert_eq!(title(&mut reads).as_deref(), Some("a longer prompt"));
        reads.pass_done();

        // A pass that did not read it forgets it.
        reads.pass_done();
        assert!(reads.now.is_empty() && reads.before.is_empty());
        // Gone: nothing.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(title(&mut reads), None);
    }

    #[test]
    fn pi_project_names_are_pis() {
        assert_eq!(
            pi_project_name(Path::new("/home/user/Workspace/tam")),
            "--home-user-Workspace-tam--"
        );
        assert_eq!(pi_project_name(Path::new("/")), "----");
        // A path with what pi makes a dash, and one it leaves alone.
        assert_eq!(pi_project_name(Path::new("/a b/c:d")), "--a b-c-d--");
        assert_eq!(pi_project_name(Path::new("/")), "----");
        assert_eq!(pi_project_name(Path::new("/")), "----");
    }

    #[test]
    fn pi_sessions_read_the_name_the_user_gave_and_the_last_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/src/app");
        let file = pi_file(
            tmp.path(),
            PI_ID,
            &[
                pi_header_line(PI_ID, cwd),
                pi_user("first question"),
                pi_assistant("an answer"),
                pi_name("pool leak"),
                pi_user_blocks("and the tests"),
            ],
        );
        let session = pi_session(&file).unwrap();
        assert_eq!(session.id, PI_ID);
        assert_eq!(session.title.as_deref(), Some("pool leak"));
        // The latest user message, blocks joined, one line.
        assert_eq!(session.last_prompt.as_deref(), Some("and the tests"));

        // A name taken back: pi writes an empty one.
        let file = pi_file(
            tmp.path(),
            "1a2b3c4d-0000-4000-8000-000000000002",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000002", cwd),
                pi_name("gone"),
                pi_nameless(),
            ],
        );
        assert_eq!(pi_session(&file).unwrap().title, None);
        // Nothing of it: no title, no prompt.
        let file = pi_file(
            tmp.path(),
            "1a2b3c4d-0000-4000-8000-000000000003",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000003", cwd),
                pi_assistant("only I spoke"),
            ],
        );
        let session = pi_session(&file).unwrap();
        assert_eq!((session.title, session.last_prompt), (None, None));
        // A file that is not a session's, and one that is not there.
        let other = tmp.path().join("other.jsonl");
        std::fs::write(&other, "{\"type\":\"message\"}\n").unwrap();
        assert_eq!(pi_session(&other), None);
        assert_eq!(pi_session(&tmp.path().join("missing.jsonl")), None);
    }

    #[test]
    fn pi_reads_a_name_from_the_start_when_the_end_has_none() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/src/app");
        // A name, then more than a window of turns.
        let mut lines = vec![
            pi_header_line(PI_ID, cwd),
            pi_name("named early"),
            pi_user("first"),
        ];
        for i in 0..3000 {
            lines.push(pi_assistant(&format!("line {i} {}", "x".repeat(80))));
        }
        let file = pi_file(tmp.path(), PI_ID, &lines);
        assert!(std::fs::metadata(&file).unwrap().len() > WINDOW);
        let session = pi_session(&file).unwrap();
        assert_eq!(session.title.as_deref(), Some("named early"));
        // The last prompt is nowhere in the end's window: the start's is kept.
        assert_eq!(session.last_prompt.as_deref(), Some("first"));
    }

    #[test]
    fn pi_titles_are_the_name_else_the_first_prompt_typed() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/src/app");
        let delivery =
            "Message msg-1a2b3c4d from api:\ntests pass\nTo reply, run: tam msg api \"<reply>\"";
        // No name: the first prompt typed, tam's deliveries left out of
        // both.
        let file = pi_file(
            tmp.path(),
            PI_ID,
            &[
                pi_header_line(PI_ID, cwd),
                pi_user(delivery),
                pi_user("why is the\npool leaking?"),
                pi_assistant("a cursor"),
                pi_user("and the tests"),
                pi_user_blocks(delivery),
            ],
        );
        let session = pi_session(&file).unwrap();
        assert_eq!(session.title.as_deref(), Some("why is the pool leaking?"));
        assert_eq!(session.last_prompt.as_deref(), Some("and the tests"));

        // A name taken back: the first prompt again, as pi shows it.
        let file = pi_file(
            tmp.path(),
            "1a2b3c4d-0000-4000-8000-000000000002",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000002", cwd),
                pi_user("first"),
                pi_name("named"),
                pi_nameless(),
            ],
        );
        assert_eq!(pi_session(&file).unwrap().title.as_deref(), Some("first"));
        // Only deliveries: nothing typed.
        let file = pi_file(
            tmp.path(),
            "1a2b3c4d-0000-4000-8000-000000000003",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000003", cwd),
                pi_user(delivery),
            ],
        );
        let session = pi_session(&file).unwrap();
        assert_eq!((session.title, session.last_prompt), (None, None));
    }

    #[test]
    fn pi_finds_a_first_prompt_past_a_long_line() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/src/app");
        // A line longer than a window before the first prompt, then more
        // than a window of turns.
        let long = serde_json::json!({"type": "custom_message", "customType": "x",
                                      "content": "y".repeat(2 * WINDOW as usize)})
        .to_string();
        let mut lines = vec![pi_header_line(PI_ID, cwd), long, pi_user("the first")];
        for i in 0..1000 {
            lines.push(pi_assistant(&format!("line {i} {}", "x".repeat(80))));
        }
        lines.push(pi_user("the last"));
        let file = pi_file(tmp.path(), PI_ID, &lines);
        let session = pi_session(&file).unwrap();
        assert_eq!(session.title.as_deref(), Some("the first"));
        assert_eq!(session.last_prompt.as_deref(), Some("the last"));
        // Past the scan's end: the last prompt (the end's), no title.
        let lines = [
            pi_header_line(PI_ID, cwd),
            serde_json::json!({"type": "custom_message",
                               "content": "y".repeat(FIRST_PROMPT_SCAN as usize)})
            .to_string(),
            pi_user("too far"),
        ];
        let file = pi_file(tmp.path(), PI_ID, &lines);
        let session = pi_session(&file).unwrap();
        assert_eq!(session.title, None);
        assert_eq!(session.last_prompt.as_deref(), Some("too far"));
    }

    #[test]
    fn claude_sessions_are_found_in_any_project() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path();
        assert!(!claude_has_session(claude, "s1"), "no projects dir");
        let project = claude.join("projects").join("-w-app-feat");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("s1.jsonl"), "{}\n").unwrap();
        std::fs::create_dir_all(claude.join("projects").join("-w-other")).unwrap();

        assert!(claude_has_session(claude, "s1"));
        assert!(!claude_has_session(claude, "s2"));
        // Not a session id: never looked up as a path.
        assert!(!claude_has_session(claude, ""));
        assert!(!claude_has_session(claude, "../projects/-w-app-feat/s1"));
    }

    /// `PiSessions` of `cwd` in `dir`.
    fn pi_in(dir: &Path, cwd: &Path) -> PiSessions {
        PiSessions {
            dir: dir.to_path_buf(),
            cwd: cwd.to_path_buf(),
        }
    }

    #[test]
    fn pi_history_and_session_files_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/src/app");
        let project = pi_in(&tmp.path().join(pi_project_name(cwd)), cwd);
        let named = pi_file(
            &project.dir,
            "1a2b3c4d-0000-4000-8000-000000000001",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000001", cwd),
                pi_user("hello"),
                pi_name("pool"),
            ],
        );
        let asked = pi_file(
            &project.dir,
            "1a2b3c4d-0000-4000-8000-000000000002",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000002", cwd),
                pi_user("just a question"),
            ],
        );
        // A session nobody typed in says nothing worth listing.
        pi_file(
            &project.dir,
            "1a2b3c4d-0000-4000-8000-000000000003",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000003", cwd),
                pi_assistant("nothing asked"),
            ],
        );
        // One whose header says it ran elsewhere (another path pi names the
        // same, `/src-app`), and one whose header is another session's.
        pi_file(
            &project.dir,
            "1a2b3c4d-0000-4000-8000-000000000006",
            &[
                pi_header_line(
                    "1a2b3c4d-0000-4000-8000-000000000006",
                    Path::new("/src-app"),
                ),
                pi_user("not here"),
            ],
        );
        pi_file(
            &project.dir,
            "1a2b3c4d-0000-4000-8000-000000000007",
            &[pi_header_line("1a2b3c4d-0000-4000-8000-000000000001", cwd)],
        );
        set_mtime(&named, 2_000);
        set_mtime(&asked, 3_000);

        let history = project.history();
        let ids: Vec<&str> = history.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "1a2b3c4d-0000-4000-8000-000000000002",
                "1a2b3c4d-0000-4000-8000-000000000001"
            ]
        );
        assert_eq!(history[0].last_prompt.as_deref(), Some("just a question"));
        assert_eq!(history[1].title.as_deref(), Some("pool"));

        // By id: the file, and nothing for an id no file has, nor for a
        // path, nor for a file that ran elsewhere or holds another session.
        assert_eq!(
            project.file("1a2b3c4d-0000-4000-8000-000000000002"),
            Some(asked)
        );
        for missing in [
            "11111111-2222-3333-4444-555555555555",
            "1a2b3c4d-0000-4000-8000-000000000006",
            "1a2b3c4d-0000-4000-8000-000000000007",
            "",
            "..",
            "a/b",
            "1a2b3c4d-0000-4000-8000-000000000002/../x",
        ] {
            assert_eq!(project.file(missing), None, "{missing}");
        }
        assert_eq!(
            pi_in(&tmp.path().join("nope"), cwd).file("1a2b3c4d-0000-4000-8000-000000000002"),
            None
        );

        // The one directory every project is in: only its own sessions.
        let flat = pi_in(&tmp.path().join("flat"), cwd);
        let elsewhere = pi_file(
            &flat.dir,
            "1a2b3c4d-0000-4000-8000-000000000004",
            &[
                pi_header_line(
                    "1a2b3c4d-0000-4000-8000-000000000004",
                    Path::new("/src/other"),
                ),
                pi_user("not this repository"),
            ],
        );
        let mine = pi_file(
            &flat.dir,
            "1a2b3c4d-0000-4000-8000-000000000005",
            &[
                pi_header_line("1a2b3c4d-0000-4000-8000-000000000005", cwd),
                pi_user("this one"),
            ],
        );
        set_mtime(&elsewhere, 1_000);
        set_mtime(&mine, 2_000);
        let history = flat.history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, "1a2b3c4d-0000-4000-8000-000000000005");
        assert_eq!(flat.file("1a2b3c4d-0000-4000-8000-000000000004"), None);
        assert_eq!(
            flat.file("1a2b3c4d-0000-4000-8000-000000000005"),
            Some(mine)
        );
    }

    /// A `PiEnv` with `HOME` at `home` and nothing else set.
    fn pi_env(home: &Path) -> PiEnv {
        PiEnv {
            home: Some(home.to_path_buf()),
            ..PiEnv::default()
        }
    }

    fn settings(file: &Path, json: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, json).unwrap();
    }

    #[test]
    fn pi_keeps_sessions_where_its_environment_and_settings_say() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let cwd = root.join("src").join("app");
        std::fs::create_dir_all(&cwd).unwrap();
        let project = pi_project_name(&cwd);
        let dir = |env: &PiEnv| env.sessions(&cwd).unwrap().dir;

        // By default, the project's directory under `~/.pi/agent`.
        let env = pi_env(&home);
        assert_eq!(dir(&env), home.join(".pi/agent/sessions").join(&project));
        assert_eq!(env.sessions(&cwd).unwrap().cwd, cwd);
        // `$PI_CODING_AGENT_DIR`, `~` expanded.
        let env = PiEnv {
            agent_dir: Some("~/pi".into()),
            ..pi_env(&home)
        };
        assert_eq!(dir(&env), home.join("pi/sessions").join(&project));

        // pi's own settings, then the project's, which win.
        settings(
            &home.join("pi/settings.json"),
            r#"{"theme": "dark", "sessionDir": "~/all-sessions"}"#,
        );
        assert_eq!(dir(&env), home.join("all-sessions"));
        settings(
            &cwd.join(".pi/settings.json"),
            "\u{feff}{\"sessionDir\": \"/var/pi\"}",
        );
        assert_eq!(dir(&env), Path::new("/var/pi"));
        // Relative: to where pi runs.
        settings(
            &cwd.join(".pi/settings.json"),
            r#"{"sessionDir": "my-sessions"}"#,
        );
        assert_eq!(dir(&env), cwd.join("my-sessions"));
        settings(
            &cwd.join(".pi/settings.json"),
            r#"{"sessionDir": "../shared/./s"}"#,
        );
        assert_eq!(dir(&env), root.join("src/shared/s"));
        // An empty one is none, even over pi's own; one that does not parse
        // is not there.
        settings(&cwd.join(".pi/settings.json"), r#"{"sessionDir": ""}"#);
        assert_eq!(dir(&env), home.join("pi/sessions").join(&project));
        settings(&cwd.join(".pi/settings.json"), r#"{"sessionDir": "#);
        assert_eq!(dir(&env), home.join("all-sessions"));

        // `$PI_CODING_AGENT_SESSION_DIR` above all, `~` expanded.
        let env = PiEnv {
            session_dir: Some("~/env-sessions".into()),
            ..env
        };
        assert_eq!(dir(&env), home.join("env-sessions"));

        // No home directory: `~` cannot be found, nor pi's default.
        let lost = PiEnv::default();
        assert_eq!(lost.sessions(&cwd), None);
        let lost = PiEnv {
            session_dir: Some("/var/pi".into()),
            ..PiEnv::default()
        };
        assert_eq!(dir(&lost), Path::new("/var/pi"));
    }

    #[test]
    fn pi_sessions_are_those_of_the_resolved_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let real = root.join("real").join("app");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("real"), &link).unwrap();
        let through = link.join("app");
        let env = pi_env(&root.join("home"));

        // pi runs in the resolved path, and names its project after it.
        let sessions = env.sessions(&through).unwrap();
        assert_eq!(sessions.cwd, real);
        assert_eq!(
            sessions.dir,
            root.join("home/.pi/agent/sessions")
                .join(pi_project_name(&real))
        );
        // Its header has the resolved path too: found through the link.
        let file = pi_file(
            &sessions.dir,
            PI_ID,
            &[pi_header_line(PI_ID, &real), pi_user("hello")],
        );
        assert_eq!(env.sessions(&through).unwrap().file(PI_ID), Some(file));
        assert_eq!(env.sessions(&through).unwrap().history().len(), 1);
    }
}
