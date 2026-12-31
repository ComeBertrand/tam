//! `tam ask` (#114): the questions agents wait on, from the command line:
//! list them, read one, answer it. Questions only: a permission or a plan is
//! approved in the agent's terminal, by its user. The daemon says who else
//! than the user may answer (`tam_daemon`'s `daemon/ask.rs`: the agent that
//! started the one that asks, and the one that supervises its project).
//!
//! An answer names the question by its id, so that it reaches no other one;
//! given an agent's name instead, it is for what that agent asks now.

use anyhow::Result;
use tam_daemon::answer;
use tam_proto::{AgentInfo, AgentState, AskAnswer, AskKind, AskQuestion, QuestionAnswer};

use crate::client::{Client, Target};
use crate::schema::{self, SCHEMA_VERSION};
use crate::script::{self, ErrorKind};
use crate::{ago, chat, format_age, ps, shell};

/// Longest question in the list, in characters.
const LISTED_LEN: usize = 100;

/// An agent that waits for the answer to a question.
pub struct Asking {
    pub agent: AgentInfo,
    /// The member or chat it runs for.
    pub of: Target,
}

impl Asking {
    /// What it asks and the id that names it, when its hook waits for the
    /// answer; `None`: only its terminal takes one.
    pub fn questions(&self) -> Option<(&str, &[AskQuestion])> {
        let ask = self.agent.detail.ask.as_ref()?;
        match &ask.kind {
            AskKind::Questions { questions } => Some((&ask.id, questions)),
            _ => None,
        }
    }

    /// What it asks, on one line.
    pub fn summary(&self) -> &str {
        let pending = self.agent.detail.pending.as_ref();
        pending.map_or("", |p| &p.summary)
    }

    /// How a command names it: `fix/api`, or a chat's id.
    fn target(&self) -> String {
        match &self.of {
            Target::Member(task, member) => task.member_label(member),
            _ => self.agent.id.clone(),
        }
    }

    /// How a message to the user names it: `'fix/api'`, `chat 'debug' (c-…)`.
    fn name(&self) -> String {
        match &self.of {
            Target::Chat(chat, _) => format!("chat {}", chat::describe(chat)),
            _ => format!("'{}'", self.target()),
        }
    }
}

/// `tam ask list`: the one that waits the longest first.
pub async fn list(json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let asking = asking(&mut client).await?;
    if json {
        let asks = asking.iter().map(schema::AskView::new).collect();
        return print_json(&schema::Asks {
            schema_version: SCHEMA_VERSION,
            asks,
        });
    }
    if asking.is_empty() {
        println!("No agent waits for the answer to a question.");
        return Ok(());
    }
    let mut rows = vec![["ID", "FROM", "SINCE", "QUESTION"].map(String::from)];
    for a in &asking {
        let from = match &a.of {
            Target::Chat(chat, _) if chat.label() != chat.id => {
                format!("{} ({})", chat.label(), chat.id)
            }
            _ => a.target(),
        };
        let theirs = match a.agent.detail.with_supervisor {
            true => "supervisor · ",
            false => "",
        };
        rows.push([
            a.questions().map_or("-", |(id, _)| id).to_string(),
            from,
            format_age(a.agent.state_since),
            format!("{theirs}{}", cut(a.summary())),
        ]);
    }
    for line in ps::table(&rows, [false, false, true, false]) {
        println!("{line}");
    }
    println!();
    println!("tam ask read ID shows one with its options, and how to answer it.");
    if asking.iter().any(|a| a.questions().is_none()) {
        println!("Without an ID, it takes the answer in its terminal only: tam attach FROM.");
    }
    if asking.iter().any(|a| a.agent.detail.with_supervisor) {
        println!("supervisor: the agent that supervises its project answers it, or asks you.");
    }
    Ok(())
}

/// `tam ask read NAME`: what it asks, in full, and how to answer.
pub async fn read(name: &str, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let asking = find(&mut client, name).await?;
    if json {
        return print_json(&schema::AskDoc {
            schema_version: SCHEMA_VERSION,
            ask: schema::AskView::new(&asking),
        });
    }
    let since = asking.agent.state_since.map(ago);
    let since = since.map_or(String::new(), |since| format!(", {since}"));
    match asking.questions() {
        Some((id, questions)) => {
            println!("{} asks ({id}{since}):\n", asking.name());
            println!("{}\n", answer::questions_text(questions));
            println!("To answer: {}", answer::command(id, questions));
        }
        None => {
            println!("{} asks{since}:\n", asking.name());
            println!("{}\n", asking.summary());
            println!("{}", in_its_terminal(&asking));
        }
    }
    Ok(())
}

/// `tam ask answer NAME ANSWER...`: one per question, in order.
pub async fn answer(name: &str, typed: &[String], json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let asking = find(&mut client, name).await?;
    let Some((id, questions)) = asking.questions() else {
        anyhow::bail!("{}", in_its_terminal(&asking));
    };
    let answers = given(questions, typed)?;
    let answer = AskAnswer::Answers {
        answers: answers.clone(),
    };
    client.answer(&asking.agent.id, id, answer).await?;

    let answered = questions.iter().zip(answers.iter().map(said));
    if json {
        return print_json(&schema::AnswerDoc {
            schema_version: SCHEMA_VERSION,
            ask: id.to_string(),
            of: schema::Subject::of(&asking.of),
            id: asking.agent.id.clone(),
            label: schema::label(&asking.of),
            answers: answered
                .map(|(q, answer)| schema::Answered {
                    question: q.question.clone(),
                    answer,
                })
                .collect(),
        });
    }
    println!("Answered {}:", asking.name());
    for (question, answer) in answered {
        println!("  {} {answer}", question.question);
    }
    Ok(())
}

/// The agents on a question, the one that waits the longest first.
async fn asking(client: &mut Client) -> Result<Vec<Asking>> {
    let agents = client.list_agents().await?;
    let tasks = client.list_tasks().await?;
    let chats = client.list_chats().await?;
    let of = |id: &str| {
        let member = tasks.iter().find_map(|t| Some((t, t.member(id)?)));
        let chat = chats.iter().find(|c| c.id == id);
        match (member, chat) {
            (Some((task, member)), _) => Some(Target::Member(task.clone(), member.clone())),
            (None, Some(chat)) => Some(Target::Chat(chat.clone(), Vec::new())),
            (None, None) => None,
        }
    };
    let mut asking: Vec<Asking> = agents
        .into_iter()
        .filter(|agent| agent.state == AgentState::Question)
        .filter_map(|agent| {
            let of = of(&agent.id)?;
            Some(Asking { agent, of })
        })
        .collect();
    asking.sort_by_key(|a| a.agent.state_since);
    Ok(asking)
}

/// The agent that asks question `name` (its id), or the one `name` names, if
/// it asks something.
async fn find(client: &mut Client, name: &str) -> Result<Asking> {
    let mut all = asking(client).await?;
    let by_id = |a: &Asking| a.questions().is_some_and(|(id, _)| id == name);
    if let Some(at) = all.iter().position(by_id) {
        return Ok(all.swap_remove(at));
    }
    let not_found = |message: String| script::error(ErrorKind::NotFound, message);
    let target = client.resolve_target(name).await.map_err(|e| {
        match name.starts_with("ask-") && script::kind_of(&e) == ErrorKind::NotFound {
            true => not_found(format!(
                "no agent waits on '{name}' any more: it was answered, or another one took its \
                 place (tam ask list)"
            )),
            false => e,
        }
    })?;
    let id = match &target {
        Target::Member(_, member) => &member.id,
        Target::Chat(chat, _) => &chat.id,
        Target::Shell(shell) => return Err(shell::misnamed(shell, "a task member or a chat")),
    };
    if let Some(at) = all.iter().position(|a| a.agent.id == *id) {
        return Ok(all.swap_remove(at));
    }
    let agents = client.list_agents().await?;
    let Some(agent) = agents.into_iter().find(|a| a.id == *id) else {
        return Err(not_found(format!("no agent is running in '{name}'")));
    };
    Err(not_found(match (agent.state, &agent.detail.pending) {
        (AgentState::Blocked, Some(pending)) => format!(
            "'{name}' asks no question: it waits for its user to approve something ({}), in its \
             terminal (tam attach {name})",
            cut(&pending.summary)
        ),
        (state, _) => format!("'{name}' asks no question: it is {state}"),
    }))
}

fn in_its_terminal(asking: &Asking) -> String {
    format!(
        "{} takes the answer in its terminal only: tam attach {}",
        asking.name(),
        asking.target()
    )
}

/// What was `typed`, as answers to `questions`: one each, in order.
fn given(questions: &[AskQuestion], typed: &[String]) -> Result<Vec<QuestionAnswer>> {
    if questions.len() != typed.len() {
        let count = |n: usize, what: &str| match n {
            1 => format!("1 {what}"),
            n => format!("{n} {what}s"),
        };
        anyhow::bail!(
            "{} for {}: give one argument per question, in order, and quote an answer of several \
             words",
            count(typed.len(), "answer"),
            count(questions.len(), "question")
        );
    }
    let pairs = questions.iter().zip(typed);
    pairs
        .map(|(question, typed)| one(question, typed.trim()))
        .collect()
}

/// `typed` as the answer to `question`: an option by its text or, as
/// `tam ask read` numbers them, its number; where it takes several, several of
/// them separated by commas, then more in one's own words; else one's own
/// words.
fn one(question: &AskQuestion, typed: &str) -> Result<QuestionAnswer> {
    if typed.is_empty() {
        anyhow::bail!("no answer to '{}'", question.question);
    }
    let options = |chosen: Vec<String>| QuestionAnswer {
        chosen,
        other: None,
    };
    if let Some(label) = option(question, typed)? {
        return Ok(options(vec![label]));
    }
    let mut labels: Vec<String> = Vec::new();
    let mut rest = Some(typed);
    while let Some(text) = rest {
        let (part, after) = match text.split_once(',') {
            Some((part, after)) => (part, Some(after)),
            None => (text, None),
        };
        match option(question, part.trim()) {
            Ok(Some(label)) if labels.contains(&label) => {}
            Ok(Some(label)) => labels.push(label),
            Err(e) if question.multi_select => return Err(e),
            _ => break,
        }
        rest = after;
    }
    let own = rest.map(str::trim).filter(|own| !own.is_empty());
    match (own, labels.len()) {
        _ if question.multi_select => Ok(QuestionAnswer {
            chosen: labels,
            other: own.map(str::to_string),
        }),
        (Some(_), _) => Ok(QuestionAnswer {
            chosen: Vec::new(),
            other: Some(typed.to_string()),
        }),
        (None, 1) => Ok(options(labels)),
        (None, _) => anyhow::bail!("'{}' takes one answer", question.question),
    }
}

/// The option of `question` that `typed` names, if it does. Where options go
/// by number, one that names none is a mistake, not an answer in one's own
/// words.
fn option(question: &AskQuestion, typed: &str) -> Result<Option<String>> {
    let labels = || question.options.iter().map(|o| &o.label);
    if let Some(label) = labels().find(|l| l.trim().to_lowercase() == typed.to_lowercase()) {
        return Ok(Some(label.clone()));
    }
    let number = typed.parse::<usize>().ok();
    let Some(number) = number.filter(|_| answer::numbered(question) && labels().len() > 0) else {
        return Ok(None);
    };
    match number.checked_sub(1).and_then(|at| labels().nth(at)) {
        Some(label) => Ok(Some(label.clone())),
        None => anyhow::bail!(
            "'{}' has no option {number} (1 to {}): to answer with that number, say it in words",
            question.question,
            labels().len()
        ),
    }
}

/// An answer as the agent gets it.
fn said(answer: &QuestionAnswer) -> String {
    let chosen = answer.chosen.iter().map(String::as_str);
    let parts: Vec<&str> = chosen.chain(answer.other.as_deref()).collect();
    parts.join(", ")
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(LISTED_LEN) {
        None => text.to_string(),
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
    }
}

fn print_json(doc: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(doc)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tam_proto::AskOption;

    fn question(options: &[&str], multi_select: bool) -> AskQuestion {
        let option = |label: &&str| AskOption {
            label: label.to_string(),
            description: None,
        };
        AskQuestion {
            question: "Which?".into(),
            header: None,
            options: options.iter().map(option).collect(),
            multi_select,
        }
    }

    /// What the agent gets for `typed`, `(own words)` in parentheses; or the
    /// error.
    fn answered(question: &AskQuestion, typed: &str) -> String {
        match one(question, typed) {
            Ok(answer) => {
                let own = answer.other.iter().map(|o| format!("({o})"));
                let parts: Vec<String> = answer.chosen.iter().cloned().chain(own).collect();
                parts.join(" + ")
            }
            Err(e) => format!("{e}"),
        }
    }

    #[test]
    fn an_answer_names_an_option_or_is_in_ones_own_words() {
        let q = question(&["Postgres", "SQLite, in memory"], false);
        for (typed, answer) in [
            ("Postgres", "Postgres"),
            ("postgres", "Postgres"),
            ("1", "Postgres"),
            ("2", "SQLite, in memory"),
            ("sqlite, in memory", "SQLite, in memory"),
            ("SQLite", "(SQLite)"),
            ("neither: MySQL, as in prod", "(neither: MySQL, as in prod)"),
            // A number before other words names no option: all is as typed.
            ("1, but in a container", "(1, but in a container)"),
            ("5432, as in prod", "(5432, as in prod)"),
            ("1,", "Postgres"),
            ("1,2", "'Which?' takes one answer"),
            ("", "no answer to 'Which?'"),
        ] {
            assert_eq!(answered(&q, typed), answer, "{typed}");
        }
        for typed in ["0", "3", "5432"] {
            let refused = format!("'Which?' has no option {typed} (1 to 2)");
            assert!(answered(&q, typed).starts_with(&refused), "{typed}");
        }
        // No options at all: anything goes.
        assert_eq!(answered(&question(&[], false), "5432"), "(5432)");
    }

    #[test]
    fn options_that_are_numbers_go_by_their_text() {
        let q = question(&["3", "5 (as now)"], false);
        assert_eq!(answered(&q, "3"), "3");
        assert_eq!(answered(&q, "1"), "(1)");
        assert_eq!(answered(&q, "10"), "(10)");
    }

    #[test]
    fn several_options_are_separated_by_commas() {
        let q = question(&["lint", "test", "docs"], true);
        for (typed, answer) in [
            ("2", "test"),
            ("1,3", "lint + docs"),
            ("docs, lint, 3", "docs + lint"),
            (
                "1, 2, and the build, if it is quick",
                "lint + test + (and the build, if it is quick)",
            ),
            ("all but docs, 1", "(all but docs, 1)"),
            ("1,", "lint"),
            (
                "1,9",
                "'Which?' has no option 9 (1 to 3): to answer with that number, say it in words",
            ),
        ] {
            assert_eq!(answered(&q, typed), answer, "{typed}");
        }
    }

    #[test]
    fn each_question_has_its_answer() {
        let two = [
            question(&["a", "b"], false),
            question(&["lint", "test"], true),
        ];
        let typed = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let answers = given(&two, &typed(&["2", " 1,2 "])).unwrap();
        assert_eq!(
            answers.iter().map(said).collect::<Vec<_>>(),
            ["b", "lint, test"]
        );
        let short = given(&two, &typed(&["2"])).unwrap_err().to_string();
        assert!(short.starts_with("1 answer for 2 questions: "), "{short}");
        let long = given(&two[..1], &typed(&["use", "the", "second"]));
        let long = long.unwrap_err().to_string();
        assert!(long.starts_with("3 answers for 1 question: "), "{long}");
    }
}
