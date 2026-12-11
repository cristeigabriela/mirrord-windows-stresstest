//! hotpaths --resolve-remote NAME --tcp HOST:PORT [--rounds 2000]
//!
//! Presses on: hooked calls an app makes over and over, where the layer must stay cheap and
//! quiet. Each round makes:
//! - `getsockname` on an `AF_UNIX` socket, one the layer does not manage. It is unbound, so
//!   the call may fail; what counts is that it returns.
//! - `getaddrinfo` on `--resolve-remote NAME`, and on `localhost`
//! - a non-blocking `connect` to `--tcp`, closed at once without waiting for it
//!
//! The harness compares how much the layer's log grew with the round count; this probe only
//! makes the calls, checks their results, and counts them.
//!
//! Pass: every resolve succeeds, and every connect returns 0 or `WSAEWOULDBLOCK`.
//! Prints `metric <op>_calls` and `metric us_per_<op>` for each op, and
//! `ok hotpaths rounds=<n>`.

use std::{
    net::ToSocketAddrs,
    os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket},
    time::{Duration, Instant},
};

use mwst_probes::{
    Blocking, RawAddress, fail, metric, ok, resolve_ansi, set_blocking, setup_error, start,
    tcp_socket, wsa_error, wsa_startup,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_UNIX, INVALID_SOCKET, SOCK_STREAM, SOCKADDR_STORAGE, SOCKET, SOCKET_ERROR,
    WSAEWOULDBLOCK, connect, getsockname, socket,
};

/// Calls made and time spent in one op.
#[derive(Default)]
struct Tally {
    calls: u64,
    spent: Duration,
}

impl Tally {
    fn time<T>(&mut self, call: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let result = call();
        self.spent += started.elapsed();
        self.calls += 1;
        result
    }

    fn report(&self, op: &str) {
        metric(&format!("{op}_calls"), self.calls);
        metric(
            &format!("us_per_{op}"),
            self.spent.as_micros() as u64 / self.calls.max(1),
        );
    }
}

fn main() {
    let mut args = start("hotpaths");
    let remote_name: String = args.required("--resolve-remote");
    let tcp: String = args.required("--tcp");
    let rounds: u64 = args.value("--rounds", 2000);
    args.finish();
    wsa_startup();

    let target = tcp
        .to_socket_addrs()
        .unwrap_or_else(|error| fail(format!("resolve {tcp}: {error}")))
        .find(|address| address.is_ipv4())
        .unwrap_or_else(|| fail(format!("{tcp} has no IPv4 address")));
    let raw_target = RawAddress::new(target);

    let unix = unsafe { socket(i32::from(AF_UNIX), SOCK_STREAM, 0) };
    if unix == INVALID_SOCKET {
        setup_error(format!("socket(AF_UNIX): WSA error {}", wsa_error()));
    }
    // SAFETY: the socket is open and ours.
    let unix = unsafe { OwnedSocket::from_raw_socket(unix as RawSocket) };
    let unix_sock = unix.as_raw_socket() as SOCKET;

    let mut getsockname_tally = Tally::default();
    let mut remote_tally = Tally::default();
    let mut local_tally = Tally::default();
    let mut connect_tally = Tally::default();

    for round in 0..rounds {
        let mut storage = SOCKADDR_STORAGE::default();
        let mut length = size_of::<SOCKADDR_STORAGE>() as i32;
        getsockname_tally
            .time(|| unsafe { getsockname(unix_sock, (&raw mut storage).cast(), &mut length) });

        if let Err(code) = remote_tally.time(|| resolve_ansi(&remote_name)) {
            fail(format!(
                "round {round}: getaddrinfo({remote_name}) failed with {code}"
            ));
        }
        match local_tally.time(|| resolve_ansi("localhost")) {
            Ok(addresses) if addresses.iter().any(|address| address.is_loopback()) => {}
            Ok(addresses) => fail(format!(
                "round {round}: localhost resolved to {addresses:?}, with no loopback address"
            )),
            Err(code) => fail(format!(
                "round {round}: getaddrinfo(localhost) failed with {code}"
            )),
        }

        let owned = tcp_socket(AF_INET);
        let sock = owned.as_raw_socket() as SOCKET;
        set_blocking(sock, Blocking::NonBlocking);
        let connected = connect_tally
            .time(|| unsafe { connect(sock, raw_target.as_ptr(), raw_target.length()) });
        if connected == SOCKET_ERROR {
            let error = wsa_error();
            if error != WSAEWOULDBLOCK {
                fail(format!(
                    "round {round}: non-blocking connect to {target} returned WSA error {error}, \
                     expected WSAEWOULDBLOCK ({WSAEWOULDBLOCK})"
                ));
            }
        }
        drop(owned);
    }

    getsockname_tally.report("getsockname");
    remote_tally.report("getaddrinfo_remote");
    local_tally.report("getaddrinfo_local");
    connect_tally.report("connect_nb");
    ok(format!("rounds={rounds}"))
}
