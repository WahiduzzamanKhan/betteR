//! Plots. With the UI comm open, ark announces each plot as a `positron.plot`
//! comm carrying a pre-rendered PNG, and re-renders on request at any size and
//! format. Hosted by an IDE, the console relays these to the IDE's plot pane;
//! standalone, it draws them inline in terminals that support images.
//!
//! The same relay carries the IDE's other comm traffic: help, interactive
//! output, the variables comm (environment explorer) and generic comm RPCs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use base64::Engine;
use serde_json::{json, Value};

use crate::config::InlinePlots;
use crate::ide::Ide;
use crate::jupyter::{Channel, KernelClient, Message};

pub const PLOT_COMM_TARGET: &str = "positron.plot";
pub const HELP_COMM_TARGET: &str = "positron.help";
pub const VARIABLES_COMM_TARGET: &str = "positron.variables";
/// Opened by ark for `View(df)` or a variables `view` request.
pub const DATA_EXPLORER_COMM_TARGET: &str = "positron.dataExplorer";

/// ark sends plot updates as unpadded base64; strict decoders (terminals,
/// `atob`) want the padding.
fn pad_base64(data: &str) -> String {
    let mut out: String = data.chars().filter(|c| !c.is_whitespace()).collect();
    while !out.len().is_multiple_of(4) {
        out.push('=');
    }
    out
}

/// A plot result (`{data, mime_type, settings}`) with normalized base64.
fn normalized(result: &Value) -> Value {
    let mut result = result.clone();
    if let Some(data) = result["data"].as_str() {
        result["data"] = Value::String(pad_base64(data));
    }
    result
}

pub enum PlotEvent {
    /// Not a plot message.
    None,
    /// A plot message, already dealt with.
    Handled,
    /// A plot to draw inline (base64 PNG).
    Image(String),
    /// Interactive output (an htmlwidget file, a local web app URL, a file to
    /// open) with no IDE to show it: hand it to the system browser/opener.
    Open { target: String, title: String },
    /// Something only the IDE can show (e.g. `View(df)`): say so.
    Note(&'static str),
}

pub struct PlotRelay {
    ide: Option<Arc<Ide>>,
    ui_comm: Mutex<Option<String>>,
    help_comm: Mutex<Option<String>>,
    variables_comm: Mutex<Option<String>>,
    /// Jupyter `msg_id` of a help-topic lookup -> the IDE's request id.
    pending_help: Mutex<HashMap<String, Value>>,
    comms: Mutex<HashSet<String>>,
    /// Jupyter `msg_id` of a render request -> the IDE's request id.
    pending: Mutex<HashMap<String, Value>>,
    /// Jupyter `msg_id` of a generic comm RPC (`comm_rpc`) -> the IDE's request id.
    pending_rpc: Mutex<HashMap<String, Value>>,
    /// Data explorer comms ark opened, which the IDE shows and addresses by id.
    data_comms: Mutex<HashSet<String>>,
    /// Standalone: comms to close, which the thread that owns the client
    /// sends from [`PlotRelay::send_requests`].
    pending_closes: Mutex<Vec<String>>,
    /// Standalone with an inline image protocol: size new plots from the
    /// terminal's pixel size (see [`PlotRelay::sync_terminal_size`]).
    terminal_sized: AtomicBool,
    /// The terminal size last sent to ark as the render size.
    sent_pixels: Mutex<Option<(u32, u32)>>,
    /// IDE requests not yet sent to ark, with when they were taken from the
    /// channel (see [`PlotRelay::expire_requests`]).
    waiting: Mutex<VecDeque<(Instant, Value)>>,
}

impl PlotRelay {
    pub fn new(ide: Option<Arc<Ide>>) -> Self {
        Self {
            ide,
            ui_comm: Mutex::new(None),
            help_comm: Mutex::new(None),
            variables_comm: Mutex::new(None),
            pending_help: Mutex::new(HashMap::new()),
            comms: Mutex::new(HashSet::new()),
            pending: Mutex::new(HashMap::new()),
            pending_rpc: Mutex::new(HashMap::new()),
            data_comms: Mutex::new(HashSet::new()),
            pending_closes: Mutex::new(Vec::new()),
            terminal_sized: AtomicBool::new(false),
            sent_pixels: Mutex::new(None),
            waiting: Mutex::new(VecDeque::new()),
        }
    }

    /// Turns on sizing of new plots from the terminal's pixel size.
    pub fn size_plots_to_terminal(&self) {
        self.terminal_sized.store(true, Ordering::SeqCst);
    }

    /// Standalone with inline plots: tells ark to render new plots to fit the
    /// terminal, whenever its pixel size changed. The size comes from the
    /// tty's window size (TIOCGWINSZ), a plain ioctl rather than a CSI 14t/16t
    /// query: there is no reply to wait for or to leak into the input, so it
    /// can't delay the prompt, and a terminal that doesn't report pixels
    /// (zero; ConPTY, some multiplexers) leaves ark at its default size.
    /// Hosted, the IDE's own plot settings apply and this does nothing.
    pub fn sync_terminal_size(&self, client: &KernelClient) {
        if !self.terminal_sized.load(Ordering::SeqCst) || self.hosted() {
            return;
        }
        let Some(pixels) = terminal_pixels() else { return };
        let Some(ui) = self.ui_comm.lock().unwrap().clone() else { return };
        let mut sent = self.sent_pixels.lock().unwrap();
        if *sent == Some(pixels) {
            return;
        }
        let (width, height) = plot_size(pixels);
        let result = client.send(
            Channel::Shell,
            "comm_msg",
            json!({
                "comm_id": ui,
                "data": {
                    "jsonrpc": "2.0",
                    "method": "did_change_plots_render_settings",
                    "params": { "settings": {
                        "size": { "width": width, "height": height },
                        "pixel_ratio": 1.0,
                        "format": "png",
                    } },
                },
            }),
        );
        // A failed send is tried again at the next call.
        if result.is_ok() {
            *sent = Some(pixels);
        }
    }

    /// The IDE channel while it's open. After the IDE rejects the console or
    /// drops the connection this is `None`, so everything falls back to what
    /// a console without an IDE does: draw plots inline, open interactive
    /// output in the browser, close the plot and data comms nobody can see.
    fn ide(&self) -> Option<&Arc<Ide>> {
        self.ide.as_ref().filter(|ide| !ide.is_closed())
    }

    pub fn hosted(&self) -> bool {
        self.ide().is_some()
    }

    pub fn set_ui_comm(&self, comm_id: &str) {
        *self.ui_comm.lock().unwrap() = Some(comm_id.to_string());
    }

    pub fn set_help_comm(&self, comm_id: &str) {
        *self.help_comm.lock().unwrap() = Some(comm_id.to_string());
    }

    pub fn set_variables_comm(&self, comm_id: &str) {
        *self.variables_comm.lock().unwrap() = Some(comm_id.to_string());
    }

    /// Records a new plot comm. Standalone, nothing but the latest plot is
    /// ever shown, so the previous comm is queued to close: ark drops a plot's
    /// recording only when its comm closes. Hosted, the IDE's `plot_close`
    /// owns that.
    fn track_plot(&self, comm_id: &str) {
        let mut comms = self.comms.lock().unwrap();
        if self.ide().is_none() {
            let mut pending = self.pending_closes.lock().unwrap();
            pending.extend(comms.drain());
        }
        comms.insert(comm_id.to_string());
    }

    /// The comms still open at exit: the help and variables comms the console
    /// opened, and the plot and data explorer comms it relays.
    pub fn console_comms(&self) -> Vec<String> {
        let help = self.help_comm.lock().unwrap().clone();
        let variables = self.variables_comm.lock().unwrap().clone();
        let mut ids: Vec<String> = help.into_iter().chain(variables).collect();
        ids.extend(self.comms.lock().unwrap().iter().cloned());
        ids.extend(self.data_comms.lock().unwrap().iter().cloned());
        ids
    }

    /// Whether handling `msg` would show something: a plot, interactive
    /// output, a help page, `View()`'s note, or a UI `show_message` (which the
    /// REPL prints). When another client causes one while the console sits at
    /// its prompt, the idle pump wakes the main loop for it instead of leaving
    /// it until the next key press. Hosted, the pump relays these itself.
    pub fn wants_main_loop(&self, msg: &Message) -> bool {
        let c = &msg.content;
        let comm_id = c["comm_id"].as_str();
        let method = c["data"]["method"].as_str().unwrap_or_default();
        let on = |comm: &Mutex<Option<String>>| comm_id.is_some() && comm.lock().unwrap().as_deref() == comm_id;
        match msg.msg_type() {
            "comm_open" => c["target_name"] == PLOT_COMM_TARGET || c["target_name"] == DATA_EXPLORER_COMM_TARGET,
            "comm_msg" if on(&self.ui_comm) => {
                matches!(method, "show_html_file" | "show_url" | "open_with_system" | "show_message")
            },
            "comm_msg" if on(&self.help_comm) => method == "show_help",
            "comm_msg" => {
                matches!(method, "update" | "show") && comm_id.is_some_and(|id| self.comms.lock().unwrap().contains(id))
            },
            _ => false,
        }
    }

    pub fn handle(&self, msg: &Message) -> PlotEvent {
        let c = &msg.content;
        let comm_id = c["comm_id"].as_str().unwrap_or_default();
        if msg.msg_type() == "comm_msg"
            && let Some(id) = msg.parent_id().and_then(|p| self.pending_rpc.lock().unwrap().remove(p))
        {
            if let Some(ide) = self.ide() {
                ide.send(json!({
                    "type": "comm_rpc_reply",
                    "id": id,
                    "result": c["data"]["result"],
                    "error": c["data"]["error"],
                }));
            }
            return PlotEvent::Handled;
        }
        match msg.msg_type() {
            // Environment explorer: `refresh` (full list) and `update` (diff)
            // after each execution, for the global env or the debug frame.
            "comm_msg" if self.variables_comm.lock().unwrap().as_deref() == Some(comm_id) => {
                if let Some(ide) = self.ide() {
                    ide.send(json!({
                        "type": "variables_event",
                        "method": c["data"]["method"],
                        "params": c["data"]["params"],
                    }));
                }
                PlotEvent::Handled
            },
            "comm_msg" if self.ui_comm.lock().unwrap().as_deref() == Some(comm_id) => self.handle_ui(&c["data"]),
            "comm_msg" if self.help_comm.lock().unwrap().as_deref() == Some(comm_id) => self.handle_help(msg),
            "comm_open" if c["target_name"] == PLOT_COMM_TARGET => {
                self.track_plot(comm_id);
                self.announce("plot_open", comm_id, &c["data"]["pre_render"])
            },
            "comm_msg" if self.comms.lock().unwrap().contains(comm_id) => {
                let data = &c["data"];
                let request = msg.parent_id().and_then(|p| self.pending.lock().unwrap().remove(p));
                if let (Some(id), Some(ide)) = (request, self.ide()) {
                    ide.send(json!({
                        "type": "plot_render_reply",
                        "id": id,
                        "result": normalized(&data["result"]),
                        "error": data["error"],
                    }));
                    return PlotEvent::Handled;
                }
                match data["method"].as_str() {
                    Some("update" | "show") => self.announce("plot_update", comm_id, &data["params"]["pre_render"]),
                    _ => PlotEvent::Handled,
                }
            },
            "comm_close" if self.comms.lock().unwrap().remove(comm_id) => {
                if let Some(ide) = self.ide() {
                    ide.send(json!({ "type": "plot_close", "comm_id": comm_id }));
                }
                PlotEvent::Handled
            },
            // Data explorer (`View(df)`): the IDE shows the table and queries
            // it with `comm_rpc`; ark sends `schema_update` / `data_update`
            // when the variable changes and closes the comm when it's gone.
            "comm_open" if c["target_name"] == DATA_EXPLORER_COMM_TARGET => {
                let Some(ide) = self.ide() else {
                    // Nobody can see this table; ark would keep it and
                    // recompute it after every execution.
                    self.pending_closes.lock().unwrap().push(comm_id.to_string());
                    return PlotEvent::Note("[View(): the data viewer only works in VS Code, with the betteR extension]");
                };
                self.data_comms.lock().unwrap().insert(comm_id.to_string());
                ide.send(json!({
                    "type": "comm_open",
                    "comm_id": comm_id,
                    "target": DATA_EXPLORER_COMM_TARGET,
                    "data": c["data"],
                }));
                PlotEvent::Handled
            },
            "comm_msg" if self.data_comms.lock().unwrap().contains(comm_id) => {
                if let Some(ide) = self.ide() {
                    ide.send(json!({
                        "type": "comm_event",
                        "comm_id": comm_id,
                        "method": c["data"]["method"],
                        "params": c["data"]["params"],
                    }));
                }
                PlotEvent::Handled
            },
            "comm_close" if self.data_comms.lock().unwrap().remove(comm_id) => {
                if let Some(ide) = self.ide() {
                    ide.send(json!({ "type": "comm_closed", "comm_id": comm_id }));
                }
                PlotEvent::Handled
            },
            _ => PlotEvent::None,
        }
    }

    /// Interactive output from ark's UI comm: htmlwidgets (`show_html_file`),
    /// web apps such as Shiny (`show_url`) and other files (`open_with_system`).
    /// Other UI events (prompt, width, ...) are left to the REPL.
    fn handle_ui(&self, data: &Value) -> PlotEvent {
        let params = &data["params"];
        // Sent after every execution: the IDE refreshes session state on it.
        // Left to the REPL too, which tracks the prompt.
        if data["method"] == "prompt_state" {
            if let Some(ide) = self.ide() {
                ide.send(json!({ "type": "prompt_state", "params": params }));
            }
            return PlotEvent::None;
        }
        let (target, title) = match data["method"].as_str() {
            Some("show_html_file") => (&params["path"], params["title"].as_str().unwrap_or("R")),
            Some("show_url") => (&params["url"], "R"),
            Some("open_with_system") => (&params["path"], "R"),
            _ => return PlotEvent::None,
        };
        let Some(target) = target.as_str() else {
            return PlotEvent::Handled;
        };
        match self.ide() {
            Some(ide) => {
                ide.send(json!({ "type": data["method"], "params": params }));
                PlotEvent::Handled
            },
            None => PlotEvent::Open {
                target: target.to_string(),
                title: title.to_string(),
            },
        }
    }

    /// Help pages (`?topic`, `help()`, `??search`): `show_help` events carry a
    /// URL on ark's local help proxy. Also replies to IDE topic lookups.
    fn handle_help(&self, msg: &Message) -> PlotEvent {
        let data = &msg.content["data"];
        let request = msg.parent_id().and_then(|p| self.pending_help.lock().unwrap().remove(p));
        if let (Some(id), Some(ide)) = (request, self.ide()) {
            let found = data["result"].as_bool().unwrap_or(false);
            let mut reply = json!({ "type": "help_topic_reply", "id": id, "found": found });
            if !data["error"].is_null() {
                reply["error"] = data["error"].clone();
            }
            ide.send(reply);
            return PlotEvent::Handled;
        }
        if data["method"] != "show_help" {
            return PlotEvent::Handled;
        }
        let params = &data["params"];
        match (self.ide(), params["content"].as_str()) {
            (Some(ide), _) => {
                ide.send(json!({ "type": "show_help", "params": params }));
                PlotEvent::Handled
            },
            (None, Some(url)) if params["kind"] == "url" => PlotEvent::Open {
                target: url.to_string(),
                title: "R help".into(),
            },
            _ => PlotEvent::Handled,
        }
    }

    fn announce(&self, kind: &str, comm_id: &str, pre_render: &Value) -> PlotEvent {
        let pre_render = &normalized(pre_render);
        match self.ide() {
            Some(ide) => {
                ide.send(json!({ "type": kind, "comm_id": comm_id, "pre_render": pre_render }));
                PlotEvent::Handled
            },
            None => match pre_render["data"].as_str() {
                Some(data) if pre_render["mime_type"] == "image/png" => PlotEvent::Image(data.to_string()),
                _ => PlotEvent::Handled,
            },
        }
    }

    /// Takes the IDE's new requests, and drops the ones whose `timeout_ms` is
    /// up before they could be sent to ark (R was busy), answering each with
    /// an error. The IDE has reported those as failed, so they must never run
    /// later: a Clear confirmed during a long model fit would wipe its result.
    /// Needs no kernel client, so the idle pump calls it while R is busy too.
    pub fn expire_requests(&self) {
        let Some(ide) = self.ide() else { return };
        let now = Instant::now();
        let mut waiting = self.waiting.lock().unwrap();
        waiting.extend(ide.take_plot_requests().into_iter().map(|req| (now, req)));
        waiting.retain(|(taken, req)| {
            let expired = expires_after(req).is_some_and(|timeout| now.duration_since(*taken) >= timeout);
            if expired && let Some(reply) = expired_reply(req) {
                ide.send(reply);
            }
            !expired
        });
    }

    /// Sends the IDE's queued plot requests (render, size hints, close) to the kernel.
    pub fn send_requests(&self, client: &KernelClient) {
        let closes = std::mem::take(&mut *self.pending_closes.lock().unwrap());
        for comm_id in closes {
            let _ = client.send(Channel::Shell, "comm_close", json!({ "comm_id": comm_id, "data": {} }));
        }
        self.sync_terminal_size(client);
        let Some(ide) = self.ide() else {
            // The IDE is gone: its data explorers can't be seen any more.
            if self.ide.is_some() {
                let mut pending = self.pending_closes.lock().unwrap();
                pending.extend(self.data_comms.lock().unwrap().drain());
            }
            return;
        };
        self.expire_requests();
        let requests: Vec<Value> = self.waiting.lock().unwrap().drain(..).map(|(_, req)| req).collect();
        for req in requests {
            let comm_id = req["comm_id"].as_str().unwrap_or_default();
            match req["type"].as_str() {
                Some("plot_render") if !self.comms.lock().unwrap().contains(comm_id) => {
                    ide.send(json!({
                        "type": "plot_render_reply",
                        "id": req["id"],
                        "error": { "message": format!("no such plot: {comm_id}") },
                    }));
                },
                Some("plot_render") => {
                    let data = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"].to_string(),
                        "method": "render",
                        "params": {
                            "size": req["size"],
                            "pixel_ratio": req["pixel_ratio"],
                            "format": req["format"],
                        },
                    });
                    match client.send(Channel::Shell, "comm_msg", json!({ "comm_id": comm_id, "data": data })) {
                        Ok(msg_id) => {
                            self.pending.lock().unwrap().insert(msg_id, req["id"].clone());
                        },
                        Err(err) => ide.send(json!({
                            "type": "plot_render_reply",
                            "id": req["id"],
                            "error": { "message": err.to_string() },
                        })),
                    }
                },
                // New plots are pre-rendered at this size, so they arrive sharp.
                // A hint with no reply: if the send fails the kernel is gone,
                // and the IDE sends the size again on its next resize.
                Some("plot_settings") => {
                    if let Some(ui) = self.ui_comm.lock().unwrap().clone() {
                        let _ = client.send(
                            Channel::Shell,
                            "comm_msg",
                            json!({
                                "comm_id": ui,
                                "data": {
                                    "jsonrpc": "2.0",
                                    "method": "did_change_plots_render_settings",
                                    "params": { "settings": {
                                        "size": req["size"],
                                        "pixel_ratio": req["pixel_ratio"],
                                        "format": "png",
                                    } },
                                },
                            }),
                        );
                    }
                },
                // Help for a topic (e.g. F1 in the editor); ark replies with
                // whether it was found and, if so, sends `show_help`.
                Some("help_topic") => {
                    let Some(help) = self.help_comm.lock().unwrap().clone() else {
                        ide.send(json!({ "type": "help_topic_reply", "id": req["id"], "found": false }));
                        continue;
                    };
                    let data = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"].to_string(),
                        "method": "show_help_topic",
                        "params": { "topic": req["topic"] },
                    });
                    // A failed send is answered at once, so F1 doesn't wait out its timeout.
                    match client.send(Channel::Shell, "comm_msg", json!({ "comm_id": help, "data": data })) {
                        Ok(msg_id) => {
                            self.pending_help.lock().unwrap().insert(msg_id, req["id"].clone());
                        },
                        Err(err) => ide.send(json!({
                            "type": "help_topic_reply",
                            "id": req["id"],
                            "found": false,
                            "error": { "message": err.to_string() },
                        })),
                    }
                },
                // A JSON-RPC request on the variables comm (`inspect`, `delete`,
                // ...) or the UI comm (`evaluate_code`); answered with `comm_rpc_reply`.
                Some("comm_rpc") => {
                    let comm = match (req["comm"].as_str(), req["comm_id"].as_str()) {
                        (Some("variables"), _) => self.variables_comm.lock().unwrap().clone(),
                        (Some("ui"), _) => self.ui_comm.lock().unwrap().clone(),
                        (_, Some(id)) if self.data_comms.lock().unwrap().contains(id) => Some(id.to_string()),
                        _ => None,
                    };
                    let Some(comm) = comm else {
                        ide.send(json!({
                            "type": "comm_rpc_reply",
                            "id": req["id"],
                            "error": { "message": format!("comm not available: {}", req["comm"].as_str().or(req["comm_id"].as_str()).unwrap_or_default()) },
                        }));
                        continue;
                    };
                    let mut data = json!({ "jsonrpc": "2.0", "id": req["id"].to_string(), "method": req["method"] });
                    if !req["params"].is_null() {
                        data["params"] = req["params"].clone();
                    }
                    match client.send(Channel::Shell, "comm_msg", json!({ "comm_id": comm, "data": data })) {
                        Ok(msg_id) => {
                            self.pending_rpc.lock().unwrap().insert(msg_id, req["id"].clone());
                        },
                        Err(err) => ide.send(json!({
                            "type": "comm_rpc_reply",
                            "id": req["id"],
                            "error": { "message": err.to_string() },
                        })),
                    }
                },
                // The IDE closed a data explorer: free ark's view of the table.
                Some("comm_close") => {
                    if self.data_comms.lock().unwrap().remove(comm_id) {
                        let _ = client.send(Channel::Shell, "comm_close", json!({ "comm_id": comm_id, "data": {} }));
                    }
                },
                // The IDE dropped the plot from its history: free ark's recording.
                // Only a plot ark still has, as `comm_close` checks for data explorers.
                Some("plot_close") if self.comms.lock().unwrap().remove(comm_id) => {
                    let _ = client.send(Channel::Shell, "comm_close", json!({ "comm_id": comm_id, "data": {} }));
                },
                _ => {},
            }
        }
    }
}

/// The terminal's size in pixels, if it reports one.
/// How long an IDE request may wait to be sent to ark: its `timeout_ms`
/// (what was left of the IDE's own timeout when it sent it). A request
/// without one (from an older extension, or a hint like `plot_settings`) never expires.
fn expires_after(req: &Value) -> Option<Duration> {
    req["timeout_ms"].as_u64().map(Duration::from_millis)
}

/// The answer to a request dropped by [`PlotRelay::expire_requests`]: the
/// request's usual reply, carrying an error that says it was not run.
fn expired_reply(req: &Value) -> Option<Value> {
    let id = &req["id"];
    match req["type"].as_str()? {
        "comm_rpc" => {
            let method = req["method"].as_str().unwrap_or("request");
            Some(json!({
                "type": "comm_rpc_reply",
                "id": id,
                "error": { "message": format!("R stayed busy, so `{method}` was not run") },
            }))
        },
        "plot_render" => Some(json!({
            "type": "plot_render_reply",
            "id": id,
            "error": { "message": "R stayed busy, so the plot was not rendered" },
        })),
        "help_topic" => Some(json!({
            "type": "help_topic_reply",
            "id": id,
            "found": false,
            "error": { "message": "R stayed busy, so help was not looked up" },
        })),
        _ => None,
    }
}

fn terminal_pixels() -> Option<(u32, u32)> {
    let size = crossterm::terminal::window_size().ok()?;
    let (w, h) = (u32::from(size.width), u32::from(size.height));
    (w > 0 && h > 0).then_some((w, h))
}

/// The plot size for a terminal of `pixels`: its full width, half its height.
/// Clamped so a tiny or huge window gives a sane image.
fn plot_size((width, height): (u32, u32)) -> (u32, u32) {
    (width.clamp(200, 3000), (height / 2).clamp(150, 2000))
}

/// Terminal inline-image protocols.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImageProtocol {
    /// iTerm2's OSC 1337 (also WezTerm, VS Code with `terminal.integrated.enableImages`).
    Iterm,
    Kitty,
    /// DEC Sixel (Windows Terminal 1.22+, also xterm, foot, VS Code with
    /// `terminal.integrated.enableImages`). Takes pixels, not a PNG.
    Sixel,
}

/// `startup.inline_plots` other than `auto` overrides detection.
pub fn detect_image_protocol(setting: InlinePlots) -> Option<ImageProtocol> {
    match setting {
        InlinePlots::Iterm => return Some(ImageProtocol::Iterm),
        InlinePlots::Kitty => return Some(ImageProtocol::Kitty),
        InlinePlots::Sixel => return Some(ImageProtocol::Sixel),
        InlinePlots::None => return None,
        InlinePlots::Auto => {},
    }
    detect_from_env(|k| std::env::var(k).unwrap_or_default())
}

/// Picks the protocol from the environment (`var` returns "" when unset).
/// `TERM_PROGRAM` decides first, since the other variables are inherited by
/// anything started from the terminal: tmux drops image sequences, and VS Code
/// started from kitty or iTerm2 has xterm.js, which can't draw kitty graphics.
/// The inherited variables count only when `TERM_PROGRAM` is empty or names
/// the same terminal.
fn detect_from_env(var: impl Fn(&str) -> String) -> Option<ImageProtocol> {
    if !var("TMUX").is_empty() {
        return None;
    }
    match var("TERM_PROGRAM").as_str() {
        "tmux" | "vscode" | "Apple_Terminal" => None,
        "iTerm.app" | "WezTerm" => Some(ImageProtocol::Iterm),
        "ghostty" => Some(ImageProtocol::Kitty),
        "kitty" => Some(ImageProtocol::Kitty),
        "" => {
            if var("TERM") == "xterm-kitty" || var("TERM") == "xterm-ghostty" || !var("KITTY_WINDOW_ID").is_empty() {
                Some(ImageProtocol::Kitty)
            } else if var("LC_TERMINAL") == "iTerm2" {
                Some(ImageProtocol::Iterm)
            } else if !var("WT_SESSION").is_empty() || !var("KONSOLE_VERSION").is_empty() {
                // Windows Terminal 1.22+ and Konsole both draw Sixel.
                Some(ImageProtocol::Sixel)
            } else {
                None
            }
        },
        _ => None,
    }
}

/// Why the terminal gets no inline plots, for the note printed instead.
pub fn no_image_hint() -> &'static str {
    let tp = std::env::var("TERM_PROGRAM").unwrap_or_default();
    if std::env::var("TMUX").is_ok_and(|v| !v.is_empty()) || tp == "tmux" {
        "[plot: tmux can't pass images through; run outside tmux, or set startup.inline_plots]"
    } else if tp == "vscode" {
        "[plot: set startup.inline_plots = \"iterm\" and terminal.integrated.enableImages, or use the VS Code extension's plot pane]"
    } else {
        "[plot: this terminal can't show images; use iTerm2, WezTerm, kitty, Ghostty, Konsole or \
         Windows Terminal, set startup.inline_plots, or the VS Code extension's plot pane]"
    }
}

/// Escape sequence that draws a base64 PNG at the cursor.
pub fn inline_image(protocol: ImageProtocol, png_base64: &str) -> Result<String> {
    // Every source (plot comm, display_data) goes through the same normalization.
    let png_base64 = pad_base64(png_base64);
    let png_base64 = png_base64.as_str();
    Ok(match protocol {
        ImageProtocol::Iterm => format!("\x1b]1337;File=inline=1;preserveAspectRatio=1:{png_base64}\x07"),
        ImageProtocol::Sixel => sixel(png_base64)?,
        ImageProtocol::Kitty => {
            // Kitty takes the payload in chunks of at most 4096 bytes.
            let chunks: Vec<&[u8]> = png_base64.as_bytes().chunks(4096).collect();
            let mut out = String::new();
            for (i, chunk) in chunks.iter().enumerate() {
                let more = u8::from(i + 1 < chunks.len());
                let chunk = std::str::from_utf8(chunk).expect("base64 is ASCII");
                if i == 0 {
                    let _ = write!(out, "\x1b_Ga=T,f=100,m={more};{chunk}\x1b\\");
                } else {
                    let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
                }
            }
            out
        },
    })
}

fn sixel(png_base64: &str) -> Result<String> {
    let png = base64::engine::general_purpose::STANDARD.decode(png_base64)?;
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    // Expand palette and low bit depths, so every image is 8-bit gray or RGB(A).
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or_else(|| anyhow!("PNG too large"))?];
    let info = reader.next_frame(&mut buf)?;
    let pixels = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => pixels.chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err(anyhow!("unexpanded indexed PNG")),
    };
    // No dithering: plots are mostly flat colours and antialiased edges, which
    // fit in 256 colours, and dithering would speckle text and lines.
    let opts = icy_sixel::EncodeOptions { diffusion: 0.0, ..Default::default() };
    Ok(icy_sixel::sixel_encode(&rgba, info.width as usize, info.height as usize, &opts)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plot_size_fits_the_terminal_within_bounds() {
        assert_eq!(plot_size((1200, 800)), (1200, 400));
        assert_eq!(plot_size((50, 40)), (200, 150));
        assert_eq!(plot_size((9000, 9000)), (3000, 2000));
    }

    #[test]
    fn base64_is_padded() {
        assert_eq!(pad_base64("QUJDRA"), "QUJDRA==");
        assert_eq!(pad_base64("QUJD\nRA=="), "QUJDRA==");
        assert_eq!(normalized(&json!({ "data": "QQ", "mime_type": "image/png" }))["data"], "QQ==");
    }

    #[test]
    fn console_comms_lists_everything_to_close() {
        let relay = PlotRelay::new(None);
        relay.set_help_comm("h");
        relay.set_variables_comm("v");
        relay.comms.lock().unwrap().insert("p".into());
        relay.data_comms.lock().unwrap().insert("d".into());
        let mut ids = relay.console_comms();
        ids.sort();
        assert_eq!(ids, ["d", "h", "p", "v"]);
    }

    #[test]
    fn standalone_keeps_only_the_latest_plot_open() {
        let relay = PlotRelay::new(None);
        relay.track_plot("a");
        relay.track_plot("b");
        assert_eq!(*relay.pending_closes.lock().unwrap(), ["a"]);
        assert_eq!(relay.console_comms(), ["b"]);
    }

    fn comm(msg_type: &str, content: Value) -> Message {
        Message { header: json!({ "msg_type": msg_type }), parent_header: json!({}), content }
    }

    #[test]
    fn wakes_the_main_loop_for_what_it_would_show() {
        let relay = PlotRelay::new(None);
        relay.set_ui_comm("ui");
        relay.set_help_comm("help");
        relay.track_plot("p");
        let on = |id: &str, method: &str| comm("comm_msg", json!({ "comm_id": id, "data": { "method": method } }));
        let wakes = |msg: &Message| relay.wants_main_loop(msg);
        assert!(wakes(&comm("comm_open", json!({ "comm_id": "q", "target_name": PLOT_COMM_TARGET }))));
        assert!(wakes(&comm("comm_open", json!({ "comm_id": "d", "target_name": DATA_EXPLORER_COMM_TARGET }))));
        assert!(!wakes(&comm("comm_open", json!({ "comm_id": "x", "target_name": "other" }))));
        assert!(wakes(&on("p", "update")));
        assert!(!wakes(&on("p", "render")));
        assert!(!wakes(&on("unknown", "update")));
        assert!(wakes(&on("help", "show_help")));
        assert!(wakes(&on("ui", "show_url")));
        assert!(wakes(&on("ui", "show_message")));
        assert!(!wakes(&on("ui", "prompt_state")));
        // No comm id never matches a comm.
        assert!(!wakes(&comm("comm_msg", json!({ "data": { "method": "show_url" } }))));
        assert!(!PlotRelay::new(None).wants_main_loop(&comm("comm_msg", json!({ "data": { "method": "show_help" } }))));
    }

    /// An IDE that accepts the console's hello and then hangs up.
    fn dropped_ide() -> Arc<Ide> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || drop(listener.accept()));
        let ide = Ide::connect(port, "token", Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        for _ in 0..500 {
            if ide.is_closed() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ide.is_closed());
        ide
    }

    #[test]
    fn falls_back_to_standalone_when_the_ide_drops() {
        let relay = PlotRelay::new(Some(dropped_ide()));
        assert!(!relay.hosted());
        // A plot is drawn inline, not sent to the dead socket.
        let pre = json!({ "data": "QQ==", "mime_type": "image/png" });
        assert!(matches!(relay.announce("plot_open", "a", &pre), PlotEvent::Image(_)));
        // Only the latest plot stays open, as standalone.
        relay.track_plot("a");
        relay.track_plot("b");
        assert_eq!(*relay.pending_closes.lock().unwrap(), ["a"]);
        // Interactive output goes to the system opener.
        let ui = json!({ "method": "show_url", "params": { "url": "http://localhost:1" } });
        assert!(matches!(relay.handle_ui(&ui), PlotEvent::Open { .. }));
    }

    /// A hosted relay whose IDE is a loopback socket; what the relay sends
    /// to the IDE arrives on the channel, one parsed message at a time.
    fn hosted_relay() -> (PlotRelay, std::sync::mpsc::Receiver<Value>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { return };
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["type"] != "hello" {
                    let _ = tx.send(msg);
                }
            }
        });
        let ide = Ide::connect(port, "token", Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        (PlotRelay::new(Some(ide)), rx)
    }

    fn sent(rx: &std::sync::mpsc::Receiver<Value>) -> Value {
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a message for the IDE")
    }

    fn nothing_sent(rx: &std::sync::mpsc::Receiver<Value>) {
        assert!(rx.recv_timeout(std::time::Duration::from_millis(200)).is_err());
    }

    fn reply(msg_type: &str, parent: &str, content: Value) -> Message {
        Message { header: json!({ "msg_type": msg_type }), parent_header: json!({ "msg_id": parent }), content }
    }

    #[test]
    fn hosted_plots_are_relayed_to_the_ide() {
        let (relay, rx) = hosted_relay();
        assert!(relay.hosted());
        let pre = json!({ "data": "QQ", "mime_type": "image/png" });
        let open = comm("comm_open", json!({ "comm_id": "p", "target_name": PLOT_COMM_TARGET, "data": { "pre_render": pre } }));
        assert!(matches!(relay.handle(&open), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["comm_id"].as_str()), (Some("plot_open"), Some("p")));
        assert_eq!(msg["pre_render"]["data"], "QQ==");
        // Hosted, earlier plots stay open.
        relay.track_plot("q");
        assert!(relay.pending_closes.lock().unwrap().is_empty());

        // An update is announced; a render reply answers the IDE's request.
        let update = comm("comm_msg", json!({ "comm_id": "q", "data": { "method": "update", "params": { "pre_render": pre } } }));
        assert!(matches!(relay.handle(&update), PlotEvent::Handled));
        assert_eq!(sent(&rx)["type"], "plot_update");
        relay.pending.lock().unwrap().insert("m1".into(), json!(7));
        let done = reply("comm_msg", "m1", json!({ "comm_id": "q", "data": { "result": { "data": "QQ" } } }));
        assert!(matches!(relay.handle(&done), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["id"].as_u64()), (Some("plot_render_reply"), Some(7)));
        assert_eq!(msg["result"]["data"], "QQ==");
        assert!(relay.pending.lock().unwrap().is_empty());

        // Closing tells the IDE once; a second close is not ours.
        let close = comm("comm_close", json!({ "comm_id": "q" }));
        assert!(matches!(relay.handle(&close), PlotEvent::Handled));
        assert_eq!(sent(&rx)["type"], "plot_close");
        assert!(matches!(relay.handle(&close), PlotEvent::None));
        nothing_sent(&rx);
    }

    #[test]
    fn standalone_plots_are_drawn_or_ignored() {
        let relay = PlotRelay::new(None);
        let pre = json!({ "data": "QQ", "mime_type": "image/png" });
        let open = comm("comm_open", json!({ "comm_id": "p", "target_name": PLOT_COMM_TARGET, "data": { "pre_render": pre } }));
        assert!(matches!(relay.handle(&open), PlotEvent::Image(data) if data == "QQ=="));
        // Not a PNG: nothing to draw.
        let svg = comm("comm_open", json!({ "comm_id": "s", "target_name": PLOT_COMM_TARGET, "data": { "pre_render": { "data": "x", "mime_type": "image/svg+xml" } } }));
        assert!(matches!(relay.handle(&svg), PlotEvent::Handled));
        // Methods other than update and show are swallowed.
        let other = comm("comm_msg", json!({ "comm_id": "s", "data": { "method": "render" } }));
        assert!(matches!(relay.handle(&other), PlotEvent::Handled));
        // Messages of no comm are not ours.
        assert!(matches!(relay.handle(&comm("comm_msg", json!({ "comm_id": "zz" }))), PlotEvent::None));
        assert!(matches!(relay.handle(&comm("status", json!({}))), PlotEvent::None));
    }

    #[test]
    fn the_data_viewer_needs_the_ide() {
        // Standalone: a note, and the comm is closed so ark doesn't keep it.
        let relay = PlotRelay::new(None);
        let open = comm("comm_open", json!({ "comm_id": "d", "target_name": DATA_EXPLORER_COMM_TARGET, "data": {} }));
        assert!(matches!(relay.handle(&open), PlotEvent::Note(_)));
        assert_eq!(*relay.pending_closes.lock().unwrap(), ["d"]);
        assert!(relay.console_comms().is_empty());

        // Hosted: opened, events and close relayed, then forgotten.
        let (relay, rx) = hosted_relay();
        assert!(matches!(relay.handle(&open), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["target"].as_str()), (Some("comm_open"), Some(DATA_EXPLORER_COMM_TARGET)));
        assert_eq!(relay.console_comms(), ["d"]);
        let event = comm("comm_msg", json!({ "comm_id": "d", "data": { "method": "data_update", "params": { "a": 1 } } }));
        assert!(matches!(relay.handle(&event), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["method"].as_str(), msg["params"]["a"].as_u64()), (Some("comm_event"), Some("data_update"), Some(1)));
        assert!(matches!(relay.handle(&comm("comm_close", json!({ "comm_id": "d" }))), PlotEvent::Handled));
        assert_eq!(sent(&rx)["type"], "comm_closed");
        assert!(relay.console_comms().is_empty());
    }

    #[test]
    fn rpc_replies_go_back_to_the_ide() {
        let (relay, rx) = hosted_relay();
        relay.pending_rpc.lock().unwrap().insert("m".into(), json!(3));
        let answer = reply("comm_msg", "m", json!({ "comm_id": "d", "data": { "result": { "rows": 2 }, "error": null } }));
        assert!(matches!(relay.handle(&answer), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["id"].as_u64(), msg["result"]["rows"].as_u64()), (Some("comm_rpc_reply"), Some(3), Some(2)));
        // An answer is taken once.
        assert!(matches!(relay.handle(&answer), PlotEvent::None));
        nothing_sent(&rx);
    }

    #[test]
    fn variables_and_ui_comms_are_relayed_hosted() {
        let (relay, rx) = hosted_relay();
        relay.set_variables_comm("v");
        relay.set_ui_comm("ui");
        let refresh = comm("comm_msg", json!({ "comm_id": "v", "data": { "method": "refresh", "params": { "n": 1 } } }));
        assert!(matches!(relay.handle(&refresh), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["method"].as_str()), (Some("variables_event"), Some("refresh")));
        // prompt_state is forwarded but left to the REPL too.
        let prompt = comm("comm_msg", json!({ "comm_id": "ui", "data": { "method": "prompt_state", "params": { "p": "> " } } }));
        assert!(matches!(relay.handle(&prompt), PlotEvent::None));
        assert_eq!(sent(&rx)["type"], "prompt_state");
        let url = comm("comm_msg", json!({ "comm_id": "ui", "data": { "method": "show_url", "params": { "url": "http://x" } } }));
        assert!(matches!(relay.handle(&url), PlotEvent::Handled));
        assert_eq!(sent(&rx)["type"], "show_url");
        // Other UI events are the REPL's.
        let width = comm("comm_msg", json!({ "comm_id": "ui", "data": { "method": "working_directory" } }));
        assert!(matches!(relay.handle(&width), PlotEvent::None));
        nothing_sent(&rx);
    }

    #[test]
    fn standalone_ui_and_help_open_in_the_system_browser() {
        let relay = PlotRelay::new(None);
        relay.set_ui_comm("ui");
        relay.set_help_comm("h");
        let ui = |method: &str, params: Value| comm("comm_msg", json!({ "comm_id": "ui", "data": { "method": method, "params": params } }));
        match relay.handle(&ui("show_html_file", json!({ "path": "/t/w.html", "title": "W" }))) {
            PlotEvent::Open { target, title } => assert_eq!((target.as_str(), title.as_str()), ("/t/w.html", "W")),
            _ => panic!("expected Open"),
        }
        match relay.handle(&ui("open_with_system", json!({ "path": "/t/f.pdf" }))) {
            PlotEvent::Open { title, .. } => assert_eq!(title, "R"),
            _ => panic!("expected Open"),
        }
        // No path: nothing to open, but not the REPL's either.
        assert!(matches!(relay.handle(&ui("show_url", json!({}))), PlotEvent::Handled));
        let help = |params: Value| comm("comm_msg", json!({ "comm_id": "h", "data": { "method": "show_help", "params": params } }));
        match relay.handle(&help(json!({ "kind": "url", "content": "http://localhost:1/h" }))) {
            PlotEvent::Open { target, title } => assert_eq!((target.as_str(), title.as_str()), ("http://localhost:1/h", "R help")),
            _ => panic!("expected Open"),
        }
        assert!(matches!(relay.handle(&help(json!({ "kind": "html", "content": "<p>" }))), PlotEvent::Handled));
    }

    #[test]
    fn help_topic_lookups_are_answered_to_the_ide() {
        let (relay, rx) = hosted_relay();
        relay.set_help_comm("h");
        relay.pending_help.lock().unwrap().insert("m".into(), json!(9));
        let found = reply("comm_msg", "m", json!({ "comm_id": "h", "data": { "result": true } }));
        assert!(matches!(relay.handle(&found), PlotEvent::Handled));
        let msg = sent(&rx);
        assert_eq!((msg["type"].as_str(), msg["id"].as_u64(), msg["found"].as_bool()), (Some("help_topic_reply"), Some(9), Some(true)));
        assert!(msg.get("error").is_none());
        relay.pending_help.lock().unwrap().insert("m2".into(), json!(10));
        let failed = reply("comm_msg", "m2", json!({ "comm_id": "h", "data": { "result": false, "error": "no" } }));
        relay.handle(&failed);
        let msg = sent(&rx);
        assert_eq!((msg["found"].as_bool(), msg["error"].as_str()), (Some(false), Some("no")));
        // A page the IDE should show.
        let page = comm("comm_msg", json!({ "comm_id": "h", "data": { "method": "show_help", "params": { "kind": "url", "content": "u" } } }));
        relay.handle(&page);
        assert_eq!(sent(&rx)["type"], "show_help");
    }

    fn detect(vars: &[(&str, &str)]) -> Option<ImageProtocol> {
        detect_from_env(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()).unwrap_or_default())
    }

    #[test]
    fn detects_known_terminals() {
        use ImageProtocol::*;
        assert_eq!(detect(&[("TERM_PROGRAM", "iTerm.app")]), Some(Iterm));
        assert_eq!(detect(&[("TERM_PROGRAM", "WezTerm")]), Some(Iterm));
        assert_eq!(detect(&[("LC_TERMINAL", "iTerm2")]), Some(Iterm));
        assert_eq!(detect(&[("TERM", "xterm-kitty")]), Some(Kitty));
        assert_eq!(detect(&[("KITTY_WINDOW_ID", "3")]), Some(Kitty));
        assert_eq!(detect(&[("TERM_PROGRAM", "ghostty")]), Some(Kitty));
        assert_eq!(detect(&[("TERM", "xterm-ghostty")]), Some(Kitty));
        assert_eq!(detect(&[("KONSOLE_VERSION", "230800")]), Some(Sixel));
        assert_eq!(detect(&[("WT_SESSION", "x")]), Some(Sixel));
        assert_eq!(detect(&[("TERM", "xterm-256color")]), None);
        assert_eq!(detect(&[]), None);
    }

    #[test]
    fn inherited_variables_do_not_override_term_program() {
        // VS Code or tmux started from kitty / iTerm2 / Windows Terminal.
        assert_eq!(detect(&[("TERM_PROGRAM", "vscode"), ("KITTY_WINDOW_ID", "3"), ("TERM", "xterm-kitty")]), None);
        assert_eq!(detect(&[("TERM_PROGRAM", "vscode"), ("LC_TERMINAL", "iTerm2")]), None);
        assert_eq!(detect(&[("TERM_PROGRAM", "vscode"), ("WT_SESSION", "x")]), None);
        assert_eq!(detect(&[("TERM_PROGRAM", "tmux"), ("KITTY_WINDOW_ID", "3")]), None);
        assert_eq!(detect(&[("TERM_PROGRAM", "tmux"), ("LC_TERMINAL", "iTerm2")]), None);
        // Older tmux sets TMUX but not TERM_PROGRAM.
        assert_eq!(detect(&[("TMUX", "/tmp/tmux-1/default,1,0"), ("KITTY_WINDOW_ID", "3")]), None);
        assert_eq!(detect(&[("TERM_PROGRAM", "Apple_Terminal"), ("LC_TERMINAL", "iTerm2")]), None);
    }

    #[test]
    fn inline_image_normalizes_base64() {
        assert_eq!(
            inline_image(ImageProtocol::Iterm, "QUJD\nRA").unwrap(),
            "\x1b]1337;File=inline=1;preserveAspectRatio=1:QUJDRA==\x07"
        );
    }

    #[test]
    fn kitty_payload_is_chunked() {
        let data = "A".repeat(5000);
        let seq = inline_image(ImageProtocol::Kitty, &data).unwrap();
        assert!(seq.starts_with("\x1b_Ga=T,f=100,m=1;"));
        assert!(seq.contains("\x1b_Gm=0;"));
        assert_eq!(seq.matches('A').count(), 5000);
    }

    #[test]
    fn iterm_sequence_wraps_payload() {
        assert_eq!(
            inline_image(ImageProtocol::Iterm, "QUJD").unwrap(),
            "\x1b]1337;File=inline=1;preserveAspectRatio=1:QUJD\x07"
        );
    }

    #[test]
    fn sixel_round_trips_a_png() {
        // 3x2 RGB: red, green, blue / white, black, gray.
        let pixels = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 128, 128, 128];
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 3, 2);
        encoder.set_color(png::ColorType::Rgb);
        encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&png);

        let seq = inline_image(ImageProtocol::Sixel, &data).unwrap();
        assert!(seq.starts_with("\x1bP"), "not a DCS sequence: {seq:?}");
        assert!(seq.ends_with("\x1b\\"));
        // Raster attributes give the size; the decoder pads to a 6-pixel band.
        assert!(seq.contains("\"1;1;3;2"), "no raster attributes: {seq:?}");
        let image = icy_sixel::SixelImage::decode(seq.as_bytes()).unwrap();
        let pixel = |i: usize| &image.pixels[i * 4..i * 4 + 4];
        assert_eq!(pixel(0), &[255, 0, 0, 255]);
        assert_eq!(pixel(4), &[0, 0, 0, 255]);
        // Sixel colours are percentages, so 128 comes back as 127 or 128.
        assert!(pixel(5)[..3].iter().all(|c| c.abs_diff(128) <= 1), "{:?}", pixel(5));
    }

    #[test]
    fn sixel_rejects_garbage() {
        assert!(inline_image(ImageProtocol::Sixel, "QUJD").is_err());
    }
}

#[cfg(test)]
mod expiry_tests {
    use super::*;

    #[test]
    fn only_requests_with_a_timeout_expire() {
        assert_eq!(expires_after(&json!({ "type": "comm_rpc", "timeout_ms": 1500 })), Some(Duration::from_millis(1500)));
        assert_eq!(expires_after(&json!({ "type": "comm_rpc" })), None);
        assert_eq!(expires_after(&json!({ "type": "plot_settings" })), None);
    }

    #[test]
    fn an_expired_request_is_answered_with_an_error() {
        let reply = expired_reply(&json!({ "type": "comm_rpc", "id": 7, "method": "clear", "timeout_ms": 1 })).unwrap();
        assert_eq!(reply["type"], "comm_rpc_reply");
        assert_eq!(reply["id"], 7);
        assert!(reply["error"]["message"].as_str().unwrap().contains("`clear` was not run"));
        let reply = expired_reply(&json!({ "type": "plot_render", "id": 8 })).unwrap();
        assert_eq!((reply["type"].as_str(), reply["id"].as_u64()), (Some("plot_render_reply"), Some(8)));
        assert!(reply["error"].is_object());
        let reply = expired_reply(&json!({ "type": "help_topic", "id": 9 })).unwrap();
        assert_eq!((reply["type"].as_str(), reply["found"].as_bool()), (Some("help_topic_reply"), Some(false)));
        assert!(reply["error"].is_object());
        assert_eq!(expired_reply(&json!({ "type": "plot_close", "comm_id": "a" })), None);
    }
}
