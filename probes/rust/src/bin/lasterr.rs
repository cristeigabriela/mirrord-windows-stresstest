//! lasterr: a hooked call must leave the caller's last error as Windows set it.
//!
//! Presses on: the layer's own work around a hooked call (logging, bookkeeping). Any Win32
//! call it makes sets the thread's last error, so unless it saves and restores it, the caller
//! reads the layer's error instead of the real one. Run with a verbose log level for the most
//! pressure. Each case clears the last error first, then checks the code the call leaves:
//! - `GetProcAddress` of a missing name: ERROR_PROC_NOT_FOUND
//! - `CreateProcessW` of a missing exe: ERROR_FILE_NOT_FOUND
//! - `closesocket(INVALID_SOCKET)`: WSAENOTSOCK
//! - a blocking connect to a closed loopback port: WSAECONNREFUSED
//!
//! Pass: all four codes are exactly as Windows documents them.

use std::{mem::size_of, ptr};

use mwst_probes::{ClosedPort, fail, ok, start, wide, wsa_startup};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PROC_NOT_FOUND, GetLastError, NO_ERROR, SetLastError,
    },
    Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, INADDR_LOOPBACK, INVALID_SOCKET, IPPROTO_TCP, SOCK_STREAM,
        SOCKADDR, SOCKADDR_IN, WSAECONNREFUSED, WSAENOTSOCK, WSAGetLastError, WSASetLastError,
        closesocket, connect, getsockname, socket,
    },
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        Threading::{CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW},
    },
};

/// One case: Ok when the call left the documented code, Err naming what it left instead.
type Check = fn() -> Result<(), String>;

fn proc_not_found() -> Result<(), String> {
    let module_name = wide("kernel32.dll");
    let module = unsafe { GetModuleHandleW(module_name.as_ptr()) };
    if module.is_null() {
        return Err("GetModuleHandleW(kernel32.dll) returned null".to_owned());
    }
    unsafe { SetLastError(NO_ERROR) };
    let address = unsafe { GetProcAddress(module, c"MwstNoSuchFunction".as_ptr().cast()) };
    let error = unsafe { GetLastError() };
    if address.is_some() {
        return Err("GetProcAddress found a function that does not exist".to_owned());
    }
    if error != ERROR_PROC_NOT_FOUND {
        return Err(format!(
            "GetProcAddress left last error {error}, expected ERROR_PROC_NOT_FOUND ({ERROR_PROC_NOT_FOUND})"
        ));
    }
    Ok(())
}

fn file_not_found() -> Result<(), String> {
    let mut command_line = wide(format!("mwst-no-such-program-{}.exe", std::process::id()));
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let no_inherit = 0;
    let no_flags = 0;
    unsafe { SetLastError(NO_ERROR) };
    let created = unsafe {
        CreateProcessW(
            ptr::null(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            no_inherit,
            no_flags,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut info,
        )
    };
    let error = unsafe { GetLastError() };
    if created != 0 {
        return Err("CreateProcessW started a program that does not exist".to_owned());
    }
    if error != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "CreateProcessW left last error {error}, expected ERROR_FILE_NOT_FOUND ({ERROR_FILE_NOT_FOUND})"
        ));
    }
    Ok(())
}

fn not_socket() -> Result<(), String> {
    unsafe { WSASetLastError(NO_ERROR as i32) };
    let result = unsafe { closesocket(INVALID_SOCKET) };
    let error = unsafe { WSAGetLastError() };
    if result == 0 {
        return Err("closesocket(INVALID_SOCKET) succeeded".to_owned());
    }
    if error != WSAENOTSOCK {
        return Err(format!(
            "closesocket(INVALID_SOCKET) left WSA error {error}, expected WSAENOTSOCK ({WSAENOTSOCK})"
        ));
    }
    Ok(())
}

fn connection_refused() -> Result<(), String> {
    let closed = ClosedPort::reserve();
    let closed_port = closed.port;
    let sock = unsafe { socket(i32::from(AF_INET), SOCK_STREAM, IPPROTO_TCP) };
    if sock == INVALID_SOCKET {
        return Err(format!("socket: WSA error {}", unsafe {
            WSAGetLastError()
        }));
    }
    let address = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: closed_port.to_be(),
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_addr: INADDR_LOOPBACK.to_be(),
            },
        },
        sin_zero: [0; 8],
    };
    unsafe { WSASetLastError(NO_ERROR as i32) };
    let result = unsafe {
        connect(
            sock,
            (&raw const address).cast::<SOCKADDR>(),
            size_of::<SOCKADDR_IN>() as i32,
        )
    };
    let error = unsafe { WSAGetLastError() };
    if result == 0 {
        // Name the local end: a local port equal to the target port is a TCP self-connect.
        let mut local = SOCKADDR_IN::default();
        let mut local_length = size_of::<SOCKADDR_IN>() as i32;
        unsafe { getsockname(sock, (&raw mut local).cast(), &mut local_length) };
        unsafe { closesocket(sock) };
        return Err(format!(
            "connect to closed port {closed_port} succeeded (local port {})",
            u16::from_be(local.sin_port)
        ));
    }
    unsafe { closesocket(sock) };
    if error != WSAECONNREFUSED {
        return Err(format!(
            "connect to closed port {closed_port} left WSA error {error}, expected WSAECONNREFUSED ({WSAECONNREFUSED})"
        ));
    }
    Ok(())
}

fn main() {
    let args = start("lasterr");
    args.finish();
    wsa_startup();

    let checks: [(&str, Check); 4] = [
        ("GetProcAddress", proc_not_found),
        ("CreateProcessW", file_not_found),
        ("closesocket", not_socket),
        ("connect", connection_refused),
    ];
    let failures: Vec<String> = checks
        .iter()
        .filter_map(|(name, check)| check().err().map(|error| format!("{name}: {error}")))
        .collect();
    if !failures.is_empty() {
        fail(failures.join("; "));
    }
    ok(format!("checks={}", checks.len()));
}
