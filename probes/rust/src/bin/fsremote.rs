//! fsremote --dir <path> --run <id> --expect <remote|local|absent> [--write | --write-only] [--skip-list]
//!
//! Presses on: mirrord's file routing in cluster mode. `<path>` is a rooted path such as
//! `/mwst/<id>`: Windows resolves it on the current drive, and mirrord drops the drive and
//! maps it to the pod's `/mwst/<id>`. The harness seeds `marker.txt` differently on each side,
//! so its content proves which side a read hit.
//!
//! With `remote` or `local`:
//! - `marker.txt` holds exactly `<expect>:<id>` (a trailing newline is allowed)
//! - `list/` holds exactly `a.txt b.txt c.txt` (left out with `--skip-list`, so a broken
//!   directory listing doesn't hide the checks after it; the harness runs it on its own)
//! - the metadata length of `marker.txt` matches its content
//! - 32 threads x 20 reads in parallel all return the same content
//! - with `--write`: write `written.txt` = `written:<id>`, read it back, rename it to
//!   `renamed.txt`, read it again, and leave it for the harness to find
//! - with `--write-only`: write `written.txt` = `written:<id>` and stop. Where it landed is the
//!   harness's check (today mirrord on Windows writes locally, so a read-back would miss it)
//!
//! With `absent`: opening `marker.txt` and listing `list/` both fail with NotFound. This is how
//! the harness proves a path that exists only on the pod is unreachable under a local rule.
//!
//! Pass: `ok fsremote side=<expect>`.

use std::{collections::BTreeSet, fs, io::ErrorKind, thread};

use mwst_probes::{fail, ok, setup_error, start};

const READERS: usize = 32;
const READS_PER_READER: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Write {
    None,
    RoundTrip,
    Only,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    Check,
    Skip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Remote,
    Local,
    Absent,
}

impl Side {
    fn parse(raw: &str) -> Self {
        match raw {
            "remote" => Self::Remote,
            "local" => Self::Local,
            "absent" => Self::Absent,
            other => setup_error(format!(
                "--expect must be remote, local or absent, not `{other}`"
            )),
        }
    }
}

/// Joins with the separator `dir` already uses, so the probe sends the layer the path shape
/// the caller chose instead of a mixed `/mwst/x\marker.txt`.
fn join(dir: &str, name: &str) -> String {
    let separator = if dir.contains('\\') { '\\' } else { '/' };
    let trimmed = dir.trim_end_matches(['/', '\\']);
    format!("{trimmed}{separator}{name}")
}

fn read_text(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| fail(format!("read {path}: {error}")))
}

fn expect_not_found(what: &str, path: &str, result: std::io::Result<String>) {
    match result {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => fail(format!(
            "{what} {path}: expected NotFound, got {error} ({:?})",
            error.kind()
        )),
        Ok(seen) => fail(format!(
            "{what} {path}: expected NotFound, but it succeeded and saw {seen:?}"
        )),
    }
}

fn check_absent(dir: &str) {
    let marker = join(dir, "marker.txt");
    expect_not_found("open", &marker, fs::read_to_string(&marker));
    let list = join(dir, "list");
    let listing = fs::read_dir(&list).map(|entries| {
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    });
    expect_not_found("list", &list, listing);
}

fn check_listing(dir: &str) {
    let list = join(dir, "list");
    let names: BTreeSet<String> = fs::read_dir(&list)
        .unwrap_or_else(|error| fail(format!("list {list}: {error}")))
        .map(|entry| match entry {
            Ok(entry) => entry.file_name().to_string_lossy().into_owned(),
            Err(error) => fail(format!("list {list} entry: {error}")),
        })
        .collect();
    let expected_names: BTreeSet<String> = ["a.txt", "b.txt", "c.txt"].map(str::to_owned).into();
    if names != expected_names {
        fail(format!(
            "{list} lists {names:?}, expected {expected_names:?}"
        ));
    }
}

fn check_present(dir: &str, run: &str, side: &str, listing: Listing, write: Write) {
    let marker = join(dir, "marker.txt");
    let content = read_text(&marker);
    let expected = format!("{side}:{run}");
    if content.trim_end_matches(['\r', '\n']) != expected {
        fail(format!("{marker} holds {content:?}, expected {expected:?}"));
    }

    if listing == Listing::Check {
        check_listing(dir);
    }

    let length = fs::metadata(&marker)
        .unwrap_or_else(|error| fail(format!("metadata {marker}: {error}")))
        .len();
    if length != content.len() as u64 {
        fail(format!(
            "metadata of {marker} says {length} bytes, but a read returned {}",
            content.len()
        ));
    }

    let mismatches: Vec<String> = thread::scope(|scope| {
        let handles: Vec<_> = (0..READERS)
            .map(|reader| {
                let (marker, content) = (&marker, &content);
                scope.spawn(move || {
                    (0..READS_PER_READER).find_map(|turn| match fs::read_to_string(marker) {
                        Ok(seen) if seen == *content => None,
                        Ok(seen) => Some(format!("reader {reader} turn {turn} saw {seen:?}")),
                        Err(error) => Some(format!("reader {reader} turn {turn}: {error}")),
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Some("reader panicked".to_owned()))
            })
            .collect()
    });
    if !mismatches.is_empty() {
        fail(format!(
            "{} of {READERS} parallel readers disagreed with {content:?}: {}",
            mismatches.len(),
            mismatches
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }

    if write == Write::None {
        return;
    }
    let written = join(dir, "written.txt");
    let payload = format!("written:{run}");
    fs::write(&written, &payload).unwrap_or_else(|error| fail(format!("write {written}: {error}")));
    if write == Write::RoundTrip {
        let renamed = join(dir, "renamed.txt");
        let seen = read_text(&written);
        if seen != payload {
            fail(format!(
                "{written} reads back {seen:?}, expected {payload:?}"
            ));
        }
        fs::rename(&written, &renamed)
            .unwrap_or_else(|error| fail(format!("rename {written} to {renamed}: {error}")));
        let seen = read_text(&renamed);
        if seen != payload {
            fail(format!(
                "{renamed} reads back {seen:?}, expected {payload:?}"
            ));
        }
    }
}

fn main() {
    let mut args = start("fsremote");
    let dir: String = args.required("--dir");
    let run: String = args.required("--run");
    let side_name: String = args.required("--expect");
    let write = match (args.flag("--write"), args.flag("--write-only")) {
        (false, false) => Write::None,
        (true, false) => Write::RoundTrip,
        (false, true) => Write::Only,
        (true, true) => setup_error("--write and --write-only are exclusive"),
    };
    let listing = if args.flag("--skip-list") {
        Listing::Skip
    } else {
        Listing::Check
    };
    args.finish();

    match Side::parse(&side_name) {
        Side::Absent if write != Write::None => {
            setup_error("--write and --write-only are not allowed with --expect absent")
        }
        Side::Absent => check_absent(&dir),
        Side::Remote | Side::Local => check_present(&dir, &run, &side_name, listing, write),
    }
    ok(format!("side={side_name}"));
}
