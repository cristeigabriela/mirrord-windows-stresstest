//! Shared helpers for the probes: the output protocol, argument parsing, deadlines, and the
//! process spawning shapes the probes press on.
//!
//! The protocol every probe follows:
//! - success: exit 0, and the last stdout line is `ok <probe> key=value ...`
//! - a failed check: `FAIL <probe>: ...` on stderr, exit 1
//! - a setup or internal error: `ERROR <probe>: ...` on stderr, exit 2
//! - metrics: `metric <name>=<integer>` lines on stdout

use std::{
    ffi::{CString, OsStr},
    fs::File,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::windows::{
        ffi::OsStrExt,
        io::{
            AsRawHandle, FromRawHandle, FromRawSocket, OwnedHandle, OwnedSocket, RawHandle,
            RawSocket,
        },
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    ptr,
    str::FromStr,
    sync::{Mutex, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Networking::WinSock::{
        ADDRINFOA, ADDRINFOW, AF_INET, AF_INET6, AF_UNSPEC, FIONBIO, FreeAddrInfoW, GetAddrInfoW,
        IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0, INADDR_LOOPBACK, INVALID_SOCKET, IPPROTO_TCP,
        SOCK_STREAM, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_IN6_0, SOCKADDR_STORAGE, SOCKET,
        SOCKET_ERROR, WSADATA, WSAGetLastError, WSAStartup, bind, freeaddrinfo, getaddrinfo,
        getsockname, ioctlsocket, socket,
    },
    Security::SECURITY_ATTRIBUTES,
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Environment::{FreeEnvironmentStringsW, GetEnvironmentStringsW},
        Pipes::CreatePipe,
        Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetExitCodeProcess,
            PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
            TerminateProcess, WaitForSingleObject,
        },
    },
};

/// How long a probe may run before its watchdog fails it, unless `--deadline-s` says otherwise.
/// Generous on purpose: a run under mirrord is many times slower than a native one, and the
/// harness keeps its own, tighter time bound.
pub const DEFAULT_DEADLINE_S: u64 = 120;

static PROBE: OnceLock<&'static str> = OnceLock::new();

fn probe_name() -> &'static str {
    PROBE.get().copied().unwrap_or("probe")
}

/// Names the probe, reads `--deadline-s`, and arms the watchdog. Every probe but `quick` and
/// `crashy` starts here.
pub fn start(probe: &'static str) -> Args {
    let _ = PROBE.set(probe);
    let mut args = Args::from_env();
    let deadline_s: u64 = args.value("--deadline-s", DEFAULT_DEADLINE_S);
    arm_watchdog(Duration::from_secs(deadline_s));
    args
}

/// `start` for a process whose command line may not be valid Unicode: arguments are read
/// lossily, so a lone surrogate becomes U+FFFD instead of a panic in `std::env::args`.
pub fn start_lossy(probe: &'static str) -> Args {
    let _ = PROBE.set(probe);
    let mut args = Args::from_env_lossy();
    let deadline_s: u64 = args.value("--deadline-s", DEFAULT_DEADLINE_S);
    arm_watchdog(Duration::from_secs(deadline_s));
    args
}

/// Fails the probe once `limit` passes, so a hang ends as a clear FAIL instead of a timeout.
fn arm_watchdog(limit: Duration) {
    thread::Builder::new()
        .name("watchdog".to_owned())
        .spawn(move || {
            thread::sleep(limit);
            fail(format!("internal deadline of {} s passed", limit.as_secs()));
        })
        .unwrap_or_else(|error| setup_error(format!("cannot start the watchdog: {error}")));
}

/// Prints one stdout line and flushes it: a child's stdout is a file or a pipe, not a console.
pub fn line(text: impl AsRef<str>) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", text.as_ref());
    let _ = out.flush();
}

pub fn metric(name: &str, value: u64) {
    line(format!("metric {name}={value}"));
}

/// Prints the `ok` line and exits 0. `fields` is `key=value ...`, or empty.
pub fn ok(fields: impl AsRef<str>) -> ! {
    let fields = fields.as_ref();
    if fields.is_empty() {
        line(format!("ok {}", probe_name()));
    } else {
        line(format!("ok {} {fields}", probe_name()));
    }
    std::process::exit(0);
}

/// A check failed: what was expected, and what was seen.
pub fn fail(message: impl AsRef<str>) -> ! {
    let _ = io::stdout().flush();
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "FAIL {}: {}", probe_name(), message.as_ref());
    let _ = err.flush();
    std::process::exit(1);
}

/// The probe could not set itself up (bad arguments, a missing sibling, an API that failed
/// before the check began).
pub fn setup_error(message: impl AsRef<str>) -> ! {
    let _ = io::stdout().flush();
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "ERROR {}: {}", probe_name(), message.as_ref());
    let _ = err.flush();
    std::process::exit(2);
}

/// Command line arguments: `--name value`, `--name=value`, repeated names, flags and
/// positionals. Read the named ones first, then the positionals, then call `finish`.
pub struct Args {
    items: Vec<String>,
}

impl Args {
    pub fn from_env() -> Self {
        Self {
            items: std::env::args().skip(1).collect(),
        }
    }

    pub fn from_env_lossy() -> Self {
        Self {
            items: std::env::args_os()
                .skip(1)
                .map(|item| item.to_string_lossy().into_owned())
                .collect(),
        }
    }

    fn take(&mut self, name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        let index = self
            .items
            .iter()
            .position(|item| item == name || item.starts_with(&prefix))?;
        let item = self.items.remove(index);
        if let Some(value) = item.strip_prefix(&prefix) {
            return Some(value.to_owned());
        }
        if index < self.items.len() {
            Some(self.items.remove(index))
        } else {
            setup_error(format!("{name} needs a value"))
        }
    }

    fn parse<T: FromStr>(name: &str, raw: &str) -> T {
        raw.parse()
            .unwrap_or_else(|_| setup_error(format!("{name}: cannot parse `{raw}`")))
    }

    pub fn value<T: FromStr>(&mut self, name: &str, default: T) -> T {
        match self.take(name) {
            Some(raw) => Self::parse(name, &raw),
            None => default,
        }
    }

    pub fn optional<T: FromStr>(&mut self, name: &str) -> Option<T> {
        self.take(name).map(|raw| Self::parse(name, &raw))
    }

    pub fn required<T: FromStr>(&mut self, name: &str) -> T {
        self.optional(name)
            .unwrap_or_else(|| setup_error(format!("{name} is required")))
    }

    /// Every value of a repeated option, in order.
    pub fn all(&mut self, name: &str) -> Vec<String> {
        let mut values = Vec::new();
        while let Some(value) = self.take(name) {
            values.push(value);
        }
        values
    }

    pub fn flag(&mut self, name: &str) -> bool {
        match self.items.iter().position(|item| item == name) {
            Some(index) => {
                self.items.remove(index);
                true
            }
            None => false,
        }
    }

    /// The next positional argument, or `default` when there is none left.
    pub fn positional<T: FromStr>(&mut self, default: T) -> T {
        match self.items.iter().position(|item| !item.starts_with("--")) {
            Some(index) => {
                let raw = self.items.remove(index);
                Self::parse("positional argument", &raw)
            }
            None => default,
        }
    }

    pub fn finish(self) {
        if !self.items.is_empty() {
            setup_error(format!("unknown arguments: {}", self.items.join(" ")));
        }
    }
}

/// A point in time a wait must not pass.
#[derive(Clone, Copy)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn after(limit: Duration) -> Self {
        Self(Instant::now() + limit)
    }

    pub fn remaining(self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }

    fn remaining_ms(self) -> u32 {
        u32::try_from(self.remaining().as_millis()).unwrap_or(u32::MAX - 1)
    }
}

/// How long one child may take before the probe gives up on it.
pub const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// Nearest-rank percentile of `values` (0..=100). Sorts in place. 0 for an empty slice.
pub fn percentile(values: &mut [u64], percent: u64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let rank = (percent * values.len() as u64).div_ceil(100).max(1);
    values[(rank as usize - 1).min(values.len() - 1)]
}

/// Another probe's exe, next to this one.
pub fn sibling(name: &str) -> PathBuf {
    let me = std::env::current_exe()
        .unwrap_or_else(|error| setup_error(format!("current_exe: {error}")));
    let path = me.with_file_name(format!("{name}.exe"));
    if !path.is_file() {
        setup_error(format!("missing sibling probe {}", path.display()));
    }
    path
}

pub fn self_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|error| setup_error(format!("current_exe: {error}")))
}

/// Prints every `metric` line of a child's stdout as this probe's own, so the harness sees it.
pub fn relay_metrics(stdout: &str) {
    for metric_line in stdout.lines().map(str::trim) {
        if metric_line.starts_with("metric ") {
            line(metric_line);
        }
    }
}

/// How long one remote round trip may take before it counts as failed.
pub const ECHO_TIMEOUT: Duration = Duration::from_secs(20);

/// Resolves `name` through `ToSocketAddrs` (the `getaddrinfo` path std takes).
pub fn resolve_std(name: &str) -> Result<Vec<IpAddr>, String> {
    use std::net::ToSocketAddrs;
    let addresses: Vec<IpAddr> = (name, 0)
        .to_socket_addrs()
        .map_err(|error| format!("resolve {name}: {error}"))?
        .map(|address| address.ip())
        .collect();
    if addresses.is_empty() {
        return Err(format!("{name} resolved to no address"));
    }
    Ok(addresses)
}

/// One round trip to a TCP echo server at `target` (`HOST:PORT`): connect, send `payload`,
/// read the same number of bytes back, and compare. Returns how long it took. For small
/// payloads only: it writes everything before it reads anything.
pub fn tcp_echo(target: &str, payload: &[u8]) -> Result<Duration, String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let started = Instant::now();
    let addresses: Vec<_> = target
        .to_socket_addrs()
        .map_err(|error| format!("resolve {target}: {error}"))?
        .collect();
    let address = addresses
        .first()
        .ok_or_else(|| format!("{target} resolved to no address"))?;
    let mut stream = TcpStream::connect_timeout(address, ECHO_TIMEOUT)
        .map_err(|error| format!("connect {target} ({address}): {error}"))?;
    stream.set_read_timeout(Some(ECHO_TIMEOUT)).ok();
    stream.set_write_timeout(Some(ECHO_TIMEOUT)).ok();
    stream
        .write_all(payload)
        .map_err(|error| format!("send to {target}: {error}"))?;
    let mut echoed = vec![0u8; payload.len()];
    stream
        .read_exact(&mut echoed)
        .map_err(|error| format!("receive from {target}: {error}"))?;
    if echoed != payload {
        return Err(format!(
            "{target} echoed {:?}, sent {:?}",
            String::from_utf8_lossy(&echoed),
            String::from_utf8_lossy(payload)
        ));
    }
    Ok(started.elapsed())
}

/// The calling thread's last Winsock error.
pub fn wsa_error() -> i32 {
    unsafe { WSAGetLastError() }
}

/// A NUL-terminated UTF-16 copy of `text`.
pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

/// The last non-empty line of `text`, trimmed.
pub fn last_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("")
}

/// 64-bit FNV-1a, enough to tell two byte strings apart in a probe.
pub fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// `len` deterministic, seed-dependent bytes (xorshift64), so every file has its own content.
pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// Starts Winsock for the raw `ws2_32` calls. std starts it on its own only for std::net.
pub fn wsa_startup() {
    // SAFETY: WSADATA is plain data; WSAStartup fills it.
    let mut data: WSADATA = unsafe { std::mem::zeroed() };
    let version_2_2: u16 = 0x0202;
    let code = unsafe { WSAStartup(version_2_2, &mut data) };
    if code != 0 {
        setup_error(format!("WSAStartup failed with {code}"));
    }
}

/// Waits on a process handle until `deadline`. `None` when the deadline passed first.
pub fn wait_process(process: RawHandle, deadline: Deadline) -> Option<u32> {
    let handle = process as HANDLE;
    match unsafe { WaitForSingleObject(handle, deadline.remaining_ms()) } {
        WAIT_OBJECT_0 => {
            let mut code = 0u32;
            if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
                setup_error(format!(
                    "GetExitCodeProcess: {}",
                    io::Error::last_os_error()
                ));
            }
            Some(code)
        }
        WAIT_TIMEOUT => None,
        other => setup_error(format!(
            "WaitForSingleObject returned {other}: {}",
            io::Error::last_os_error()
        )),
    }
}

/// A child that ran to its end.
pub struct Finished {
    pub code: u32,
    pub stdout: String,
    pub elapsed: Duration,
}

fn read_all(mut reader: impl Read + Send + 'static) -> JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Runs `command` with its stdout captured, waiting at most until `deadline`.
pub fn run_command(command: &mut Command, deadline: Deadline) -> Result<Finished, String> {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn {command:?}: {error}"))?;
    let reader = read_all(child.stdout.take().expect("stdout is piped"));
    let code = wait_child(&mut child, deadline)?;
    let elapsed = started.elapsed();
    let stdout = reader.join().unwrap_or_default();
    Ok(Finished {
        code,
        stdout,
        elapsed,
    })
}

/// Waits for a std child until `deadline`; kills it and errs when the deadline passes.
pub fn wait_child(child: &mut Child, deadline: Deadline) -> Result<u32, String> {
    match wait_process(child.as_raw_handle(), deadline) {
        Some(code) => {
            let _ = child.wait();
            Ok(code)
        }
        None => {
            let _ = child.kill();
            Err(format!("child {} did not exit in time", child.id()))
        }
    }
}

/// Whether a raw child starts running or waits for `ResumeThread`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StartState {
    Running,
    Suspended,
}

/// Where a raw child's stdout goes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stdout {
    /// This process's own stdout.
    Inherit,
    /// A pipe this process reads.
    Capture,
}

/// A `CreateProcessW` call the way .NET makes it: no application name, so Windows resolves
/// the program from the command line itself.
pub struct RawSpawn<'a> {
    pub command_line: &'a str,
    /// A full Unicode environment block (double-NUL terminated), or `None` to inherit.
    pub environment: Option<&'a [u16]>,
    pub start: StartState,
    pub stdout: Stdout,
}

pub struct RawChild {
    pub process: OwnedHandle,
    pub thread: OwnedHandle,
    pub pid: u32,
    reader: Option<JoinHandle<String>>,
}

impl RawChild {
    /// Waits for the exit code; kills the child and errs when the deadline passes.
    pub fn wait(&self, deadline: Deadline) -> Result<u32, String> {
        match wait_process(self.process.as_raw_handle(), deadline) {
            Some(code) => Ok(code),
            None => {
                let killed_exit_code = 1;
                unsafe {
                    TerminateProcess(self.process.as_raw_handle() as HANDLE, killed_exit_code)
                };
                Err(format!("child {} did not exit in time", self.pid))
            }
        }
    }

    /// Everything the child wrote to its captured stdout. Call after `wait`.
    pub fn stdout(mut self) -> String {
        self.reader
            .take()
            .map(|reader| reader.join().unwrap_or_default())
            .unwrap_or_default()
    }
}

/// Raw spawns share one lock, so one spawn's inheritable pipe end never leaks into a sibling
/// started at the same moment (that would hold the sibling's reader open past its exit).
static RAW_SPAWN_LOCK: Mutex<()> = Mutex::new(());

pub fn create_process(spawn: &RawSpawn) -> io::Result<RawChild> {
    create_process_units(spawn, wide(spawn.command_line))
}

/// `create_process` with the command line given as raw UTF-16 units (NUL-terminated), so it
/// can hold what a `&str` cannot, such as an unpaired surrogate. `spawn.command_line` is unused.
pub fn create_process_units(spawn: &RawSpawn, mut command_line: Vec<u16>) -> io::Result<RawChild> {
    if command_line.last() != Some(&0) {
        command_line.push(0);
    }
    let mut flags: PROCESS_CREATION_FLAGS = 0;
    if spawn.environment.is_some() {
        flags |= CREATE_UNICODE_ENVIRONMENT;
    }
    if spawn.start == StartState::Suspended {
        flags |= CREATE_SUSPENDED;
    }

    let guard = RAW_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    startup.hStdError = unsafe { GetStdHandle(STD_ERROR_HANDLE) };

    // The write end lives until CreateProcessW returns; dropping it after leaves the child
    // as the only writer, so the reader sees end-of-file when the child exits.
    let mut pipe: Option<(OwnedHandle, OwnedHandle)> = None;
    match spawn.stdout {
        Stdout::Inherit => startup.hStdOutput = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) },
        Stdout::Capture => {
            let (read, write) = inheritable_pipe()?;
            startup.hStdOutput = write.as_raw_handle() as HANDLE;
            pipe = Some((read, write));
        }
    }

    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let environment = spawn
        .environment
        .map_or(ptr::null(), |block| block.as_ptr().cast());
    let no_application_name = ptr::null();
    let inherit_handles = 1;
    let created = unsafe {
        CreateProcessW(
            no_application_name,
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            inherit_handles,
            flags,
            environment,
            ptr::null(),
            &startup,
            &mut info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    drop(guard);

    let reader = pipe.map(|(read, write)| {
        drop(write);
        read_all(File::from(read))
    });
    // SAFETY: CreateProcessW succeeded, so both handles are open and now ours.
    Ok(RawChild {
        process: unsafe { OwnedHandle::from_raw_handle(info.hProcess as RawHandle) },
        thread: unsafe { OwnedHandle::from_raw_handle(info.hThread as RawHandle) },
        pid: info.dwProcessId,
        reader,
    })
}

/// An anonymous pipe whose write end a child can inherit and whose read end it cannot.
fn inheritable_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut read: HANDLE = ptr::null_mut();
    let mut write: HANDLE = ptr::null_mut();
    let default_size = 0;
    if unsafe { CreatePipe(&mut read, &mut write, &attributes, default_size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe succeeded, so both handles are open and ours.
    let read = unsafe { OwnedHandle::from_raw_handle(read as RawHandle) };
    let write = unsafe { OwnedHandle::from_raw_handle(write as RawHandle) };
    let not_inheritable = 0;
    if unsafe {
        SetHandleInformation(
            read.as_raw_handle() as HANDLE,
            HANDLE_FLAG_INHERIT,
            not_inheritable,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((read, write))
}

/// This process's environment as raw `NAME=value` entries, straight from
/// `GetEnvironmentStringsW`, so the hidden `=C:=...` entries come along too.
pub fn environment_entries() -> Vec<Vec<u16>> {
    let base = unsafe { GetEnvironmentStringsW() };
    if base.is_null() {
        setup_error("GetEnvironmentStringsW returned null");
    }
    let mut entries = Vec::new();
    let mut cursor = base;
    // SAFETY: the block is a run of NUL-terminated strings ending in an empty one.
    unsafe {
        while *cursor != 0 {
            let mut len = 0;
            while *cursor.add(len) != 0 {
                len += 1;
            }
            entries.push(std::slice::from_raw_parts(cursor, len).to_vec());
            cursor = cursor.add(len + 1);
        }
        FreeEnvironmentStringsW(base);
    }
    entries
}

/// The name part of a raw `NAME=value` entry. A leading `=` belongs to the name (`=C:`).
pub fn entry_name(entry: &[u16]) -> String {
    let equals = u16::from(b'=');
    let end = entry
        .iter()
        .skip(1)
        .position(|unit| *unit == equals)
        .map_or(entry.len(), |index| index + 1);
    String::from_utf16_lossy(&entry[..end])
}

/// A Unicode environment block from entries: sorted by name, case-insensitively, as
/// `CreateProcessW` documents, and double-NUL terminated.
pub fn environment_block(mut entries: Vec<Vec<u16>>) -> Vec<u16> {
    entries.sort_by_cached_key(|entry| entry_name(entry).to_uppercase());
    let mut block = Vec::new();
    for entry in entries {
        block.extend(entry);
        block.push(0);
    }
    block.push(0);
    block
}

/// The address a `SOCKADDR` holds, for the IPv4 and IPv6 families.
///
/// # Safety
/// `address` must point to a valid `SOCKADDR_IN` or `SOCKADDR_IN6` of the family it names.
unsafe fn socket_address_ip(address: *const SOCKADDR) -> Option<IpAddr> {
    if address.is_null() {
        return None;
    }
    match unsafe { (*address).sa_family } {
        AF_INET => {
            let v4 = unsafe { &*address.cast::<SOCKADDR_IN>() };
            let raw = unsafe { v4.sin_addr.S_un.S_addr };
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(raw))))
        }
        AF_INET6 => {
            let v6 = unsafe { &*address.cast::<SOCKADDR_IN6>() };
            Some(IpAddr::V6(Ipv6Addr::from(unsafe { v6.sin6_addr.u.Byte })))
        }
        _ => None,
    }
}

/// Resolves `name` once through `getaddrinfo` and frees the result with `freeaddrinfo`.
/// Errs with the resolver's own error code. Call `wsa_startup` first.
pub fn resolve_ansi(name: &str) -> Result<Vec<IpAddr>, i32> {
    let node = CString::new(name).unwrap_or_else(|_| setup_error("a host name holds a NUL"));
    let hints = ADDRINFOA {
        ai_family: i32::from(AF_UNSPEC),
        ai_socktype: SOCK_STREAM,
        ..unsafe { std::mem::zeroed() }
    };
    let mut head: *mut ADDRINFOA = ptr::null_mut();
    let no_service = ptr::null();
    let code = unsafe { getaddrinfo(node.as_ptr().cast(), no_service, &hints, &mut head) };
    if code != 0 {
        return Err(code);
    }
    let mut addresses = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: getaddrinfo succeeded, so the chain is valid until freeaddrinfo.
        let entry = unsafe { &*cursor };
        addresses.extend(unsafe { socket_address_ip(entry.ai_addr) });
        cursor = entry.ai_next;
    }
    unsafe { freeaddrinfo(head) };
    Ok(addresses)
}

/// Resolves `name` once through `GetAddrInfoW` and frees the result with `FreeAddrInfoW`.
/// Errs with the resolver's own error code. Call `wsa_startup` first.
pub fn resolve_wide(name: &str) -> Result<Vec<IpAddr>, i32> {
    let node = wide(name);
    let hints = ADDRINFOW {
        ai_family: i32::from(AF_UNSPEC),
        ai_socktype: SOCK_STREAM,
        ..unsafe { std::mem::zeroed() }
    };
    let mut head: *mut ADDRINFOW = ptr::null_mut();
    let no_service = ptr::null();
    let code = unsafe { GetAddrInfoW(node.as_ptr(), no_service, &hints, &mut head) };
    if code != 0 {
        return Err(code);
    }
    let mut addresses = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: GetAddrInfoW succeeded, so the chain is valid until FreeAddrInfoW.
        let entry = unsafe { &*cursor };
        addresses.extend(unsafe { socket_address_ip(entry.ai_addr) });
        cursor = entry.ai_next;
    }
    unsafe { FreeAddrInfoW(head) };
    Ok(addresses)
}

/// A socket address in the form the raw `ws2_32` calls take.
pub enum RawAddress {
    V4(SOCKADDR_IN),
    V6(SOCKADDR_IN6),
}

impl RawAddress {
    pub fn new(address: SocketAddr) -> Self {
        match address {
            SocketAddr::V4(v4) => Self::V4(SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: v4.port().to_be(),
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from(*v4.ip()).to_be(),
                    },
                },
                sin_zero: [0; 8],
            }),
            SocketAddr::V6(v6) => Self::V6(SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: v6.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: v6.scope_id(),
                },
            }),
        }
    }

    pub fn as_ptr(&self) -> *const SOCKADDR {
        match self {
            Self::V4(v4) => (v4 as *const SOCKADDR_IN).cast(),
            Self::V6(v6) => (v6 as *const SOCKADDR_IN6).cast(),
        }
    }

    pub fn length(&self) -> i32 {
        match self {
            Self::V4(_) => size_of::<SOCKADDR_IN>() as i32,
            Self::V6(_) => size_of::<SOCKADDR_IN6>() as i32,
        }
    }
}

/// The address `getsockname` or `getpeername` wrote into `storage`, for IPv4 and IPv6.
pub fn socket_addr(storage: &SOCKADDR_STORAGE) -> Option<SocketAddr> {
    let address: *const SOCKADDR = (storage as *const SOCKADDR_STORAGE).cast();
    // SAFETY: the storage is large enough for either family, and its family field says which.
    let ip = unsafe { socket_address_ip(address) }?;
    let port = match storage.ss_family {
        AF_INET => unsafe { (*address.cast::<SOCKADDR_IN>()).sin_port },
        _ => unsafe { (*address.cast::<SOCKADDR_IN6>()).sin6_port },
    };
    Some(SocketAddr::new(ip, u16::from_be(port)))
}

/// `getsockname`: the socket's local address, or the Winsock error.
pub fn local_address(sock: SOCKET) -> Result<SocketAddr, i32> {
    let mut storage = SOCKADDR_STORAGE::default();
    let mut length = size_of::<SOCKADDR_STORAGE>() as i32;
    if unsafe { getsockname(sock, (&raw mut storage).cast(), &mut length) } == SOCKET_ERROR {
        return Err(wsa_error());
    }
    socket_addr(&storage).ok_or(0)
}

/// A new TCP socket of `family` (`AF_INET` or `AF_INET6`), closed on drop.
pub fn tcp_socket(family: u16) -> OwnedSocket {
    wsa_startup();
    let sock = unsafe { socket(i32::from(family), SOCK_STREAM, IPPROTO_TCP) };
    if sock == INVALID_SOCKET {
        setup_error(format!(
            "socket(family {family}): WSA error {}",
            wsa_error()
        ));
    }
    // SAFETY: the socket is open and ours.
    unsafe { OwnedSocket::from_raw_socket(sock as RawSocket) }
}

/// Whether a socket's calls block or return `WSAEWOULDBLOCK`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Blocking {
    Blocking,
    NonBlocking,
}

pub fn set_blocking(sock: SOCKET, mode: Blocking) {
    let mut non_blocking: u32 = match mode {
        Blocking::Blocking => 0,
        Blocking::NonBlocking => 1,
    };
    if unsafe { ioctlsocket(sock, FIONBIO, &mut non_blocking) } == SOCKET_ERROR {
        setup_error(format!("ioctlsocket(FIONBIO): WSA error {}", wsa_error()));
    }
}

/// A loopback TCP port that is held but has no listener, so a connect to it is refused.
///
/// Binding a listener and dropping it does not keep a port closed: the next connect can be
/// handed that same port as its own source and connect to itself, or another process can
/// start listening there. A socket that is bound but never listens holds the port for as long
/// as it lives, and a connect to it still gets a reset.
pub struct ClosedPort {
    _holder: OwnedSocket,
    pub port: u16,
}

impl ClosedPort {
    pub fn reserve() -> Self {
        wsa_startup();
        let sock = unsafe { socket(i32::from(AF_INET), SOCK_STREAM, IPPROTO_TCP) };
        if sock == INVALID_SOCKET {
            setup_error(format!("socket: WSA error {}", unsafe {
                WSAGetLastError()
            }));
        }
        // SAFETY: the socket is open and ours; OwnedSocket closes it on drop.
        let holder = unsafe { OwnedSocket::from_raw_socket(sock as RawSocket) };
        let any_port = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: 0,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: INADDR_LOOPBACK.to_be(),
                },
            },
            sin_zero: [0; 8],
        };
        let length = size_of::<SOCKADDR_IN>() as i32;
        if unsafe { bind(sock, (&raw const any_port).cast(), length) } == SOCKET_ERROR {
            setup_error(format!("bind: WSA error {}", unsafe { WSAGetLastError() }));
        }
        let mut bound = SOCKADDR_IN::default();
        let mut bound_length = length;
        if unsafe { getsockname(sock, (&raw mut bound).cast(), &mut bound_length) } == SOCKET_ERROR
        {
            setup_error(format!("getsockname: WSA error {}", unsafe {
                WSAGetLastError()
            }));
        }
        Self {
            _holder: holder,
            port: u16::from_be(bound.sin_port),
        }
    }
}
