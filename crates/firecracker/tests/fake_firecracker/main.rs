// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! A stand-in for the `firecracker` binary, so VM lifecycle tests run without KVM.
//!
//! It is started like Firecracker (`fake-firecracker --api-sock <path> [--no-seccomp]`),
//! serves the REST API on that unix socket, appends every request to a log, and can be told
//! to misbehave. It runs no guest.
//!
//! ## Behavior file
//! Optional `fake-firecracker.json` two directories above the socket (the runtime root, since
//! the socket is `<root>/<vm_id>/api.sock`), so concurrent tests do not share settings:
//!
//! | key | effect |
//! |---|---|
//! | `request_log` | file that receives one JSON line `{"method","path","body"}` per request |
//! | `liveness_socket` | unix socket the process connects to at start and holds open; the test sees EOF on it exactly when the process is gone |
//! | `exit_before_socket` | print an error and exit with this code before binding |
//! | `never_bind` | stay alive without ever creating the socket |
//! | `fail_on` | `["PUT /boot-source", ...]`: answer 400 to these requests |
//! | `never_running` | `GET /` reports `Not started` even after `InstanceStart` |
//! | `exit_after_instance_start` | answer `InstanceStart`, then exit with this code |
//! | `ignore_ctrl_alt_del` | answer `SendCtrlAltDel` but keep running |
//!
//! Otherwise `InstanceStart` makes `GET /` report `Running`, `PATCH /vm` pauses and resumes,
//! and `SendCtrlAltDel` makes the process remove its socket and exit 0 like a halted guest.

use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Behavior {
    request_log: Option<PathBuf>,
    liveness_socket: Option<PathBuf>,
    exit_before_socket: Option<i32>,
    never_bind: bool,
    fail_on: Vec<String>,
    never_running: bool,
    exit_after_instance_start: Option<i32>,
    ignore_ctrl_alt_del: bool,
}

struct Request {
    method: String,
    path: String,
    body: String,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let socket = args
        .windows(2)
        .find(|pair| pair[0] == "--api-sock")
        .map(|pair| PathBuf::from(&pair[1]))
        .expect("--api-sock <path> is required");
    let behavior = load_behavior(&socket);

    // Held until the process ends; the kernel closes it, whichever way that happens.
    let _liveness = behavior
        .liveness_socket
        .as_deref()
        .map(|path| UnixStream::connect(path).expect("connect to the liveness socket"));

    if let Some(code) = behavior.exit_before_socket {
        eprintln!("fake-firecracker: refusing to start");
        std::process::exit(code);
    }
    if behavior.never_bind {
        loop {
            std::thread::park();
        }
    }

    let listener = UnixListener::bind(&socket).expect("bind the API socket");
    let behavior = Arc::new(behavior);
    let instance_state = Arc::new(Mutex::new("Not started"));
    for connection in listener.incoming().flatten() {
        let behavior = Arc::clone(&behavior);
        let instance_state = Arc::clone(&instance_state);
        let socket = socket.clone();
        std::thread::spawn(move || serve(connection, &socket, &behavior, &instance_state));
    }
}

fn load_behavior(socket: &Path) -> Behavior {
    let file = socket
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("fake-firecracker.json"));
    match file.map(std::fs::read_to_string) {
        Some(Ok(text)) => serde_json::from_str(&text).expect("valid fake-firecracker.json"),
        _ => Behavior::default(),
    }
}

fn serve(
    connection: UnixStream,
    socket: &Path,
    behavior: &Behavior,
    instance_state: &Mutex<&'static str>,
) {
    let mut reader = BufReader::new(connection.try_clone().expect("clone the connection"));
    let mut writer = connection;
    while let Some(request) = read_request(&mut reader) {
        record(behavior, &request);
        let key = format!("{} {}", request.method, request.path);
        if behavior.fail_on.contains(&key) {
            respond(
                &mut writer,
                "400 Bad Request",
                r#"{"fault_message":"injected failure"}"#,
            );
            continue;
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/") => {
                let state = *instance_state.lock().unwrap();
                let body = format!(
                    r#"{{"id":"fake","state":"{state}","vmm_version":"fake","app_name":"Firecracker"}}"#
                );
                respond(&mut writer, "200 OK", &body);
            }
            ("PUT", "/actions") if request.body.contains("InstanceStart") => {
                if !behavior.never_running {
                    *instance_state.lock().unwrap() = "Running";
                }
                respond(&mut writer, "204 No Content", "");
                if let Some(code) = behavior.exit_after_instance_start {
                    std::process::exit(code);
                }
            }
            ("PUT", "/actions") if request.body.contains("SendCtrlAltDel") => {
                respond(&mut writer, "204 No Content", "");
                if !behavior.ignore_ctrl_alt_del {
                    let _ = std::fs::remove_file(socket);
                    std::process::exit(0);
                }
            }
            ("PATCH", "/vm") => {
                let state = if request.body.contains("Paused") {
                    "Paused"
                } else {
                    "Running"
                };
                *instance_state.lock().unwrap() = state;
                respond(&mut writer, "204 No Content", "");
            }
            _ => respond(&mut writer, "204 No Content", ""),
        }
    }
}

/// One HTTP/1.1 request, or `None` when the peer closed the connection.
fn read_request(reader: &mut BufReader<UnixStream>) -> Option<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut content_length = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok()?;
            }
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn record(behavior: &Behavior, request: &Request) {
    let Some(log) = &behavior.request_log else {
        return;
    };
    let line = serde_json::json!({
        "method": request.method,
        "path": request.path,
        "body": request.body,
    });
    // Appended and closed per request, so the line is on disk before the reply is sent.
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("open the request log");
    writeln!(file, "{line}").expect("write the request log");
}

fn respond(writer: &mut UnixStream, status: &str, body: &str) {
    let response = if body.is_empty() {
        format!("HTTP/1.1 {status}\r\nServer: Firecracker API\r\nConnection: keep-alive\r\n\r\n")
    } else {
        format!(
            "HTTP/1.1 {status}\r\nServer: Firecracker API\r\nConnection: keep-alive\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let _ = writer.write_all(response.as_bytes());
}
