//! suspended [--marker FILE] [--root DIR] [--hold-ms H]: a child created with CREATE_SUSPENDED.
//!
//! Presses on: the contract a hooked CreateProcess must keep for suspended children, the way
//! Detours, sandboxes and job-assigning launchers create them. The child is this exe in
//! `--append` mode, which appends `ran` to the marker file and exits.
//! Pass:
//! - the child has not run before `ResumeThread` (no marker after H ms, default 2000)
//! - `ResumeThread` returns 1: the caller's one suspension is intact
//! - the child exits 0 and ran exactly once
//!
//! FILE defaults to DIR/suspended-<pid>.marker (DIR defaults to the current folder), and is
//! removed on success.

use std::{fs, io::Write, os::windows::io::AsRawHandle, path::PathBuf};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, RawSpawn, StartState, Stdout, create_process, fail, ok, self_exe,
    setup_error, start, wait_process,
};
use windows_sys::Win32::{Foundation::HANDLE, System::Threading::ResumeThread};

fn runs(marker: &PathBuf) -> usize {
    fs::read_to_string(marker)
        .map(|text| text.lines().filter(|line| line.trim() == "ran").count())
        .unwrap_or(0)
}

fn main() {
    let mut args = start("suspended");
    if let Some(marker) = args.optional::<PathBuf>("--append") {
        args.finish();
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&marker)
            .and_then(|mut file| file.write_all(b"ran\n"))
            .unwrap_or_else(|error| {
                setup_error(format!("append to {}: {error}", marker.display()))
            });
        std::process::exit(0);
    }
    let root: PathBuf = args.value("--root", PathBuf::from("."));
    let marker: PathBuf = args.value(
        "--marker",
        root.join(format!("suspended-{}.marker", std::process::id())),
    );
    let hold_ms: u64 = args.value("--hold-ms", 2000);
    args.finish();
    let _ = fs::remove_file(&marker);

    let command_line = format!(
        "\"{}\" --append \"{}\"",
        self_exe().display(),
        marker.display()
    );
    let child = create_process(&RawSpawn {
        command_line: &command_line,
        environment: None,
        start: StartState::Suspended,
        stdout: Stdout::Inherit,
    })
    .unwrap_or_else(|error| setup_error(format!("CreateProcessW `{command_line}`: {error}")));

    // A child wrongly left running would exit inside this window; a suspended one cannot.
    let hold = Deadline::after(std::time::Duration::from_millis(hold_ms));
    if let Some(code) = wait_process(child.process.as_raw_handle(), hold) {
        fail(format!(
            "the child exited ({code}) before ResumeThread: it was not suspended"
        ));
    }
    let early = runs(&marker);
    if early != 0 {
        fail(format!("the child ran {early} time(s) before ResumeThread"));
    }

    let previous = unsafe { ResumeThread(child.thread.as_raw_handle() as HANDLE) };
    if previous != 1 {
        let _ = child.wait(Deadline::after(CHILD_TIMEOUT));
        fail(format!(
            "ResumeThread returned {previous}, expected 1 (the caller's single suspension)"
        ));
    }
    let code = child
        .wait(Deadline::after(CHILD_TIMEOUT))
        .unwrap_or_else(|error| fail(error));
    let total = runs(&marker);
    if code != 0 || total != 1 {
        fail(format!(
            "the child exited {code} and ran {total} time(s), expected 0 and once"
        ));
    }
    let _ = fs::remove_file(&marker);
    ok(format!("pid={}", child.pid));
}
