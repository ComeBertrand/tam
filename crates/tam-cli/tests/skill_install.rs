//! The real `tam skill install`: into `$CLAUDE_CONFIG_DIR`, else `~/.claude`,
//! never over a skill of the user's unless told to, needing no daemon.
//!
//! What it takes for its own copy, and what for the user's: the unit tests of
//! `tam_daemon::skill`.

use std::path::Path;
use std::process::{Command, Output};

fn install(root: &Path, claude: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tam"));
    cmd.args(["skill", "install"])
        .args(args)
        .env("HOME", root.join("home"))
        .env("XDG_RUNTIME_DIR", root.join("rt"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("TAM_AGENT_ID")
        .env_remove("TAM_SOCKET")
        .current_dir(root);
    if let Some(dir) = claude {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    cmd.output().unwrap()
}

#[test]
fn the_skill_is_installed_for_the_sessions_tam_does_not_start() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    let ok = |claude: Option<&Path>, args: &[&str]| {
        let out = install(&root, claude, args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let own = root.join("claude");
    let version = env!("CARGO_PKG_VERSION");
    let out = ok(Some(&own), &[]);
    let dir = own.join("skills").join("tam");
    let said = format!("Installed tam's skill {version} in {}", dir.display());
    assert!(out.starts_with(&said), "{out}");
    let skill = std::fs::read_to_string(dir.join("skills/tam/SKILL.md")).unwrap();
    assert_eq!(skill, tam_daemon::skill::SKILL);
    assert!(!root.join("home/.claude").exists());
    assert!(ok(Some(&own), &[]).contains("already"));

    // `~/.claude`, where the user made a skill of that name.
    let mine = root.join("home/.claude/skills/tam/SKILL.md");
    std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
    std::fs::write(&mine, "mine").unwrap();
    let out = install(&root, None, &[]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let why = String::from_utf8(out.stderr).unwrap();
    assert!(why.contains("tam skill install --replace"), "{why}");
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
    let out = ok(None, &["--replace"]);
    let kept = root.join("home/.claude/tam-skill-replaced");
    let said = format!("The one that was there is in {}", kept.display());
    assert!(out.contains(&said), "{out}");
    assert_eq!(
        std::fs::read_to_string(kept.join("SKILL.md")).unwrap(),
        "mine"
    );
    assert!(!mine.exists());

    // No daemon was started for it.
    assert!(!root.join("rt").exists());
}
