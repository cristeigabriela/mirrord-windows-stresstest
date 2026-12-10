//! hostname [--expect NAME] [--repeat N]: Winsock's `gethostname`, N times.
//!
//! Presses on: the hostname hook. In cluster mode mirrord can answer with the pod's name, so
//! the harness passes `--expect`; in trace-only mode the local name must come back.
//! Pass: every call returns the same name, and it equals NAME (case-insensitive) when given.

use mwst_probes::{fail, line, ok, start, wsa_startup};
use windows_sys::Win32::Networking::WinSock::{NI_MAXHOST, WSAGetLastError, gethostname};

fn host_name() -> String {
    let mut buffer = [0u8; NI_MAXHOST as usize];
    let result = unsafe { gethostname(buffer.as_mut_ptr(), buffer.len() as i32) };
    if result != 0 {
        fail(format!("gethostname failed: WSA error {}", unsafe {
            WSAGetLastError()
        }));
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

fn main() {
    let mut args = start("hostname");
    let expect: Option<String> = args.optional("--expect");
    let repeat: u32 = args.value("--repeat", 8);
    args.finish();

    wsa_startup();
    let first = host_name();
    if first.is_empty() {
        fail("gethostname returned an empty name");
    }
    for turn in 1..repeat {
        let again = host_name();
        if again != first {
            fail(format!(
                "call {turn} returned {again:?}, the first returned {first:?}"
            ));
        }
    }
    line(format!("hostname={first}"));
    if let Some(expected) = expect
        && !first.eq_ignore_ascii_case(&expected)
    {
        fail(format!("hostname is {first:?}, expected {expected:?}"));
    }
    ok("");
}
