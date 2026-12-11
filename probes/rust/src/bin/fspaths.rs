//! fspaths --path P --expect remote:<content>|local:<content>|absent [--cwd DIR] [--path-with-drive]
//!
//! Presses on: Linux-style paths that Windows roots on a drive. A rooted path such as
//! `/mwst/<id>/ro/marker.txt` has no drive, so Windows resolves it on the current directory's
//! drive (`C:\mwst\...` with a CWD on C:). Apps get such paths from the pod's environment
//! (a token file, a mounted secret), and mirrord has to decide where they go.
//! - `--cwd DIR` first moves the current directory (for example to another drive), which
//!   changes the drive the path lands on.
//! - `--path-with-drive` also tries the drive-qualified form (`C:\mwst\...`, on the current
//!   drive) with the same expectation.
//!
//! The harness seeds the file differently on each side, as `fsremote` does: `remote:<id>` on
//! the pod and `local:<id>` here. So the expected content is the whole `--expect` value, side
//! included, and the content alone proves which side a read hit.
//!
//! Pass: each path reads exactly `<side>:<content>` (a trailing newline is allowed), or, with
//! `absent`, fails with NotFound (file or path not found).
//! Prints `ok fspaths expect=<side> paths=<n>`.

use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, Prefix},
};

use mwst_probes::{fail, line, ok, setup_error, start};

enum Expect {
    Content { side: String, content: String },
    Absent,
}

impl Expect {
    fn parse(raw: &str) -> Self {
        match raw.split_once(':') {
            Some((side @ ("remote" | "local"), _)) => Self::Content {
                side: side.to_owned(),
                content: raw.to_owned(),
            },
            None if raw == "absent" => Self::Absent,
            _ => setup_error(format!(
                "--expect must be remote:<content>, local:<content> or absent, not `{raw}`"
            )),
        }
    }

    fn side(&self) -> &str {
        match self {
            Self::Content { side, .. } => side,
            Self::Absent => "absent",
        }
    }
}

/// `P` on the current directory's drive, written with backslashes: `C:\mwst\...`.
fn with_drive(path: &str) -> String {
    if !path.starts_with(['/', '\\']) {
        setup_error(format!(
            "--path-with-drive needs a rooted path without a drive, not `{path}`"
        ));
    }
    let current = std::env::current_dir()
        .unwrap_or_else(|error| setup_error(format!("current_dir: {error}")));
    let drive = match current.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => char::from(letter),
            _ => setup_error(format!(
                "the current directory {} is not on a drive letter",
                current.display()
            )),
        },
        _ => setup_error(format!(
            "the current directory {} has no prefix",
            current.display()
        )),
    };
    format!("{drive}:{}", path.replace('/', "\\"))
}

fn check(path: &str, expect: &Expect) {
    let full = std::path::absolute(Path::new(path))
        .map(|full| full.display().to_string())
        .unwrap_or_else(|error| format!("<{error}>"));
    line(format!("fspaths path={path} full={full}"));
    let result = fs::read_to_string(path);
    match (expect, result) {
        (Expect::Content { content, .. }, Ok(seen)) => {
            if seen.trim_end_matches(['\r', '\n']) != content {
                fail(format!(
                    "{path} (full {full}) holds {seen:?}, expected {content:?}"
                ));
            }
        }
        (Expect::Content { .. }, Err(error)) => fail(format!("read {path} (full {full}): {error}")),
        (Expect::Absent, Err(error)) if error.kind() == ErrorKind::NotFound => {
            line(format!(
                "fspaths path={path} absent os_error={}",
                error.raw_os_error().unwrap_or(0)
            ));
        }
        (Expect::Absent, Err(error)) => fail(format!(
            "{path} (full {full}): expected NotFound, got {error} ({:?})",
            error.kind()
        )),
        (Expect::Absent, Ok(seen)) => fail(format!(
            "{path} (full {full}): expected NotFound, but it read {seen:?}"
        )),
    }
}

fn main() {
    let mut args = start("fspaths");
    let path: String = args.required("--path");
    let expect = Expect::parse(&args.required::<String>("--expect"));
    let cwd: Option<String> = args.optional("--cwd");
    let also_with_drive = args.flag("--path-with-drive");
    args.finish();

    if let Some(cwd) = cwd {
        std::env::set_current_dir(&cwd)
            .unwrap_or_else(|error| setup_error(format!("SetCurrentDirectory({cwd}): {error}")));
    }
    let current = std::env::current_dir()
        .map(|current| current.display().to_string())
        .unwrap_or_else(|error| format!("<{error}>"));
    line(format!("fspaths cwd={current}"));

    let mut paths = vec![path.clone()];
    if also_with_drive {
        paths.push(with_drive(&path));
    }
    for path in &paths {
        check(path, &expect);
    }
    ok(format!("expect={} paths={}", expect.side(), paths.len()))
}
