//! Discord Rich Presence over the local Discord IPC pipe (named pipe on Windows).
//!
//! Shows the playing video (title, channel, elapsed/remaining time and a
//! "Watch on YouTube" button) on the user's Discord profile. Off unless the
//! user enables it in Settings and enters their own Discord Application ID.
//! Any failure (Discord not running, bad ID, pipe closed) disables presence
//! quietly and never interferes with playback.
use crate::media_session::{Snapshot, State};
use gpui_kit::App;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Discord rate-limits presence updates; stay well under it.
const MIN_INTERVAL: Duration = Duration::from_secs(5);
/// How long to wait before retrying a failed connection.
const RETRY_AFTER: Duration = Duration::from_secs(30);

enum Msg {
    /// A new activity payload, or None to clear presence.
    Activity(Option<Value>),
}

pub fn init(cx: &mut App) {
    let (tx, rx) = channel::<Msg>();
    if std::thread::Builder::new().name("discord-presence".into()).spawn(move || worker(rx)).is_err() {
        return;
    }
    let mut last_key = String::new();
    crate::media_session::follow(cx, move |snap, time, _| {
        let activity = activity_for(snap.as_ref(), time);
        // Dedupe on everything except the timestamps, which only need
        // refreshing when the video, state or position jumps (seek).
        let key = match &activity {
            Some(a) => format!(
                "{}|{}|{}",
                a["details"].as_str().unwrap_or_default(),
                a["state"].as_str().unwrap_or_default(),
                a["timestamps"]["start"].as_i64().unwrap_or_default() / 10,
            ),
            None => String::new(),
        };
        if key != last_key {
            last_key = key;
            let _ = tx.send(Msg::Activity(activity));
        }
    });
}

fn activity_for(snap: Option<&Snapshot>, time: f64) -> Option<Value> {
    let s = crate::store::settings_snapshot();
    if !s.discord_presence || s.discord_app_id.trim().is_empty() {
        return None;
    }
    let snap = snap?;
    if snap.state != State::Playing {
        return None;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let speed = if snap.speed > 0.0 { snap.speed } else { 1.0 };
    let start = now - (time.max(0.0) / speed) as i64;
    let mut activity = json!({
        // 3 = Watching
        "type": 3,
        "details": truncate(&snap.title, 128),
        "state": truncate(&snap.channel, 128),
        "timestamps": { "start": start },
        "buttons": [{
            "label": "YouTubeで見る",
            "url": format!("https://www.youtube.com/watch?v={}", snap.id),
        }],
    });
    if snap.duration > 0.0 {
        activity["timestamps"]["end"] = json!(start + (snap.duration / speed) as i64);
    }
    Some(activity)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

struct Conn {
    stream: Box<dyn ReadWrite>,
    app_id: String,
}

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

fn worker(rx: Receiver<Msg>) {
    let mut conn: Option<Conn> = None;
    let mut pending: Option<Option<Value>> = None;
    let mut last_sent: Option<Instant> = None;
    let mut retry_at = Instant::now();
    let mut nonce = 0u64;
    loop {
        let timeout = match (pending.is_some(), last_sent) {
            (true, Some(t)) => MIN_INTERVAL.saturating_sub(t.elapsed()),
            _ => Duration::from_secs(3600),
        };
        match rx.recv_timeout(timeout) {
            Ok(Msg::Activity(a)) => pending = Some(a),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(c) = conn.as_mut() {
                    nonce += 1;
                    let _ = send_activity(c, None, nonce);
                }
                return;
            }
        }
        let Some(activity) = pending.clone() else { continue };
        if last_sent.is_some_and(|t| t.elapsed() < MIN_INTERVAL) {
            continue;
        }
        let app_id = crate::store::settings_snapshot().discord_app_id.trim().to_string();
        if activity.is_none() && conn.is_none() {
            pending = None;
            continue;
        }
        if app_id.is_empty() {
            conn = None;
            pending = None;
            continue;
        }
        if conn.as_ref().is_none_or(|c| c.app_id != app_id) {
            conn = None;
            if Instant::now() < retry_at {
                continue;
            }
            match connect(&app_id) {
                Some(c) => conn = Some(c),
                None => {
                    retry_at = Instant::now() + RETRY_AFTER;
                    // Keep `pending` so a later update retries; drop it if
                    // it only asked to clear.
                    if activity.is_none() {
                        pending = None;
                    }
                    continue;
                }
            }
        }
        nonce += 1;
        let ok = conn.as_mut().is_some_and(|c| send_activity(c, activity.as_ref(), nonce));
        if ok {
            last_sent = Some(Instant::now());
            pending = None;
        } else {
            conn = None;
            retry_at = Instant::now() + RETRY_AFTER;
            if activity.is_none() {
                pending = None;
            }
        }
    }
}

fn connect(app_id: &str) -> Option<Conn> {
    for i in 0..10 {
        let Some(mut stream) = open_pipe(i) else { continue };
        let handshake = json!({ "v": 1, "client_id": app_id });
        if write_frame(&mut stream, 0, &handshake).is_err() {
            continue;
        }
        // Discord answers with a READY dispatch (or closes on a bad ID).
        match read_frame(&mut stream) {
            Some((1, v)) if v["evt"].as_str() != Some("ERROR") => {
                return Some(Conn { stream, app_id: app_id.to_string() });
            }
            _ => continue,
        }
    }
    None
}

#[cfg(windows)]
fn open_pipe(i: u32) -> Option<Box<dyn ReadWrite>> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!(r"\\.\pipe\discord-ipc-{i}"))
        .ok()
        .map(|f| Box::new(f) as Box<dyn ReadWrite>)
}

#[cfg(not(windows))]
fn open_pipe(i: u32) -> Option<Box<dyn ReadWrite>> {
    use std::os::unix::net::UnixStream;
    let bases = [
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os("TMPDIR"),
        std::env::var_os("TMP"),
        std::env::var_os("TEMP"),
    ];
    for base in bases.into_iter().flatten() {
        let path = std::path::PathBuf::from(base).join(format!("discord-ipc-{i}"));
        if let Ok(s) = UnixStream::connect(path) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            return Some(Box::new(s) as Box<dyn ReadWrite>);
        }
    }
    None
}

fn write_frame(stream: &mut dyn ReadWrite, opcode: u32, payload: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    stream.write_all(&frame)?;
    stream.flush()
}

fn read_frame(stream: &mut dyn ReadWrite) -> Option<(u32, Value)> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header).ok()?;
    let opcode = u32::from_le_bytes(header[0..4].try_into().ok()?);
    let len = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    if len > 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).ok()?;
    Some((opcode, serde_json::from_slice(&body).ok()?))
}

fn send_activity(conn: &mut Conn, activity: Option<&Value>, nonce: u64) -> bool {
    let payload = json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": std::process::id(),
            "activity": activity.cloned().unwrap_or(Value::Null),
        },
        "nonce": nonce.to_string(),
    });
    if write_frame(&mut conn.stream, 1, &payload).is_err() {
        return false;
    }
    // Drain the response so the pipe buffer never fills; a missing or
    // error response means the connection is dead.
    matches!(read_frame(&mut conn.stream), Some((1, v)) if v["evt"].as_str() != Some("ERROR"))
}
