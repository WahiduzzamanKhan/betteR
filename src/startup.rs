//! Startup output: what R prints while the session starts, mainly from
//! `.Rprofile` (e.g. renv's "Project loaded"). ark sends it on IOPub before any
//! command runs, so a console that attaches later (the VS Code extension
//! opens its console once the session is ready) would never see it.
//!
//! `better --kernel` therefore subscribes to its own IOPub before R starts and
//! records stream output, up to the first execution, in a file next to the
//! connection file. A console that attaches replays it.
//!
//! Not when a console starts its own kernel (`--no-startup-record`). Ark starts
//! R only once its first IOPub subscriber has connected, so early output isn't
//! dropped. A recorder would be that first subscriber and start R while the
//! console might still be connecting, losing what `.Rprofile` prints. Without
//! one, the console itself is first and sees all of it live.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{json, Value};

use crate::jupyter::{ConnectionInfo, IopubListener, Message};

/// Enough for any realistic startup; stops a runaway profile filling the disk.
const MAX_BYTES: usize = 1 << 20;

/// `kernel.json` -> `kernel.startup.jsonl`.
pub fn path_for(connection_file: &Path) -> PathBuf {
    connection_file.with_extension("startup.jsonl")
}

/// Written in place of what didn't fit in [`MAX_BYTES`].
const TRUNCATED: &str = "[startup output truncated]\n";

/// Starts recording in the background. Must run before the kernel starts R.
/// Failures are reported on stderr, which in kernel mode is the kernel's log.
pub fn record(info: &ConnectionInfo, connection_file: &Path) {
    let listener = match IopubListener::connect(info) {
        Ok(listener) => listener,
        Err(err) => return eprintln!("better: not recording startup output: {err:#}"),
    };
    let path = path_for(connection_file);
    std::thread::spawn(move || {
        // Owner-only, like the connection file: it holds session output. A
        // recording left by an earlier kernel on the same connection file is
        // replaced; `create_private` won't open an existing file or a symlink.
        let _ = std::fs::remove_file(&path);
        let mut file = match crate::kernel::create_private(&path) {
            Ok(file) => file,
            Err(err) => return eprintln!("better: not recording startup output to {}: {err:#}", path.display()),
        };
        if let Err(err) = record_messages(|| listener.recv(), &mut file, MAX_BYTES) {
            eprintln!("better: stopped recording startup output: {err:#}");
        }
    });
}

/// Writes the stream output `next` yields until the first command, at most
/// `max_bytes` of it, then [`TRUNCATED`]. `next` gives `None` for a message
/// it skipped; its errors, and failed writes, end the recording.
fn record_messages(mut next: impl FnMut() -> Result<Option<Message>>, out: &mut impl Write, max_bytes: usize) -> Result<()> {
    let mut written = 0;
    loop {
        let Some(msg) = next()? else { continue };
        match msg.msg_type() {
            // The first command: startup is over.
            "execute_input" => return Ok(()),
            "stream" => {
                let line = json!({ "name": msg.content["name"], "text": msg.content["text"] }).to_string() + "\n";
                written += line.len();
                if written > max_bytes {
                    let marker = json!({ "name": "stderr", "text": TRUNCATED }).to_string() + "\n";
                    return Ok(out.write_all(marker.as_bytes())?);
                }
                out.write_all(line.as_bytes())?;
            },
            _ => {},
        }
    }
}

/// The recorded startup output as `(stream, text)` chunks, in order.
pub fn read(connection_file: &Path) -> Vec<(String, String)> {
    let Ok(file) = std::fs::File::open(path_for(connection_file)) else {
        return vec![];
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .filter_map(|v| Some((v["name"].as_str()?.to_string(), v["text"].as_str()?.to_string())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_sits_next_to_the_connection_file() {
        assert_eq!(path_for(Path::new("/tmp/x/kernel.json")), PathBuf::from("/tmp/x/kernel.startup.jsonl"));
    }

    fn msg(msg_type: &str, content: Value) -> Message {
        Message { header: json!({ "msg_type": msg_type }), parent_header: json!({}), content }
    }

    fn stream(text: &str) -> Message {
        msg("stream", json!({ "name": "stdout", "text": text }))
    }

    /// What `record_messages` writes for `items` (`None`: a skipped message).
    fn recorded(items: Vec<Option<Message>>, max_bytes: usize) -> (String, Result<()>) {
        let mut items = items.into_iter();
        let mut out = Vec::new();
        let result = record_messages(|| items.next().ok_or_else(|| anyhow::anyhow!("socket closed")), &mut out, max_bytes);
        (String::from_utf8(out).unwrap(), result)
    }

    #[test]
    fn recording_skips_undecodable_messages_and_stops_at_the_first_command() {
        let items = vec![Some(stream("a")), None, Some(msg("status", json!({}))), Some(stream("b")), Some(msg("execute_input", json!({}))), Some(stream("c"))];
        let (out, result) = recorded(items, MAX_BYTES);
        result.unwrap();
        assert_eq!(out, "{\"name\":\"stdout\",\"text\":\"a\"}\n{\"name\":\"stdout\",\"text\":\"b\"}\n");
    }

    #[test]
    fn recording_marks_where_it_was_cut_off() {
        let (out, result) = recorded(vec![Some(stream("a")), Some(stream("b")), Some(stream("c"))], 40);
        result.unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert_eq!(lines[1], json!({ "name": "stderr", "text": TRUNCATED }).to_string());
        // A socket error ends it, with the error.
        let (_, result) = recorded(vec![Some(stream("a"))], MAX_BYTES);
        assert_eq!(result.unwrap_err().to_string(), "socket closed");
    }

    #[test]
    fn reads_recorded_chunks_in_order() {
        let dir = std::env::temp_dir().join(format!("better-startup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = dir.join("kernel.json");
        std::fs::write(
            path_for(&conn),
            "{\"name\":\"stdout\",\"text\":\"a\\n\"}\nnot json\n{\"name\":\"stderr\",\"text\":\"b\\n\"}\n",
        )
        .unwrap();
        assert_eq!(read(&conn), vec![("stdout".into(), "a\n".into()), ("stderr".into(), "b\n".into())]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(read(&conn).is_empty());
    }
}
