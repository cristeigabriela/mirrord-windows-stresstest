//! quick [code]: exits at once with `code` (default 0), printing nothing.
//!
//! Presses on: the layer-init race. A process that exits as fast as one can is the hardest
//! case for an injected layer still setting itself up.
//! Pass: the exit code is `code`. No `ok` line: output would slow the exit down, and the
//! parent checks the code.

fn main() {
    // No shared helpers and no watchdog thread on purpose: they would add startup work.
    let code: u32 = match std::env::args().nth(1) {
        Some(raw) => raw.parse().unwrap_or_else(|_| {
            eprintln!("ERROR quick: cannot parse exit code `{raw}`");
            std::process::exit(2)
        }),
        None => 0,
    };
    // ExitProcess takes a u32; the cast keeps large codes such as NTSTATUS values intact.
    std::process::exit(code as i32);
}
