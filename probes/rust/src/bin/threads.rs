//! threads --waves W --per-wave T: create and join T threads, W times over.
//!
//! Presses on: DLL thread attach and detach churn. Every thread start and exit runs the
//! layer's thread callbacks; each thread also makes a small syscall and a file metadata call,
//! so it does hooked work while the next ones start.
//! Pass: every thread returns its own result, and the total is exactly W * T.

use std::{thread, time::Instant};

use mwst_probes::{fail, metric, ok, self_exe, setup_error, start};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

fn main() {
    let mut args = start("threads");
    let waves: usize = args.value("--waves", 20);
    let per_wave: usize = args.value("--per-wave", 64);
    args.finish();

    let exe = self_exe();
    let started = Instant::now();
    let mut total = 0usize;
    for wave in 0..waves {
        let handles: Vec<_> = (0..per_wave)
            .map(|index| {
                let exe = exe.clone();
                thread::Builder::new()
                    .spawn(move || -> Result<usize, String> {
                        let ticks = unsafe { GetTickCount64() };
                        if ticks == 0 {
                            return Err("GetTickCount64 returned 0".to_owned());
                        }
                        let length = std::fs::metadata(&exe)
                            .map_err(|error| format!("metadata {}: {error}", exe.display()))?
                            .len();
                        if length == 0 {
                            return Err(format!("{} has length 0", exe.display()));
                        }
                        Ok(index)
                    })
                    .unwrap_or_else(|error| {
                        setup_error(format!("wave {wave} thread {index}: {error}"))
                    })
            })
            .collect();
        for (index, handle) in handles.into_iter().enumerate() {
            match handle.join() {
                Ok(Ok(returned)) if returned == index => total += 1,
                Ok(Ok(returned)) => fail(format!(
                    "wave {wave} thread {index} returned {returned}, expected {index}"
                )),
                Ok(Err(error)) => fail(format!("wave {wave} thread {index}: {error}")),
                Err(_) => fail(format!("wave {wave} thread {index} panicked")),
            }
        }
    }

    let expected = waves * per_wave;
    if total != expected {
        fail(format!("{total} threads finished, expected {expected}"));
    }
    metric("elapsed_ms", started.elapsed().as_millis() as u64);
    ok(format!("total={total}"));
}
