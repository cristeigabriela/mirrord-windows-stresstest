//! burst --count N --parallel P: N short-lived children, at most P at a time.
//!
//! Presses on: many processes starting and exiting close together, each going through the
//! CreateProcess hook and the layer's startup. Child i is `quick.exe <i % 7>`, and every 5th
//! is `cmd /c exit <i % 7>` instead, so a lost or swapped exit code shows.
//! Pass: every child exits with exactly its expected code.

use std::{
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Instant,
};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, fail, metric, ok, percentile, setup_error, sibling, start, wait_child,
};

/// Exit codes cycle through 0..7, so neighbors expect different codes.
const CODE_CYCLE: usize = 7;
/// Every this-many-th child runs through `cmd /c exit` instead of `quick.exe`.
const CMD_EVERY: usize = 5;

fn main() {
    let mut args = start("burst");
    let count: usize = args.value("--count", 60);
    let parallel: usize = args.value("--parallel", 8);
    args.finish();
    if parallel == 0 {
        setup_error("--parallel must be at least 1");
    }

    let quick = sibling("quick");
    let next = AtomicUsize::new(0);
    let durations_ms = Mutex::new(Vec::with_capacity(count));
    let failures = Mutex::new(Vec::new());

    thread::scope(|scope| {
        for _ in 0..parallel.min(count.max(1)) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    let expected = (index % CODE_CYCLE) as u32;
                    let mut command = if (index + 1).is_multiple_of(CMD_EVERY) {
                        let mut command = Command::new("cmd");
                        command.args(["/c", "exit", &expected.to_string()]);
                        command
                    } else {
                        let mut command = Command::new(&quick);
                        command.arg(expected.to_string());
                        command
                    };
                    let started = Instant::now();
                    let result = command
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .spawn()
                        .map_err(|error| format!("spawn: {error}"))
                        .and_then(|mut child| wait_child(&mut child, Deadline::after(CHILD_TIMEOUT)));
                    let elapsed = started.elapsed().as_millis() as u64;
                    match result {
                        Ok(code) if code == expected => durations_ms.lock().unwrap().push(elapsed),
                        Ok(code) => failures.lock().unwrap().push(format!(
                            "child {index} {command:?} exited {code} (0x{code:08X}), expected {expected}"
                        )),
                        Err(error) => failures
                            .lock()
                            .unwrap()
                            .push(format!("child {index} {command:?}: {error}")),
                    }
                }
            });
        }
    });

    let failures = failures.into_inner().unwrap();
    if !failures.is_empty() {
        let shown: Vec<_> = failures.iter().take(5).cloned().collect();
        fail(format!(
            "{} of {count} children failed: {}",
            failures.len(),
            shown.join("; ")
        ));
    }

    let mut durations = durations_ms.into_inner().unwrap();
    metric("spawn_ms_p50", percentile(&mut durations, 50));
    metric("spawn_ms_p95", percentile(&mut durations, 95));
    metric("spawn_ms_max", durations.iter().copied().max().unwrap_or(0));
    ok(format!("count={count}"));
}
