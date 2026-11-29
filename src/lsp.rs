//! Console completion via ark's LSP: the input buffer is mirrored into a
//! virtual document and `textDocument/completion` is queried against it, so the
//! console and the editor share one completion engine and one live session.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use reedline::{CompletionResult, CompletionStatus, Completer, Span, Suggestion};
use serde_json::{json, Value};
use unicode_width::UnicodeWidthStr;

use crate::assist::{code_context, Generation, SharedDocs};
use crate::ide::Ide;

const DOC_URI: &str = "untitled:better-console";
/// How long ark may take to answer `initialize`.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// The requests waiting for a response, by id; `None` once the connection is
/// gone.
type Pending = Arc<Mutex<Option<HashMap<i64, mpsc::Sender<Value>>>>>;

/// A connection to ark's LSP. A reader thread owns the socket's read side,
/// with no timeout, so a message that arrives slowly is never cut short and
/// the framing can't slip. It hands each response to the request waiting for
/// its id and drops the ones nobody waits for any more (their request timed
/// out). Each request waits only as long as its caller allows.
pub struct LspClient {
    writer: Arc<Mutex<TcpStream>>,
    pending: Pending,
    next_id: i64,
    version: i32,
}

impl LspClient {
    /// Connects and initializes. `_root` is unused: ark reads only
    /// `workspaceFolders`, and the console sends none, so ark doesn't index
    /// the working directory (which may well be the home directory).
    pub fn connect(port: u16, _root: &std::path::Path) -> Result<Self> {
        let stream = TcpStream::connect(("127.0.0.1", port)).context("connecting to ark LSP")?;
        let mut client = Self::start(stream)?;
        client.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "capabilities": {
                    // ark only speaks UTF-16.
                    "general": { "positionEncodings": ["utf-16"] },
                    "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } },
                },
            }),
            INITIALIZE_TIMEOUT,
        )?;
        client.notify("initialized", json!({}))?;
        client.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": DOC_URI, "languageId": "r", "version": 0, "text": "" } }),
        )?;
        Ok(client)
    }

    /// The client for `stream`, with its reader thread running.
    fn start(stream: TcpStream) -> Result<Self> {
        let reader = BufReader::new(stream.try_clone()?);
        let writer = Arc::new(Mutex::new(stream));
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        std::thread::Builder::new().name("lsp-reader".into()).spawn({
            let (pending, writer) = (pending.clone(), writer.clone());
            move || read_loop(reader, &pending, &writer)
        })?;
        Ok(Self { writer, pending, next_id: 1, version: 0 })
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        send(&self.writer, &json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    /// Sends a request and waits up to `timeout` for its response. A response
    /// that comes later is dropped by the reader thread.
    pub fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = mpsc::channel();
        match self.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(id, tx),
            None => bail!("LSP connection closed"),
        };
        let reply = send(&self.writer, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .and_then(|()| {
                rx.recv_timeout(timeout).map_err(|err| match err {
                    RecvTimeoutError::Timeout => anyhow!("LSP {method} timed out"),
                    RecvTimeoutError::Disconnected => anyhow!("LSP connection closed"),
                })
            });
        if let Some(pending) = self.pending.lock().unwrap().as_mut() {
            pending.remove(&id);
        }
        let msg = reply?;
        if let Some(err) = msg.get("error") {
            bail!("LSP {method} failed: {err}");
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Mirrors the input buffer into the console document.
    fn sync(&mut self, text: &str) -> Result<()> {
        self.version += 1;
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": DOC_URI, "version": self.version },
                "contentChanges": [{ "text": text }],
            }),
        )
    }

    fn position(&self, text: &str, pos: usize) -> Value {
        let (line, character) = byte_to_position(text, pos);
        json!({ "textDocument": { "uri": DOC_URI }, "position": { "line": line, "character": character } })
    }

    /// The LSP completion result for `text` with the cursor at byte `pos`.
    pub fn completions(&mut self, text: &str, pos: usize, timeout: Duration) -> Result<Value> {
        self.sync(text)?;
        let params = self.position(text, pos);
        self.request("textDocument/completion", params, timeout)
    }

    /// The completion item with its documentation filled in (`completionItem/resolve`).
    pub fn resolve(&mut self, item: &Value, timeout: Duration) -> Result<Value> {
        self.request("completionItem/resolve", item.clone(), timeout)
    }

    /// The LSP signature help for the call around byte `pos`, or null.
    pub fn signature_help(&mut self, text: &str, pos: usize, timeout: Duration) -> Result<Value> {
        self.sync(text)?;
        let params = self.position(text, pos);
        self.request("textDocument/signatureHelp", params, timeout)
    }
}

impl Drop for LspClient {
    /// Ends the reader thread.
    fn drop(&mut self) {
        if let Ok(stream) = self.writer.lock() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// Writes one message, whole, so the reader thread's replies can't interleave.
fn send(writer: &Mutex<impl Write>, payload: &Value) -> Result<()> {
    let body = serde_json::to_vec(payload)?;
    let mut message = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    message.extend(body);
    let mut writer = writer.lock().map_err(|_| anyhow!("LSP client unavailable"))?;
    writer.write_all(&message)?;
    Ok(writer.flush()?)
}

/// The body of the next message, or `None` at the end of the stream.
fn read_frame(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut length = None;
    let mut started = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            if started {
                bail!("LSP connection closed mid-message");
            }
            return Ok(None);
        }
        started = true;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            length = Some(v.trim().parse::<usize>()?);
        }
    }
    let mut body = vec![0; length.ok_or_else(|| anyhow!("LSP message without Content-Length"))?];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

/// The reader thread: routes every message until the connection ends, then
/// fails the requests still waiting, and any made later, at once.
fn read_loop(mut reader: impl BufRead, pending: &Pending, writer: &Mutex<impl Write>) {
    while let Ok(Some(body)) = read_frame(&mut reader) {
        // The length was right, so the next message still starts in the right place.
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
            continue;
        };
        if route(msg, pending, writer).is_err() {
            break;
        }
    }
    pending.lock().unwrap().take();
}

fn route(msg: Value, pending: &Pending, writer: &Mutex<impl Write>) -> Result<()> {
    let Some(id) = msg.get("id") else {
        // A notification.
        return Ok(());
    };
    if msg.get("method").is_some() {
        // Server-to-client request (e.g. registerCapability): ack and move on.
        return send(writer, &json!({ "jsonrpc": "2.0", "id": id, "result": null }));
    }
    // A response; one to a request that timed out finds no one waiting.
    let waiting = id.as_i64().and_then(|id| pending.lock().unwrap().as_mut()?.remove(&id));
    if let Some(tx) = waiting {
        let _ = tx.send(msg);
    }
    Ok(())
}

fn byte_to_position(text: &str, pos: usize) -> (u32, u32) {
    let before = &text[..pos];
    let line = before.matches('\n').count() as u32;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let character = before[line_start..].encode_utf16().count();
    (line, character as u32)
}

fn position_to_byte(text: &str, pos: &Value) -> Option<usize> {
    let line = pos["line"].as_u64()? as usize;
    let character = pos["character"].as_u64()? as usize;
    let mut offset = 0;
    for (i, l) in text.split('\n').enumerate() {
        if i == line {
            let mut units = 0;
            for (b, ch) in l.char_indices() {
                if units >= character {
                    return Some(offset + b);
                }
                units += ch.len_utf16();
            }
            return Some(offset + l.len());
        }
        offset += l.len() + 1;
    }
    None
}

/// Start of the R identifier ending at `pos`.
fn word_start(text: &str, pos: usize) -> usize {
    let before = &text[..pos];
    before
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '.' || *c == '_')
        .last()
        .map_or(pos, |(i, _)| i)
}

/// [`ranked_suggestions`] without the items they came from.
#[cfg(test)]
pub fn to_suggestions(text: &str, pos: usize, items: &[Value]) -> Vec<Suggestion> {
    ranked_suggestions(text, pos, items).into_iter().map(|(s, _)| s).collect()
}

/// Converts LSP completion items into reedline suggestions, each with the item
/// it came from: resolves the span to replace, filters by the typed prefix
/// (LSP leaves filtering to clients), and orders by the server's `sortText`.
fn ranked_suggestions<'a>(text: &str, pos: usize, items: &'a [Value]) -> Vec<(Suggestion, &'a Value)> {
    let mut out: Vec<(bool, String, Suggestion, &Value)> = Vec::new();
    for item in items {
        let label = item["label"].as_str().unwrap_or_default();
        let edit = &item["textEdit"];
        let range = edit.get("range").or_else(|| edit.get("replace"));
        let (start, end) = match range {
            Some(r) => match (position_to_byte(text, &r["start"]), position_to_byte(text, &r["end"])) {
                (Some(s), Some(e)) if s <= pos && e >= s => (s, e.max(pos)),
                _ => (word_start(text, pos), pos),
            },
            None => (word_start(text, pos), pos),
        };
        let value = edit["newText"]
            .as_str()
            .or_else(|| item["insertText"].as_str())
            .unwrap_or(label)
            .to_string();
        let value = if item["insertTextFormat"] == 2 { snippet_to_cursor(&value) } else { value };

        let prefix = &text[start..pos];
        let filter = item["filterText"].as_str().unwrap_or(label);
        if !filter.to_lowercase().starts_with(&prefix.to_lowercase()) {
            continue;
        }
        let exact_case = filter.starts_with(prefix);
        let sort = item["sortText"].as_str().unwrap_or(label).to_string();

        out.push((
            !exact_case,
            sort,
            Suggestion {
                value,
                display_override: (label != filter || item["insertTextFormat"] == 2).then(|| label.to_string()),
                span: Span::new(start, end),
                ..Default::default()
            },
            item,
        ));
    }
    out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut seen = std::collections::HashSet::new();
    let mut ranked: Vec<(Suggestion, &Value)> = out
        .into_iter()
        .map(|(_, _, s, item)| (s, item))
        .filter(|(s, _)| seen.insert(s.value.clone()))
        .collect();
    add_package_column(&mut ranked);
    ranked
}

/// Widest name the package column lines up after; longer names push it out.
const NAME_COLUMN: usize = 40;

/// Shows each suggestion's package in a second column, as the editor does:
/// `mean        {base}`.
fn add_package_column(ranked: &mut [(Suggestion, &Value)]) {
    let package = |item: &Value| item["labelDetails"]["description"].as_str().filter(|p| !p.is_empty()).map(str::to_string);
    if !ranked.iter().any(|(_, item)| package(item).is_some()) {
        return;
    }
    let name = |s: &Suggestion| s.display_override.clone().unwrap_or_else(|| s.value.clone());
    let width = ranked.iter().map(|(s, _)| name(s).width()).max().unwrap_or(0).min(NAME_COLUMN);
    for (suggestion, item) in ranked.iter_mut() {
        if let Some(package) = package(item) {
            let name = name(suggestion);
            let pad = width.saturating_sub(name.width());
            suggestion.display_override = Some(format!("{name}{}  {package}", " ".repeat(pad)));
        }
    }
}

/// Reedline leaves the cursor after the inserted text, so keep only the text
/// up to the snippet's first tab stop: `fn($0)` -> `fn(`, as R's own completer does.
fn snippet_to_cursor(snippet: &str) -> String {
    let mut out = String::new();
    let mut chars = snippet.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            '$' if chars.peek().is_some_and(|c| *c == '{' || c.is_ascii_digit()) => break,
            _ => out.push(c),
        }
    }
    out
}

/// Where console completions come from: our own LSP connection to ark when
/// standalone, or the IDE's language client when hosted (so the kernel keeps a
/// single LSP client, which ark expects).
#[derive(Clone)]
pub enum CompletionBackend {
    Lsp(Arc<Mutex<LspClient>>),
    Ide(Arc<Ide>),
    None,
}

/// Completion items, and whether the server said the list is incomplete (so it
/// mustn't be narrowed locally).
type Completions = (Vec<Value>, bool);

impl CompletionBackend {
    pub fn completions(&self, text: &str, pos: usize, timeout: Duration) -> Result<Completions> {
        let result = match self {
            Self::Lsp(lsp) => lsp.lock().map_err(|_| anyhow!("LSP client unavailable"))?.completions(text, pos, timeout)?,
            Self::Ide(ide) => ide.request("complete", text, pos, timeout)?,
            Self::None => return Ok((vec![], false)),
        };
        let (items, incomplete) = match result {
            Value::Array(items) => (items, false),
            Value::Object(mut list) => match list.remove("items") {
                Some(Value::Array(items)) => (items, list.get("isIncomplete") == Some(&Value::Bool(true))),
                _ => (vec![], false),
            },
            _ => (vec![], false),
        };
        Ok((items, incomplete))
    }

    /// The completion item with its help filled in by ark.
    pub fn resolve(&self, item: &Value, timeout: Duration) -> Result<Value> {
        match self {
            Self::Lsp(lsp) => lsp.lock().map_err(|_| anyhow!("LSP client unavailable"))?.resolve(item, timeout),
            Self::Ide(ide) => ide.request_value(json!({ "type": "resolve", "item": item }), timeout),
            Self::None => Ok(item.clone()),
        }
    }

    /// ark's signature help for the call around byte `pos` (null if none).
    pub fn signature(&self, text: &str, pos: usize, timeout: Duration) -> Result<Value> {
        match self {
            Self::Lsp(lsp) => lsp.lock().map_err(|_| anyhow!("LSP client unavailable"))?.signature_help(text, pos, timeout),
            Self::Ide(ide) => ide.request("signature", text, pos, timeout),
            Self::None => Ok(Value::Null),
        }
    }
}

/// When completion as you type shows suggestions (`completion.min_chars` and
/// `completion.delay_ms`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trigger {
    /// Name characters before the cursor.
    pub min_chars: usize,
    /// How long typing must pause first.
    pub delay: Duration,
}

/// Completion as you type gives up quickly rather than stall typing.
const AUTO_TIMEOUT: Duration = Duration::from_millis(800);
const EXPLICIT_TIMEOUT: Duration = Duration::from_secs(3);

/// The server's answer for one word, narrowed locally as the word grows, until
/// code runs.
struct Cached {
    /// The text before the word and after the cursor: the word's context.
    before: String,
    after: String,
    prefix: String,
    items: Vec<Value>,
    /// The [`Generation`] it was asked in.
    generation: u64,
}

pub struct LspCompleter {
    backend: CompletionBackend,
    /// Help for the suggestions, shared with the menu that fetches it.
    docs: SharedDocs,
    /// Set (by the edit mode) when Tab asked for completions.
    tab_pressed: Arc<AtomicBool>,
    /// Counts the completion menu's openings, odd while open (kept by the menu).
    menu_openings: Arc<AtomicU64>,
    /// The word context Tab was pressed in, and the menu opening it led to:
    /// while that menu stays open there, any prefix gets suggestions.
    explicit: Option<(String, u64)>,
    cache: Option<Cached>,
    generation: Generation,
    trigger: Trigger,
    /// The pause being waited for, and the line and cursor it is for.
    waiting: Option<(Instant, String, usize)>,
    /// The line and cursor whose pause has passed.
    due: Option<(String, usize)>,
    /// The menu opening that has shown suggestions: no more waiting in it.
    shown_in: Option<u64>,
}

impl LspCompleter {
    pub fn new(
        backend: CompletionBackend,
        docs: SharedDocs,
        tab_pressed: Arc<AtomicBool>,
        menu_openings: Arc<AtomicU64>,
        generation: Generation,
        trigger: Trigger,
    ) -> Self {
        Self {
            backend,
            docs,
            tab_pressed,
            menu_openings,
            explicit: None,
            cache: None,
            generation,
            trigger,
            waiting: None,
            due: None,
            shown_in: None,
        }
    }

    /// The suggestions for `items`; notes which item each came from, for the
    /// menu to show its help.
    fn suggestions(&self, line: &str, pos: usize, items: &[Value]) -> Vec<Suggestion> {
        let ranked = ranked_suggestions(line, pos, items);
        let items = ranked.iter().map(|(_, item)| (*item).clone()).collect();
        self.docs.lock().unwrap().set_items(items, self.generation.current());
        ranked.into_iter().map(|(suggestion, _)| suggestion).collect()
    }

    /// Whether completion as you type has anything worth showing here: a name
    /// of at least `min_chars` characters, or right after `$`, `@` or `::`;
    /// never inside strings or comments.
    fn wanted(line: &str, start: usize, pos: usize, min_chars: usize) -> bool {
        let before = &line[..start];
        let prefix = &line[start..pos];
        if prefix.starts_with(|c: char| c.is_ascii_digit()) || code_context(line, pos).in_string_or_comment {
            return false;
        }
        prefix.chars().count() >= min_chars || before.ends_with('$') || before.ends_with('@') || before.ends_with("::")
    }
}

impl Completer for LspCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let start = word_start(line, pos);
        let before = &line[..start];
        let after = &line[pos..];
        let prefix = &line[start..pos];
        let opening = self.menu_openings.load(Ordering::SeqCst);
        if self.tab_pressed.swap(false, Ordering::SeqCst) {
            self.explicit = Some((before.to_string(), opening));
        }
        let explicit = self.explicit.as_ref().is_some_and(|(b, o)| b == before && *o == opening);
        if !explicit && !Self::wanted(line, start, pos, self.trigger.min_chars) {
            self.waiting = None;
            self.docs.lock().unwrap().items.clear();
            return CompletionResult::fresh(Vec::new());
        }
        // With a delay, a menu that hasn't shown anything yet stays empty
        // until typing pauses: `poll_completion` then has reedline ask again.
        // Once it shows suggestions, they follow the typing at once.
        if !explicit && !self.trigger.delay.is_zero() && self.shown_in != Some(opening) {
            let here = (line.to_string(), pos);
            if self.due.take().is_none_or(|due| due != here) {
                self.waiting = Some((Instant::now() + self.trigger.delay, here.0, here.1));
                return CompletionResult::Pending;
            }
        }
        self.waiting = None;
        let result = self.lookup(line, pos, before, after, prefix, explicit);
        if !result.suggestions().is_empty() {
            self.shown_in = Some(opening);
        }
        result
    }

    fn poll_completion(&mut self) -> CompletionStatus {
        let Some((deadline, ..)) = &self.waiting else {
            return CompletionStatus::Idle;
        };
        // Tab doesn't wait.
        if Instant::now() < *deadline && !self.tab_pressed.load(Ordering::SeqCst) {
            return CompletionStatus::Pending;
        }
        let (_, line, pos) = self.waiting.take().expect("waiting");
        self.due = Some((line, pos));
        CompletionStatus::Ready
    }
}

impl LspCompleter {
    /// The suggestions for the word before `pos`, from the cache or ark.
    fn lookup(&mut self, line: &str, pos: usize, before: &str, after: &str, prefix: &str, explicit: bool) -> CompletionResult {
        let generation = self.generation.current();
        let reusable = self.cache.as_ref().is_some_and(|c| {
            c.generation == generation && c.before == before && c.after == after && prefix.starts_with(c.prefix.as_str())
        });
        if !reusable {
            self.cache = None;
            let timeout = if explicit { EXPLICIT_TIMEOUT } else { AUTO_TIMEOUT };
            // Reedline passes the line only up to the cursor, so a string being
            // typed is unterminated, and ark offers no file paths for those.
            let closed;
            let text = match code_context(line, pos).open_quote {
                Some(quote) => {
                    closed = format!("{line}{quote}");
                    &closed
                },
                None => line,
            };
            let Ok((items, incomplete)) = self.backend.completions(text, pos, timeout) else {
                self.docs.lock().unwrap().items.clear();
                return CompletionResult::fresh(Vec::new());
            };
            let suggestions = self.suggestions(line, pos, &items);
            // An incomplete list must be asked for again as the word grows.
            if !incomplete {
                self.cache = Some(Cached {
                    before: before.to_string(),
                    after: after.to_string(),
                    prefix: prefix.to_string(),
                    items,
                    generation,
                });
            }
            return CompletionResult::fresh(suggestions);
        }
        let cached = self.cache.as_ref().expect("reusable cache");
        CompletionResult::fresh(self.suggestions(line, pos, &cached.items))
    }
}

/// What kind of thing a completion is, shown beside the menu until its help
/// arrives, or instead of help (the package is in the list itself).
pub fn kind_label(item: &Value) -> Option<String> {
    let kind = match item["kind"].as_u64() {
        Some(2 | 3) => Some("function"),
        Some(5) => Some("column"),
        Some(6) => Some("variable"),
        Some(9) => Some("package"),
        Some(12) => Some("value"),
        Some(14) => Some("keyword"),
        Some(15) => Some("snippet"),
        Some(17) => Some("file"),
        Some(19) => Some("folder"),
        Some(21) => Some("constant"),
        Some(22) => Some("object"),
        _ => None,
    };
    let label = item["label"].as_str().unwrap_or_default();
    let detail = item["detail"].as_str().filter(|d| *d != label && !d.is_empty());
    detail.or(kind).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_roundtrip_with_utf16() {
        let text = "a <- \"é😀\"\nfoo$b";
        let pos = text.len();
        let (line, ch) = byte_to_position(text, pos);
        assert_eq!((line, ch), (1, 5));
        assert_eq!(position_to_byte(text, &json!({"line": 1, "character": 4})), Some(text.len() - 1));
        // "😀" is two UTF-16 units; position after it on line 0.
        let after_emoji = text.find('😀').unwrap() + '😀'.len_utf8();
        let (l, c) = byte_to_position(text, after_emoji);
        assert_eq!(position_to_byte(text, &json!({"line": l, "character": c})), Some(after_emoji));
    }

    #[test]
    fn suggestions_filter_prefix_and_use_text_edit_range() {
        let text = "y$c";
        let items = vec![
            json!({"label": "mpg", "sortText": "1"}),
            json!({"label": "cyl", "sortText": "2"}),
            json!({"label": "carb", "sortText": "3",
                   "textEdit": {"newText": "carb", "range": {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 3}}}}),
        ];
        let s = to_suggestions(text, 3, &items);
        let values: Vec<_> = s.iter().map(|s| (s.value.as_str(), s.span.start, s.span.end)).collect();
        assert_eq!(values, vec![("cyl", 2, 3), ("carb", 2, 3)]);
    }

    #[test]
    fn packages_are_a_second_column() {
        let items = vec![
            json!({"label": "mean", "sortText": "1", "insertText": "mean($0)", "insertTextFormat": 2, "labelDetails": {"description": "{base}"}}),
            json!({"label": "mean.Date", "sortText": "2", "labelDetails": {"description": "{base}"}}),
            json!({"label": "meaning", "sortText": "3"}),
        ];
        let shown: Vec<_> = to_suggestions("mea", 3, &items)
            .into_iter()
            .map(|s| (s.value, s.display_override))
            .collect();
        assert_eq!(
            shown,
            vec![
                ("mean(".into(), Some("mean       {base}".into())),
                ("mean.Date".into(), Some("mean.Date  {base}".into())),
                ("meaning".into(), None),
            ]
        );
        // Without packages, names stand alone.
        assert_eq!(to_suggestions("y$c", 3, &[json!({"label": "cyl"})])[0].display_override, None);
    }

    #[test]
    fn dotted_identifiers_are_one_word() {
        assert_eq!(word_start("x <- is.na", 10), 5);
        assert_eq!(word_start("f(", 2), 2);
    }

    #[test]
    fn snippets_stop_at_first_tabstop() {
        assert_eq!(snippet_to_cursor("print_me_please($0)"), "print_me_please(");
        assert_eq!(snippet_to_cursor("lm(${1:formula})"), "lm(");
        assert_eq!(snippet_to_cursor("cost\\$"), "cost$");
        assert_eq!(snippet_to_cursor("mpg"), "mpg");
    }

    #[test]
    fn kind_labels_prefer_detail_then_kind() {
        assert_eq!(kind_label(&json!({"label": "mean", "kind": 3})).as_deref(), Some("function"));
        assert_eq!(kind_label(&json!({"label": "x", "kind": 6})).as_deref(), Some("variable"));
        assert_eq!(kind_label(&json!({"label": "dplyr", "kind": 9})).as_deref(), Some("package"));
        assert_eq!(kind_label(&json!({"label": "x", "kind": 6, "detail": "numeric"})).as_deref(), Some("numeric"));
        // A detail that repeats the label, or is empty, says nothing.
        assert_eq!(kind_label(&json!({"label": "x", "kind": 6, "detail": "x"})).as_deref(), Some("variable"));
        assert_eq!(kind_label(&json!({"label": "x", "kind": 6, "detail": ""})).as_deref(), Some("variable"));
        assert_eq!(kind_label(&json!({"label": "x", "kind": 99})), None);
        assert_eq!(kind_label(&json!({"label": "x"})), None);
    }

    #[test]
    fn completion_as_you_type_needs_a_name_or_an_accessor() {
        let wanted = |line: &str, min: usize| LspCompleter::wanted(line, word_start(line, line.len()), line.len(), min);
        assert!(!wanted("x <- m", 2));
        assert!(wanted("x <- me", 2));
        assert!(wanted("x$", 3));
        assert!(wanted("x@", 3));
        assert!(wanted("stats::", 3));
        // Numbers, strings and comments are never completed.
        assert!(!wanted("x <- 123", 1));
        assert!(!wanted("x <- \"abc", 1));
        assert!(!wanted("# abc", 1));
    }

    /// A completer over a fake IDE that counts the completion requests it gets.
    fn completer(delay: Duration, items: Value, incomplete: bool) -> (LspCompleter, Arc<std::sync::atomic::AtomicUsize>, Arc<AtomicBool>, Generation) {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = asked.clone();
        let ide = crate::ide::tests::fake_ide(move |msg| {
            counter.fetch_add(1, Ordering::SeqCst);
            // As the extension forwards the language client's result: a bare list, or a list object.
            let result = if incomplete { json!({ "items": items, "isIncomplete": true }) } else { items.clone() };
            json!({ "type": "complete_reply", "id": msg["id"], "items": result })
        });
        let tab = Arc::new(AtomicBool::new(false));
        let generation = Generation::default();
        let completer = LspCompleter::new(
            CompletionBackend::Ide(ide),
            SharedDocs::default(),
            tab.clone(),
            Arc::new(AtomicU64::new(1)),
            generation.clone(),
            Trigger { min_chars: 2, delay },
        );
        (completer, asked, tab, generation)
    }

    fn values(result: &CompletionResult) -> Vec<String> {
        result.suggestions().iter().map(|s| s.value.clone()).collect()
    }

    #[test]
    fn a_word_is_asked_for_once_and_narrowed_locally() {
        let items = json!([{"label": "mean"}, {"label": "median"}, {"label": "min"}]);
        let (mut c, asked, _, generation) = completer(Duration::ZERO, items, false);
        assert_eq!(values(&c.complete("me", 2)), ["mean", "median"]);
        assert_eq!(values(&c.complete("mea", 3)), ["mean"]);
        assert_eq!(asked.load(Ordering::SeqCst), 1, "narrowing the word needs no new request");
        // A different context, or code having run, asks again.
        c.complete("f(me", 4);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        generation.advance();
        c.complete("f(mea", 5);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        // Deleting back past the cached prefix asks again too.
        c.complete("f(m", 3);
        c.complete("f(me", 4);
        assert!(asked.load(Ordering::SeqCst) >= 4);
    }

    #[test]
    fn an_incomplete_list_is_asked_for_again_as_the_word_grows() {
        let items = json!([{"label": "mean"}]);
        let (mut c, asked, _, _) = completer(Duration::ZERO, items, true);
        c.complete("me", 2);
        c.complete("mea", 3);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn short_words_ask_nothing_until_tab() {
        let (mut c, asked, tab, _) = completer(Duration::ZERO, json!([{"label": "mean"}]), false);
        assert!(values(&c.complete("m", 1)).is_empty());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        tab.store(true, Ordering::SeqCst);
        assert_eq!(values(&c.complete("m", 1)), ["mean"]);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn typing_must_pause_before_suggestions_show() {
        let (mut c, asked, tab, _) = completer(Duration::from_millis(50), json!([{"label": "mean"}]), false);
        assert!(matches!(c.complete("me", 2), CompletionResult::Pending));
        assert!(matches!(c.poll_completion(), CompletionStatus::Pending));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        std::thread::sleep(Duration::from_millis(80));
        assert!(matches!(c.poll_completion(), CompletionStatus::Ready));
        assert_eq!(values(&c.complete("me", 2)), ["mean"]);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(matches!(c.poll_completion(), CompletionStatus::Idle));

        // Tab doesn't wait.
        let (mut c, _, tab2, _) = completer(Duration::from_secs(60), json!([{"label": "mean"}]), false);
        assert!(matches!(c.complete("me", 2), CompletionResult::Pending));
        tab2.store(true, Ordering::SeqCst);
        assert!(matches!(c.poll_completion(), CompletionStatus::Ready));
        drop(tab);
    }

    /// One LSP message, framed.
    fn frame(msg: Value) -> Vec<u8> {
        let body = serde_json::to_vec(&msg).unwrap();
        [format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes(), body].concat()
    }

    fn parsed(body: Option<Vec<u8>>) -> Value {
        serde_json::from_slice(&body.expect("a message")).unwrap()
    }

    /// A stream that hands out its chunks one read at a time, as a socket does
    /// when messages arrive in pieces.
    struct Chunks(std::collections::VecDeque<Vec<u8>>);

    impl std::io::Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(mut chunk) = self.0.pop_front() else {
                return Ok(0);
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            if n < chunk.len() {
                self.0.push_front(chunk.split_off(n));
            }
            Ok(n)
        }
    }

    fn chunks(parts: &[&[u8]]) -> BufReader<Chunks> {
        BufReader::new(Chunks(parts.iter().map(|p| p.to_vec()).collect()))
    }

    #[test]
    fn a_message_split_mid_header_is_read_whole() {
        let msg = frame(json!({"jsonrpc": "2.0", "id": 1, "result": "ok"}));
        // Cut inside the header's name, its value, and the body.
        let (a, rest) = msg.split_at(7);
        let (b, rest) = rest.split_at(10);
        let (c, d) = rest.split_at(10);
        let mut reader = chunks(&[a, b, c, d]);
        assert_eq!(parsed(read_frame(&mut reader).unwrap())["result"], "ok");
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn two_messages_in_one_read_are_both_read() {
        let both = [
            frame(json!({"jsonrpc": "2.0", "id": 1, "result": "one"})),
            frame(json!({"jsonrpc": "2.0", "id": 2, "result": "two"})),
        ]
        .concat();
        let mut reader = chunks(&[&both]);
        assert_eq!(parsed(read_frame(&mut reader).unwrap())["result"], "one");
        assert_eq!(parsed(read_frame(&mut reader).unwrap())["result"], "two");
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn a_stream_cut_mid_message_is_an_error() {
        assert!(read_frame(&mut chunks(&[b"Content-Length: 10\r\n"])).is_err());
        assert!(read_frame(&mut chunks(&[b"Content-Length: 10\r\n\r\n{}"])).is_err());
    }

    #[test]
    fn late_replies_are_dropped_and_server_requests_acked() {
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (tx, rx) = mpsc::channel();
        // Request 1 timed out and is no longer pending; request 2 waits.
        pending.lock().unwrap().as_mut().unwrap().insert(2, tx);
        let stream = [
            frame(json!({"jsonrpc": "2.0", "id": 1, "result": "late"})),
            frame(json!({"jsonrpc": "2.0", "method": "window/logMessage", "params": {}})),
            frame(json!({"jsonrpc": "2.0", "id": "r", "method": "client/registerCapability", "params": {}})),
            frame(json!({"jsonrpc": "2.0", "id": 2, "result": "fresh"})),
        ]
        .concat();
        let writer = Mutex::new(Vec::new());
        read_loop(chunks(&[&stream]), &pending, &writer);
        assert_eq!(rx.try_recv().unwrap()["result"], "fresh");
        assert!(rx.try_recv().is_err());
        let written = writer.into_inner().unwrap();
        assert_eq!(parsed(read_frame(&mut written.as_slice()).unwrap()), json!({"jsonrpc": "2.0", "id": "r", "result": null}));
        // The stream ended: nothing waits any more, and nothing can.
        assert!(pending.lock().unwrap().is_none());
    }

    /// A client connected to a fake server, and the server's end.
    fn connected() -> (LspClient, BufReader<TcpStream>, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = LspClient::start(TcpStream::connect(listener.local_addr().unwrap()).unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        (client, BufReader::new(stream.try_clone().unwrap()), stream)
    }

    #[test]
    fn a_reply_cut_short_by_a_timeout_does_not_desync_the_next() {
        let (mut client, mut from_client, mut to_client) = connected();
        let server = std::thread::spawn(move || {
            let slow = parsed(read_frame(&mut from_client).unwrap());
            // Part of the reply's header, then nothing until the client gives up.
            let late = frame(json!({"jsonrpc": "2.0", "id": slow["id"], "result": "late"}));
            let (head, tail) = late.split_at(10);
            to_client.write_all(head).unwrap();
            let next = parsed(read_frame(&mut from_client).unwrap());
            let fresh = frame(json!({"jsonrpc": "2.0", "id": next["id"], "result": "fresh"}));
            to_client.write_all(&[tail, &fresh].concat()).unwrap();
            (from_client, to_client)
        });
        let err = client.request("slow", json!({}), Duration::from_millis(50)).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert_eq!(client.request("next", json!({}), Duration::from_secs(5)).unwrap(), "fresh");

        // A closed connection fails a request at once, not at its deadline.
        drop(server.join().unwrap());
        let start = Instant::now();
        assert!(client.request("gone", json!({}), Duration::from_secs(5)).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
