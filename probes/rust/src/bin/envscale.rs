//! envscale [--reps 10]: a benchmark of spawning as the environment grows.
//!
//! Presses on: the CreateProcess hook's handling of the child's environment, which it reads
//! and rebuilds on every spawn. For 50, 200 and 800 extra variables (`MWST_ENVSCALE_<n>`, 16
//! characters each), it times `--reps` spawns of `cmd /d /c exit 0`, waiting for each, in two
//! ways: inheriting this process's environment, and passing an explicit Unicode block built
//! from it. A cost that grows faster than the variable count shows up as a steep curve.
//!
//! Prints `metric spawn_ms_per_<vars>_<inherit|explicit>` (the mean, in ms) for each pair.
//! Pass: it ran, and every child exited 0. The numbers are not judged here.

use std::time::Instant;

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, RawSpawn, StartState, Stdout, create_process, environment_block,
    environment_entries, fail, metric, ok, setup_error, start,
};

const SIZES: [usize; 3] = [50, 200, 800];
const VALUE: &str = "0123456789abcdef";

#[derive(Clone, Copy)]
enum Environment {
    Inherit,
    Explicit,
}

impl Environment {
    fn name(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Explicit => "explicit",
        }
    }
}

fn variable(index: usize) -> String {
    format!("MWST_ENVSCALE_{index:04}")
}

fn main() {
    let mut args = start("envscale");
    let reps: u64 = args.value("--reps", 10);
    args.finish();
    if reps == 0 {
        setup_error("--reps must be at least 1");
    }

    let command_line = "cmd.exe /d /c exit 0";
    for size in SIZES {
        for index in 0..size {
            // SAFETY: the only other thread is the watchdog, which reads no environment.
            unsafe { std::env::set_var(variable(index), VALUE) };
        }
        let block = environment_block(environment_entries());

        for environment in [Environment::Inherit, Environment::Explicit] {
            let started = Instant::now();
            for rep in 0..reps {
                let child = create_process(&RawSpawn {
                    command_line,
                    environment: match environment {
                        Environment::Inherit => None,
                        Environment::Explicit => Some(block.as_slice()),
                    },
                    start: StartState::Running,
                    stdout: Stdout::Inherit,
                })
                .unwrap_or_else(|error| {
                    fail(format!(
                        "{size} vars, {} spawn {rep}: CreateProcessW: {error}",
                        environment.name()
                    ))
                });
                let code = child
                    .wait(Deadline::after(CHILD_TIMEOUT))
                    .unwrap_or_else(|error| {
                        fail(format!(
                            "{size} vars, {} spawn {rep}: {error}",
                            environment.name()
                        ))
                    });
                if code != 0 {
                    fail(format!(
                        "{size} vars, {} spawn {rep}: `{command_line}` exited {code} (0x{code:08X})",
                        environment.name()
                    ));
                }
            }
            metric(
                &format!("spawn_ms_per_{size}_{}", environment.name()),
                started.elapsed().as_millis() as u64 / reps,
            );
        }

        for index in 0..size {
            // SAFETY: as above.
            unsafe { std::env::remove_var(variable(index)) };
        }
    }
    ok(format!("reps={reps} sizes=50,200,800"))
}
