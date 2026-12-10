//! spawner --mode <plain|envblock|bigenv>: `CreateProcessW` the way .NET calls it.
//!
//! Presses on: the CreateProcess hook with no application name and a bare command line,
//! `cmd /c echo spawned-%MWST_MARK%`, which Windows resolves through PATH. std's `Command`
//! always passes an application name, so it never takes this path.
//! - `plain`: the child inherits this process's environment
//! - `envblock`: an explicit block = this environment + `MWST_MARK=from-block`
//! - `bigenv`: the same, padded with ~200-character `MWST_FILL_<n>` variables to about
//!   30,000 UTF-16 units
//!
//! For the explicit blocks, this process first sets its own `MWST_MARK=parent-only`: a hook
//! that drops or replaces the block hands the child that value instead.
//! Pass: the child's stdout is `spawned-<expected>`, read through a pipe.

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, RawSpawn, StartState, Stdout, create_process, entry_name,
    environment_block, environment_entries, fail, last_line, metric, ok, setup_error, start,
};

const COMMAND_LINE: &str = "cmd /c echo spawned-%MWST_MARK%";
const MARK: &str = "MWST_MARK";
const BIG_BLOCK_UNITS: usize = 30_000;

/// The environment block for an explicit mode: this environment with MWST_MARK replaced,
/// plus filler variables until the block reaches `target_units`.
fn explicit_block(target_units: usize) -> (Vec<u16>, usize) {
    let mut entries: Vec<Vec<u16>> = environment_entries()
        .into_iter()
        .filter(|entry| !entry_name(entry).eq_ignore_ascii_case(MARK))
        .collect();
    entries.push(format!("{MARK}=from-block").encode_utf16().collect());

    let units =
        |entries: &[Vec<u16>]| entries.iter().map(|entry| entry.len() + 1).sum::<usize>() + 1;
    let filler_value = "abcdefghij".repeat(20);
    let mut fillers = 0;
    while units(&entries) < target_units {
        entries.push(
            format!("MWST_FILL_{fillers:05}={filler_value}")
                .encode_utf16()
                .collect(),
        );
        fillers += 1;
    }
    (environment_block(entries), fillers)
}

fn main() {
    let mut args = start("spawner");
    let mode: String = args.value("--mode", "plain".to_owned());
    args.finish();

    let (block, expected) = match mode.as_str() {
        "plain" => {
            // cmd leaves an undefined variable as written.
            let inherited = std::env::var(MARK).unwrap_or_else(|_| format!("%{MARK}%"));
            (None, format!("spawned-{inherited}"))
        }
        "envblock" | "bigenv" => {
            // SAFETY: no other thread reads or writes the environment yet.
            unsafe { std::env::set_var(MARK, "parent-only") };
            let target = if mode == "bigenv" { BIG_BLOCK_UNITS } else { 0 };
            let (block, fillers) = explicit_block(target);
            metric("block_units", block.len() as u64);
            metric("fill_vars", fillers as u64);
            (Some(block), "spawned-from-block".to_owned())
        }
        other => setup_error(format!(
            "--mode must be plain, envblock or bigenv, not `{other}`"
        )),
    };

    let child = create_process(&RawSpawn {
        command_line: COMMAND_LINE,
        environment: block.as_deref(),
        start: StartState::Running,
        stdout: Stdout::Capture,
    })
    .unwrap_or_else(|error| fail(format!("CreateProcessW `{COMMAND_LINE}`: {error}")));
    let code = child
        .wait(Deadline::after(CHILD_TIMEOUT))
        .unwrap_or_else(|error| fail(error));
    let stdout = child.stdout();
    let seen = last_line(&stdout);
    if code != 0 || seen != expected {
        fail(format!(
            "the child exited {code} and printed {seen:?}, expected 0 and {expected:?}"
        ));
    }
    ok(format!("mode={mode}"));
}
