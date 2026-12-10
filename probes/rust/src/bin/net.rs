//! net --mode local
//! net --mode remote --tcp HOST:PORT [--udp HOST:PORT] [--resolve NAME]...
//!
//! Presses on: the socket and DNS hooks.
//!
//! `local` stays on loopback, so it works with no cluster:
//! - a TCP echo server, 32 concurrent clients x 20 round trips of varying sizes
//! - a UDP echo on loopback, 200 datagrams, none lost
//! - a non-blocking connect, waited on with WSAPoll, then `getsockname` and `local_addr()`
//! - a connect to a closed port, which must fail with ConnectionRefused (WSAECONNREFUSED):
//!   the error code has to survive the hooks
//! - `localhost` must resolve to a loopback address
//!
//! `remote` talks to an echo server, usually by DNS name, so in cluster mode the name and the
//! traffic both go through the pod: 16 TCP clients x 10 `ping-<n>` lines, optional UDP
//! datagrams, and each `--resolve NAME` through both `ToSocketAddrs` and `GetAddrInfoW`.
//!
//! Pass: every byte comes back as sent, and every check above holds.

use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    mem::size_of,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    os::windows::io::FromRawSocket,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use mwst_probes::{
    Args, ClosedPort, fail, line, metric, ok, pattern, percentile, resolve_wide, setup_error,
    start, wsa_startup,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, FIONBIO, IN_ADDR, IN_ADDR_0, INADDR_LOOPBACK, INVALID_SOCKET, IPPROTO_TCP, POLLWRNORM,
    SO_ERROR, SOCK_STREAM, SOCKADDR, SOCKADDR_IN, SOCKET_ERROR, SOL_SOCKET, WSAEWOULDBLOCK,
    WSAGetLastError, WSAPOLLFD, WSAPoll, connect, getsockname, getsockopt, ioctlsocket, socket,
};

const IO_TIMEOUT: Duration = Duration::from_secs(20);

fn main() {
    let mut args = start("net");
    let mode: String = args.value("--mode", "local".to_owned());
    match mode.as_str() {
        "local" => {
            args.finish();
            local();
        }
        "remote" => remote(args),
        other => setup_error(format!("--mode must be local or remote, not `{other}`")),
    }
}

// ---- local ----

const LOCAL_CLIENTS: usize = 32;
const LOCAL_ROUND_TRIPS: usize = 20;
const UDP_DATAGRAMS: usize = 200;

fn local() {
    let echo_port = start_tcp_echo();
    let (mut connect_ms, mut rtt_us) = tcp_clients(echo_port);
    udp_loopback();
    nonblocking_connect(echo_port);
    refused_connect();
    resolve_localhost();

    metric("connect_ms_p95", percentile(&mut connect_ms, 95));
    metric("rtt_us_p50", percentile(&mut rtt_us, 50));
    ok("mode=local");
}

/// An echo server on loopback; one thread per connection, echoing until the client closes.
fn start_tcp_echo() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap_or_else(|error| setup_error(format!("bind the echo server: {error}")));
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(0);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                let mut buffer = vec![0u8; 64 * 1024];
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if stream.write_all(&buffer[..read]).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    port
}

/// Returns the connect times (ms) and the round-trip times (µs) of every client.
fn tcp_clients(port: u16) -> (Vec<u64>, Vec<u64>) {
    let connect_ms = Mutex::new(Vec::new());
    let rtt_us = Mutex::new(Vec::new());
    let errors: Vec<String> = thread::scope(|scope| {
        let handles: Vec<_> = (0..LOCAL_CLIENTS)
            .map(|client| {
                let (connect_ms, rtt_us) = (&connect_ms, &rtt_us);
                scope.spawn(move || -> Result<(), String> {
                    let started = Instant::now();
                    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                        .map_err(|error| format!("client {client} connect: {error}"))?;
                    connect_ms
                        .lock()
                        .unwrap()
                        .push(started.elapsed().as_millis() as u64);
                    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                    for turn in 0..LOCAL_ROUND_TRIPS {
                        // Sizes from 1 byte to 16 KiB, different for every client and turn.
                        let size = 1 + (client * 7919 + turn * 104_729) % (16 * 1024);
                        let sent = pattern((client * 1000 + turn) as u64, size);
                        let trip = Instant::now();
                        stream.write_all(&sent).map_err(|error| {
                            format!("client {client} turn {turn} write: {error}")
                        })?;
                        let mut received = vec![0u8; size];
                        stream.read_exact(&mut received).map_err(|error| {
                            format!("client {client} turn {turn} read: {error}")
                        })?;
                        rtt_us
                            .lock()
                            .unwrap()
                            .push(trip.elapsed().as_micros() as u64);
                        if received != sent {
                            return Err(format!(
                                "client {client} turn {turn}: {size} bytes came back changed"
                            ));
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| match handle.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some("client thread panicked".to_owned()),
            })
            .collect()
    });
    if !errors.is_empty() {
        fail(format!(
            "{} of {LOCAL_CLIENTS} TCP clients failed: {}",
            errors.len(),
            errors
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    (
        connect_ms.into_inner().unwrap(),
        rtt_us.into_inner().unwrap(),
    )
}

/// Ping-pong datagrams with an echo thread on loopback. Loopback drops nothing, so a lost
/// datagram is a failure.
fn udp_loopback() {
    let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap_or_else(|error| setup_error(format!("bind the UDP echo: {error}")));
    let server_address = server
        .local_addr()
        .unwrap_or_else(|error| setup_error(format!("{error}")));
    thread::spawn(move || {
        let mut buffer = [0u8; 2048];
        while let Ok((read, from)) = server.recv_from(&mut buffer) {
            let _ = server.send_to(&buffer[..read], from);
        }
    });

    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap_or_else(|error| setup_error(format!("bind the UDP client: {error}")));
    client
        .connect(server_address)
        .unwrap_or_else(|error| fail(format!("UDP connect: {error}")));
    client.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buffer = [0u8; 2048];
    for index in 0..UDP_DATAGRAMS {
        let sent = pattern(50_000 + index as u64, 1 + index * 7 % 1400);
        client
            .send(&sent)
            .unwrap_or_else(|error| fail(format!("UDP datagram {index} send: {error}")));
        let read = client.recv(&mut buffer).unwrap_or_else(|error| {
            fail(format!(
                "UDP datagram {index} receive (lost on loopback?): {error}"
            ))
        });
        if buffer[..read] != sent[..] {
            fail(format!(
                "UDP datagram {index}: {read} bytes came back, sent {}, or they differ",
                sent.len()
            ));
        }
    }
}

/// A non-blocking connect, the shape async runtimes use: connect returns WSAEWOULDBLOCK,
/// the socket turns writable, and only then is the local address known.
fn nonblocking_connect(port: u16) {
    wsa_startup();
    let sock = unsafe { socket(i32::from(AF_INET), SOCK_STREAM, IPPROTO_TCP) };
    if sock == INVALID_SOCKET {
        setup_error(format!("socket: WSA error {}", unsafe {
            WSAGetLastError()
        }));
    }
    // SAFETY: the socket is open and ours; TcpStream closes it on drop.
    let stream = unsafe { TcpStream::from_raw_socket(sock as u64) };

    let mut nonblocking: u32 = 1;
    if unsafe { ioctlsocket(sock, FIONBIO, &mut nonblocking) } == SOCKET_ERROR {
        setup_error(format!("ioctlsocket(FIONBIO): WSA error {}", unsafe {
            WSAGetLastError()
        }));
    }
    let address = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: port.to_be(),
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_addr: INADDR_LOOPBACK.to_be(),
            },
        },
        sin_zero: [0; 8],
    };
    let connected = unsafe {
        connect(
            sock,
            (&raw const address).cast::<SOCKADDR>(),
            size_of::<SOCKADDR_IN>() as i32,
        )
    };
    if connected == SOCKET_ERROR {
        let error = unsafe { WSAGetLastError() };
        if error != WSAEWOULDBLOCK {
            fail(format!(
                "non-blocking connect: WSA error {error}, expected WSAEWOULDBLOCK ({WSAEWOULDBLOCK})"
            ));
        }
    }

    let mut poll = [WSAPOLLFD {
        fd: sock,
        events: POLLWRNORM,
        revents: 0,
    }];
    let timeout_ms = IO_TIMEOUT.as_millis() as i32;
    let ready = unsafe { WSAPoll(poll.as_mut_ptr(), 1, timeout_ms) };
    if ready == SOCKET_ERROR {
        fail(format!("WSAPoll: WSA error {}", unsafe {
            WSAGetLastError()
        }));
    }
    if ready == 0 || poll[0].revents & POLLWRNORM == 0 {
        fail(format!(
            "non-blocking connect never turned writable (ready={ready} revents=0x{:x})",
            poll[0].revents
        ));
    }

    let mut socket_error: i32 = -1;
    let mut length = size_of::<i32>() as i32;
    let read = unsafe {
        getsockopt(
            sock,
            SOL_SOCKET,
            SO_ERROR,
            (&raw mut socket_error).cast(),
            &mut length,
        )
    };
    if read == SOCKET_ERROR || socket_error != 0 {
        fail(format!(
            "non-blocking connect: SO_ERROR={socket_error} (getsockopt returned {read})"
        ));
    }

    let mut local: SOCKADDR_IN = SOCKADDR_IN::default();
    let mut local_length = size_of::<SOCKADDR_IN>() as i32;
    if unsafe { getsockname(sock, (&raw mut local).cast(), &mut local_length) } == SOCKET_ERROR {
        fail(format!(
            "getsockname after a non-blocking connect: WSA error {}",
            unsafe { WSAGetLastError() }
        ));
    }
    if local.sin_port == 0 {
        fail("getsockname after a non-blocking connect returned port 0");
    }
    match stream.local_addr() {
        Ok(address)
            if address.ip().is_loopback() && address.port() == u16::from_be(local.sin_port) => {}
        Ok(address) => fail(format!(
            "local_addr() says {address}, getsockname says port {}",
            u16::from_be(local.sin_port)
        )),
        Err(error) => fail(format!(
            "local_addr() after a non-blocking connect: {error}"
        )),
    }
}

/// The error a refused connect returns must reach the caller unchanged.
fn refused_connect() {
    let closed = ClosedPort::reserve();
    let closed_port = closed.port;
    match TcpStream::connect((Ipv4Addr::LOCALHOST, closed_port)) {
        Ok(_) => fail(format!("connect to closed port {closed_port} succeeded")),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => {}
        Err(error) => fail(format!(
            "connect to closed port {closed_port}: {error} ({:?}, os error {:?}), expected ConnectionRefused",
            error.kind(),
            error.raw_os_error()
        )),
    }
}

fn resolve_localhost() {
    let addresses: Vec<SocketAddr> = ("localhost", 0)
        .to_socket_addrs()
        .unwrap_or_else(|error| fail(format!("resolve localhost: {error}")))
        .collect();
    if !addresses.iter().any(|address| address.ip().is_loopback()) {
        fail(format!(
            "localhost resolved to {addresses:?}, with no loopback address"
        ));
    }
}

// ---- remote ----

const REMOTE_CLIENTS: usize = 16;
const REMOTE_ROUND_TRIPS: usize = 10;
const UDP_REMOTE_DATAGRAMS: usize = 10;
/// UDP may drop a datagram through a tunnel, so each one may be sent this many times.
const UDP_SENDS_PER_DATAGRAM: usize = 3;

fn remote(mut args: Args) {
    let tcp: String = args.required("--tcp");
    let udp: Option<String> = args.optional("--udp");
    let names = args.all("--resolve");
    args.finish();

    wsa_startup();
    for name in &names {
        resolve_both(name);
    }
    remote_tcp(&tcp);
    if let Some(udp) = udp {
        let retries = remote_udp(&udp);
        metric("udp_retries", retries);
    }
    ok("mode=remote");
}

fn resolve_both(name: &str) {
    let std_addresses: Vec<IpAddr> = (name, 0)
        .to_socket_addrs()
        .unwrap_or_else(|error| fail(format!("resolve {name} with ToSocketAddrs: {error}")))
        .map(|address| address.ip())
        .collect();
    if std_addresses.is_empty() {
        fail(format!("ToSocketAddrs resolved {name} to no address"));
    }
    let wide_addresses = resolve_wide(name)
        .unwrap_or_else(|code| fail(format!("GetAddrInfoW({name}) failed with {code}")));
    if wide_addresses.is_empty() {
        fail(format!("GetAddrInfoW resolved {name} to no address"));
    }
    let all: BTreeSet<String> = std_addresses
        .iter()
        .chain(&wide_addresses)
        .map(ToString::to_string)
        .collect();
    line(format!(
        "resolved {name}={}",
        all.into_iter().collect::<Vec<_>>().join(",")
    ));
}

fn remote_tcp(target: &str) {
    let errors: Vec<String> = thread::scope(|scope| {
        let handles: Vec<_> = (0..REMOTE_CLIENTS)
            .map(|client| {
                scope.spawn(move || -> Result<(), String> {
                    let stream = TcpStream::connect(target)
                        .map_err(|error| format!("client {client} connect {target}: {error}"))?;
                    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                    let mut writer = stream
                        .try_clone()
                        .map_err(|error| format!("client {client} clone: {error}"))?;
                    let mut reader = BufReader::new(stream);
                    for turn in 0..REMOTE_ROUND_TRIPS {
                        let sent = format!("ping-{}\n", client * 1000 + turn);
                        writer.write_all(sent.as_bytes()).map_err(|error| {
                            format!("client {client} turn {turn} write: {error}")
                        })?;
                        let mut received = String::new();
                        reader.read_line(&mut received).map_err(|error| {
                            format!("client {client} turn {turn} read: {error}")
                        })?;
                        if received != sent {
                            return Err(format!(
                                "client {client} turn {turn}: sent {sent:?}, got {received:?}"
                            ));
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| match handle.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some("client thread panicked".to_owned()),
            })
            .collect()
    });
    if !errors.is_empty() {
        fail(format!(
            "{} of {REMOTE_CLIENTS} TCP clients to {target} failed: {}",
            errors.len(),
            errors
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
}

/// Returns how many datagrams had to be sent again.
fn remote_udp(target: &str) -> u64 {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .unwrap_or_else(|error| setup_error(format!("bind a UDP socket: {error}")));
    socket
        .connect(target)
        .unwrap_or_else(|error| fail(format!("UDP connect {target}: {error}")));
    socket.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut retries = 0u64;
    let mut buffer = [0u8; 2048];
    for index in 0..UDP_REMOTE_DATAGRAMS {
        let sent = format!("dgram-{index}");
        let mut echoed = false;
        for attempt in 0..UDP_SENDS_PER_DATAGRAM {
            if attempt > 0 {
                retries += 1;
            }
            socket
                .send(sent.as_bytes())
                .unwrap_or_else(|error| fail(format!("UDP send to {target}: {error}")));
            match socket.recv(&mut buffer) {
                Ok(read) if buffer[..read] == *sent.as_bytes() => {
                    echoed = true;
                    break;
                }
                Ok(read) => fail(format!(
                    "UDP {target}: sent {sent:?}, got {:?}",
                    String::from_utf8_lossy(&buffer[..read])
                )),
                Err(error)
                    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {}
                Err(error) => fail(format!("UDP receive from {target}: {error}")),
            }
        }
        if !echoed {
            fail(format!(
                "UDP {target}: no echo for {sent:?} after {UDP_SENDS_PER_DATAGRAM} sends"
            ));
        }
    }
    retries
}
