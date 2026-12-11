//! suspendpid [--hold-s 35] [--root DIR]: a child held suspended past mirrord's readiness wait.
//!
//! Presses on: the CreateProcess hook's wait for a child to become ready, when the caller
//! keeps the child suspended longer than that wait (about 30 s). The child is this exe in
//! `--append` mode: it appends `ran` to a marker file and exits 0.
//!
//! The probe creates the child with CREATE_SUSPENDED, holds it `--hold-s` seconds in all
//! (counted from just before `CreateProcessW`, which may itself block), then resumes it.
//! It reports what happened instead of judging it; the harness decides what a given mirrord
//! version should do (today mirrord may write a "slow to start" note, a `*.report.txt`):
//! - `metric create_return_ms`: how long `CreateProcessW` took to return
//! - `metric ran_before_resume`: 1 when the child ran while it should have been suspended
//! - `metric resume_previous`: what `ResumeThread` returned (1 is the caller's own suspension)
//! - `metric after_resume_ms`: from `ResumeThread` to the child's exit
//!
//! Pass: the child ran exactly once and exited 0.
//! Prints `ok suspendpid pid=<n> resume_previous=<n> ran_before_resume=<0|1>`.
//!
//! FILE is DIR/suspendpid-<pid>.marker (DIR defaults to the current folder), removed on success.

use std::{
    fs,
    io::Write,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, RawSpawn, StartState, Stdout, create_process, fail, metric, ok,
    self_exe, setup_error, start, wait_process,
};
use windows_sys::Win32::{Foundation::HANDLE, System::Threading::ResumeThread};

fn runs(marker: &Path) -> usize {
    fs::read_to_string(marker)
        .map(|text| text.lines().filter(|line| line.trim() == "ran").count())
        .unwrap_or(0)
}

fn main() {
    let mut args = start("suspendpid");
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
    let hold_s: u64 = args.value("--hold-s", 35);
    args.finish();
    let marker = root.join(format!("suspendpid-{}.marker", std::process::id()));
    let _ = fs::remove_file(&marker);

    let command_line = format!(
        "\"{}\" --append \"{}\"",
        self_exe().display(),
        marker.display()
    );
    let started = Instant::now();
    let child = create_process(&RawSpawn {
        command_line: &command_line,
        environment: None,
        start: StartState::Suspended,
        stdout: Stdout::Inherit,
    })
    .unwrap_or_else(|error| setup_error(format!("CreateProcessW `{command_line}`: {error}")));
    let create_return_ms = started.elapsed().as_millis() as u64;
    metric("create_return_ms", create_return_ms);

    // Hold what is left of the hold on the child's handle: a suspended child cannot exit, so
    // this wait times out unless something resumed it.
    let hold = Duration::from_secs(hold_s).saturating_sub(started.elapsed());
    let exited_early = wait_process(child.process.as_raw_handle(), Deadline::after(hold));
    let ran_before_resume = runs(&marker);
    metric("held_ms", started.elapsed().as_millis() as u64);
    metric("ran_before_resume", u64::from(ran_before_resume > 0));

    let resumed = Instant::now();
    let previous = unsafe { ResumeThread(child.thread.as_raw_handle() as HANDLE) };
    metric("resume_previous", u64::from(previous));
    let code = match exited_early {
        Some(code) => code,
        None => child
            .wait(Deadline::after(CHILD_TIMEOUT))
            .unwrap_or_else(|error| fail(error)),
    };
    metric("after_resume_ms", resumed.elapsed().as_millis() as u64);

    let total = runs(&marker);
    if code != 0 || total != 1 {
        fail(format!(
            "the child exited {code} (0x{code:08X}) and ran {total} time(s), expected 0 and once \
             (ran before resume: {ran_before_resume}, ResumeThread returned {previous})"
        ));
    }
    let _ = fs::remove_file(&marker);
    ok(format!(
        "pid={} resume_previous={previous} ran_before_resume={}",
        child.pid,
        u8::from(ran_before_resume > 0)
    ))
}
