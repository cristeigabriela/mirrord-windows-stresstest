//! iocp --tcp HOST:PORT [--sizes 1,4096,1048576]
//!
//! Presses on: socket I/O the way .NET and other runtimes do it, next to the plain way. Each
//! payload size goes to the echo server at `--tcp` and back twice, on a fresh connection each:
//! - `blocking`: a `socket()` socket, a sender thread calling `send` while the main thread
//!   calls `recv`
//! - `iocp`: a `WSASocketW(WSA_FLAG_OVERLAPPED)` socket tied to an I/O completion port, with
//!   one `WSASend` and one `WSARecv` in flight at a time, completed through
//!   `GetQueuedCompletionStatus`
//!
//! Sending and receiving overlap in both modes, so a large payload never deadlocks on full
//! socket buffers.
//!
//! Pass: every mode and size gets back exactly the bytes it sent.
//! Prints `metric us_<mode>_<size>` per run, `metric kib_per_s_<mode>` per mode, and
//! `ok iocp sizes=<n> modes=blocking,iocp`.

use std::{
    net::{SocketAddr, ToSocketAddrs},
    os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket},
    ptr, thread,
    time::{Duration, Instant},
};

use mwst_probes::{
    ECHO_TIMEOUT, RawAddress, checksum, fail, metric, ok, pattern, setup_error, start, tcp_socket,
    wsa_error, wsa_startup,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE},
    Networking::WinSock::{
        AF_INET, AF_INET6, INVALID_SOCKET, IPPROTO_TCP, SO_RCVTIMEO, SOCK_STREAM, SOCKET,
        SOCKET_ERROR, SOL_SOCKET, WSA_FLAG_OVERLAPPED, WSA_IO_PENDING, WSABUF, WSARecv, WSASend,
        WSASocketW, connect, recv, send, setsockopt,
    },
    System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED},
};

/// The most one `send`, `recv`, `WSASend` or `WSARecv` moves at once.
const CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Blocking,
    Iocp,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::Iocp => "iocp",
        }
    }
}

fn family_of(address: SocketAddr) -> u16 {
    if address.is_ipv4() { AF_INET } else { AF_INET6 }
}

fn connect_to(sock: SOCKET, address: SocketAddr, label: &str) {
    let raw = RawAddress::new(address);
    if unsafe { connect(sock, raw.as_ptr(), raw.length()) } == SOCKET_ERROR {
        fail(format!(
            "{label}: connect {address}: WSA error {}",
            wsa_error()
        ));
    }
}

/// `send` from a second thread while this one calls `recv`.
fn blocking_round_trip(address: SocketAddr, payload: &[u8], label: &str) -> Vec<u8> {
    let owned = tcp_socket(family_of(address));
    let sock = owned.as_raw_socket() as SOCKET;
    connect_to(sock, address, label);
    let timeout_ms = ECHO_TIMEOUT.as_millis() as u32;
    unsafe {
        setsockopt(
            sock,
            SOL_SOCKET,
            SO_RCVTIMEO,
            (&raw const timeout_ms).cast(),
            size_of::<u32>() as i32,
        )
    };

    let no_flags = 0;
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut sent = 0;
            while sent < payload.len() {
                let chunk = &payload[sent..payload.len().min(sent + CHUNK)];
                let wrote = unsafe { send(sock, chunk.as_ptr(), chunk.len() as i32, no_flags) };
                if wrote == SOCKET_ERROR || wrote == 0 {
                    fail(format!(
                        "{label}: send after {sent} bytes: WSA error {}",
                        wsa_error()
                    ));
                }
                sent += wrote as usize;
            }
        });
        let mut received = Vec::with_capacity(payload.len());
        let mut buffer = vec![0u8; CHUNK];
        while received.len() < payload.len() {
            let read = unsafe { recv(sock, buffer.as_mut_ptr(), buffer.len() as i32, no_flags) };
            match read {
                SOCKET_ERROR => fail(format!(
                    "{label}: recv after {} bytes: WSA error {}",
                    received.len(),
                    wsa_error()
                )),
                0 => fail(format!(
                    "{label}: the peer closed after {} of {} bytes",
                    received.len(),
                    payload.len()
                )),
                read => received.extend_from_slice(&buffer[..read as usize]),
            }
        }
        received
    })
}

/// Fails unless an overlapped call either finished at once or is pending.
fn check_posted(result: i32, what: &str, label: &str) {
    if result == SOCKET_ERROR {
        let error = wsa_error();
        if error != WSA_IO_PENDING {
            fail(format!("{label}: {what}: WSA error {error}"));
        }
    }
}

/// One `WSASend` and one `WSARecv` in flight at a time, completed through a completion port.
/// Errors end the process at once (`fail`), so no buffer is freed under a pending operation.
fn iocp_round_trip(address: SocketAddr, payload: &[u8], label: &str) -> Vec<u8> {
    wsa_startup();
    let no_protocol_info = ptr::null();
    let no_group = 0;
    let raw_sock = unsafe {
        WSASocketW(
            i32::from(family_of(address)),
            SOCK_STREAM,
            IPPROTO_TCP,
            no_protocol_info,
            no_group,
            WSA_FLAG_OVERLAPPED,
        )
    };
    if raw_sock == INVALID_SOCKET {
        setup_error(format!("{label}: WSASocketW: WSA error {}", wsa_error()));
    }
    // SAFETY: the socket is open and ours.
    let owned = unsafe { OwnedSocket::from_raw_socket(raw_sock as RawSocket) };
    let sock = owned.as_raw_socket() as SOCKET;
    connect_to(sock, address, label);

    let new_port = ptr::null_mut();
    let key = 1;
    let one_thread = 1;
    let port = unsafe { CreateIoCompletionPort(sock as HANDLE, new_port, key, one_thread) };
    if port.is_null() {
        setup_error(format!(
            "{label}: CreateIoCompletionPort: error {}",
            unsafe { GetLastError() }
        ));
    }

    let mut send_overlapped = Box::new(OVERLAPPED::default());
    let mut recv_overlapped = Box::new(OVERLAPPED::default());
    let send_target: *mut OVERLAPPED = &raw mut *send_overlapped;
    let recv_target: *mut OVERLAPPED = &raw mut *recv_overlapped;
    let mut recv_buffer = vec![0u8; CHUNK];
    let mut received = Vec::with_capacity(payload.len());
    let mut sent = 0usize;
    let mut send_in_flight = false;
    let mut recv_in_flight = false;
    let no_completion_routine = None;

    loop {
        if !send_in_flight && sent < payload.len() {
            let chunk = &payload[sent..payload.len().min(sent + CHUNK)];
            let buffer = WSABUF {
                len: chunk.len() as u32,
                buf: chunk.as_ptr().cast_mut(),
            };
            unsafe { *send_target = OVERLAPPED::default() };
            let mut sent_now = 0u32;
            let no_flags = 0;
            let result = unsafe {
                WSASend(
                    sock,
                    &buffer,
                    1,
                    &mut sent_now,
                    no_flags,
                    send_target,
                    no_completion_routine,
                )
            };
            check_posted(result, "WSASend", label);
            send_in_flight = true;
        }
        if !recv_in_flight && received.len() < payload.len() {
            let buffer = WSABUF {
                len: recv_buffer.len() as u32,
                buf: recv_buffer.as_mut_ptr(),
            };
            unsafe { *recv_target = OVERLAPPED::default() };
            let mut received_now = 0u32;
            let mut flags = 0u32;
            let result = unsafe {
                WSARecv(
                    sock,
                    &buffer,
                    1,
                    &mut received_now,
                    &mut flags,
                    recv_target,
                    no_completion_routine,
                )
            };
            check_posted(result, "WSARecv", label);
            recv_in_flight = true;
        }
        if !send_in_flight && !recv_in_flight {
            break;
        }

        // A completion is queued even when the call finished at once, so every posted
        // operation is counted here, exactly once.
        let mut bytes = 0u32;
        let mut completion_key = 0usize;
        let mut completed: *mut OVERLAPPED = ptr::null_mut();
        let dequeued = unsafe {
            GetQueuedCompletionStatus(
                port,
                &mut bytes,
                &mut completion_key,
                &mut completed,
                ECHO_TIMEOUT.as_millis() as u32,
            )
        };
        if completed.is_null() {
            fail(format!(
                "{label}: no completion in {} s (error {}; {sent} sent, {} received)",
                ECHO_TIMEOUT.as_secs(),
                unsafe { GetLastError() },
                received.len()
            ));
        }
        if dequeued == 0 {
            let which = if completed == send_target {
                "WSASend"
            } else {
                "WSARecv"
            };
            fail(format!(
                "{label}: {which} completed with error {}",
                unsafe { GetLastError() }
            ));
        }
        if completed == send_target {
            sent += bytes as usize;
            send_in_flight = false;
        } else if completed == recv_target {
            if bytes == 0 {
                fail(format!(
                    "{label}: the peer closed after {} of {} bytes",
                    received.len(),
                    payload.len()
                ));
            }
            received.extend_from_slice(&recv_buffer[..bytes as usize]);
            recv_in_flight = false;
        } else {
            fail(format!(
                "{label}: a completion for an operation this probe never posted"
            ));
        }
    }
    unsafe { CloseHandle(port) };
    received
}

fn main() {
    let mut args = start("iocp");
    let tcp: String = args.required("--tcp");
    let sizes_text: String = args.value("--sizes", "1,4096,1048576".to_owned());
    args.finish();
    let sizes: Vec<usize> = sizes_text
        .split(',')
        .map(|size| {
            size.trim()
                .parse()
                .ok()
                .filter(|size| *size > 0)
                .unwrap_or_else(|| setup_error(format!("--sizes: `{size}` is not a size")))
        })
        .collect();

    let address = tcp
        .to_socket_addrs()
        .unwrap_or_else(|error| fail(format!("resolve {tcp}: {error}")))
        .next()
        .unwrap_or_else(|| fail(format!("{tcp} resolved to no address")));

    for mode in [Mode::Blocking, Mode::Iocp] {
        let mut total_bytes = 0u64;
        let mut total_time = Duration::ZERO;
        for &size in &sizes {
            let payload = pattern(size as u64, size);
            let label = format!("{} {size} bytes", mode.name());
            let started = Instant::now();
            let echoed = match mode {
                Mode::Blocking => blocking_round_trip(address, &payload, &label),
                Mode::Iocp => iocp_round_trip(address, &payload, &label),
            };
            let elapsed = started.elapsed();
            if echoed != payload {
                fail(format!(
                    "{label}: got {} bytes back (checksum {:x}), sent {} (checksum {:x})",
                    echoed.len(),
                    checksum(&echoed),
                    payload.len(),
                    checksum(&payload)
                ));
            }
            metric(
                &format!("us_{}_{size}", mode.name()),
                elapsed.as_micros() as u64,
            );
            total_bytes += 2 * size as u64;
            total_time += elapsed;
        }
        let micros = total_time.as_micros().max(1) as u64;
        metric(
            &format!("kib_per_s_{}", mode.name()),
            total_bytes * 1_000_000 / 1024 / micros,
        );
    }
    ok(format!("sizes={} modes=blocking,iocp", sizes.len()))
}
