//! incoming --port P --marker M --timeout-s T: an HTTP listener for mirrord's steal and
//! mirror modes.
//!
//! Presses on: the listen, bind and accept hooks. Listens on `0.0.0.0:P`, prints
//! `listening port=P`, then answers every request. A request whose path holds M gets
//! `200 OK` with body `stolen:M`; any other request (a health check, say) gets `200 OK` with
//! body `ignored`. In mirror mode mirrord drops the response, which is fine: arrival is the
//! check.
//! Pass: a request with M arrives within T seconds.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Duration,
};

use mwst_probes::{fail, line, ok, setup_error, start};

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the client to close after the answer, so the answer is delivered
/// before the process exits.
const LINGER: Duration = Duration::from_secs(2);

/// Reads one request head and answers it. Returns whether its path held the marker.
fn serve(stream: TcpStream, marker: &str) -> std::io::Result<bool> {
    stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }
    let path = request_line.split_whitespace().nth(1).unwrap_or("");
    let matched = !marker.is_empty() && path.contains(marker);
    let body = if matched {
        format!("stolen:{marker}")
    } else {
        "ignored".to_owned()
    };
    let mut writer = stream;
    write!(
        writer,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    writer.flush()?;
    if matched {
        let _ = writer.shutdown(std::net::Shutdown::Write);
        writer.set_read_timeout(Some(LINGER))?;
        let mut rest = Vec::new();
        let _ = writer.read_to_end(&mut rest);
    }
    Ok(matched)
}

fn main() {
    let mut args = start("incoming");
    let port: u16 = args.required("--port");
    let marker: String = args.required("--marker");
    let timeout_s: u64 = args.value("--timeout-s", 60);
    args.finish();
    if marker.is_empty() {
        setup_error("--marker must not be empty");
    }

    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .unwrap_or_else(|error| setup_error(format!("bind 0.0.0.0:{port}: {error}")));
    let bound = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(port);
    line(format!("listening port={bound}"));

    let (found, arrived) = mpsc::channel::<()>();
    let accept_marker = marker.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let (found, marker) = (found.clone(), accept_marker.clone());
            thread::spawn(move || {
                if let Ok(true) = serve(stream, &marker) {
                    let _ = found.send(());
                }
            });
        }
    });

    match arrived.recv_timeout(Duration::from_secs(timeout_s)) {
        Ok(()) => {}
        Err(_) => fail(format!(
            "no request with the marker arrived within {timeout_s} s"
        )),
    }
    ok(format!("marker={marker}"));
}
