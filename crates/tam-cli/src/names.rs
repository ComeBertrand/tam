//! A name for a task made without one (`tam new` with no NAME, the
//! dashboard's `n` with an empty name): an adjective and the surname of a
//! pioneer of computing or science, `bold-ritchie`, as Claude Code names
//! its branches. It is the branch's name too: one that no task, branch or
//! worktree directory of the repositories has.

use std::collections::HashSet;
use std::path::PathBuf;

use tam_worktree::config::Config;

const ADJECTIVES: &[&str] = &[
    "able", "agile", "amber", "ample", "apt", "ardent", "astute", "avid", "balmy", "blithe",
    "bold", "brave", "breezy", "bright", "brisk", "calm", "candid", "cheery", "civil", "clever",
    "cosmic", "cozy", "crisp", "curious", "dapper", "daring", "deft", "eager", "earnest", "elated",
    "epic", "exact", "fair", "fearless", "festive", "fleet", "fond", "frank", "fresh", "gallant",
    "gentle", "giddy", "glad", "golden", "grand", "happy", "hardy", "hearty", "honest", "humble",
    "jolly", "jovial", "keen", "kind", "lively", "lucid", "lucky", "mellow", "merry", "mighty",
    "modest", "neat", "nimble", "noble", "patient", "peppy", "plucky", "polite", "proud", "quick",
    "quiet", "quirky", "radiant", "rapid", "ready", "regal", "robust", "rosy", "sharp", "shiny",
    "sleek", "smart", "snappy", "snug", "solid", "spry", "steady", "stellar", "sturdy", "sunny",
    "swift", "tidy", "tranquil", "trusty", "upbeat", "vivid", "warm", "wise", "witty", "zesty",
    "zippy",
];

const SURNAMES: &[&str] = &[
    "adleman",
    "allen",
    "archimedes",
    "babbage",
    "backus",
    "bartik",
    "bohr",
    "boole",
    "borg",
    "cantor",
    "cerf",
    "church",
    "codd",
    "conway",
    "cook",
    "curie",
    "curry",
    "darwin",
    "diffie",
    "dijkstra",
    "dirac",
    "engelbart",
    "erdos",
    "estrin",
    "euclid",
    "euler",
    "faraday",
    "fermat",
    "fermi",
    "feynman",
    "fourier",
    "franklin",
    "galileo",
    "galois",
    "gauss",
    "godel",
    "goldberg",
    "hamilton",
    "hamming",
    "hawking",
    "hellman",
    "hilbert",
    "hoare",
    "hopper",
    "huffman",
    "hypatia",
    "jackson",
    "johnson",
    "kahn",
    "karp",
    "kay",
    "kepler",
    "kernighan",
    "knuth",
    "kolmogorov",
    "lamarr",
    "lamport",
    "laplace",
    "leibniz",
    "liskov",
    "lovelace",
    "markov",
    "maxwell",
    "mccarthy",
    "mcclintock",
    "meitner",
    "milner",
    "minsky",
    "napier",
    "nash",
    "neumann",
    "newton",
    "noether",
    "pascal",
    "perlman",
    "pike",
    "planck",
    "ramanujan",
    "riemann",
    "ritchie",
    "rivest",
    "sagan",
    "shamir",
    "shannon",
    "steele",
    "sutherland",
    "tarjan",
    "tesla",
    "thompson",
    "torvalds",
    "turing",
    "vaughan",
    "wilkes",
    "wing",
    "wirth",
    "wozniak",
    "yao",
    "zuse",
];

/// A name for a new task in the repositories `roots` (main checkouts) for
/// which `tasks` (whether a task has it) is false, and that is no branch of
/// those repositories nor a worktree directory of theirs (see [`taken_in`]).
pub fn for_task(roots: &[PathBuf], config: &Config, tasks: impl Fn(&str) -> bool) -> String {
    let in_repos = taken_in(roots, config);
    generate(|name| tasks(name) || in_repos(name))
}

/// Whether a name is taken in the repositories `roots`: a branch of theirs
/// or of their remotes (it would be checked out rather than made: maybe
/// what a dropped task left), or a worktree directory where the config puts
/// one. A repository git cannot list has no branches here.
fn taken_in<'a>(roots: &'a [PathBuf], config: &'a Config) -> impl Fn(&str) -> bool + 'a {
    let branches: HashSet<String> = roots
        .iter()
        .flat_map(|root| tam_worktree::git::branch_names(root).unwrap_or_default())
        .collect();
    move |name| {
        branches.contains(name)
            || roots.iter().any(|root| {
                tam_worktree::worktree::target_dir(config, root, name)
                    .symlink_metadata()
                    .is_ok()
            })
    }
}

/// `<adjective>-<surname>` for which `taken` is false; once a hundred in a
/// row are taken, one of them with the first free number after it.
pub fn generate(taken: impl Fn(&str) -> bool) -> String {
    let pick =
        |words: &[&'static str]| words[tam_daemon::ledger::random_u32() as usize % words.len()];
    let candidate = || format!("{}-{}", pick(ADJECTIVES), pick(SURNAMES));
    if let Some(name) = (0..100).map(|_| candidate()).find(|name| !taken(name)) {
        return name;
    }
    let base = candidate();
    (2u32..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken(name))
        .expect("a free number")
}

/// Whether `name` has the shape of a generated one, without a number.
#[cfg(test)]
pub fn is_generated(name: &str) -> bool {
    name.split_once('-').is_some_and(|(adjective, surname)| {
        ADJECTIVES.contains(&adjective) && SURNAMES.contains(&surname)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_make_branch_names() {
        for words in [ADJECTIVES, SURNAMES] {
            assert!(words.len() >= 90, "{}", words.len());
            let unique: HashSet<_> = words.iter().collect();
            assert_eq!(unique.len(), words.len(), "a word twice");
            for word in words {
                assert!(
                    !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase()),
                    "{word}"
                );
            }
        }
    }

    #[test]
    fn a_generated_name_is_not_taken() {
        for _ in 0..200 {
            let name = generate(|name| name.starts_with('b'));
            assert!(is_generated(&name), "{name}");
            assert!(!name.starts_with('b'), "{name}");
        }
        // Every name of two words taken: one with a number.
        let name = generate(|name| name.split('-').count() == 2);
        assert!(
            name.ends_with("-2") && is_generated(&name[..name.len() - 2]),
            "{name}"
        );
        let name = generate(|name| !name.ends_with("-3"));
        assert!(name.ends_with("-3"), "{name}");
    }

    #[test]
    fn a_branch_or_a_worktree_directory_takes_a_name() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("api");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = tam_worktree::git::command()
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        git(&["branch", "bold-ritchie"]);
        let config = Config {
            worktree_root: tmp.path().join("wt"),
            ..Config::default()
        };
        std::fs::create_dir_all(tmp.path().join("wt/api--calm-turing")).unwrap();

        let roots = [repo];
        let taken = taken_in(&roots, &config);
        assert!(taken("bold-ritchie"), "a branch");
        assert!(taken("calm-turing"), "a worktree directory");
        assert!(taken("main"));
        assert!(!taken("keen-knuth"));
        let name = for_task(&roots, &config, |name| name == "keen-knuth");
        assert!(!["bold-ritchie", "calm-turing", "keen-knuth"].contains(&name.as_str()));
    }
}
