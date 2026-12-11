//! hookbench [--scale 1]: a benchmark of what hooked calls cost on handles the layer does
//! not manage.
//!
//! Presses on: the fixed cost the layer adds to every call it hooks, even when the call is
//! not about anything mirrord handles. Three tight loops, timed:
//! - `GetFileType(stdout)` x 1,000,000 x scale
//! - `CreateEventW` + `CloseHandle` x 1,000,000 x scale (`CloseHandle` checks the layer's
//!   handle maps)
//! - `socket` + `closesocket` x 100,000 x scale (both touch the layer's socket map)
//!
//! Prints `metric ns_per_getfiletype`, `ns_per_event_close` and `ns_per_socket_close`.
//! Pass: it ran, and every call did its job (the same file type each time, every event and
//! socket created and closed). The numbers are not judged here.

use std::{hint::black_box, ptr, time::Instant};

use mwst_probes::{fail, metric, ok, setup_error, start, wsa_error, wsa_startup};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError},
    Networking::WinSock::{AF_INET, INVALID_SOCKET, IPPROTO_TCP, SOCK_STREAM, closesocket, socket},
    Storage::FileSystem::GetFileType,
    System::{
        Console::{GetStdHandle, STD_OUTPUT_HANDLE},
        Threading::CreateEventW,
    },
};

fn ns_per(started: Instant, calls: u64) -> u64 {
    started.elapsed().as_nanos() as u64 / calls.max(1)
}

fn main() {
    let mut args = start("hookbench");
    let scale: u64 = args.value("--scale", 1);
    args.finish();
    if scale == 0 {
        setup_error("--scale must be at least 1");
    }
    let file_type_calls = 1_000_000 * scale;
    let event_calls = 1_000_000 * scale;
    let socket_calls = 100_000 * scale;

    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let expected_type = unsafe { GetFileType(stdout) };
    let started = Instant::now();
    for call in 0..file_type_calls {
        let file_type = unsafe { GetFileType(black_box(stdout)) };
        if file_type != expected_type {
            fail(format!(
                "GetFileType(stdout) call {call} returned {file_type}, the first returned {expected_type}"
            ));
        }
    }
    metric("ns_per_getfiletype", ns_per(started, file_type_calls));

    let no_attributes = ptr::null();
    let auto_reset = 0;
    let not_signaled = 0;
    let no_name = ptr::null();
    let started = Instant::now();
    for call in 0..event_calls {
        let event = unsafe { CreateEventW(no_attributes, auto_reset, not_signaled, no_name) };
        if event.is_null() {
            fail(format!("CreateEventW call {call}: error {}", unsafe {
                GetLastError()
            }));
        }
        if unsafe { CloseHandle(event) } == 0 {
            fail(format!("CloseHandle call {call}: error {}", unsafe {
                GetLastError()
            }));
        }
    }
    metric("ns_per_event_close", ns_per(started, event_calls));

    wsa_startup();
    let started = Instant::now();
    for call in 0..socket_calls {
        let sock = unsafe { socket(i32::from(AF_INET), SOCK_STREAM, IPPROTO_TCP) };
        if sock == INVALID_SOCKET {
            fail(format!("socket call {call}: WSA error {}", wsa_error()));
        }
        if unsafe { closesocket(sock) } != 0 {
            fail(format!(
                "closesocket call {call}: WSA error {}",
                wsa_error()
            ));
        }
    }
    metric("ns_per_socket_close", ns_per(started, socket_calls));

    ok(format!("scale={scale}"))
}
