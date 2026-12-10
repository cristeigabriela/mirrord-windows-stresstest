//! longrun --seconds S --interval-ms I [--max-tick-ms M] [--root DIR]: a steady load for S
//! seconds, one tick every I ms.
//!
//! Presses on: a long-lived session, where a slow leak or a stuck lock shows up as a stall
//! rather than a failure. Each tick starts `quick.exe`, writes and reads back a temp file
//! under DIR, makes a loopback TCP connect, and resolves `localhost`.
//! Pass: every tick's work succeeds, and no tick takes longer than M ms (default 5000).

use std::{
    fs,
    io::Read,
    net::{Ipv4Addr, TcpListener, TcpStream, ToSocketAddrs},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, fail, metric, ok, pattern, percentile, setup_error, sibling, start,
    wait_child,
};

/// How long each step of one tick took, so a stall names its step.
#[derive(Default)]
struct Steps {
    spawn_ms: u64,
    file_ms: u64,
    connect_ms: u64,
    resolve_ms: u64,
}

fn tick(
    index: u64,
    quick: &PathBuf,
    temp: &PathBuf,
    port: u16,
    steps: &mut Steps,
) -> Result<(), String> {
    let step = Instant::now();
    let mut child = Command::new(quick)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn quick: {error}"))?;
    let code = wait_child(&mut child, Deadline::after(CHILD_TIMEOUT))?;
    if code != 0 {
        return Err(format!("quick exited {code}"));
    }
    steps.spawn_ms = step.elapsed().as_millis() as u64;
    let step = Instant::now();

    let content = pattern(index, 4096);
    fs::write(temp, &content).map_err(|error| format!("write {}: {error}", temp.display()))?;
    let mut read_back = Vec::new();
    fs::File::open(temp)
        .and_then(|mut file| file.read_to_end(&mut read_back))
        .map_err(|error| format!("read {}: {error}", temp.display()))?;
    if read_back != content {
        return Err(format!("{} read back different bytes", temp.display()));
    }
    steps.file_ms = step.elapsed().as_millis() as u64;
    let step = Instant::now();

    TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("loopback connect: {error}"))?;
    steps.connect_ms = step.elapsed().as_millis() as u64;
    let step = Instant::now();

    let resolved = ("localhost", 0)
        .to_socket_addrs()
        .map_err(|error| format!("resolve localhost: {error}"))?
        .count();
    if resolved == 0 {
        return Err("localhost resolved to no address".to_owned());
    }
    steps.resolve_ms = step.elapsed().as_millis() as u64;
    Ok(())
}

fn main() {
    let mut args = start("longrun");
    let seconds: u64 = args.value("--seconds", 20);
    let interval_ms: u64 = args.value("--interval-ms", 500);
    let max_tick_ms: u64 = args.value("--max-tick-ms", 5000);
    let root: PathBuf = args.value("--root", PathBuf::from("."));
    args.finish();

    let quick = sibling("quick");
    let temp = root.join(format!("longrun-{}.tmp", std::process::id()));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap_or_else(|error| setup_error(format!("bind the loopback listener: {error}")));
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(0);
    // Accepts and drops every connection; the tick only checks that connect completes.
    thread::spawn(move || for _ in listener.incoming() {});

    let started = Instant::now();
    let end = started + Duration::from_secs(seconds);
    let interval = Duration::from_millis(interval_ms);
    let mut ticks_ms = Vec::new();
    let mut index = 0u64;
    while Instant::now() < end {
        let due = started + interval * index as u32;
        // Pacing, not synchronization: the next tick is due at a fixed time.
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
        let tick_started = Instant::now();
        let mut steps = Steps::default();
        if let Err(error) = tick(index, &quick, &temp, port, &mut steps) {
            let _ = fs::remove_file(&temp);
            fail(format!("tick {index}: {error}"));
        }
        let elapsed = tick_started.elapsed().as_millis() as u64;
        if elapsed > max_tick_ms {
            let _ = fs::remove_file(&temp);
            fail(format!(
                "tick {index} took {elapsed} ms, over the {max_tick_ms} ms limit (a stall): spawn {} ms, file {} ms, connect {} ms, resolve {} ms",
                steps.spawn_ms, steps.file_ms, steps.connect_ms, steps.resolve_ms
            ));
        }
        ticks_ms.push(elapsed);
        index += 1;
    }
    let _ = fs::remove_file(&temp);

    let ticks = ticks_ms.len();
    metric("tick_ms_p50", percentile(&mut ticks_ms, 50));
    metric("tick_ms_p95", percentile(&mut ticks_ms, 95));
    metric("tick_ms_max", ticks_ms.iter().copied().max().unwrap_or(0));
    ok(format!("ticks={ticks}"));
}
