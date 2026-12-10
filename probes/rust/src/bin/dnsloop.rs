//! dnsloop --mode <ansi|wide|both> --host H --turns N: resolve and free, many times over.
//!
//! Presses on: the resolver hooks and, above all, the free that matches each resolve
//! (`getaddrinfo`/`freeaddrinfo`, `GetAddrInfoW`/`FreeAddrInfoW`). A layer that answers with
//! memory of its own must reclaim it itself; a free that reaches `ws2_32` instead faults only
//! later, when the allocator hands the same address out again. One turn proves nothing, so
//! this loops.
//! Pass: every turn resolves to at least one address, and the process survives the loop.

use std::time::Instant;

use mwst_probes::{fail, metric, ok, resolve_ansi, resolve_wide, setup_error, start, wsa_startup};

fn main() {
    let mut args = start("dnsloop");
    let mode: String = args.value("--mode", "both".to_owned());
    let host: String = args.value("--host", "localhost".to_owned());
    let turns: u64 = args.value("--turns", 2000);
    args.finish();

    let (ansi, wide) = match mode.as_str() {
        "ansi" => (true, false),
        "wide" => (false, true),
        "both" => (true, true),
        other => setup_error(format!("--mode must be ansi, wide or both, not `{other}`")),
    };

    wsa_startup();
    let started = Instant::now();
    for turn in 0..turns {
        if ansi {
            match resolve_ansi(&host) {
                Ok(addresses) if !addresses.is_empty() => {}
                Ok(_) => fail(format!(
                    "turn {turn}: getaddrinfo({host}) returned no address"
                )),
                Err(code) => fail(format!(
                    "turn {turn}: getaddrinfo({host}) failed with {code}"
                )),
            }
        }
        if wide {
            match resolve_wide(&host) {
                Ok(addresses) if !addresses.is_empty() => {}
                Ok(_) => fail(format!(
                    "turn {turn}: GetAddrInfoW({host}) returned no address"
                )),
                Err(code) => fail(format!(
                    "turn {turn}: GetAddrInfoW({host}) failed with {code}"
                )),
            }
        }
    }
    metric("elapsed_ms", started.elapsed().as_millis() as u64);
    ok(format!("turns={turns}"));
}
