//! tree --depth D --fanout F: a process tree, F children per node, D levels below the root.
//!
//! Presses on: the CreateProcess hook across three spawn shapes, rotated per child:
//! - `std::process::Command` (application name set, quoted command line)
//! - raw `CreateProcessW` with no application name and a bare `tree.exe ...` command line, the
//!   .NET shape, which Windows resolves from the parent's own directory
//! - `cmd /c <self> ...`, so the layer must follow a child it did not start directly
//!
//! Each node starts its children at once, checks each exited 0 and printed its own `ok tree`
//! line, and sums their node counts.
//! Pass: every node's count is exactly sum(F^i, i = 0..=D) for its depth.

use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, RawSpawn, StartState, Stdout, create_process, fail, last_line, metric,
    ok, run_command, self_exe, start,
};

/// The nodes in a full tree: 1 + F + F^2 + ... + F^depth.
fn expected_nodes(depth: u32, fanout: u64) -> u64 {
    (0..=depth).map(|level| fanout.pow(level)).sum()
}

#[derive(Clone, Copy, Debug)]
enum Style {
    Command,
    RawBare,
    ViaCmd,
}

const STYLES: [Style; 3] = [Style::Command, Style::RawBare, Style::ViaCmd];

/// Starts one child of `style` and returns its exit code and stdout.
fn run_child(
    style: Style,
    depth: u32,
    fanout: u64,
    deadline: Deadline,
) -> Result<(u32, String), String> {
    let exe = self_exe();
    let child_args = format!("--depth {depth} --fanout {fanout} --child");
    match style {
        Style::Command => {
            let finished = run_command(Command::new(&exe).args(child_args.split(' ')), deadline)?;
            Ok((finished.code, finished.stdout))
        }
        Style::RawBare => {
            let name = exe
                .file_name()
                .expect("an exe path has a file name")
                .to_string_lossy();
            let command_line = format!("{name} {child_args}");
            let child = create_process(&RawSpawn {
                command_line: &command_line,
                environment: None,
                start: StartState::Running,
                stdout: Stdout::Capture,
            })
            .map_err(|error| format!("CreateProcessW `{command_line}`: {error}"))?;
            let code = child.wait(deadline)?;
            Ok((code, child.stdout()))
        }
        Style::ViaCmd => {
            // `/s` strips only the outer quotes, so a path with spaces still works.
            use std::os::windows::process::CommandExt;
            let line = format!("/d /s /c \"\"{}\" {child_args}\"", exe.display());
            let finished = run_command(Command::new("cmd").raw_arg(line), deadline)?;
            Ok((finished.code, finished.stdout))
        }
    }
}

fn main() {
    let mut args = start("tree");
    let depth: u32 = args.value("--depth", 3);
    let fanout: u64 = args.value("--fanout", 3);
    let is_root = !args.flag("--child");
    args.finish();
    let started = Instant::now();

    let mut nodes = 1u64;
    if depth > 0 {
        let deadline = Deadline::after(CHILD_TIMEOUT + Duration::from_secs(30) * depth);
        let children: Vec<_> = (0..fanout)
            .map(|index| {
                let style = STYLES[index as usize % STYLES.len()];
                (
                    style,
                    thread::spawn(move || run_child(style, depth - 1, fanout, deadline)),
                )
            })
            .collect();

        for (index, (style, handle)) in children.into_iter().enumerate() {
            let (code, stdout) = match handle.join() {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => fail(format!("child {index} ({style:?}): {error}")),
                Err(_) => fail(format!("child {index} ({style:?}): spawn thread panicked")),
            };
            if code != 0 {
                fail(format!(
                    "child {index} ({style:?}) exited {code} (0x{code:08X}), expected 0; stdout: {stdout:?}"
                ));
            }
            let last = last_line(&stdout);
            let count: u64 = last
                .strip_prefix("ok tree nodes=")
                .and_then(|value| value.parse().ok())
                .unwrap_or_else(|| {
                    fail(format!(
                        "child {index} ({style:?}) last line was {last:?}, expected `ok tree nodes=N`"
                    ))
                });
            nodes += count;
        }
    }

    let expected = expected_nodes(depth, fanout);
    if nodes != expected {
        fail(format!(
            "depth {depth} fanout {fanout}: counted {nodes} nodes, expected {expected}"
        ));
    }
    if is_root {
        metric("elapsed_ms", started.elapsed().as_millis() as u64);
    }
    ok(format!("nodes={nodes}"));
}
