//! envcheck [--expect NAME=VALUE]... [--absent NAME]... [--child]
//!
//! Presses on: the environment a process sees under mirrord, and its inheritance through the
//! CreateProcess hook. With `--child`, it also starts:
//! - itself, without `--child`, with the same expectations
//! - `cmd /c echo %NAME%` for the first expected name
//!
//! Values should be plain text: `cmd`'s echo would act on characters like `&` or `>`.
//! Pass: every expected variable has its value, every absent one is missing, in this process
//! and in both children.

use std::{os::windows::process::CommandExt, process::Command};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, fail, last_line, ok, run_command, self_exe, setup_error, start,
};

fn main() {
    let mut args = start("envcheck");
    let expects: Vec<(String, String)> = args
        .all("--expect")
        .into_iter()
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if !name.is_empty() => (name.to_owned(), value.to_owned()),
            _ => setup_error(format!("--expect needs NAME=VALUE, not `{pair}`")),
        })
        .collect();
    let absents = args.all("--absent");
    let with_children = args.flag("--child");
    args.finish();

    for (name, value) in &expects {
        match std::env::var(name) {
            Ok(seen) if seen == *value => {}
            Ok(seen) => fail(format!("{name} is {seen:?}, expected {value:?}")),
            Err(error) => fail(format!("{name}: {error}, expected {value:?}")),
        }
    }
    for name in &absents {
        if let Ok(seen) = std::env::var(name) {
            fail(format!("{name} is set to {seen:?}, expected it absent"));
        }
    }

    if with_children {
        let mut command = Command::new(self_exe());
        for (name, value) in &expects {
            command.arg("--expect").arg(format!("{name}={value}"));
        }
        for name in &absents {
            command.arg("--absent").arg(name);
        }
        let finished = run_command(&mut command, Deadline::after(CHILD_TIMEOUT))
            .unwrap_or_else(|error| fail(format!("child envcheck: {error}")));
        let last = last_line(&finished.stdout);
        if finished.code != 0 || last != "ok envcheck" {
            fail(format!(
                "child envcheck exited {} with last line {last:?}, expected 0 and `ok envcheck`",
                finished.code
            ));
        }

        if let Some((name, value)) = expects.first() {
            // A raw argument, so `%NAME%` reaches cmd unquoted and cmd expands it.
            let finished = run_command(
                Command::new("cmd").raw_arg(format!("/d /c echo %{name}%")),
                Deadline::after(CHILD_TIMEOUT),
            )
            .unwrap_or_else(|error| fail(format!("cmd echo: {error}")));
            let seen = last_line(&finished.stdout);
            if finished.code != 0 || seen != value.trim() {
                fail(format!(
                    "cmd sees {name}={seen:?} (exit {}), expected {value:?}",
                    finished.code
                ));
            }
        }
    }
    ok("");
}
