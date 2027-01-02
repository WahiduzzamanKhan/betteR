//! Minimal Jupyter messaging client (wire protocol v5.3) over ZeroMQ.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;

const DELIMITER: &[u8] = b"<IDS|MSG>";
const PROTOCOL_VERSION: &str = "5.3";

/// Comm target names, all in one place. The `positron.*` ones are opened by or
/// for the frontend; `ARK_DAP` and `LSP` are server comms ark opens on request.
pub mod comm_target {
    pub const PLOT: &str = "positron.plot";
    pub const HELP: &str = "positron.help";
    pub const VARIABLES: &str = "positron.variables";
    pub const UI: &str = "positron.ui";
    /// Opened by ark for `View(df)` or a variables `view` request.
    pub const DATA_EXPLORER: &str = "positron.dataExplorer";
    pub const ARK_DAP: &str = "ark_dap";
    pub const LSP: &str = "lsp";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub shell_port: u16,
    pub iopub_port: u16,
    pub stdin_port: u16,
    pub control_port: u16,
    pub hb_port: u16,
    pub ip: String,
    pub key: String,
    pub transport: String,
    pub signature_scheme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_name: Option<String>,
}

impl ConnectionInfo {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading connection file {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    fn endpoint(&self, port: u16) -> String {
        format!("{}://{}:{}", self.transport, self.ip, port)
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub header: Value,
    pub parent_header: Value,
    pub content: Value,
}

impl Message {
    pub fn msg_type(&self) -> &str {
        self.header["msg_type"].as_str().unwrap_or("")
    }

    pub fn parent_id(&self) -> Option<&str> {
        self.parent_header["msg_id"].as_str()
    }
}

fn sign(key: Option<&[u8]>, parts: &[&[u8]]) -> String {
    let Some(key) = key else {
        return String::new();
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    for p in parts {
        mac.update(p);
    }
    hex::encode(mac.finalize().into_bytes())
}

/// Checks a hex `signature` against the HMAC of `parts`, in constant time.
fn verify(key: &[u8], parts: &[&[u8]], signature: &[u8]) -> Result<()> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    for p in parts {
        mac.update(p);
    }
    let Ok(expected) = hex::decode(signature) else {
        bail!("invalid message signature");
    };
    mac.verify_slice(&expected).map_err(|_| anyhow::anyhow!("invalid message signature"))
}

/// Parses (and, with a key, verifies) a multipart Jupyter message.
fn decode(frames: &[Vec<u8>], key: Option<&[u8]>) -> Result<Message> {
    let Some(delim) = frames.iter().position(|f| f == DELIMITER) else {
        bail!("malformed Jupyter message: no delimiter");
    };
    if frames.len() < delim + 6 {
        bail!("malformed Jupyter message: too few frames");
    }
    let [signature, header, parent, metadata, content] = [1, 2, 3, 4, 5].map(|i| &frames[delim + i]);
    if let Some(key) = key {
        verify(key, &[header, parent, metadata, content], signature)?;
    }
    Ok(Message {
        header: serde_json::from_slice(header).context("header frame")?,
        parent_header: serde_json::from_slice(parent).context("parent header frame")?,
        content: serde_json::from_slice(content).context("content frame")?,
    })
}

/// Receives one message. One that doesn't decode (bad signature, malformed
/// frames) is reported on stderr and skipped as `Ok(None)`: it's been read off
/// the socket, and losing one message shouldn't end a session. Interrupted
/// waits (`EINTR`) are `Ok(None)` too. Other socket errors are returned.
fn recv_decoded(socket: &zmq::Socket, key: Option<&[u8]>) -> Result<Option<Message>> {
    let frames = match socket.recv_multipart(0) {
        Ok(frames) => frames,
        Err(zmq::Error::EINTR) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    match decode(&frames, key) {
        Ok(msg) => Ok(Some(msg)),
        Err(err) => {
            eprintln!("better: ignored a kernel message that couldn't be decoded: {err:#}");
            Ok(None)
        },
    }
}

/// The key to sign and verify messages with, or `None` when the kernel uses no
/// key. Fails for a signature scheme this client can't verify.
fn signing_key(info: &ConnectionInfo) -> Result<Option<Vec<u8>>> {
    if info.key.is_empty() {
        return Ok(None);
    }
    if info.signature_scheme != "hmac-sha256" {
        bail!("unsupported signature scheme {}", info.signature_scheme);
    }
    Ok(Some(info.key.as_bytes().to_vec()))
}

/// A SUB socket on the kernel's IOPub port, subscribed to everything. It keeps
/// its context alive. Connecting before the kernel binds is fine.
fn subscriber(ctx: &zmq::Context, info: &ConnectionInfo) -> Result<zmq::Socket> {
    let socket = ctx.socket(zmq::SUB)?;
    socket.set_linger(0)?;
    socket.set_subscribe(b"")?;
    socket.connect(&info.endpoint(info.iopub_port))?;
    Ok(socket)
}

/// A listen-only IOPub subscriber.
pub struct IopubListener {
    socket: zmq::Socket,
    key: Option<Vec<u8>>,
}

impl IopubListener {
    /// Subscribes to everything. Connecting before the kernel binds is fine:
    /// ZeroMQ connects (and subscribes) as soon as the port opens.
    pub fn connect(info: &ConnectionInfo) -> Result<Self> {
        let key = signing_key(info)?;
        let socket = subscriber(&zmq::Context::new(), info)?;
        Ok(Self { socket, key })
    }

    /// The next message, or `None` for one that was skipped (see [`recv_decoded`]).
    pub fn recv(&self) -> Result<Option<Message>> {
        recv_decoded(&self.socket, self.key.as_deref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Shell,
    Control,
    Stdin,
    Iopub,
}

pub struct KernelClient {
    shell: zmq::Socket,
    control: zmq::Socket,
    stdin: zmq::Socket,
    iopub: zmq::Socket,
    key: Option<Vec<u8>>,
    session: String,
    alive: Arc<AtomicBool>,
    /// Called with the type and content of each message once it is sent or
    /// received, so a test can act at an exact point in between.
    #[cfg(test)]
    pub tap: Option<Tap>,
}

#[cfg(test)]
pub type Tap = Box<dyn Fn(&str, &Value) + Send>;

impl KernelClient {
    pub fn connect(info: &ConnectionInfo) -> Result<Self> {
        let key = signing_key(info)?;
        let ctx = zmq::Context::new();
        let session = uuid::Uuid::new_v4().to_string();

        // The kernel routes `input_request`s on stdin to the identity that sent
        // the `execute_request` on shell, so both sockets share one identity.
        let identity = session.as_bytes();
        let dealer = |port: u16| -> Result<zmq::Socket> {
            let s = ctx.socket(zmq::DEALER)?;
            s.set_identity(identity)?;
            s.set_linger(0)?;
            s.connect(&info.endpoint(port))?;
            Ok(s)
        };
        let shell = dealer(info.shell_port)?;
        let control = dealer(info.control_port)?;
        let stdin = dealer(info.stdin_port)?;
        let iopub = subscriber(&ctx, info)?;

        let alive = Arc::new(AtomicBool::new(true));
        spawn_heartbeat(ctx.clone(), info.endpoint(info.hb_port), alive.clone());

        Ok(Self {
            shell,
            control,
            stdin,
            iopub,
            key,
            session,
            alive,
            #[cfg(test)]
            tap: None,
        })
    }

    /// False once the kernel has stopped answering heartbeats.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn socket(&self, channel: Channel) -> &zmq::Socket {
        match channel {
            Channel::Shell => &self.shell,
            Channel::Control => &self.control,
            Channel::Stdin => &self.stdin,
            Channel::Iopub => &self.iopub,
        }
    }

    fn sign(&self, parts: &[&[u8]]) -> String {
        sign(self.key.as_deref(), parts)
    }

    /// Sends a message and returns its `msg_id`.
    pub fn send(&self, channel: Channel, msg_type: &str, content: Value) -> Result<String> {
        self.send_with_parent(channel, msg_type, content, json!({}))
    }

    pub fn send_with_parent(
        &self,
        channel: Channel,
        msg_type: &str,
        content: Value,
        parent_header: Value,
    ) -> Result<String> {
        let msg_id = uuid::Uuid::new_v4().to_string();
        let header = json!({
            "msg_id": msg_id,
            "session": self.session,
            // `USER` on Unix, `USERNAME` on Windows.
            "username": std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into()),
            "date": chrono::Utc::now().to_rfc3339(),
            "msg_type": msg_type,
            "version": PROTOCOL_VERSION,
        });
        let header = serde_json::to_vec(&header)?;
        let parent = serde_json::to_vec(&parent_header)?;
        let metadata = b"{}".to_vec();
        let body = serde_json::to_vec(&content)?;
        let signature = self.sign(&[&header, &parent, &metadata, &body]);
        let frames: Vec<&[u8]> = vec![
            DELIMITER,
            signature.as_bytes(),
            &header,
            &parent,
            &metadata,
            &body,
        ];
        self.socket(channel).send_multipart(frames, 0)?;
        #[cfg(test)]
        if let Some(tap) = &self.tap {
            tap(msg_type, &content);
        }
        Ok(msg_id)
    }

    /// Waits up to `timeout` for a message on any of `channels`. `None` when
    /// none came, or one came that didn't decode (see [`recv_decoded`]).
    pub fn poll(&self, channels: &[Channel], timeout: Duration) -> Result<Option<(Channel, Message)>> {
        let mut items: Vec<zmq::PollItem> = channels
            .iter()
            .map(|c| self.socket(*c).as_poll_item(zmq::POLLIN))
            .collect();
        let n = match zmq::poll(&mut items, timeout.as_millis() as i64) {
            Ok(n) => n,
            // Ctrl-C (forwarded to the kernel as an interrupt) lands here.
            Err(zmq::Error::EINTR) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            return Ok(None);
        }
        let ready = items.iter().position(zmq::PollItem::is_readable);
        drop(items);
        let Some(channel) = ready.map(|i| channels[i]) else {
            return Ok(None);
        };
        let msg = recv_decoded(self.socket(channel), self.key.as_deref())?;
        #[cfg(test)]
        if let (Some(tap), Some(msg)) = (&self.tap, &msg) {
            tap(msg.msg_type(), &msg.content);
        }
        Ok(msg.map(|msg| (channel, msg)))
    }

    /// Sends a request and waits for the reply with matching parent on the same
    /// channel. Messages on other channels are left queued.
    pub fn request(&self, channel: Channel, msg_type: &str, content: Value, timeout: Duration) -> Result<Message> {
        let msg_id = self.send(channel, msg_type, content)?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for {msg_type} reply");
            }
            if let Some((_, msg)) = self.poll(&[channel], remaining)?
                && msg.parent_id() == Some(msg_id.as_str())
            {
                return Ok(msg);
            }
        }
    }

    /// Asks `kernel_info` until the kernel answers, waiting for both the shell
    /// reply and an IOPub status for one of the requests (which guarantees the
    /// IOPub subscription is live), and returns the reply. A reply to
    /// any request this call sent counts: the kernel answers them in turn, so
    /// one stuck behind a long `execute` is answered as soon as it ends. Until
    /// the shell answers, requests are resent less and less often, since each
    /// one only queues behind the first.
    ///
    /// `timeout`: `None` waits as long as `abort` allows. `abort` is polled
    /// between messages and fails startup with its error. Other IOPub
    /// messages that arrive meanwhile, such as `.Rprofile` output, go to
    /// `on_other`.
    pub fn wait_ready(
        &self,
        timeout: Option<Duration>,
        mut abort: impl FnMut() -> Option<anyhow::Error>,
        mut on_other: impl FnMut(Message),
    ) -> Result<Value> {
        const FIRST_RETRY: Duration = Duration::from_millis(500);
        const MAX_RETRY: Duration = Duration::from_secs(10);
        let start = Instant::now();
        let mut sent: Vec<String> = Vec::new();
        let (mut next_send, mut retry) = (start, FIRST_RETRY);
        let (mut reply, mut iopub) = (None, false);
        loop {
            if let Some(timeout) = timeout
                && start.elapsed() > timeout
            {
                bail!("kernel did not become ready within {timeout:?}");
            }
            if let Some(err) = abort() {
                return Err(err);
            }
            if Instant::now() >= next_send {
                sent.push(self.send(Channel::Shell, "kernel_info_request", json!({}))?);
                next_send = Instant::now() + retry;
                retry = (retry * 2).min(MAX_RETRY);
            }
            let Some((channel, msg)) = self.poll(&[Channel::Shell, Channel::Iopub], Duration::from_millis(50))? else {
                continue;
            };
            let ours = msg.parent_id().is_some_and(|id| sent.iter().any(|s| s == id));
            match channel {
                Channel::Shell if ours => {
                    reply = Some(msg.content);
                    // The shell is answering: if IOPub missed this request's
                    // status (a subscription still connecting), ask again soon.
                    retry = FIRST_RETRY;
                    next_send = next_send.min(Instant::now() + FIRST_RETRY);
                },
                Channel::Iopub if ours && msg.msg_type() == "status" => iopub = true,
                // Ark names the shell request in progress as the parent of
                // whatever it prints, so `.Rprofile` output, which runs while
                // later requests are answered, can name one of ours.
                Channel::Iopub => on_other(msg),
                _ => {},
            }
            if iopub && let Some(reply) = reply.take() {
                return Ok(reply);
            }
        }
    }

    /// Sends the JSON-RPC message `data` (a request or notification, without
    /// its `"jsonrpc"` field, which is added) to the comm `comm_id`. Returns the
    /// `comm_msg`'s message id, which ark's reply names as its parent.
    pub fn comm_msg(&self, comm_id: &str, mut data: Value) -> Result<String> {
        data["jsonrpc"] = json!("2.0");
        self.send(Channel::Shell, "comm_msg", json!({ "comm_id": comm_id, "data": data }))
    }

    pub fn open_comm(&self, target: &str, data: Value) -> Result<String> {
        let comm_id = uuid::Uuid::new_v4().to_string();
        self.send(
            Channel::Shell,
            "comm_open",
            json!({ "comm_id": comm_id, "target_name": target, "data": data }),
        )?;
        Ok(comm_id)
    }

    /// Opens a server comm (`lsp`, `ark_dap`) and returns its comm id and the
    /// TCP port ark reports in `server_started`. Other IOPub traffic goes to
    /// `on_other`. `abort` is polled between messages and fails with its error.
    pub fn start_server_comm(
        &self,
        target: &str,
        timeout: Duration,
        mut abort: impl FnMut() -> Option<anyhow::Error>,
        mut on_other: impl FnMut(&Message),
    ) -> Result<(String, u16)> {
        let comm_id = self.open_comm(target, json!({ "ip_address": "127.0.0.1" }))?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(err) = abort() {
                return Err(err);
            }
            let Some((_, msg)) = self.poll(&[Channel::Iopub], Duration::from_millis(100))? else {
                continue;
            };
            let data = &msg.content["data"];
            let ours = msg.content["comm_id"] == comm_id.as_str();
            match msg.msg_type() {
                "comm_msg" if ours => {
                    if data["method"] == "server_started"
                        && let Some(port) = data["params"]["port"].as_u64()
                    {
                        let port = u16::try_from(port).with_context(|| format!("ark reported port {port} for its {target} server"))?;
                        return Ok((comm_id, port));
                    }
                },
                // Ark closes the comm when its server failed to start.
                "comm_close" if ours => bail!("ark could not start its {target} server"),
                _ => on_other(&msg),
            }
        }
        bail!("ark did not start its {target} server")
    }
}

/// Pings the kernel's heartbeat socket every second and clears `alive` after
/// several missed pongs.
fn spawn_heartbeat(ctx: zmq::Context, endpoint: String, alive: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let make = || -> Option<zmq::Socket> {
            let s = ctx.socket(zmq::REQ).ok()?;
            s.set_linger(0).ok()?;
            s.connect(&endpoint).ok()?;
            Some(s)
        };
        let mut misses = 0;
        let mut sock = make();
        loop {
            let Some(s) = sock.as_ref() else {
                // No socket, so no way to tell: say the kernel is gone
                // rather than leave it looking alive forever.
                alive.store(false, Ordering::Relaxed);
                return;
            };
            let ok = s.send("ping", 0).is_ok() && matches!(s.poll(zmq::POLLIN, 3000), Ok(n) if n > 0);
            if ok && s.recv_bytes(0).is_ok() {
                misses = 0;
                alive.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_secs(1));
            } else {
                misses += 1;
                if misses >= 3 {
                    alive.store(false, Ordering::Relaxed);
                }
                // A REQ socket that missed its reply is stuck; replace it.
                sock = make();
            }
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const KEY: &[u8] = b"secret";

    fn frames(signature: &str) -> Vec<Vec<u8>> {
        let [header, parent, metadata, content] = [r#"{"msg_type":"status"}"#, "{}", "{}", r#"{"execution_state":"idle"}"#];
        vec![
            b"<IDS|MSG>".to_vec(),
            signature.as_bytes().to_vec(),
            header.as_bytes().to_vec(),
            parent.as_bytes().to_vec(),
            metadata.as_bytes().to_vec(),
            content.as_bytes().to_vec(),
        ]
    }

    fn signed() -> Vec<Vec<u8>> {
        let unsigned = frames("");
        let parts: Vec<&[u8]> = unsigned[2..].iter().map(Vec::as_slice).collect();
        frames(&sign(Some(KEY), &parts))
    }

    #[test]
    fn accepts_a_valid_signature() {
        let msg = decode(&signed(), Some(KEY)).unwrap();
        assert_eq!(msg.msg_type(), "status");
    }

    #[test]
    fn rejects_a_bad_signature() {
        let good = signed();
        let sig = String::from_utf8(good[1].clone()).unwrap();
        // Same length, last hex digit changed.
        let flipped = format!("{}{}", &sig[..sig.len() - 1], if sig.ends_with('0') { '1' } else { '0' });
        for bad in [flipped.as_str(), "", "not hex", &sig[..sig.len() - 2]] {
            assert!(decode(&frames(bad), Some(KEY)).is_err(), "accepted {bad:?}");
        }
        assert!(decode(&good, Some(b"other key")).is_err());
    }

    #[test]
    fn skips_verification_without_a_key() {
        assert!(decode(&frames(""), None).is_ok());
    }

    #[test]
    fn identity_frames_before_the_delimiter_are_skipped() {
        let mut with_ids = vec![b"identity-1".to_vec(), b"identity-2".to_vec()];
        with_ids.extend(signed());
        assert_eq!(decode(&with_ids, Some(KEY)).unwrap().msg_type(), "status");
    }

    #[test]
    fn malformed_messages_are_errors() {
        // No delimiter at all, and an empty message.
        let no_delimiter: Vec<Vec<u8>> = signed().into_iter().skip(1).collect();
        assert!(decode(&no_delimiter, Some(KEY)).unwrap_err().to_string().contains("no delimiter"));
        assert!(decode(&[], None).is_err());
        // Too few frames after the delimiter, one short at a time.
        let full = signed();
        for len in 1..full.len() {
            let err = decode(&full[..len], Some(KEY)).unwrap_err();
            assert!(err.to_string().contains("too few frames"), "{len}: {err}");
        }
        // Identity frames don't count towards the frames after the delimiter.
        let mut short = vec![b"identity".to_vec()];
        short.extend(full[..full.len() - 1].iter().cloned());
        assert!(decode(&short, Some(KEY)).is_err());
    }

    #[test]
    fn non_json_frames_are_errors() {
        for broken in [2, 3, 5] {
            let mut bad = frames("");
            bad[broken] = b"not json".to_vec();
            assert!(decode(&bad, None).is_err(), "frame {broken}");
        }
        // The metadata frame is signed but never parsed.
        let mut odd_metadata = frames("");
        odd_metadata[4] = b"not json".to_vec();
        assert!(decode(&odd_metadata, None).is_ok());
    }

    #[test]
    fn an_empty_key_still_verifies() {
        // An empty `key` in the connection file means no signing, which the
        // caller expresses as `None`; `Some(b"")` is a real (empty) HMAC key.
        let unsigned = frames("");
        let parts: Vec<&[u8]> = unsigned[2..].iter().map(Vec::as_slice).collect();
        let sig = sign(Some(b""), &parts);
        assert_eq!(sig.len(), 64);
        assert!(decode(&frames(&sig), Some(b"")).is_ok());
        assert!(decode(&frames(""), Some(b"")).is_err());
        assert!(decode(&frames(&sig), Some(KEY)).is_err());
        assert_eq!(sign(None, &parts), "");
    }

    #[test]
    fn a_signature_covers_every_signed_frame() {
        let good = signed();
        for tampered in 2..6 {
            let mut bad = good.clone();
            bad[tampered].extend_from_slice(b" ");
            assert!(decode(&bad, Some(KEY)).is_err(), "frame {tampered} is not signed");
        }
    }

    /// A kernel that answers each `kernel_info_request` as ark does when
    /// `.Rprofile` prints while it answers: output whose parent is that
    /// request, then busy, idle and the reply.
    fn fake_kernel() -> ConnectionInfo {
        let (ctx, shell, iopub, info) = fake_sockets();
        std::thread::spawn(move || {
            let _ctx = ctx;
            loop {
                let Ok(frames) = shell.recv_multipart(0) else { return };
                let delim = frames.iter().position(|f| f == DELIMITER).unwrap();
                let parent = frames[delim + 2].clone();
                let message = |msg_type: &str, content: Value| -> Vec<Vec<u8>> {
                    let mut frames = message(msg_type, content);
                    frames[3] = parent.clone();
                    frames
                };
                let publish = |frames: Vec<Vec<u8>>| iopub.send_multipart(frames, 0).unwrap();
                publish(message("stream", json!({ "name": "stdout", "text": "profile output\n" })));
                publish(message("status", json!({ "execution_state": "busy" })));
                publish(message("status", json!({ "execution_state": "idle" })));
                let mut reply = vec![frames[0].clone()];
                reply.extend(message("kernel_info_reply", json!({ "status": "ok" })));
                shell.send_multipart(reply, 0).unwrap();
            }
        });
        info
    }

    /// A kernel that "runs" each execute request, and the log of what it did:
    /// each request's code, and `interrupt`s. The code `busy` runs until it's
    /// interrupted. Like ark, it drops an interrupt that arrives before the code
    /// runs; here one always does (or none comes), the worst case for a client.
    pub(crate) fn executing_kernel() -> (ConnectionInfo, std::sync::mpsc::Receiver<String>) {
        // How long a client that sends no interrupt is waited for.
        const NO_INTERRUPT: i64 = 2000;
        let (ctx, shell, iopub, mut info) = fake_sockets();
        let bind = |kind| {
            let s = ctx.socket(kind).unwrap();
            s.set_linger(0).unwrap();
            s.bind("tcp://127.0.0.1:*").unwrap();
            let port = s.get_last_endpoint().unwrap().unwrap().rsplit(':').next().unwrap().parse().unwrap();
            (s, port)
        };
        let (control, control_port) = bind(zmq::ROUTER);
        let (heartbeat, hb_port) = bind(zmq::REP);
        (info.control_port, info.hb_port) = (control_port, hb_port);
        std::thread::spawn(move || {
            while let Ok(ping) = heartbeat.recv_bytes(0) {
                if heartbeat.send(ping, 0).is_err() {
                    return;
                }
            }
        });
        let (log, logged) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ctx = ctx;
            let note = |what: &str| drop(log.send(what.to_string()));
            let interrupted = || {
                let came = control.poll(zmq::POLLIN, NO_INTERRUPT).unwrap() > 0;
                if came {
                    control.recv_multipart(0).unwrap();
                }
                came
            };
            while let Ok(frames) = shell.recv_multipart(0) {
                let delim = frames.iter().position(|f| f == DELIMITER).unwrap();
                let header: Value = serde_json::from_slice(&frames[delim + 2]).unwrap();
                let request: Value = serde_json::from_slice(&frames[delim + 5]).unwrap();
                let answer = |msg_type: &str, content: Value| {
                    let mut answer = message(msg_type, content);
                    answer[3] = frames[delim + 2].clone();
                    answer
                };
                let publish = |msg_type: &str, content: Value| iopub.send_multipart(answer(msg_type, content), 0).unwrap();
                publish("status", json!({ "execution_state": "busy" }));
                let reply = match header["msg_type"].as_str() {
                    Some("execute_request") => {
                        let code = request["code"].as_str().unwrap();
                        if code == "busy" && interrupted() {
                            note("interrupt while idle");
                        }
                        note(code);
                        publish("execute_input", json!({ "code": code }));
                        if code == "busy" && interrupted() {
                            note("interrupt");
                        }
                        publish("status", json!({ "execution_state": "idle" }));
                        "execute_reply"
                    },
                    Some("kernel_info_request") => "kernel_info_reply",
                    _ => continue,
                };
                let mut routed = vec![frames[0].clone()];
                routed.extend(answer(reply, json!({ "status": "ok" })));
                shell.send_multipart(routed, 0).unwrap();
            }
        });
        (info, logged)
    }

    /// A kernel's shell (ROUTER) and IOPub (PUB) sockets, bound on loopback,
    /// and connection info for them. Nothing listens on the other ports.
    fn fake_sockets() -> (zmq::Context, zmq::Socket, zmq::Socket, ConnectionInfo) {
        let ctx = zmq::Context::new();
        let shell = ctx.socket(zmq::ROUTER).unwrap();
        let iopub = ctx.socket(zmq::PUB).unwrap();
        for s in [&shell, &iopub] {
            s.set_linger(0).unwrap();
            s.bind("tcp://127.0.0.1:*").unwrap();
        }
        let port = |s: &zmq::Socket| s.get_last_endpoint().unwrap().unwrap().rsplit(':').next().unwrap().parse().unwrap();
        let info = ConnectionInfo {
            shell_port: port(&shell),
            iopub_port: port(&iopub),
            stdin_port: free_port(),
            control_port: free_port(),
            hb_port: free_port(),
            ip: "127.0.0.1".into(),
            key: String::new(),
            transport: "tcp".into(),
            signature_scheme: "hmac-sha256".into(),
            kernel_name: None,
        };
        (ctx, shell, iopub, info)
    }

    /// Unsigned frames of a message whose header has `msg_type`.
    fn message(msg_type: &str, content: Value) -> Vec<Vec<u8>> {
        let header = json!({ "msg_id": uuid::Uuid::new_v4().to_string(), "msg_type": msg_type });
        let [header, content] = [header, content].map(|v| serde_json::to_vec(&v).unwrap());
        vec![DELIMITER.to_vec(), vec![], header, b"{}".to_vec(), b"{}".to_vec(), content]
    }

    #[test]
    fn an_undecodable_message_is_skipped_not_fatal() {
        let (ctx, shell, _iopub, info) = fake_sockets();
        std::thread::spawn(move || {
            let _ctx = ctx;
            let frames = shell.recv_multipart(0).unwrap();
            let mut garbage = vec![frames[0].clone()];
            garbage.extend(message("status", json!({})));
            garbage[3] = b"not json".to_vec();
            shell.send_multipart(garbage, 0).unwrap();
            let mut good = vec![frames[0].clone()];
            good.extend(message("kernel_info_reply", json!({})));
            shell.send_multipart(good, 0).unwrap();
            // Keep the socket open until the client is done.
            let _ = shell.recv_multipart(0);
        });
        let client = KernelClient::connect(&info).unwrap();
        client.send(Channel::Shell, "kernel_info_request", json!({})).unwrap();
        let t = Duration::from_secs(10);
        assert!(client.poll(&[Channel::Shell], t).unwrap().is_none());
        let (_, msg) = client.poll(&[Channel::Shell], t).unwrap().unwrap();
        assert_eq!(msg.msg_type(), "kernel_info_reply");
    }

    #[test]
    fn comm_msg_wraps_a_json_rpc_message_for_the_comm() {
        let (ctx, shell, _iopub, info) = fake_sockets();
        let client = KernelClient::connect(&info).unwrap();
        let msg_id = client.comm_msg("c1", json!({ "id": "7", "method": "render" })).unwrap();
        let frames = shell.recv_multipart(0).unwrap();
        let delim = frames.iter().position(|f| f == DELIMITER).unwrap();
        let header: Value = serde_json::from_slice(&frames[delim + 2]).unwrap();
        let content: Value = serde_json::from_slice(&frames[delim + 5]).unwrap();
        assert_eq!((header["msg_type"].as_str(), header["msg_id"].as_str()), (Some("comm_msg"), Some(msg_id.as_str())));
        assert_eq!(content, json!({ "comm_id": "c1", "data": { "jsonrpc": "2.0", "id": "7", "method": "render" } }));
        drop(ctx);
    }

    /// A kernel that answers a server comm's `comm_open` by publishing, until
    /// the test ends: `comm_close` for target `fails`, a `server_started`
    /// with an impossible port for `huge`. Repeated, since a subscription
    /// that's still connecting misses messages.
    fn server_comm_kernel() -> ConnectionInfo {
        let (ctx, shell, iopub, info) = fake_sockets();
        std::thread::spawn(move || {
            let _ctx = ctx;
            let frames = shell.recv_multipart(0).unwrap();
            let delim = frames.iter().position(|f| f == DELIMITER).unwrap();
            let content: Value = serde_json::from_slice(&frames[delim + 5]).unwrap();
            let comm_id = &content["comm_id"];
            let reply = match content["target_name"].as_str() {
                Some("fails") => message("comm_close", json!({ "comm_id": comm_id, "data": {} })),
                _ => message(
                    "comm_msg",
                    json!({ "comm_id": comm_id, "data": { "method": "server_started", "params": { "port": 70000 } } }),
                ),
            };
            for _ in 0..1000 {
                if iopub.send_multipart(reply.clone(), 0).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        info
    }

    #[test]
    fn start_server_comm_fails_as_soon_as_ark_closes_the_comm() {
        for (target, expected) in [("fails", "could not start its fails server"), ("huge", "port 70000")] {
            let client = KernelClient::connect(&server_comm_kernel()).unwrap();
            let start = Instant::now();
            let err = client.start_server_comm(target, Duration::from_secs(15), || None, |_| {}).unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{err:#}");
            assert!(start.elapsed() < Duration::from_secs(10), "waited {:?}", start.elapsed());
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn wait_ready_passes_on_output_that_names_its_request() {
        let client = KernelClient::connect(&fake_kernel()).unwrap();
        let mut other = Vec::new();
        let reply = client
            .wait_ready(Some(Duration::from_secs(20)), || None, |msg| other.push(msg))
            .unwrap();
        assert_eq!(reply["status"], "ok");
        // IOPub may miss the first answers while it subscribes, but not the
        // one that made `wait_ready` return.
        assert!(other.iter().any(|m| m.msg_type() == "stream"), "{other:?}");
        assert!(other.iter().all(|m| m.msg_type() != "status" || m.parent_id().is_none()), "{other:?}");
    }
}
