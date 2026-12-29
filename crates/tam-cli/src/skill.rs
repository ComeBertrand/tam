//! `tam skill`: the Claude Code skill that delegates with tam, installed for
//! the sessions tam does not start (see `tam_daemon::skill`, which has it).

use anyhow::{Context, Result};
use tam_daemon::sessions;
use tam_daemon::skill::{self, Installed};

use crate::cli::SkillCommand;

pub fn run(command: SkillCommand) -> Result<()> {
    let SkillCommand::Install { replace } = command;
    let claude = sessions::claude_dir()
        .context("Claude Code's directory is unknown: neither CLAUDE_CONFIG_DIR nor HOME is set")?;
    let done = skill::install(&claude, replace)?;
    let dir = skill::installed_dir(&claude);
    let (dir, version) = (dir.display(), skill::VERSION);
    match &done {
        Installed::Already => println!("tam's skill {version} is in {dir} already"),
        Installed::Updated => println!("Updated tam's skill to {version} in {dir}"),
        Installed::New => println!("Installed tam's skill {version} in {dir}"),
        Installed::Replaced(kept) => {
            println!("Installed tam's skill {version} in {dir}");
            println!("The one that was there is in {}", kept.display());
        }
    }
    if done != Installed::Already {
        println!("New Claude Code sessions have it, as tam:tam");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::{Command, CommandFactory};
    use tam_daemon::skill::SKILL;

    /// What a skill's text names: what `tam` lacks, and the commands it has.
    #[derive(Default)]
    struct Named {
        unknown: Vec<String>,
        commands: BTreeSet<String>,
    }

    fn named(skill: &str) -> Named {
        let mut tam = crate::cli::Cli::command();
        tam.build();
        let mut named = Named::default();
        let mut prose = String::new();
        let mut in_block = false;
        for line in skill.lines() {
            if line.trim_start().starts_with("```") {
                in_block = !in_block;
            } else if !in_block {
                prose.push_str(line);
                prose.push(' ');
            } else if line.starts_with("tam ") {
                let (code, comment) = line.split_once(" #").unwrap_or((line, ""));
                let command = named.command(&tam, code);
                // `# ...and print its reply (--timeout SECS, default 90)`
                let said = comment.split(|c: char| c != '-' && !c.is_alphanumeric());
                for flag in said.filter(|w| w.starts_with('-') && !w.trim_matches('-').is_empty()) {
                    named.flag(&command, flag, line);
                }
            }
        }
        // Between backticks: a command, or a flag, which some command must have
        // (which one is not checked).
        for code in prose.split('`').skip(1).step_by(2) {
            if code.starts_with("tam ") {
                named.command(&tam, code);
            } else if code.starts_with('-') && code != "--" {
                let flag = code.split_whitespace().next().unwrap();
                if !tam.get_subcommands().any(|c| has_flag(c, flag)) {
                    named.unknown.push(format!("{flag}, of no command"));
                }
            }
        }
        named
    }

    impl Named {
        /// Check `tam …` word by word, and return the command it is.
        fn command(&mut self, tam: &Command, code: &str) -> Command {
            let mut command = tam.clone();
            let mut name = String::from("tam");
            for word in code.split_whitespace().skip(1) {
                let word = word.trim_matches(['[', ']']);
                // What follows is another program's, or a text of several words.
                if word == "--" || (word.starts_with('"') && !word[1..].ends_with('"')) {
                    break;
                }
                if word.starts_with('-') {
                    self.flag(&command, word, code);
                } else if let Some(sub) = command.find_subcommand(word) {
                    name = format!("{name} {word}");
                    command = sub.clone();
                } else if command.get_positionals().next().is_none()
                    && !is_value(&command, code, word)
                {
                    self.unknown.push(format!("'{word}' after {name}: {code}"));
                    return command;
                }
            }
            self.commands.insert(name);
            command
        }

        fn flag(&mut self, command: &Command, flag: &str, code: &str) {
            if !has_flag(command, flag) {
                let name = command.get_name();
                self.unknown.push(format!("{flag}, of {name}: {code}"));
            }
        }
    }

    /// Whether `word` follows, in `code`, a flag of `command` that takes a
    /// value.
    fn is_value(command: &Command, code: &str, word: &str) -> bool {
        let words: Vec<&str> = code.split_whitespace().collect();
        words.windows(2).any(|w| {
            w[1] == word
                && command.get_arguments().any(|a| {
                    let named = is_named(a, w[0]);
                    named && a.get_action().takes_values()
                })
        })
    }

    fn is_named(arg: &clap::Arg, flag: &str) -> bool {
        match flag.strip_prefix("--") {
            Some(long) => arg.get_long() == Some(long),
            None => arg.get_short().map(String::from).as_deref() == flag.strip_prefix('-'),
        }
    }

    fn has_flag(command: &Command, flag: &str) -> bool {
        flag.starts_with('-') && command.get_arguments().any(|a| is_named(a, flag))
    }

    #[test]
    fn the_skill_names_only_commands_and_flags_tam_has() {
        let named = named(SKILL);
        assert_eq!(named.unknown, Vec::<String>::new());
        for command in [
            "tam ask answer",
            "tam diff",
            "tam drop",
            "tam merge",
            "tam msg",
            "tam new",
            "tam output",
            "tam peers",
            "tam result",
            "tam run",
            "tam snooze",
            "tam split",
            "tam wait",
        ] {
            assert!(named.commands.contains(command), "{command}: not found");
        }
        // Signs of a way around something tam lacks: the skill has none (fix
        // tam instead).
        for gone in ["tam#", "until tam", "origin/<default>"] {
            assert!(!SKILL.contains(gone), "{gone}");
        }
    }

    #[test]
    fn a_command_or_flag_tam_has_not_is_found() {
        for (skill, unknown) in [
            ("```bash\ntam nwe <name>\n```", "'nwe' after tam"),
            (
                "```bash\ntam new <name> --detached\n```",
                "--detached, of new",
            ),
            ("```bash\ntam ask reply x\n```", "'reply' after tam ask"),
            (
                "```bash\ntam msg <name> \"<text>\" --wiat\n```",
                "--wiat, of msg",
            ),
            (
                "```bash\ntam msg <name>   # and wait (--tmeout SECS)\n```",
                "--tmeout, of msg",
            ),
            ("Then `tam\nps --jsn`.", "--jsn, of ps"),
            ("Give `--bref <ref>`.", "--bref, of no command"),
            ("Give `-z`.", "-z, of no command"),
        ] {
            let found = named(skill).unknown;
            assert_eq!(found.len(), 1, "{skill}: {found:?}");
            assert!(found[0].starts_with(unknown), "{skill}: {found:?}");
        }
        let fine = "```bash\ntam new x -d -p \"$(cat <<'EOF'\ntext --nope\nEOF\n)\"\n\
                    tam diff x --turn -- --stat   # its last turn (--turn 3: the third)\n```\n\
                    Or `tam run x -d -- --model opus`, `$x` and `--`.";
        assert_eq!(named(fine).unknown, Vec::<String>::new());
    }
}
