//! exitcode --code N [--via-child]: exits with N; with `--via-child`, starts `quick N` and
//! exits with the child's code.
//!
//! Presses on: exit code propagation, through mirrord itself and, with `--via-child`, through
//! the CreateProcess hook too. N is a u32, so NTSTATUS-sized values like 3221225477 work.
//! Pass: the harness sees exit code N. Prints `exitcode code=N` (and `child=M`), no `ok`
//! line, since the exit code is usually not 0.

use std::process::Command;

use mwst_probes::{CHILD_TIMEOUT, Deadline, line, setup_error, sibling, start, wait_child};

fn main() {
    let mut args = start("exitcode");
    let code: u32 = args.required("--code");
    let via_child = args.flag("--via-child");
    args.finish();

    if !via_child {
        line(format!("exitcode code={code}"));
        std::process::exit(code as i32);
    }

    let mut child = Command::new(sibling("quick"))
        .arg(code.to_string())
        .spawn()
        .unwrap_or_else(|error| setup_error(format!("spawn quick: {error}")));
    let child_code = wait_child(&mut child, Deadline::after(CHILD_TIMEOUT))
        .unwrap_or_else(|error| setup_error(error));
    line(format!("exitcode code={code} child={child_code}"));
    std::process::exit(child_code as i32);
}
