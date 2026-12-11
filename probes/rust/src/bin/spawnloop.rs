//! spawnloop --mode short [--count 50]
//! spawnloop --mode connect --tcp HOST:PORT [--hold-ms 3000]
//!
//! Presses on: what the CreateProcess hook costs the parent.
//! - `short`: N sequential `cmd /d /c exit 0`, each waited before the next, the shape of a
//!   build tool. Prints `metric spawn_ms_p50/p95/max`.
//! - `connect`: one long-lived child (this exe) that connects to the echo server and keeps
//!   echoing for `--hold-ms`. The parent times how long `CreateProcessW` takes to return,
//!   against how long the child takes in all. Prints `metric create_return_ms`,
//!   `child_total_ms`, and the child's `child_connect_ms` and `child_round_trips`.
//!
//! Pass: every child exits 0 (the connect child after at least one good round trip), and no
//! child hangs past its deadline.

use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

use mwst_probes::{
    Args, CHILD_TIMEOUT, Deadline, ECHO_TIMEOUT, RawSpawn, StartState, Stdout, create_process,
    fail, last_line, metric, ok, pattern, percentile, relay_metrics, self_exe, setup_error, start,
};

fn main() {
    let mut args = start("spawnloop");
    let mode: String = args.value("--mode", "short".to_owned());
    match mode.as_str() {
        "short" => short(args),
        "connect" => connect(args),
        "connect-child" => connect_child(args),
        other => setup_error(format!("--mode must be short or connect, not `{other}`")),
    }
}

fn short(mut args: Args) -> ! {
    let count: usize = args.value("--count", 50);
    args.finish();
    if count == 0 {
        setup_error("--count must be at least 1");
    }

    let command_line = "cmd.exe /d /c exit 0";
    let mut spawn_ms = Vec::with_capacity(count);
    for index in 0..count {
        let started = Instant::now();
        let child = create_process(&RawSpawn {
            command_line,
            environment: None,
            start: StartState::Running,
            stdout: Stdout::Inherit,
        })
        .unwrap_or_else(|error| fail(format!("spawn {index}: CreateProcessW: {error}")));
        let code = child
            .wait(Deadline::after(CHILD_TIMEOUT))
            .unwrap_or_else(|error| fail(format!("spawn {index}: {error}")));
        if code != 0 {
            fail(format!(
                "spawn {index}: `{command_line}` exited {code} (0x{code:08X}), expected 0"
            ));
        }
        spawn_ms.push(started.elapsed().as_millis() as u64);
    }
    let total: u64 = spawn_ms.iter().sum();
    metric("spawn_ms_p50", percentile(&mut spawn_ms, 50));
    metric("spawn_ms_p95", percentile(&mut spawn_ms, 95));
    metric("spawn_ms_max", percentile(&mut spawn_ms, 100));
    metric("spawn_ms_total", total);
    ok(format!("mode=short count={count}"))
}

fn connect(mut args: Args) -> ! {
    let tcp: String = args.required("--tcp");
    let hold_ms: u64 = args.value("--hold-ms", 3000);
    args.finish();

    let command_line = format!(
        "\"{}\" --mode connect-child --tcp {tcp} --hold-ms {hold_ms}",
        self_exe().display()
    );
    let started = Instant::now();
    let child = create_process(&RawSpawn {
        command_line: &command_line,
        environment: None,
        start: StartState::Running,
        stdout: Stdout::Capture,
    })
    .unwrap_or_else(|error| setup_error(format!("CreateProcessW `{command_line}`: {error}")));
    let create_return_ms = started.elapsed().as_millis() as u64;
    let deadline = Deadline::after(CHILD_TIMEOUT + Duration::from_millis(hold_ms));
    let code = child.wait(deadline).unwrap_or_else(|error| fail(error));
    let child_total_ms = started.elapsed().as_millis() as u64;
    let output = child.stdout();
    relay_metrics(&output);
    metric("create_return_ms", create_return_ms);
    metric("child_total_ms", child_total_ms);
    if code != 0 {
        fail(format!(
            "the connect child exited {code} (0x{code:08X}), expected 0; its stdout: {output:?}"
        ));
    }
    let last = last_line(&output);
    if !last.starts_with("ok spawnloop mode=connect-child") {
        fail(format!(
            "the connect child's last line was {last:?}, expected `ok spawnloop mode=connect-child ...`"
        ));
    }
    ok(format!(
        "mode=connect create_return_ms={create_return_ms} child_total_ms={child_total_ms}"
    ))
}

/// Connects once, then echoes numbered payloads until `--hold-ms` has passed.
fn connect_child(mut args: Args) -> ! {
    let tcp: String = args.required("--tcp");
    let hold_ms: u64 = args.required("--hold-ms");
    args.finish();
    let started = Instant::now();

    let address = tcp
        .to_socket_addrs()
        .unwrap_or_else(|error| fail(format!("child: resolve {tcp}: {error}")))
        .next()
        .unwrap_or_else(|| fail(format!("child: {tcp} resolved to no address")));
    let mut stream = TcpStream::connect_timeout(&address, ECHO_TIMEOUT)
        .unwrap_or_else(|error| fail(format!("child: connect {tcp}: {error}")));
    metric("child_connect_ms", started.elapsed().as_millis() as u64);
    stream.set_read_timeout(Some(ECHO_TIMEOUT)).ok();

    let hold = Duration::from_millis(hold_ms);
    let mut round_trips = 0u64;
    while round_trips == 0 || started.elapsed() < hold {
        let sent = pattern(round_trips, 1 + (round_trips as usize * 131) % 2048);
        stream
            .write_all(&sent)
            .unwrap_or_else(|error| fail(format!("child: round trip {round_trips} send: {error}")));
        let mut echoed = vec![0u8; sent.len()];
        stream.read_exact(&mut echoed).unwrap_or_else(|error| {
            fail(format!("child: round trip {round_trips} receive: {error}"))
        });
        if echoed != sent {
            fail(format!(
                "child: round trip {round_trips}: {} bytes came back changed",
                sent.len()
            ));
        }
        round_trips += 1;
    }
    metric("child_round_trips", round_trips);
    ok(format!("mode=connect-child round_trips={round_trips}"))
}
