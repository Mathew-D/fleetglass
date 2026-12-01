//! Umbriel IPC client: one-shot request/reply plus a subscribe stream.

use serde_json::{json, Value};
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub fn socket_path() -> PathBuf {
    if let Ok(p) = env::var("UMBRIEL_SOCKET") {
        return PathBuf::from(p);
    }
    let runtime = env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let disp = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    PathBuf::from(runtime).join(format!("umbriel-{disp}.sock"))
}

fn roundtrip(req: &Value) -> Result<Value, String> {
    let mut s = UnixStream::connect(socket_path()).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    s.write_all(format!("{req}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&s)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
    if let Some(err) = v.get("err") {
        return Err(err.to_string());
    }
    Ok(v.get("ok").cloned().unwrap_or(Value::Null))
}

pub fn windows() -> Vec<Value> {
    roundtrip(&json!({"cmd": "windows"}))
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

/// Raw `outputs` query: connector name, layout position, logical size, scale.
pub fn outputs() -> Vec<Value> {
    roundtrip(&json!({"cmd": "outputs"}))
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

pub fn action(name: &str, fields: &[(&str, Value)]) -> Result<Value, String> {
    let mut req = json!({"cmd": "action", "action": name});
    if let Value::Object(map) = &mut req {
        for (k, v) in fields {
            map.insert((*k).to_string(), v.clone());
        }
    }
    roundtrip(&req)
}

pub fn window_focus(id: &str) {
    let _ = action("window-focus", &[("window", json!(id))]);
}

#[allow(dead_code)] // wired up with ctrl+click in phase 3
pub fn window_minimize(id: &str) {
    let _ = action("window-minimize", &[("window", json!(id))]);
}

pub fn capture_scale(id: &str, scale: f32) {
    let _ = roundtrip(&json!({
        "cmd": "capture-scale",
        "args": [id, format!("{scale:.3}")],
    }));
}

fn window_event_entries(msg: &Value) -> Option<Vec<Value>> {
    let data = msg.get("data")?;
    data.as_array()
        .or_else(|| data.get("windows").and_then(Value::as_array))
        .cloned()
}

/// Spawn a thread streaming `windows` snapshots; events arrive as `Value`s
/// on the returned receiver (the `data` payload of each event). The second
/// return value is an eventfd signalled on every snapshot so the main loop
/// can poll it alongside the wayland socket instead of waking on a fixed
/// tick; -1 if creation failed.
pub fn subscribe_windows() -> (mpsc::Receiver<Vec<Value>>, i32) {
    let (tx, rx) = mpsc::channel();
    let evt = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let path = socket_path();
    thread::spawn(move || {
        loop {
            let res = (|| -> Result<(), String> {
                let mut s = UnixStream::connect(&path).map_err(|e| e.to_string())?;
                s.write_all(
                    b"{\"cmd\":\"subscribe\",\"events\":[\"windows\"]}\n",
                )
                .map_err(|e| e.to_string())?;
                let reader = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
                for line in reader.lines() {
                    let line = line.map_err(|e| e.to_string())?;
                    let msg: Value = match serde_json::from_str(line.trim()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if msg.get("event").and_then(|e| e.as_str()) == Some("windows") {
                        let Some(entries) = window_event_entries(&msg) else {
                            eprintln!("[ipc] invalid windows snapshot");
                            continue;
                        };
                        if tx.send(entries).is_err() {
                            return Ok(());
                        }
                        if evt >= 0 {
                            let one: u64 = 1;
                            unsafe {
                                libc::write(
                                    evt,
                                    &one as *const u64 as *const libc::c_void,
                                    8,
                                );
                            }
                        }
                    }
                }
                Ok(())
            })();
            let _ = res;
            thread::sleep(Duration::from_secs(2));
        }
    });
    (rx, evt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_events_distinguish_empty_snapshots_from_invalid_payloads() {
        assert_eq!(window_event_entries(&json!({"data": []})), Some(vec![]));
        assert_eq!(window_event_entries(&json!({"data": {"windows": []}})), Some(vec![]));
        assert_eq!(window_event_entries(&json!({"data": {}})), None);
        assert_eq!(window_event_entries(&json!({})), None);
    }
}
