//! surrogate --resolve NAME [--tcp HOST:PORT] [--max-ms 5000]
//!
//! Presses on: a child whose command line is not valid Unicode. The parent builds the child's
//! command line as raw UTF-16 with an unpaired high surrogate (0xD800) in its last argument,
//! and starts it with `CreateProcessW`. A layer that reads the child's arguments as strings
//! can fail while setting up; the old failure stalled every remote call for about 30 s.
//!
//! The child reads its own arguments lossily (so the probe itself never trips on them), then
//! times one `--resolve NAME` and, with `--tcp`, one echo round trip.
//!
//! Pass: the child exits 0, and each remote call succeeded in under `--max-ms` milliseconds.
//! The parent prints `ok surrogate child_exit=0 resolve_ms=<n>`.

use std::time::{Duration, Instant};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, RawSpawn, StartState, Stdout, create_process_units, fail, last_line,
    line, metric, ok, relay_metrics, resolve_std, self_exe, setup_error, start, start_lossy,
    tcp_echo,
};

/// An unpaired high surrogate: valid UTF-16 code unit, invalid Unicode on its own.
const LONE_SURROGATE: u16 = 0xD800;

fn main() {
    let is_child = std::env::args_os()
        .nth(1)
        .is_some_and(|first| first == "--as-child");
    if is_child {
        child();
    }
    parent();
}

fn child() -> ! {
    let mut args = start_lossy("surrogate");
    let _ = args.flag("--as-child");
    let name: String = args.required("--resolve");
    let tcp: Option<String> = args.optional("--tcp");
    let max_ms: u64 = args.required("--max-ms");
    // The argument that holds the surrogate; its lossy value is never used.
    let _: String = args.required("--junk");
    args.finish();
    let limit = Duration::from_millis(max_ms);

    let started = Instant::now();
    let resolved = resolve_std(&name);
    let resolve_time = started.elapsed();
    metric("resolve_ms", resolve_time.as_millis() as u64);
    let addresses = resolved.unwrap_or_else(|error| fail(format!("child: {error}")));
    if resolve_time > limit {
        fail(format!(
            "child: resolving {name} took {} ms, limit {max_ms} ms",
            resolve_time.as_millis()
        ));
    }
    line(format!(
        "surrogate role=child resolved {name}={addresses:?}"
    ));

    if let Some(tcp) = tcp {
        let payload = format!("surrogate-{}\n", std::process::id());
        let round_trip = tcp_echo(&tcp, payload.as_bytes())
            .unwrap_or_else(|error| fail(format!("child: {error}")));
        metric("tcp_ms", round_trip.as_millis() as u64);
        if round_trip > limit {
            fail(format!(
                "child: the echo round trip to {tcp} took {} ms, limit {max_ms} ms",
                round_trip.as_millis()
            ));
        }
    }
    ok(format!(
        "role=child resolve_ms={}",
        resolve_time.as_millis()
    ))
}

fn parent() -> ! {
    let mut args = start("surrogate");
    let name: String = args.required("--resolve");
    let tcp: Option<String> = args.optional("--tcp");
    let max_ms: u64 = args.value("--max-ms", 5000);
    args.finish();

    let mut text = format!(
        "\"{}\" --as-child --resolve {name} --max-ms {max_ms}",
        self_exe().display()
    );
    if let Some(tcp) = &tcp {
        text.push_str(&format!(" --tcp {tcp}"));
    }
    text.push_str(" --junk x");
    let mut command_line: Vec<u16> = text.encode_utf16().collect();
    command_line.push(LONE_SURROGATE);
    if String::from_utf16(&command_line).is_ok() {
        setup_error("the command line came out as valid Unicode");
    }

    let started = Instant::now();
    let child = create_process_units(
        &RawSpawn {
            command_line: "",
            environment: None,
            start: StartState::Running,
            stdout: Stdout::Capture,
        },
        command_line,
    )
    .unwrap_or_else(|error| setup_error(format!("CreateProcessW `{text}<0xD800>`: {error}")));
    // A minute: long enough to see a 30 s stall end, instead of cutting it off.
    let code = child
        .wait(Deadline::after(CHILD_TIMEOUT))
        .unwrap_or_else(|error| fail(error));
    let child_ms = started.elapsed().as_millis() as u64;
    let output = child.stdout();
    relay_metrics(&output);
    metric("child_ms", child_ms);
    if code != 0 {
        fail(format!(
            "the child exited {code} (0x{code:08X}), expected 0; its stdout: {output:?}"
        ));
    }
    let last = last_line(&output);
    let resolve_ms = last
        .strip_prefix("ok surrogate role=child resolve_ms=")
        .unwrap_or_else(|| {
            fail(format!(
                "the child's last line was {last:?}, expected `ok surrogate role=child ...`"
            ))
        });
    ok(format!("child_exit=0 resolve_ms={resolve_ms}"))
}
