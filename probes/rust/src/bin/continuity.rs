//! continuity --tcp HOST:PORT [--resolve NAME]...
//!
//! Presses on: a session that outlives the process that started part of it. The root starts
//! an intermediate child; the intermediate starts a grandchild (the leaf) and exits at once,
//! while the root stays up. The leaf waits until the intermediate is gone, then makes its
//! remote calls: each `--resolve NAME` and one `--tcp` echo round trip. So the layer in the
//! leaf must keep working after the process that spawned it has exited.
//!
//! The leaf reports through the intermediate's stdout pipe, which it inherits and the root
//! reads to its end. The intermediate hands the leaf an inheritable handle to itself, so the
//! leaf waits on that handle instead of sleeping.
//!
//! Pass: the intermediate exits 0, and the leaf's last line is `ok continuity role=leaf ...`,
//! printed only after its remote calls all succeeded with the intermediate already gone.
//! The root prints `ok continuity mid_exit=0 leaf=ok`.

use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    time::Instant,
};

use mwst_probes::{
    CHILD_TIMEOUT, Deadline, ECHO_TIMEOUT, RawSpawn, StartState, Stdout, create_process, fail,
    last_line, line, metric, ok, relay_metrics, resolve_std, self_exe, setup_error, start,
    tcp_echo, wait_process,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

fn main() {
    let mut args = start("continuity");
    let tcp: String = args.required("--tcp");
    let names = args.all("--resolve");
    if args.flag("--as-mid") {
        args.finish();
        mid(&tcp, &names);
    }
    if let Some(mid_handle) = args.optional::<usize>("--as-leaf") {
        args.finish();
        leaf(mid_handle, &tcp, &names);
    }
    args.finish();
    root(&tcp, &names);
}

/// `--tcp X --resolve A --resolve B`, for a child's command line.
fn remote_args(tcp: &str, names: &[String]) -> String {
    let mut text = format!("--tcp {tcp}");
    for name in names {
        text.push_str(&format!(" --resolve {name}"));
    }
    text
}

fn root(tcp: &str, names: &[String]) -> ! {
    let started = Instant::now();
    let command_line = format!(
        "\"{}\" --as-mid {}",
        self_exe().display(),
        remote_args(tcp, names)
    );
    let mid = create_process(&RawSpawn {
        command_line: &command_line,
        environment: None,
        start: StartState::Running,
        stdout: Stdout::Capture,
    })
    .unwrap_or_else(|error| setup_error(format!("CreateProcessW `{command_line}`: {error}")));
    let mid_exit = mid
        .wait(Deadline::after(CHILD_TIMEOUT))
        .unwrap_or_else(|error| fail(format!("the intermediate: {error}")));
    let mid_gone_ms = started.elapsed().as_millis() as u64;
    if mid_exit != 0 {
        fail(format!(
            "the intermediate exited {mid_exit} (0x{mid_exit:08X}), expected 0"
        ));
    }

    // The pipe ends only once the leaf, the last writer, has exited too.
    let output = mid.stdout();
    relay_metrics(&output);
    let last = last_line(&output);
    if !last.starts_with("ok continuity role=leaf") {
        fail(format!(
            "the leaf's last line was {last:?}, expected `ok continuity role=leaf ...`; all of it: {output:?}"
        ));
    }
    metric("mid_gone_ms", mid_gone_ms);
    metric("total_ms", started.elapsed().as_millis() as u64);
    ok("mid_exit=0 leaf=ok")
}

/// Starts the leaf with an inheritable handle to this process, then exits without waiting.
fn mid(tcp: &str, names: &[String]) -> ! {
    let inheritable = 1;
    // SYNCHRONIZE to wait on it, and query rights for the exit code `wait_process` reads.
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    let me = unsafe { OpenProcess(access, inheritable, GetCurrentProcessId()) };
    if me.is_null() {
        setup_error(format!(
            "OpenProcess(self): {}",
            std::io::Error::last_os_error()
        ));
    }
    let command_line = format!(
        "\"{}\" --as-leaf {} {}",
        self_exe().display(),
        me as usize,
        remote_args(tcp, names)
    );
    let leaf = create_process(&RawSpawn {
        command_line: &command_line,
        environment: None,
        start: StartState::Running,
        stdout: Stdout::Inherit,
    })
    .unwrap_or_else(|error| setup_error(format!("CreateProcessW `{command_line}`: {error}")));
    line(format!(
        "continuity role=mid pid={} leaf_pid={}",
        std::process::id(),
        leaf.pid
    ));
    std::process::exit(0);
}

fn leaf(mid_handle: usize, tcp: &str, names: &[String]) -> ! {
    // SAFETY: the intermediate opened this handle as inheritable and passed its value; this
    // process inherited it at the same value and is now its only user.
    let mid = unsafe { OwnedHandle::from_raw_handle(mid_handle as RawHandle) };
    let waited = Instant::now();
    if wait_process(mid.as_raw_handle(), Deadline::after(CHILD_TIMEOUT)).is_none() {
        fail("the intermediate was still running a minute after it started the leaf");
    }
    metric("leaf_waited_ms", waited.elapsed().as_millis() as u64);

    let remote = Instant::now();
    for name in names {
        let addresses = resolve_std(name)
            .unwrap_or_else(|error| fail(format!("leaf, after the intermediate exited: {error}")));
        line(format!(
            "continuity role=leaf resolved {name}={}",
            addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    let payload = format!("continuity-{}\n", std::process::id());
    tcp_echo(tcp, payload.as_bytes()).unwrap_or_else(|error| {
        fail(format!(
            "leaf, after the intermediate exited (limit {} s): {error}",
            ECHO_TIMEOUT.as_secs()
        ))
    });
    metric("leaf_remote_ms", remote.elapsed().as_millis() as u64);
    ok(format!("role=leaf resolved={} tcp=ok", names.len()))
}
