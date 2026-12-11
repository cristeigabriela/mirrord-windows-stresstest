//! nbconnect --tcp HOST:PORT [--closed HOST:PORT]
//!
//! Presses on: the outgoing connect hook when the app asks for the local address before a
//! non-blocking connect has finished, the way Netty does on a JVM. For each of two sockets,
//! an IPv4 one and a dual-stack one (`AF_INET6` with `IPV6_V6ONLY=0`, so an IPv4 target goes
//! through as `::ffff:a.b.c.d`):
//! 1. switch to non-blocking, and `connect` (it returns `WSAEWOULDBLOCK`)
//! 2. `getsockname` twice at once, before the connect completes
//! 3. wait for writable with `WSAPoll`, then read `SO_ERROR`
//! 4. for `--tcp`: send the HTTP/2 client preface and read the same bytes back
//!
//! The same runs against `--closed`, a port with no listener (by default a held loopback port
//! nobody listens on), where step 3 must report `WSAECONNREFUSED`.
//!
//! Pass: every early `getsockname` succeeds (any local address will do), the connect to
//! `--tcp` completes with `SO_ERROR` 0 and a matching echo, and the connect to the closed
//! port fails with `WSAECONNREFUSED`.
//! Prints `ok nbconnect families=ipv4,dual echo=ok closed=refused`.

use std::{
    net::{SocketAddr, ToSocketAddrs},
    os::windows::io::{AsRawSocket, OwnedSocket},
    time::Instant,
};

use mwst_probes::{
    Blocking, ClosedPort, ECHO_TIMEOUT, RawAddress, fail, line, local_address, metric, ok,
    set_blocking, setup_error, start, tcp_socket, wsa_error,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, IPPROTO_IPV6, IPV6_V6ONLY, POLLERR, POLLHUP, POLLWRNORM, SO_ERROR,
    SO_RCVTIMEO, SOCKET, SOCKET_ERROR, SOL_SOCKET, WSAECONNREFUSED, WSAEWOULDBLOCK, WSAPOLLFD,
    WSAPoll, connect, getsockopt, recv, send, setsockopt,
};

/// What gRPC clients send first; any bytes would do, the echo sends them back.
const HTTP2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Ipv4,
    DualStack,
}

impl Family {
    fn name(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::DualStack => "dual",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Echo,
    Refused,
}

/// The address `family`'s socket connects to: IPv4 as is, or mapped into IPv6 for the
/// dual-stack socket.
fn address_for(family: Family, target: &str) -> SocketAddr {
    let addresses: Vec<SocketAddr> = target
        .to_socket_addrs()
        .unwrap_or_else(|error| fail(format!("resolve {target}: {error}")))
        .collect();
    let first_v4 = addresses.iter().find(|address| address.is_ipv4()).copied();
    match (family, first_v4) {
        (Family::Ipv4, Some(v4)) => v4,
        (Family::Ipv4, None) => setup_error(format!(
            "{target} has no IPv4 address ({addresses:?}), needed for the IPv4 socket"
        )),
        (Family::DualStack, Some(SocketAddr::V4(v4))) => {
            SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
        }
        (Family::DualStack, _) => addresses
            .first()
            .copied()
            .unwrap_or_else(|| fail(format!("{target} resolved to no address"))),
    }
}

fn open(family: Family) -> OwnedSocket {
    match family {
        Family::Ipv4 => tcp_socket(AF_INET),
        Family::DualStack => {
            let sock = tcp_socket(AF_INET6);
            let v6_only: i32 = 0;
            let set = unsafe {
                setsockopt(
                    sock.as_raw_socket() as SOCKET,
                    IPPROTO_IPV6,
                    IPV6_V6ONLY,
                    (&raw const v6_only).cast(),
                    size_of::<i32>() as i32,
                )
            };
            if set == SOCKET_ERROR {
                setup_error(format!(
                    "setsockopt(IPV6_V6ONLY=0): WSA error {}",
                    wsa_error()
                ));
            }
            sock
        }
    }
}

fn socket_error(sock: SOCKET) -> i32 {
    let mut error: i32 = -1;
    let mut length = size_of::<i32>() as i32;
    let read = unsafe {
        getsockopt(
            sock,
            SOL_SOCKET,
            SO_ERROR,
            (&raw mut error).cast(),
            &mut length,
        )
    };
    if read == SOCKET_ERROR {
        fail(format!("getsockopt(SO_ERROR): WSA error {}", wsa_error()));
    }
    error
}

/// One non-blocking connect with early `getsockname` calls. Returns the connect time in ms.
fn attempt(family: Family, target: &str, expect: Expect) -> u64 {
    let label = format!("{} socket to {target}", family.name());
    let address = address_for(family, target);
    let owned = open(family);
    let sock = owned.as_raw_socket() as SOCKET;
    set_blocking(sock, Blocking::NonBlocking);

    let started = Instant::now();
    let raw = RawAddress::new(address);
    if unsafe { connect(sock, raw.as_ptr(), raw.length()) } == SOCKET_ERROR {
        let error = wsa_error();
        if error != WSAEWOULDBLOCK {
            fail(format!(
                "{label}: non-blocking connect to {address} returned WSA error {error}, \
                 expected WSAEWOULDBLOCK ({WSAEWOULDBLOCK})"
            ));
        }
    }

    // The point of the probe: ask before the connect has completed.
    for turn in 1..=2 {
        match local_address(sock) {
            Ok(local) => line(format!(
                "nbconnect {} early getsockname #{turn}={local}",
                family.name()
            )),
            Err(error) => fail(format!(
                "{label}: getsockname #{turn} before the connect completed failed with WSA error {error}"
            )),
        }
    }

    let mut poll = [WSAPOLLFD {
        fd: sock,
        events: POLLWRNORM,
        revents: 0,
    }];
    let timeout_ms = ECHO_TIMEOUT.as_millis() as i32;
    let ready = unsafe { WSAPoll(poll.as_mut_ptr(), 1, timeout_ms) };
    if ready == SOCKET_ERROR {
        fail(format!("{label}: WSAPoll: WSA error {}", wsa_error()));
    }
    if ready == 0 {
        fail(format!(
            "{label}: the connect did not complete in {} s",
            ECHO_TIMEOUT.as_secs()
        ));
    }
    let connect_ms = started.elapsed().as_millis() as u64;
    let revents = poll[0].revents;
    let error = socket_error(sock);

    match expect {
        Expect::Refused => {
            if error != WSAECONNREFUSED {
                fail(format!(
                    "{label} (no listener): SO_ERROR={error} (revents=0x{revents:x}), \
                     expected WSAECONNREFUSED ({WSAECONNREFUSED})"
                ));
            }
        }
        Expect::Echo => {
            if error != 0 || revents & (POLLERR | POLLHUP) != 0 {
                fail(format!(
                    "{label}: the connect failed: SO_ERROR={error} revents=0x{revents:x}"
                ));
            }
            let local = local_address(sock).unwrap_or_else(|error| {
                fail(format!(
                    "{label}: getsockname after the connect: WSA error {error}"
                ))
            });
            if local.port() == 0 {
                fail(format!(
                    "{label}: getsockname after the connect says port 0 ({local})"
                ));
            }
            echo(sock, &label);
        }
    }
    connect_ms
}

fn echo(sock: SOCKET, label: &str) {
    set_blocking(sock, Blocking::Blocking);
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
    let sent = unsafe {
        send(
            sock,
            HTTP2_PREFACE.as_ptr(),
            HTTP2_PREFACE.len() as i32,
            no_flags,
        )
    };
    if sent != HTTP2_PREFACE.len() as i32 {
        fail(format!(
            "{label}: send returned {sent} of {} bytes (WSA error {})",
            HTTP2_PREFACE.len(),
            wsa_error()
        ));
    }
    let mut echoed = Vec::with_capacity(HTTP2_PREFACE.len());
    let mut buffer = [0u8; 256];
    while echoed.len() < HTTP2_PREFACE.len() {
        let read = unsafe { recv(sock, buffer.as_mut_ptr(), buffer.len() as i32, no_flags) };
        match read {
            SOCKET_ERROR => fail(format!("{label}: recv: WSA error {}", wsa_error())),
            0 => fail(format!(
                "{label}: the peer closed after {} of {} echoed bytes",
                echoed.len(),
                HTTP2_PREFACE.len()
            )),
            read => echoed.extend_from_slice(&buffer[..read as usize]),
        }
    }
    if echoed != HTTP2_PREFACE {
        fail(format!(
            "{label}: echoed {:?}, sent {:?}",
            String::from_utf8_lossy(&echoed),
            String::from_utf8_lossy(HTTP2_PREFACE)
        ));
    }
}

fn main() {
    let mut args = start("nbconnect");
    let tcp: String = args.required("--tcp");
    let closed_target: Option<String> = args.optional("--closed");
    args.finish();

    // Held for the whole run, so nobody else can start listening on it.
    let held = closed_target.is_none().then(ClosedPort::reserve);
    let closed = closed_target
        .or_else(|| held.as_ref().map(|port| format!("127.0.0.1:{}", port.port)))
        .expect("one of the two is set");

    for family in [Family::Ipv4, Family::DualStack] {
        let connect_ms = attempt(family, &tcp, Expect::Echo);
        metric(&format!("connect_ms_{}", family.name()), connect_ms);
        let refused_ms = attempt(family, &closed, Expect::Refused);
        metric(&format!("refused_ms_{}", family.name()), refused_ms);
    }
    ok("families=ipv4,dual echo=ok closed=refused")
}
