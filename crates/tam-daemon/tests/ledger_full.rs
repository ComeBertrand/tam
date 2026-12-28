//! A ledger append that fails halfway (a full disk) leaves the file as it
//! was: the next event is not written on the end of a partial line (#113).
//! One test per file: it limits the size of the files its process writes.

use std::path::Path;

use tam_daemon::ledger::Ledger;
use tam_proto::NewMember;

/// Have writes past `limit` bytes of a file fail (`None`: no limit), after
/// writing what fits.
fn limit_file_size(limit: Option<u64>) {
    // SAFETY: plain libc calls on a local struct.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let mut rlimit = std::mem::zeroed::<libc::rlimit>();
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut rlimit), 0);
        rlimit.rlim_cur = limit.map_or(rlimit.rlim_max, |l| l as libc::rlim_t);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &rlimit), 0);
    }
}

fn member(name: &str) -> NewMember {
    NewMember {
        repo_root: "/src/app".into(),
        branch: name.into(),
        dir: Path::new("/w").join(name),
    }
}

#[test]
fn a_failed_append_leaves_the_ledger_as_it_was() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ledger.jsonl");
    let (mut ledger, _) = Ledger::open(&path).unwrap();
    ledger.create_task("before", &[member("before")]).unwrap();
    let before = std::fs::read(&path).unwrap();

    limit_file_size(Some(before.len() as u64 + 20));
    let failed = ledger.create_task("full", &[member("full")]);
    limit_file_size(None);
    assert!(failed.is_err());
    assert!(ledger.task("full").is_none());
    assert_eq!(
        String::from_utf8_lossy(&std::fs::read(&path).unwrap()),
        String::from_utf8_lossy(&before)
    );

    ledger.create_task("after", &[member("after")]).unwrap();
    drop(ledger);
    let (ledger, report) = Ledger::open(&path).unwrap();
    assert!(report.malformed.is_empty(), "{:?}", report.malformed);
    let names: Vec<String> = ledger.tasks().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["after", "before"]);
}
