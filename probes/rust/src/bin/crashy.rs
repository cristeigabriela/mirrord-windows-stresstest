//! crashy [--in-thread]: writes through a null pointer, so the process dies with
//! STATUS_ACCESS_VIOLATION.
//!
//! A negative control only: the harness checks it sees the crash, exit code and all, through
//! mirrord. `--in-thread` faults on a second thread instead of the main one.
//! Pass: never "passes"; the expected exit code is STATUS_ACCESS_VIOLATION.

use std::io::Write;

use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
};

fn fault() {
    // SAFETY: none. Faulting is the point of this probe.
    unsafe { std::ptr::null_mut::<u8>().write_volatile(1) };
}

fn main() {
    let in_thread = std::env::args().any(|arg| arg == "--in-thread");

    // No "stopped working" dialog: the crash must end the process, never open a window.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };

    println!("crashy: about to fault in_thread={in_thread}");
    let _ = std::io::stdout().flush();

    if in_thread {
        let _ = std::thread::spawn(fault).join();
    } else {
        fault();
    }
    eprintln!("ERROR crashy: still running after the fault");
    std::process::exit(2);
}
