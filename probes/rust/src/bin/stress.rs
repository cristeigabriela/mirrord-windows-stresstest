//! stress <threads> <children> <depth>: many threads plus a run of children, some nested.
//!
//! Presses on: thread creation (DLL thread attach) at the same time as short-lived children
//! that exit mid-handshake, and nested children like a build tool's process tree. Child i is
//! `quick.exe` (i % 3 == 0), `cmd /c echo leaf` (i % 3 == 1), or a nested `stress 4 2 <depth-1>`
//! (i % 3 == 2, while depth > 0; a `cmd` leaf otherwise).
//! Pass: every child exits 0, every `cmd` leaf prints `leaf`, every nested stress prints its
//! own `ok stress` line, and the threads' results sum exactly to 0 + 1 + ... + (threads - 1).

use std::{process::Command, thread};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, fail, last_line, ok, run_command, self_exe, setup_error, sibling,
    start,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

const NESTED_THREADS: usize = 4;
const NESTED_CHILDREN: usize = 2;

fn main() {
    let mut args = start("stress");
    let threads: usize = args.positional(32);
    let children: usize = args.positional(8);
    let depth: usize = args.positional(1);
    args.finish();

    // Started before the children so thread attach overlaps the spawns.
    let handles: Vec<_> = (0..threads)
        .map(|index| {
            thread::Builder::new()
                .spawn(move || {
                    // A real call per thread, so each one does work under the layer.
                    let _ = unsafe { GetTickCount64() };
                    index
                })
                .unwrap_or_else(|error| setup_error(format!("thread {index}: {error}")))
        })
        .collect();

    let quick = sibling("quick");
    for index in 0..children {
        let deadline = Deadline::after(CHILD_TIMEOUT);
        let (mut command, expect) = match index % 3 {
            0 => (Command::new(&quick), None),
            2 if depth > 0 => {
                let mut command = Command::new(self_exe());
                command.args([
                    NESTED_THREADS.to_string(),
                    NESTED_CHILDREN.to_string(),
                    (depth - 1).to_string(),
                ]);
                let line = format!(
                    "ok stress threads={NESTED_THREADS} children={NESTED_CHILDREN} depth={}",
                    depth - 1
                );
                (command, Some(line))
            }
            _ => {
                let mut command = Command::new("cmd");
                command.args(["/c", "echo leaf"]);
                (command, Some("leaf".to_owned()))
            }
        };
        let finished = run_command(&mut command, deadline)
            .unwrap_or_else(|error| fail(format!("child {index}: {error}")));
        if finished.code != 0 {
            fail(format!(
                "child {index} {command:?} exited {} (0x{:08X}), expected 0",
                finished.code, finished.code
            ));
        }
        if let Some(expected) = expect {
            let last = last_line(&finished.stdout);
            if last != expected {
                fail(format!(
                    "child {index} {command:?}: last line {last:?}, expected {expected:?}"
                ));
            }
        }
    }

    let mut total = 0usize;
    for (index, handle) in handles.into_iter().enumerate() {
        total += handle
            .join()
            .unwrap_or_else(|_| fail(format!("thread {index} panicked")));
    }
    let expected = threads * threads.saturating_sub(1) / 2;
    if total != expected {
        fail(format!("thread sum {total}, expected {expected}"));
    }
    ok(format!(
        "threads={threads} children={children} depth={depth}"
    ));
}
