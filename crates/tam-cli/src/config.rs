use std::os::unix::process::CommandExt;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::tui::keys::LeaveKey;

/// Raw TOML shape — all fields optional.
#[derive(Debug, Deserialize, Default)]
pub struct ConfigFile {
    pub spawn: Option<SpawnConfig>,
    pub agent: Option<AgentConfig>,
    pub session: Option<SessionConfig>,
    pub tui: Option<TuiConfig>,
}

#[derive(Debug, Deserialize)]
pub struct SpawnConfig {
    pub wrapper: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct AgentConfig {
    /// The program every agent runs: `claude` (the default) or `pi`.
    pub program: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionConfig {
    pub finder: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TuiConfig {
    #[serde(default)]
    pub commands: Vec<CustomCommand>,
    /// `dark` (24-bit palette) or `ansi` (the terminal's 16 colours).
    pub theme: Option<String>,
    /// Whether the `unicorn` theme's rainbows move (default: yes).
    pub animate: Option<bool>,
    /// The key that gives the keyboard back (default: ctrl-]).
    pub leave_key: Option<String>,
    /// What `v` does: `standard` (default) or `nvim`.
    pub scroll_mode: Option<String>,
}

/// What `v` does in the dashboard (`[tui] scroll_mode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScrollMode {
    /// The pane scrolls through the agent's screen and history.
    #[default]
    Standard,
    /// A copy of the agent's text opens in nvim, in the pane, with its
    /// colours (in a terminal buffer, a row per line).
    Nvim,
    /// The same copy as plain text (a file, wrapped rows joined into one
    /// line): `nvim-plain`.
    NvimPlain,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CustomCommand {
    pub name: String,
    pub key: String,
    pub command: String,
}

impl CustomCommand {
    pub fn key_char(&self) -> char {
        self.key.chars().next().unwrap_or('\0')
    }
}

/// Resolved config with defaults applied.
#[derive(Debug)]
pub struct Config {
    pub finder: Option<String>,
    pub commands: Vec<CustomCommand>,
    pub theme: Option<String>,
    pub animate: bool,
    /// The key that gives the keyboard back: from the dashboard's pane to
    /// its list, and out of an attach (the dashboard's or `tam attach`).
    pub leave_key: LeaveKey,
    /// What `v` does: scroll the pane, or open its text in nvim.
    pub scroll_mode: ScrollMode,
    /// Command every agent's command is given to, in its worktree (e.g.
    /// `["direnv", "exec", "."]`: the worktree's dev environment). Empty:
    /// none.
    pub wrapper: Vec<String>,
    /// The agent `tam new`, `tam run`, `tam chat` and the dashboard start:
    /// `claude` (the default) or `pi`. A chat keeps the one it was made
    /// with.
    pub agent: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            finder: None,
            commands: Vec::new(),
            theme: None,
            animate: true,
            leave_key: LeaveKey::default(),
            scroll_mode: ScrollMode::default(),
            wrapper: Vec::new(),
            agent: tam_proto::default_provider(),
        }
    }
}

/// The agents a client starts. Not a path or another program: those get no
/// hooks, no sessions and no messages, which nothing would say.
pub const AGENTS: [&str; 2] = ["claude", "pi"];

pub fn parse_config(toml_str: &str) -> Result<Config> {
    let file: ConfigFile = toml::from_str(toml_str)?;

    let finder = file.session.as_ref().and_then(|s| s.finder.clone());

    let commands = file
        .tui
        .as_ref()
        .map(|t| t.commands.clone())
        .unwrap_or_default();
    validate_custom_commands(&commands)?;

    let theme = file.tui.as_ref().and_then(|t| t.theme.clone());
    if let Some(theme) = &theme {
        anyhow::ensure!(
            matches!(theme.as_str(), "dark" | "unicorn" | "ansi"),
            "tui.theme is 'dark', 'unicorn' or 'ansi', not '{theme}'"
        );
    }

    let leave_key = match file.tui.as_ref().and_then(|t| t.leave_key.as_deref()) {
        Some(name) => LeaveKey::parse(name).map_err(|e| anyhow::anyhow!("tui.leave_key: {e}"))?,
        None => LeaveKey::default(),
    };

    let scroll_mode = match file.tui.as_ref().and_then(|t| t.scroll_mode.as_deref()) {
        None | Some("standard") => ScrollMode::Standard,
        Some("nvim") => ScrollMode::Nvim,
        Some("nvim-plain") => ScrollMode::NvimPlain,
        Some(other) => {
            anyhow::bail!("tui.scroll_mode is 'standard', 'nvim' or 'nvim-plain', not '{other}'")
        }
    };

    let wrapper = file
        .spawn
        .as_ref()
        .and_then(|s| s.wrapper.clone())
        .unwrap_or_default();
    if wrapper
        .first()
        .is_some_and(|program| program.trim().is_empty())
    {
        anyhow::bail!("spawn.wrapper: the first word must be the command to run");
    }

    let agent = match file.agent.as_ref().and_then(|a| a.program.as_deref()) {
        None => tam_proto::default_provider(),
        Some(program) => {
            let program = program.trim();
            anyhow::ensure!(
                !program.is_empty(),
                "agent.program: the program every agent runs must be named"
            );
            anyhow::ensure!(
                !program.contains(char::is_whitespace),
                "agent.program: one program, not a command line ('{program}')"
            );
            anyhow::ensure!(
                AGENTS.contains(&program),
                "agent.program: '{}' is not an agent tam runs ({})",
                program,
                AGENTS.join(", ")
            );
            program.to_string()
        }
    };

    Ok(Config {
        finder,
        commands,
        theme,
        animate: file.tui.as_ref().and_then(|t| t.animate).unwrap_or(true),
        leave_key,
        scroll_mode,
        wrapper,
        agent,
    })
}

/// Load config from `$XDG_CONFIG_HOME/tam/config.toml`, else
/// `~/.config/tam/config.toml` ([`tam_worktree::config::config_path`]).
pub fn load_config() -> Result<Config> {
    match tam_worktree::config::config_path().filter(|path| path.exists()) {
        Some(path) => parse_config(&std::fs::read_to_string(&path)?),
        None => Ok(Config::default()),
    }
}

pub(crate) fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.bytes().all(|b| {
        matches!(
            b,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'/'
                | b'.'
                | b':'
                | b'@'
                | b'='
                | b'+'
                | b','
        )
    }) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// What a custom command's placeholders stand for: for a task member, its
/// task's name, its id and its worktree; for a chat, its label, its id and
/// its repository's main checkout. `provider` is its agent's, else empty.
pub struct CommandValues<'a> {
    pub task: &'a str,
    pub id: &'a str,
    pub dir: &'a Path,
    pub provider: &'a str,
}

/// `template` with its placeholders replaced, each quoted for the shell.
fn expand_command(template: &str, values: &CommandValues) -> String {
    let dir = values.dir.to_string_lossy();
    template
        .replace("{task}", &shell_quote(values.task))
        .replace("{id}", &shell_quote(values.id))
        .replace("{dir}", &shell_quote(&dir))
        .replace("{provider}", &shell_quote(values.provider))
}

pub fn run_custom_command(template: &str, values: &CommandValues) -> Result<()> {
    let cmd = expand_command(template, values);

    unsafe {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .pre_exec(|| {
                nix::unistd::setsid().map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
                Ok(())
            })
            .spawn()
            .with_context(|| format!("failed to run command: {cmd}"))?;
    }
    Ok(())
}

const RESERVED_KEYS: &[char] = &[
    'q', 'j', 'k', 'h', 'l', 's', 'd', 'f', '/', 'g', 'G', 't', '?', 'a',
];

/// The dashboard's keys a custom command may still bind: those that came
/// after custom commands could have taken them (a config that binds one
/// keeps working: every command reads it, but `hook-notify` and
/// `inbox-wait`). Bound, the key runs the custom command, and the
/// dashboard's action has no key.
pub const YIELDING_KEYS: &[char] = &['c', 'p', 'N', 'v', 'x', 'z', ' ', 'M', 'S', 'P'];

fn validate_custom_commands(commands: &[CustomCommand]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for cmd in commands {
        if cmd.key.chars().count() != 1 {
            anyhow::bail!(
                "custom command '{}': key must be a single character, got '{}'",
                cmd.name,
                cmd.key
            );
        }
        let c = cmd.key_char();
        if RESERVED_KEYS.contains(&c) {
            anyhow::bail!(
                "custom command '{}': key '{}' is reserved by a built-in action",
                cmd.name,
                cmd.key
            );
        }
        if !seen.insert(c) {
            anyhow::bail!("custom command '{}': duplicate key '{}'", cmd.name, cmd.key);
        }
    }
    Ok(())
}

/// Remove the hooks older versions of `tam init` wrote into the agent's
/// global settings. tam now injects its hooks into each agent it spawns, so
/// the global ones only fired for every session outside tam too.
pub fn remove_legacy_hooks(agent: &str) -> Result<()> {
    match agent {
        "claude" => {
            let settings_path = dirs::home_dir()
                .context("cannot determine home directory")?
                .join(".claude")
                .join("settings.json");
            remove_legacy_claude_hooks(&settings_path)
        }
        _ => anyhow::bail!("init not supported for agent '{agent}'"),
    }
}

fn remove_legacy_claude_hooks(settings_path: &Path) -> Result<()> {
    println!("Claude hooks are now injected into each agent tam spawns; nothing to install.");
    if !settings_path.exists() {
        return Ok(());
    }
    let content = std::fs::read_to_string(settings_path)
        .with_context(|| format!("failed to read {}", settings_path.display()))?;
    let mut settings: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse {}", settings_path.display()))?;

    let removed = strip_legacy_hooks(&mut settings);
    if removed.is_empty() {
        println!("No old tam hooks in {}.", settings_path.display());
        return Ok(());
    }
    let formatted = serde_json::to_string_pretty(&settings)?;
    std::fs::write(settings_path, formatted.as_bytes())
        .with_context(|| format!("failed to write {}", settings_path.display()))?;
    println!(
        "Removed old tam hooks from {}: {}",
        settings_path.display(),
        removed.join(", ")
    );
    Ok(())
}

/// Whether a hook command is one written by an older `tam init` (or zinc).
fn is_legacy_hook_command(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or("");
    let program = program.rsplit('/').next().unwrap_or(program);
    matches!(program, "tam" | "zinc")
        && words.next() == Some("hook-notify")
        && words.next() == Some("--event")
}

/// Remove legacy tam hook handlers from a Claude settings object, dropping
/// matcher groups and events left empty. Returns the removed events.
fn strip_legacy_hooks(settings: &mut serde_json::Value) -> Vec<String> {
    let mut removed = Vec::new();
    let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
        return removed;
    };
    for (event, groups) in hooks.iter_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        groups.retain_mut(|group| {
            let Some(handlers) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
                return true;
            };
            let before = handlers.len();
            handlers.retain(|h| !h["command"].as_str().is_some_and(is_legacy_hook_command));
            if handlers.len() == before {
                return true;
            }
            let label = match group.get("matcher").and_then(|m| m.as_str()) {
                Some(m) if !m.is_empty() => format!("{event}({m})"),
                _ => event.clone(),
            };
            removed.push(label);
            !group["hooks"].as_array().is_some_and(|h| h.is_empty())
        });
    }
    hooks.retain(|_, groups| !groups.as_array().is_some_and(|g| g.is_empty()));
    if hooks.is_empty() {
        if let Some(obj) = settings.as_object_mut() {
            obj.remove("hooks");
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_is_one_of_three_and_rainbows_can_stand_still() {
        let config = parse_config("[tui]\ntheme = \"unicorn\"\nanimate = false\n").unwrap();
        assert_eq!(config.theme.as_deref(), Some("unicorn"));
        assert!(!config.animate);
        assert!(parse_config("").unwrap().animate);
        assert!(parse_config("[tui]\ntheme = \"pink\"\n").is_err());
    }

    #[test]
    fn the_leave_key_is_ctrl_bracket_unless_set() {
        assert_eq!(parse_config("").unwrap().leave_key.name(), "ctrl-]");
        let config = parse_config("[tui]\nleave_key = \"ctrl-o\"\n").unwrap();
        assert_eq!(config.leave_key.name(), "ctrl-o");
        // A key an attach would leave on in the middle of another's bytes.
        let refused = parse_config("[tui]\nleave_key = \"ctrl-[\"\n").unwrap_err();
        assert!(refused.to_string().contains("tui.leave_key"), "{refused}");
        assert!(parse_config("[tui]\nleave_key = \"F12\"\n").is_err());
    }

    #[test]
    fn v_scrolls_the_pane_unless_nvim_reads_it() {
        assert_eq!(parse_config("").unwrap().scroll_mode, ScrollMode::Standard);
        let config = parse_config("[tui]\nscroll_mode = \"standard\"\n").unwrap();
        assert_eq!(config.scroll_mode, ScrollMode::Standard);
        let config = parse_config("[tui]\nscroll_mode = \"nvim\"\n").unwrap();
        assert_eq!(config.scroll_mode, ScrollMode::Nvim);
        let config = parse_config("[tui]\nscroll_mode = \"nvim-plain\"\n").unwrap();
        assert_eq!(config.scroll_mode, ScrollMode::NvimPlain);
        for other in ["vim", "less", "NVIM", "", "nvim_plain", "plain"] {
            let toml = format!("[tui]\nscroll_mode = \"{other}\"\n");
            let refused = parse_config(&toml).unwrap_err().to_string();
            assert!(refused.contains("tui.scroll_mode"), "{other}: {refused}");
        }
    }

    #[test]
    fn defaults() {
        let config = Config::default();
        assert!(config.wrapper.is_empty() && config.animate);
        assert_eq!(config.agent, "claude");
    }

    #[test]
    fn retired_daemon_scrollback_setting_is_ignored() {
        // Its byte buffer is gone: the daemon keeps the agent's terminal.
        let config = parse_config("[daemon]\nscrollback = 1048576\n").unwrap();
        assert!(config.commands.is_empty());
    }

    #[test]
    fn parse_empty_toml() {
        let config = parse_config("").unwrap();
        assert!(config.commands.is_empty() && config.wrapper.is_empty());
    }

    #[test]
    fn the_retired_default_agent_setting_is_ignored() {
        // `[agent] program` replaced it: configs written for other agents
        // still load, and start Claude.
        let toml = r#"
[spawn]
default_agent = "codex"
"#;
        let config = parse_config(toml).unwrap();
        assert!(config.wrapper.is_empty());
        assert_eq!(config.agent, "claude");
    }

    #[test]
    fn parse_agent_program() {
        let config = parse_config("[agent]\nprogram = \"pi\"\n").unwrap();
        assert_eq!(config.agent, "pi");
        // A program, not a command line.
        let err = parse_config("[agent]\nprogram = \"pi --model x\"\n").unwrap_err();
        assert!(err.to_string().contains("agent.program"), "{err}");
        let err = parse_config("[agent]\nprogram = \" \"\n").unwrap_err();
        assert!(err.to_string().contains("agent.program"), "{err}");
        // Only the agents tam drives: another program would get no hooks.
        let err = parse_config("[agent]\nprogram = \"codex\"\n").unwrap_err();
        assert!(err.to_string().contains("not an agent"), "{err}");
        // Ignored keys of other agents' configs still load.
        let config = parse_config("[agent]\ndefault_agent = \"codex\"\n").unwrap();
        assert_eq!(config.agent, "claude");
    }

    #[test]
    fn parse_spawn_wrapper() {
        let config = parse_config("[spawn]\nwrapper = [\"direnv\", \"exec\", \".\"]\n").unwrap();
        assert_eq!(config.wrapper, ["direnv", "exec", "."]);
        let config = parse_config("[spawn]\nwrapper = []\n").unwrap();
        assert!(config.wrapper.is_empty());
        let err = parse_config("[spawn]\nwrapper = [\"\", \"exec\"]\n").unwrap_err();
        assert!(err.to_string().contains("spawn.wrapper"), "{err}");
        // A command line, not a shell string.
        assert!(parse_config("[spawn]\nwrapper = \"direnv exec .\"\n").is_err());
    }

    #[test]
    fn parse_session_finder() {
        let toml = r#"
[session]
finder = "fzf"
"#;
        let config = parse_config(toml).unwrap();
        assert_eq!(config.finder.unwrap(), "fzf");
    }

    #[test]
    fn the_task_and_reply_keys_are_reserved() {
        for key in ["t", "a"] {
            let toml =
                format!("[[tui.commands]]\nname = \"x\"\nkey = \"{key}\"\ncommand = \"true\"\n");
            let err = parse_config(&toml).unwrap_err().to_string();
            assert!(err.contains("reserved"), "{key}: {err}");
        }
    }

    #[test]
    fn the_newer_dashboard_keys_yield_to_a_custom_command() {
        for key in YIELDING_KEYS {
            let toml =
                format!("[[tui.commands]]\nname = \"x\"\nkey = \"{key}\"\ncommand = \"true\"\n");
            let config = parse_config(&toml).unwrap();
            assert_eq!(config.commands[0].key_char(), *key);
        }
    }

    #[test]
    fn custom_command_placeholders() {
        let values = CommandValues {
            task: "Chat design",
            id: "c-0000abcd",
            dir: Path::new("/src/my tam"),
            provider: "claude",
        };
        assert_eq!(
            expand_command("x {task} {id} {dir} {provider}", &values),
            "x 'Chat design' c-0000abcd '/src/my tam' claude"
        );
    }

    #[test]
    fn shell_quote_safe_string() {
        assert_eq!(shell_quote("/tmp/foo-bar"), "/tmp/foo-bar");
    }

    #[test]
    fn shell_quote_spaces() {
        assert_eq!(shell_quote("/tmp/my project"), "'/tmp/my project'");
    }

    #[test]
    fn shell_quote_injection() {
        assert_eq!(shell_quote("/tmp/foo; rm -rf /"), "'/tmp/foo; rm -rf /'");
    }

    #[test]
    fn legacy_hook_commands() {
        assert!(is_legacy_hook_command("tam hook-notify --event stop"));
        assert!(is_legacy_hook_command("zinc hook-notify --event stop"));
        assert!(is_legacy_hook_command(
            "/usr/bin/tam hook-notify --event notification:idle_prompt"
        ));
        assert!(!is_legacy_hook_command(
            "'/nix/store/x/bin/tam' hook-notify"
        ));
        assert!(!is_legacy_hook_command("tam hook-notify"));
        assert!(!is_legacy_hook_command("notify-send done"));
    }

    #[test]
    fn strips_only_legacy_hooks() {
        let legacy = |e: &str| serde_json::json!({"type": "command", "command": format!("tam hook-notify --event {e}"), "timeout": 5});
        let mine = serde_json::json!({"type": "command", "command": "notify-send stop"});
        let mut settings = serde_json::json!({
            "model": "opus",
            "hooks": {
                "UserPromptSubmit": [{"hooks": [legacy("user_prompt_submit")]}],
                "Stop": [{"hooks": [legacy("stop"), mine.clone()]}],
                "Notification": [
                    {"matcher": "idle_prompt", "hooks": [legacy("notification:idle_prompt")]},
                    {"matcher": "permission_prompt", "hooks": [legacy("notification:permission_prompt")]}
                ],
                "PreToolUse": [{"matcher": "Bash", "hooks": [mine.clone()]}]
            }
        });
        let removed = strip_legacy_hooks(&mut settings);
        assert_eq!(
            removed,
            vec![
                "Notification(idle_prompt)",
                "Notification(permission_prompt)",
                "Stop",
                "UserPromptSubmit"
            ]
        );
        assert_eq!(
            settings,
            serde_json::json!({
                "model": "opus",
                "hooks": {
                    "Stop": [{"hooks": [mine.clone()]}],
                    "PreToolUse": [{"matcher": "Bash", "hooks": [mine]}]
                }
            })
        );
        // Idempotent
        assert!(strip_legacy_hooks(&mut settings).is_empty());
    }

    #[test]
    fn drops_hooks_key_when_only_legacy_hooks() {
        let mut settings = serde_json::json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "tam hook-notify --event stop"}]}]}
        });
        assert_eq!(strip_legacy_hooks(&mut settings), vec!["Stop"]);
        assert_eq!(settings, serde_json::json!({}));
    }

    #[test]
    fn removes_legacy_hooks_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"tam hook-notify --event stop"}]}]},"theme":"dark"}"#,
        )
        .unwrap();
        remove_legacy_claude_hooks(&path).unwrap();
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after, serde_json::json!({"theme": "dark"}));
        // Missing file is fine
        remove_legacy_claude_hooks(&dir.path().join("none.json")).unwrap();
    }
}
