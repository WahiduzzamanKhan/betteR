//! Channel between the console and its host IDE (the VS Code extension),
//! carried as JSON lines over loopback TCP. The IDE listens on `127.0.0.1`
//! and starts the console with `--ide <port>`, and with a secret token in the
//! `BETTER_IDE_TOKEN` environment variable (not on the command line, where
//! other users could read it). Any local user can connect to the port, so the
//! console's first line is `{"type":"hello","token":"<token>","protocol":N}`,
//! and the IDE closes any connection that doesn't start with the right token.
//!
//! `protocol` is [`PROTOCOL`]. The console and the extension are installed
//! separately, so they can come from different releases. Bump [`PROTOCOL`]
//! whenever a message, or what it means, changes in a way the other side would
//! get wrong, and bump the extension's `PROTOCOL` and `MIN_CONSOLE_VERSION` to
//! match. An IDE that speaks a different protocol (or one before the field
//! existed) answers the hello with `{"type":"incompatible","message":"…"}`,
//! which the console shows, and closes the connection. That message is the
//! one part of the protocol that never changes.
//!
//! Console -> IDE: `dap_port`, `debug` (start/stop), `complete`, `signature` and `resolve` requests,
//! plot events (`plot_open`, `plot_update`, `plot_close`, `plot_render_reply`),
//! interactive output (`show_html_file`, `show_url`, `open_with_system`),
//! help (`show_help`, `help_topic_reply`), environment explorer
//! (`variables_event`, `comm_rpc_reply`), data explorers (`comm_open`,
//! `comm_event`, `comm_closed`) and `prompt_state` after each execution.
//! IDE -> console: `incompatible` (see above), `execute` (code + optional file location), `complete_reply`,
//! `signature_reply`, `resolve_reply` (each with an `error` string instead of its result when the
//! IDE could not answer: the console doesn't cache such a reply),
//! plot requests (`plot_render`, `plot_settings`, `plot_close`), `help_topic`,
//! `comm_rpc` (a JSON-RPC request on the variables or UI comm, or on a data
//! explorer by `comm_id`), `comm_close` (a data explorer).
//!
//! Naming, frozen at protocol 1 because consoles and extensions of different
//! releases have to keep understanding each other: a closed data explorer is
//! `comm_closed` from the console but `comm_close` from the IDE (plots use
//! `plot_close` both ways), and `comm_open` carries `target` although only data
//! explorers are forwarded. The extension also accepts `comm_close` for a
//! closed data explorer and a `comm_open` without `target`, so the next
//! [`PROTOCOL`] bump can settle on one verb per event and drop `target`. Every
//! relay request gets an answer when it has a reply type (`plot_render_reply`,
//! `help_topic_reply`, `comm_rpc_reply`), with an `error` when it couldn't be
//! sent to ark; `plot_settings` and the closes have none and are best effort.
//! A relay request may carry `timeout_ms`, what was left of the IDE's timeout
//! when it was sent, counted by the console from when it receives the request:
//! one still unsent to ark by then (R was busy) is dropped unrun and answered
//! with an `error`, since the IDE reports it as failed.
//! An older console ignores the field, so the IDE can't count on it.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// The version of this channel's messages; see the module doc.
pub const PROTOCOL: u32 = 1;

/// IDE requests relayed to ark's comms by [`crate::plots::CommRelay::relay_requests`].
/// They're routed by this explicit list, not by name prefix, so a new message
/// whose name happens to start with `plot_` or `comm_` doesn't land here by accident.
const RELAY_REQUESTS: &[&str] = &["plot_render", "plot_settings", "plot_close", "help_topic", "comm_rpc", "comm_close"];

pub struct Ide {
    writer: Mutex<TcpStream>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>,
    inbox: Mutex<VecDeque<Value>>,
    /// Plot requests are served by the background IOPub thread without
    /// interrupting line editing, so they're kept apart from `inbox`. Each
    /// with when it arrived, which its `timeout_ms` counts from.
    plot_requests: Mutex<VecDeque<(Instant, Value)>>,
    next_id: AtomicU64,
    /// The IDE closed the connection: requests fail at once instead of
    /// waiting for a reply that can't come.
    closed: Arc<AtomicBool>,
}

impl Ide {
    /// Connects to the IDE on loopback `port`, proves itself with `token`, and
    /// starts reading. `wake` is raised whenever an event that needs the main
    /// loop (e.g. `execute`) arrives, so line editing can yield.
    pub fn connect(port: u16, token: &str, wake: Arc<AtomicBool>) -> Result<Arc<Self>> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .with_context(|| format!("connecting to the IDE on port {port}"))?;
        // Small, latency-sensitive messages (completion requests).
        stream.set_nodelay(true)?;
        let hello = json!({ "type": "hello", "token": token, "protocol": PROTOCOL }).to_string() + "\n";
        stream.write_all(hello.as_bytes()).context("sending hello to the IDE")?;
        let reader = BufReader::new(stream.try_clone()?);
        let ide = Arc::new(Self {
            writer: Mutex::new(stream),
            pending: Mutex::new(HashMap::new()),
            inbox: Mutex::new(VecDeque::new()),
            plot_requests: Mutex::new(VecDeque::new()),
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
        });
        let weak = Arc::downgrade(&ide);
        let closed = ide.closed.clone();
        std::thread::spawn(move || {
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                let Some(ide) = weak.upgrade() else { break };
                let reply = match msg["type"].as_str() {
                    Some("complete_reply") => Some("items"),
                    Some("signature_reply") => Some("help"),
                    Some("resolve_reply") => Some("item"),
                    _ => None,
                };
                if let Some(field) = reply {
                    if let Some(tx) = msg["id"].as_u64().and_then(|id| ide.pending.lock().unwrap().remove(&id)) {
                        // A reply carrying `error` is a failure, not an answer.
                        let _ = tx.send(match msg["error"].as_str() {
                            Some(error) => Err(error.to_string()),
                            None => Ok(msg[field].clone()),
                        });
                    }
                } else if msg["type"].as_str().is_some_and(|t| RELAY_REQUESTS.contains(&t)) {
                    ide.plot_requests.lock().unwrap().push_back((Instant::now(), msg));
                } else {
                    ide.inbox.lock().unwrap().push_back(msg);
                    wake.store(true, Ordering::SeqCst);
                }
            }
            closed.store(true, Ordering::SeqCst);
            // Pending requests fail now rather than at their timeout.
            if let Some(ide) = weak.upgrade() {
                ide.pending.lock().unwrap().clear();
            }
        });
        Ok(ide)
    }

    /// Whether the IDE has closed the connection (or it failed).
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn send(&self, msg: Value) {
        let mut line = msg.to_string();
        line.push('\n');
        let _ = self.writer.lock().unwrap().write_all(line.as_bytes());
    }

    pub fn take_events(&self) -> Vec<Value> {
        self.inbox.lock().unwrap().drain(..).collect()
    }

    /// The queued relay requests, each with when it was received.
    pub fn take_plot_requests(&self) -> Vec<(Instant, Value)> {
        self.plot_requests.lock().unwrap().drain(..).collect()
    }

    /// Asks the IDE's language client about the input: `complete` (the
    /// completion result) or `signature` (signature help). `offset` is a byte
    /// offset into `text`; returned positions are UTF-16.
    pub fn request(&self, kind: &str, text: &str, offset: usize, timeout: Duration) -> Result<Value> {
        self.request_value(json!({ "type": kind, "text": text, "offset": offset }), timeout)
    }

    /// Sends `message` with a fresh `id` and waits for the IDE's reply to it.
    pub fn request_value(&self, mut message: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        // Registered before `closed` is checked: the reader thread sets
        // `closed` before it drops the pending senders, so either this sees
        // it, or the sender is dropped and the wait below ends at once.
        self.pending.lock().unwrap().insert(id, tx);
        if self.is_closed() {
            self.pending.lock().unwrap().remove(&id);
            bail!("the IDE closed the connection");
        }
        message["id"] = json!(id);
        self.send(message);
        let reply = rx.recv_timeout(timeout);
        self.pending.lock().unwrap().remove(&id);
        match reply {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => bail!("the IDE could not answer: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("the IDE didn't answer within {timeout:?}"),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the IDE closed the connection"),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A fake IDE that answers each request with the reply `answer` builds.
    pub(crate) fn fake_ide(answer: impl Fn(&Value) -> Value + Send + 'static) -> Arc<Ide> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines() {
                let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if msg["type"] == "hello" {
                    continue;
                }
                writer.write_all((answer(&msg).to_string() + "\n").as_bytes()).unwrap();
            }
        });
        Ide::connect(port, "token", Arc::new(AtomicBool::new(false))).unwrap()
    }

    #[test]
    fn a_reply_with_an_error_is_an_error_not_an_answer() {
        let ide = fake_ide(|msg| match msg["type"].as_str() {
            Some("complete") => json!({ "type": "complete_reply", "id": msg["id"], "items": [], "error": "boom" }),
            Some("signature") => json!({ "type": "signature_reply", "id": msg["id"], "help": null }),
            _ => json!({ "type": "resolve_reply", "id": msg["id"], "item": { "label": "f" }, "error": "boom" }),
        });
        let t = Duration::from_secs(5);
        assert!(ide.request("complete", "x", 1, t).unwrap_err().to_string().contains("boom"));
        assert!(ide.request_value(json!({ "type": "resolve", "item": {} }), t).is_err());
        // A genuine "nothing here" is still an answer.
        assert_eq!(ide.request("signature", "x", 1, t).unwrap(), Value::Null);
    }

    #[test]
    fn request_errors_say_what_happened() {
        // An IDE that reads the request and hangs up without answering.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(stream).lines();
            let _hello = lines.next();
            let _request = lines.next();
        });
        let ide = Ide::connect(port, "token", Arc::new(AtomicBool::new(false))).unwrap();
        let start = std::time::Instant::now();
        let err = ide.request("complete", "x", 1, Duration::from_secs(30)).unwrap_err();
        assert_eq!(err.to_string(), "the IDE closed the connection");
        assert!(start.elapsed() < Duration::from_secs(10), "waited {:?}", start.elapsed());
        // Once closed, at once.
        assert_eq!(ide.request("complete", "x", 1, Duration::from_secs(30)).unwrap_err().to_string(), "the IDE closed the connection");

        // An IDE that never answers.
        let ide = fake_ide(|_| json!({ "type": "ignored" }));
        let err = ide.request("complete", "x", 1, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.to_string(), "the IDE didn't answer within 100ms");
    }

    #[test]
    fn only_listed_requests_are_relayed_to_ark() {
        let sent = ["plot_render", "plot_settings", "plot_close", "help_topic", "comm_rpc", "comm_close", "execute", "plot_future", "comm_future"];
        let ide = fake_ide(move |msg| json!({ "type": sent[msg["n"].as_u64().unwrap() as usize] }));
        for n in 0..sent.len() {
            ide.send(json!({ "type": "ping", "n": n }));
        }
        let (mut relayed, mut events) = (Vec::new(), Vec::new());
        for _ in 0..500 {
            relayed.extend(ide.take_plot_requests().into_iter().map(|(_, msg)| msg));
            events.extend(ide.take_events());
            if relayed.len() + events.len() == sent.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let types = |msgs: &[Value]| msgs.iter().map(|m| m["type"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(types(&relayed), RELAY_REQUESTS);
        assert_eq!(types(&events), ["execute", "plot_future", "comm_future"]);
    }
}
