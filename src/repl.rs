//! The interactive loop: reedline input, Jupyter execution, output rendering.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use nu_ansi_term::{Color, Style};
use reedline::{
    default_emacs_keybindings, DefaultHinter, EditCommand, Emacs, FileBackedHistory, Highlighter, IdeMenu,
    HistoryItem, KeyCode, KeyModifiers, MenuBuilder, Prompt, PromptEditMode, PromptHistorySearch, PromptHistorySearchStatus, Reedline,
    ReedlineEvent, ReedlineMenu, Signal, ValidationResult, Validator,
};
use serde_json::{json, Value};

use crate::assist::{AutoCompleteMode, CompletionMenu, Docs, Generation, LspCompleter, SignatureLine, Trigger, COMPLETION_MENU};
use crate::config::{Accept, Config, Newline, Popup};
use crate::highlight::RHighlighter;
use crate::ide::Ide;
use crate::jupyter::{comm_target, Channel, KernelClient, Message};
use crate::kernel::{SessionEnd, SpawnedKernel, QUIT_GRACE};
use crate::lsp::{CompletionBackend, LspClient};
use crate::plots::{
    detect_image_protocol, inline_image, ImageProtocol, PlotEvent, CommRelay,
};


#[derive(Clone)]
struct RPrompt {
    input: String,
    continuation: String,
}

impl RPrompt {
    fn is_browser(&self) -> bool {
        is_browser_prompt(&self.input)
    }
}

fn is_browser_prompt(prompt: &str) -> bool {
    prompt
        .strip_prefix("Browse[")
        .and_then(|rest| rest.split_once("]>"))
        .is_some_and(|(depth, _)| !depth.is_empty() && depth.chars().all(|c| c.is_ascii_digit()))
}

impl Prompt for RPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.input)
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.continuation)
    }
    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        let failing = match search.status {
            PromptHistorySearchStatus::Passing => "",
            PromptHistorySearchStatus::Failing => "failing ",
        };
        Cow::Owned(format!("({failing}reverse-i-search: {}) ", search.term))
    }
    fn get_prompt_color(&self) -> reedline::Color {
        if self.is_browser() { reedline::Color::Yellow } else { reedline::Color::Blue }
    }
    fn get_prompt_multiline_color(&self) -> nu_ansi_term::Color {
        Color::DarkGray
    }
}

/// Plain prompt for `readline()`-style input requests.
struct InputPrompt(String);

impl Prompt for InputPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.0)
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_history_search_indicator(&self, _: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

/// Enter submits only when the kernel says the input parses as complete;
/// otherwise reedline inserts a newline and shows the continuation prompt.
struct KernelValidator {
    client: Arc<Mutex<KernelClient>>,
}

impl Validator for KernelValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        let client = self.client.lock().unwrap();
        let reply = client.request(
            Channel::Shell,
            "is_complete_request",
            json!({ "code": line }),
            Duration::from_secs(2),
        );
        match reply {
            Ok(m) if m.content["status"] == "incomplete" => ValidationResult::Incomplete,
            Ok(_) => ValidationResult::Complete,
            // A slow or failing kernel must not make Enter submit `f <- function() {`:
            // judge the input with the parser instead.
            Err(_) if locally_incomplete(line) => ValidationResult::Incomplete,
            Err(_) => ValidationResult::Complete,
        }
    }
}

/// Whether `code` looks unfinished to the parser: a node it had to supply
/// (`MISSING`), or an `ERROR` that runs to the end of the input. A syntax error
/// in the middle is not incomplete: R should report it.
fn locally_incomplete(code: &str) -> bool {
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&tree_sitter_r::LANGUAGE.into()).is_err() {
        return false;
    }
    let Some(tree) = parser.parse(code, None) else {
        return false;
    };
    let root = tree.root_node();
    if !root.has_error() {
        return false;
    }
    let end = code.trim_end().len();
    let mut cursor = root.walk();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_missing() || (node.is_error() && node.end_byte() >= end) {
            return true;
        }
        if node.has_error() {
            stack.extend(node.children(&mut cursor));
        }
    }
    false
}

pub enum Origin {
    Spawned(SpawnedKernel),
    /// Attached to a running kernel through this connection file.
    Attached(PathBuf),
}

/// How the console runs, decided once by `main` from whether stdin is a
/// terminal. Interactive mode has line editors; piped mode runs a script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Interactive,
    Piped,
}

pub struct Repl {
    client: Arc<Mutex<KernelClient>>,
    /// The line editors; `None` in piped mode.
    editors: Option<Editors>,
    prompt: RPrompt,
    origin: Origin,
    ui_comm: Option<String>,
    /// Raised by the Ctrl-C handler. It belongs to the code being run until
    /// `execute_all` returns, which takes it; never cleared in between, or a
    /// Ctrl-C between two expressions would be lost. What is raised at the
    /// prompt is stale by the time the next command is submitted, so
    /// `run_loop` clears it there.
    interrupted: Arc<AtomicBool>,
    /// Where output goes, and what is on the terminal.
    screen: Screen,
    width: u16,
    ide: Option<Arc<Ide>>,
    dap_comm: Option<String>,
    /// The `lsp` server comm, held for the console's own completion.
    lsp_comm: Option<String>,
    /// Raised to make `read_line` yield to the main loop (IDE request,
    /// debugger command, or output from another client).
    wake: Arc<AtomicBool>,
    /// IOPub messages collected by the idle pump while the editor waits, each
    /// with whether the pump already gave it to the plot relay (hosted), so
    /// it isn't relayed to the IDE twice.
    idle_inbox: Arc<Mutex<VecDeque<(Message, bool)>>>,
    queue: VecDeque<Queued>,
    /// Advanced whenever R may have changed what's defined, so the line
    /// editor asks ark again instead of reusing an earlier answer.
    generation: Generation,
    echo_highlighter: RHighlighter,
    /// The running code was typed here (not sent by the IDE), so a debugger
    /// stop it causes should leave keyboard focus in the console.
    running_typed_input: bool,
    plots: Arc<CommRelay>,
    image_protocol: Option<ImageProtocol>,
    settings: Config,
}

/// Interactive mode's line editors.
struct Editors {
    factory: EditorFactory,
    /// The prompt's editor. `None` only while `new_prompt_after_output`
    /// replaces it.
    line: Option<Reedline>,
    /// For `readline()`-style input requests.
    input: Reedline,
}

/// What the prompt's line editor is built with, to build it again (see
/// `new_prompt_after_output`).
struct EditorFactory {
    settings: Config,
    client: Arc<Mutex<KernelClient>>,
    completion: CompletionBackend,
    /// The terminal supports the kitty keyboard protocol (asked once at startup).
    kitty: bool,
    /// Running inside the IDE.
    hosted: bool,
    generation: Generation,
    wake: Arc<AtomicBool>,
}

/// The console's output to the terminal (or to stdout and stderr in piped
/// mode): the line being written, R's held debugger lines, and the prompt
/// left on screen after yielding mid-edit, which output has to erase first.
struct Screen {
    /// Standard input is a terminal. Otherwise this is a batch run: R's
    /// stderr, errors and notes go to stderr, and nothing is asked or opened.
    mode: Mode,
    /// Paint stdout / stderr: only when it is a terminal and `NO_COLOR` is unset.
    color_out: bool,
    color_err: bool,
    /// Stdout and stderr.
    out: Box<dyn Write + Send>,
    err: Box<dyn Write + Send>,
    /// Something was written since the last newline.
    line_open: bool,
    /// The text of that open line, so input prompts can redraw it. Only kept
    /// in interactive mode: a batch run's lines can be arbitrarily long.
    partial_line: String,
    /// The open line was written to stderr (piped mode), so a newline closing
    /// it goes there too.
    partial_on_stderr: bool,
    /// Stdout's reader has gone away (`better < s.R | head`); the script stops.
    pipe_closed: bool,
    /// The first other failure to write a batch run's output (a full disk):
    /// the script stops, and `run_script` reports it.
    write_error: Option<std::io::Error>,
    /// Output starting with one of R's debugger lines (`Called from:`, `debug
    /// at`, ...), held until the prompt shows whether R really stopped in
    /// the browser, and since when.
    held_debug: DebugHold,
    /// We yielded mid-edit, so this prompt is still drawn.
    drawn_prompt: Option<DrawnPrompt>,
    /// Something was printed over that prompt since, so the editor must draw
    /// a new one (see `new_prompt_after_output`).
    prompt_overwritten: bool,
}

/// A prompt as the line editor left it drawn when it yielded.
struct DrawnPrompt {
    prompt: RPrompt,
    buffer: String,
    cursor: usize,
}

/// How R introduces the lines it prints when the browser stops (`debugging
/// in:` comes first when a function flagged with `debug()` is called).
const DEBUG_PREFIXES: [&str; 4] = ["Called from: ", "debugging in: ", "debug at ", "debug: "];

/// A script's exit code after Ctrl-C interrupted it: 128 + `SIGINT` on Unix, as
/// a shell reports a command that Ctrl-C ended; `STATUS_CONTROL_C_EXIT`
/// (`0xC000013A`) on Windows, as `cmd` and PowerShell report one.
pub const INTERRUPTED_EXIT_CODE: i32 = if cfg!(windows) { 0xC000_013A_u32 as i32 } else { 130 };

/// Ctrl-C while the console was starting: it gives up, and exits with
/// [`INTERRUPTED_EXIT_CODE`].
#[derive(Debug)]
pub struct StartupInterrupted;

impl std::fmt::Display for StartupInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted during startup")
    }
}

impl std::error::Error for StartupInterrupted {}

/// After this long, startup says what it's waiting for.
const SLOW_STARTUP: Duration = Duration::from_secs(3);

/// Startup's waits for R, which say once, after [`SLOW_STARTUP`], what they wait for.
struct Waiting {
    since: Instant,
    noted: bool,
}

/// Held output that no browser prompt claimed within this time is the user's own.
const DEBUG_HOLD: Duration = Duration::from_secs(1);

/// Output held back from the first line that looks like a debugger line, until
/// the prompt shows whether R really stopped in the browser.
#[derive(Default)]
struct DebugHold(Option<(String, Instant)>);

impl DebugHold {
    /// Takes R's stdout: returns what to print now. From a line that starts
    /// like a debugger line on, the text is held (and all later text with it).
    fn feed(&mut self, text: &str, at_line_start: bool, now: Instant) -> String {
        if let Some((held, _)) = &mut self.0 {
            held.push_str(text);
            return String::new();
        }
        match debug_lines_start(text, at_line_start) {
            Some(i) => {
                self.0 = Some((text[i..].to_string(), now));
                text[..i].to_string()
            },
            None => text.to_string(),
        }
    }

    /// Whether something has been held for longer than [`DEBUG_HOLD`].
    fn expired(&self, now: Instant) -> bool {
        self.0.as_ref().is_some_and(|(_, since)| now.duration_since(*since) > DEBUG_HOLD)
    }

    fn take(&mut self) -> Option<String> {
        self.0.take().map(|(text, _)| text)
    }
}

/// Ark hides R's debugger lines, since Positron shows the location in the
/// editor. A terminal console needs them to follow along, so they're turned
/// back on, unless the user set the option themselves.
const SHOW_DEBUG_LINES: &str = "if (is.null(getOption(\"ark.debugger.filter_debug_output\"))) \
options(ark.debugger.filter_debug_output = FALSE)";

/// Code the console runs on someone else's behalf: the IDE's Run Selection or
/// a debugger step clicked in the IDE. It is echoed as if typed.
struct Queued {
    code: String,
    location: Option<Value>,
    remember: bool,
}

enum Outcome {
    Done { error: bool, interrupted: bool },
    KernelGone,
}

/// A top-level expression and its (row, byte column) extent in the input.
struct Chunk {
    text: String,
    start: (usize, usize),
    end: (usize, usize),
}

fn end_point(code: &str) -> (usize, usize) {
    let rows = code.matches('\n').count();
    let last_line_start = code.rfind('\n').map_or(0, |i| i + 1);
    (rows, code.len() - last_line_start)
}

/// Shifts a chunk's position by the location of the whole input, giving the
/// file location ark uses for srcrefs and breakpoints (columns in UTF-8 bytes).
fn chunk_location(location: &Value, chunk: &Chunk) -> Value {
    let base_line = location["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
    let base_char = location["range"]["start"]["character"].as_u64().unwrap_or(0) as usize;
    let shift = |(row, col): (usize, usize)| {
        json!({ "line": base_line + row, "character": if row == 0 { base_char + col } else { col } })
    };
    json!({ "uri": location["uri"], "range": { "start": shift(chunk.start), "end": shift(chunk.end) } })
}

/// Splits input into top-level R expressions. ark keeps evaluating the
/// remaining expressions of a request after an interrupt, so the console sends
/// them one at a time and stops on interrupt or error, like R's own console.
/// Input that doesn't parse is sent whole so R reports the syntax error.
fn split_top_level(code: &str) -> Vec<Chunk> {
    let whole = || {
        vec![Chunk {
            text: code.to_string(),
            start: (0, 0),
            end: end_point(code),
        }]
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&tree_sitter_r::LANGUAGE.into()).is_err() {
        return whole();
    }
    let Some(tree) = parser.parse(code, None) else {
        return whole();
    };
    let root = tree.root_node();
    if root.has_error() {
        return whole();
    }
    let mut cursor = root.walk();
    let chunks: Vec<Chunk> = root
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment")
        .map(|n| Chunk {
            text: code[n.byte_range()].to_string(),
            start: (n.start_position().row, n.start_position().column),
            end: (n.end_position().row, n.end_position().column),
        })
        .collect();
    if chunks.is_empty() { whole() } else { chunks }
}

/// True for the IOPub status that ends a request from any client: R may have
/// run code or changed the session (a Clear in the IDE's Environment view).
fn finishes_request(msg: &Message) -> bool {
    msg.msg_type() == "status" && msg.content["execution_state"] == "idle"
}

/// True for what R printed while the session started (`.Rprofile`): stream
/// output that no code run on request caused. Ark names the shell request in
/// progress as its parent, if any: here a `kernel_info_request` or a
/// `comm_open`, which run no R code of their own.
fn is_startup_output(msg: &Message) -> bool {
    msg.msg_type() == "stream" && msg.parent_header["msg_type"] != "execute_request"
}

/// True for a comm message on `comm`, which is `None` until it's open.
fn is_comm(comm: Option<&str>, msg: &Message) -> bool {
    comm.is_some() && msg.content["comm_id"].as_str() == comm
}

/// True for IOPub traffic that should interrupt line editing: debugger
/// commands from the IDE, and output produced on behalf of another client,
/// including plots, help and interactive output (see [`CommRelay::wants_main_loop`]).
fn needs_main_loop(msg: &Message, dap_comm: Option<&str>, plots: &CommRelay) -> bool {
    match msg.msg_type() {
        "comm_msg" if is_comm(dap_comm, msg) => true,
        "stream" | "execute_result" | "display_data" | "error" => true,
        _ => plots.wants_main_loop(msg),
    }
}

impl Repl {
    pub fn start(
        client: KernelClient,
        origin: Origin,
        mode: Mode,
        settings: Config,
        interrupted: Arc<AtomicBool>,
        ide: Option<(u16, String)>,
    ) -> Result<Self> {
        let wake = Arc::new(AtomicBool::new(false));
        let ide = match ide {
            Some((port, token)) => Some(Ide::connect(port, &token, wake.clone())?),
            None => None,
        };
        let mut repl = Self::new(client, origin, mode, settings, interrupted, ide, wake);
        let (info, backend) = match repl.connect_session() {
            Ok(started) => started,
            Err(err) => {
                // Ctrl-C: a session we started ends as `q()` would, rather
                // than being killed; an attached one is left running.
                if err.is::<StartupInterrupted>() {
                    repl.screen.finish_line();
                    repl.shutdown();
                }
                return Err(err);
            },
        };

        if mode == Mode::Interactive {
            let r_version = info["language_info"]["version"].as_str().unwrap_or("R");
            let ark = info["implementation_version"].as_str().unwrap_or("?");
            let how = match &repl.origin {
                Origin::Spawned(_) => "new session",
                Origin::Attached(_) => "attached to running session",
            };
            let kitty = reedline::kitty_protocol_available();
            let hosted = repl.ide.is_some();
            let (key, newline) = newline_key(repl.settings.newline(), kitty, hosted);
            if key == NewlineKey::Shift && !shift_enter_distinct(kitty, hosted) {
                let warning = "better: editing.newline = \"shift_enter\", but this terminal sends Shift-Enter as \
                               Enter, so it runs the line (the kitty keyboard protocol would tell them apart)";
                eprintln!("{}", Color::DarkGray.paint(warning));
            }
            if repl.settings.banner() {
                let complete = match repl.settings.accept() {
                    Accept::Tab => "Tab completes",
                    Accept::Enter => "Enter completes",
                };
                let dim = Color::DarkGray.normal();
                println!("{}", Color::Blue.bold().paint(r_version.trim()));
                println!("{}", dim.paint(format!("ark {ark} · {how}")));
                println!("{}", dim.paint(format!("{complete} · {newline} newline · Ctrl-C interrupts · Ctrl-D quits")));
            }
            repl.replay_startup_output();
            let factory = EditorFactory {
                settings: repl.settings.clone(),
                client: repl.client.clone(),
                completion: backend,
                kitty,
                hosted,
                generation: repl.generation.clone(),
                wake: repl.wake.clone(),
            };
            let line = factory.build()?;
            repl.editors = Some(Editors { factory, line: Some(line), input: Reedline::create() });
            repl.spawn_idle_pump();
        }
        Ok(repl)
    }

    /// The console's state before its session is connected (`connect_session`).
    fn new(
        client: KernelClient,
        origin: Origin,
        mode: Mode,
        settings: Config,
        interrupted: Arc<AtomicBool>,
        ide: Option<Arc<Ide>>,
        wake: Arc<AtomicBool>,
    ) -> Self {
        let plots = Arc::new(CommRelay::new(ide.clone()));
        Self {
            client: Arc::new(Mutex::new(client)),
            editors: None,
            prompt: RPrompt {
                input: "> ".into(),
                continuation: "+ ".into(),
            },
            origin,
            ui_comm: None,
            interrupted,
            screen: Screen::new(mode),
            width: terminal_width(),
            ide,
            dap_comm: None,
            lsp_comm: None,
            wake,
            idle_inbox: Arc::new(Mutex::new(VecDeque::new())),
            queue: VecDeque::new(),
            generation: Generation::default(),
            echo_highlighter: RHighlighter::new(),
            running_typed_input: false,
            plots,
            // Escapes drawn into a file or pipe would corrupt it.
            image_protocol: if std::io::stdout().is_terminal() { detect_image_protocol(settings.inline_plots()) } else { None },
            settings,
        }
    }

    /// Waits for the session to be ready, then opens the comms the console
    /// uses. Returns the kernel's `kernel_info` and how to complete. Ctrl-C
    /// fails it with [`StartupInterrupted`].
    fn connect_session(&mut self) -> Result<(Value, CompletionBackend)> {
        let mut waiting = Waiting { since: Instant::now(), noted: false };
        let info = self.wait_ready(&mut waiting)?;
        self.open_ui_comm(&mut waiting)?;
        self.run_silently(SHOW_DEBUG_LINES)?;

        if let Some(ide) = self.ide.clone() {
            // Like completion below: the console works without it.
            if let Err(err) = self.open_debugger(&ide) {
                if err.is::<StartupInterrupted>() {
                    return Err(err);
                }
                eprintln!("{}", Color::Yellow.paint(format!("debugger unavailable: {err:#}")));
            }
        }
        if self.image_protocol.is_some() && self.interactive() {
            self.plots.size_plots_to_terminal();
        }
        self.sync_plot_size();
        // Opening the help comm starts R's help server and ark's help proxy;
        // help pages then arrive as `show_help` events.
        let help = self.client.lock().unwrap().open_comm(comm_target::HELP, json!({}))?;
        self.plots.set_help_comm(&help);
        // The IDE's environment explorer: ark sends the variables of the
        // global env (or the debug frame) and serves `inspect`, `delete`, ...
        if self.ide.is_some() {
            let variables = self.client.lock().unwrap().open_comm(comm_target::VARIABLES, json!({}))?;
            self.plots.set_variables_comm(&variables);
        }

        let backend = if !self.settings.lsp() {
            CompletionBackend::None
        } else if let Some(ide) = &self.ide {
            // Hosted: the IDE owns the kernel's one LSP connection.
            CompletionBackend::Ide(ide.clone())
        } else if self.interactive() {
            match self.open_lsp() {
                Ok(lsp) => CompletionBackend::Lsp(Arc::new(Mutex::new(lsp))),
                Err(err) if err.is::<StartupInterrupted>() => return Err(err),
                Err(err) => {
                    eprintln!("{}", Color::Yellow.paint(format!("completion unavailable: {err:#}")));
                    CompletionBackend::None
                },
            }
        } else {
            CompletionBackend::None
        };
        Ok((info, backend))
    }

    /// Shows what R printed while the session started (e.g. `.Rprofile`, renv),
    /// as recorded by the kernel. A spawned kernel's console saw it live; one
    /// that attached later replays it.
    fn replay_startup_output(&mut self) {
        let Origin::Attached(connection_file) = &self.origin else {
            return;
        };
        for (stream, text) in crate::startup::read(connection_file) {
            let style = (stream == "stderr").then(|| Color::LightRed.normal());
            self.screen.write(&text, style);
        }
        self.screen.finish_line();
    }
}

impl EditorFactory {
    /// Builds a line editor for the prompt.
    fn build(&self) -> Result<Reedline> {
        let (backend, kitty) = (self.completion.clone(), self.kitty);
        let settings = &self.settings;
        let mut keybindings = default_emacs_keybindings();
        // Esc first, so that Enter runs the line rather than taking a suggestion.
        let run = ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Enter]);
        let enter = match settings.accept() {
            // Tab takes the highlighted suggestion (or asks for suggestions
            // when none are showing); Enter always runs.
            Accept::Tab => {
                keybindings.add_binding(
                    KeyModifiers::NONE,
                    KeyCode::Tab,
                    ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuAccept, ReedlineEvent::Menu(COMPLETION_MENU.into())]),
                );
                run
            },
            // Enter takes the highlighted suggestion while there are any, and
            // runs the line otherwise; Tab opens the menu, then moves through it.
            Accept::Enter => {
                keybindings.add_binding(
                    KeyModifiers::NONE,
                    KeyCode::Tab,
                    ReedlineEvent::UntilFound(vec![ReedlineEvent::Menu(COMPLETION_MENU.into()), ReedlineEvent::MenuNext]),
                );
                ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuAccept, run])
            },
        };
        keybindings.add_binding(KeyModifiers::SHIFT, KeyCode::BackTab, ReedlineEvent::MenuPrevious);
        // Only the `editing.newline` key inserts a newline; Shift-Enter and
        // Alt-Enter otherwise act as Enter. Hosted, the IDE binds the chosen
        // key itself and sends Alt-Enter's ESC CR for it.
        let hosted = self.hosted;
        let (key, _) = newline_key(settings.newline(), kitty, hosted);
        for (modifiers, this) in [(KeyModifiers::SHIFT, NewlineKey::Shift), (KeyModifiers::ALT, NewlineKey::Alt)] {
            let event = if this == key || (hosted && this == NewlineKey::Alt) {
                ReedlineEvent::Edit(vec![EditCommand::InsertNewline])
            } else {
                enter.clone()
            };
            keybindings.add_binding(modifiers, KeyCode::Enter, event);
        }
        keybindings.add_binding(KeyModifiers::NONE, KeyCode::Enter, enter);

        let tab_pressed = Arc::new(AtomicBool::new(false));
        let menu_openings = Arc::new(AtomicU64::new(0));
        let docs = Arc::new(Mutex::new(Docs::default()));
        let menu = IdeMenu::default()
            .with_name(COMPLETION_MENU)
            .with_marker("")
            // A typed character that can't extend the name (space, `(`, ...) closes it.
            .with_word_chars("._")
            .with_default_border()
            // The height includes the border's two rows.
            .with_max_completion_height(settings.max_suggestions() + 2);
        let trigger = Trigger { min_chars: settings.min_chars(), delay: Duration::from_millis(settings.delay_ms()) };
        let popup = settings.popup() == Popup::Typing;

        let mut editor = Reedline::create()
            .with_highlighter(Box::new(RHighlighter::new()))
            .with_validator(Box::new(KernelValidator {
                client: self.client.clone(),
            }))
            .with_completer(Box::new(LspCompleter::new(
                backend.clone(),
                docs.clone(),
                tab_pressed.clone(),
                menu_openings.clone(),
                self.generation.clone(),
                trigger,
            )))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(CompletionMenu::new(
                menu,
                menu_openings,
                docs,
                backend.clone(),
            ))))
            // Refreshes an open menu as you type; `CompletionMenu` keeps a lone suggestion from being inserted.
            .with_quick_completions(true)
            .with_partial_completions(false)
            .with_status_line(Box::new(SignatureLine::new(backend, self.generation.clone())))
            .with_edit_mode(Box::new(AutoCompleteMode::new(Emacs::new(keybindings), tab_pressed, popup)))
            .use_bracketed_paste(true)
            // Lets terminals that support it report Shift-Enter apart from Enter, so
            // it can be the newline key.
            .use_kitty_keyboard_enhancement(kitty)
            .with_break_signal(self.wake.clone());
        if settings.history_suggestions() {
            editor = editor.with_hinter(Box::new(DefaultHinter::default().with_style(Style::new().fg(Color::DarkGray))));
        }
        if !trigger.delay.is_zero() {
            // How often reedline checks the completer's pause timer between keys.
            editor = editor.with_poll_interval(Duration::from_millis(20));
        }
        if settings.history_size() == 0 {
            // No history, and the file is left alone (a file-backed history
            // of size 0 would empty it).
            editor = editor.with_history(Box::new(FileBackedHistory::new(0)?));
        } else if let Some(path) = history_path() {
            let (history, warning) = open_history(settings.history_size(), path);
            if let Some(warning) = warning {
                // The editor is rebuilt after every run; say so once.
                static WARNED: AtomicBool = AtomicBool::new(false);
                if !WARNED.swap(true, Ordering::Relaxed) {
                    println!("{}", Color::DarkGray.normal().paint(warning));
                }
            }
            editor = editor.with_history(Box::new(history));
        }
        Ok(editor)
    }
}

impl Repl {
    /// Waits for the kernel to answer `kernel_info`. One we started answers
    /// once R has initialized, before the profiles run, so it gets a minute.
    /// One we attach to may be busy with other code for any length of time,
    /// so the console waits as long as its heartbeat answers.
    fn wait_ready(&mut self, waiting: &mut Waiting) -> Result<Value> {
        let timeout = matches!(self.origin, Origin::Spawned(_)).then_some(Duration::from_secs(60));
        let client = self.client.clone();
        let client = client.lock().unwrap();
        let mut early = Vec::new();
        let info = client.wait_ready(
            timeout,
            || {
                self.note_waiting(waiting);
                self.startup_abort(&client)
            },
            |msg| early.push(msg),
        )?;
        drop(client);
        // Output R printed while starting (`.Rprofile`) can arrive before the
        // kernel answers. A spawned kernel's console shows it as it does any
        // output. An attached console replays the recorded copy instead (see
        // `replay_startup_output`), so showing this too would print it twice.
        if matches!(self.origin, Origin::Spawned(_)) {
            for msg in &early {
                self.handle_iopub(msg);
            }
        }
        Ok(info)
    }

    /// Runs R code that prints nothing and isn't kept in history.
    fn run_silently(&mut self, code: &str) -> Result<()> {
        let client = self.client.clone();
        let client = client.lock().unwrap();
        let request = json!({
            "code": code,
            "silent": true,
            "store_history": false,
            "user_expressions": {},
            "allow_stdin": false,
            "stop_on_error": false,
        });
        let msg_id = client.send(Channel::Shell, "execute_request", request)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(err) = self.startup_abort(&client) {
                return Err(err);
            }
            match client.poll(&[Channel::Iopub, Channel::Shell], Duration::from_millis(100))? {
                Some((Channel::Shell, msg)) if msg.parent_id() == Some(msg_id.as_str()) => break,
                Some((Channel::Iopub, msg)) if msg.parent_id() != Some(msg_id.as_str()) => self.handle_iopub(&msg),
                _ => {},
            }
        }
        Ok(())
    }

    /// The UI comm gives us prompt changes (e.g. `Browse[1]>`) and lets R
    /// format output to the terminal width. It also carries the frontend calls
    /// the console answers: `show_html_file`, `show_url`, `open_with_system`,
    /// `show_message`, plot render settings, and `evaluate_code`. Hosted, the
    /// IDE also gets the `prompt_state` relay. Ark opens it, and sends the first
    /// `prompt_state`, once R is at a prompt: after the site and user profiles,
    /// which run after `kernel_info` is answered, or after the code an
    /// attached session is busy with. Everything sent later queues behind it
    /// on ark's shell thread, so this waits for it as long as it takes (a
    /// renv restore can take minutes), unless Ctrl-C or the kernel ends it.
    fn open_ui_comm(&mut self, waiting: &mut Waiting) -> Result<()> {
        let client = self.client.clone();
        let client = client.lock().unwrap();
        let comm_id = client.open_comm(comm_target::UI, json!({ "console_width": self.width }))?;
        self.ui_comm = Some(comm_id.clone());
        // Before the first `prompt_state` arrives, so the relay passes it on
        // to the IDE too (it may already be at `Browse[1]>`).
        self.plots.set_ui_comm(&comm_id);
        loop {
            if let Some(err) = self.startup_abort(&client) {
                return Err(err);
            }
            self.note_waiting(waiting);
            let Some((_, msg)) = client.poll(&[Channel::Iopub], Duration::from_millis(100))? else {
                continue;
            };
            // An attached console replays the recorded copy instead (see
            // `replay_startup_output`).
            if matches!(self.origin, Origin::Attached(_)) && is_startup_output(&msg) {
                continue;
            }
            let is_prompt = msg.msg_type() == "comm_msg"
                && msg.content["comm_id"] == comm_id.as_str()
                && msg.content["data"]["method"] == "prompt_state";
            self.handle_iopub(&msg);
            if is_prompt {
                return Ok(());
            }
        }
    }

    /// Why startup has to stop now, if it does: Ctrl-C, a kernel we started
    /// exited, or an attached kernel stopped answering its heartbeat. (A
    /// kernel we started is watched through its process instead: its
    /// heartbeat may not be up yet.)
    fn startup_abort(&mut self, client: &KernelClient) -> Option<anyhow::Error> {
        if self.interrupted.load(Ordering::SeqCst) {
            return Some(StartupInterrupted.into());
        }
        if self.kernel_exited() {
            return Some(anyhow!("kernel exited during startup{}", self.exit_details()));
        }
        match &self.origin {
            Origin::Attached(path) if !client.is_alive() => {
                Some(anyhow!("the kernel of {} isn't answering", path.display()))
            },
            _ => None,
        }
    }

    /// Says once, when startup has taken a while, what it's waiting for.
    fn note_waiting(&mut self, waiting: &mut Waiting) {
        if waiting.noted || waiting.since.elapsed() < SLOW_STARTUP || !std::io::stdin().is_terminal() {
            return;
        }
        waiting.noted = true;
        let what = match self.origin {
            Origin::Spawned(_) => "waiting for R to start (.Rprofile)... Ctrl-C gives up",
            Origin::Attached(_) => "waiting for R (.Rprofile, or code it's already running)... Ctrl-C gives up",
        };
        self.screen.finish_line();
        self.screen.write(what, Some(Color::DarkGray.normal()));
        self.screen.finish_line();
    }

    /// While the editor waits, a background thread moves IOPub traffic into
    /// `idle_inbox` and wakes the main loop for anything that must be acted on
    /// or shown. It only ever `try_lock`s the client, so it never competes with
    /// an execute (which holds the lock throughout). Not a reedline idle
    /// callback: those force a cursor-position query on every repaint.
    fn spawn_idle_pump(&self) {
        let client = Arc::downgrade(&self.client);
        let inbox = self.idle_inbox.clone();
        let wake = self.wake.clone();
        let dap_comm = self.dap_comm.clone();
        let plots = self.plots.clone();
        let generation = self.generation.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let Some(client) = client.upgrade() else { return };
                // Even while an execute holds the client: an IDE request that
                // waited too long is dropped and answered now, not run later.
                plots.expire_requests();
                let Ok(client) = client.try_lock() else { continue };
                // Hosted plot traffic is relayed right here, without
                // interrupting whatever is being typed at the prompt.
                plots.relay_requests(&client);
                while let Ok(Some((_, msg))) = client.poll(&[Channel::Iopub], Duration::ZERO) {
                    // What's left after relaying (`prompt_state`, output) is
                    // the REPL's to handle.
                    let relayed = plots.hosted();
                    if relayed && !matches!(plots.handle(&msg), PlotEvent::None) {
                        continue;
                    }
                    // Right away, not when the main loop next runs: completion
                    // at the prompt being typed must see it.
                    if finishes_request(&msg) {
                        generation.advance();
                    }
                    if needs_main_loop(&msg, dap_comm.as_deref(), &plots) {
                        wake.store(true, Ordering::SeqCst);
                    }
                    inbox.lock().unwrap().push_back((msg, relayed));
                }
            }
        });
    }

    /// Opens ark's debugger comm and tells the IDE which port to attach to.
    /// Holding the comm makes this console the one that runs debugger
    /// commands (`n`, `c`, ...) clicked in the IDE.
    fn open_debugger(&mut self, ide: &Ide) -> Result<()> {
        let client = self.client.clone();
        let (comm_id, port) = client
            .lock()
            .unwrap()
            .start_server_comm(comm_target::ARK_DAP, Duration::from_secs(15), self.interrupt_check(), |msg| self.handle_iopub(msg))?;
        self.dap_comm = Some(comm_id);
        ide.send(json!({ "type": "dap_port", "port": port }));
        Ok(())
    }

    /// Fails a startup step with [`StartupInterrupted`] on Ctrl-C.
    fn interrupt_check(&self) -> impl FnMut() -> Option<anyhow::Error> + use<> {
        let interrupted = self.interrupted.clone();
        move || interrupted.load(Ordering::SeqCst).then(|| StartupInterrupted.into())
    }

    fn open_lsp(&mut self) -> Result<LspClient> {
        let client = self.client.clone();
        let (comm_id, port) = client
            .lock()
            .unwrap()
            .start_server_comm(comm_target::LSP, Duration::from_secs(15), self.interrupt_check(), |msg| self.handle_iopub(msg))?;
        self.lsp_comm = Some(comm_id);
        LspClient::connect(port, &std::env::current_dir()?)
    }

    /// The interactive session. Returns the console's exit code: R's own exit
    /// status, or 1 if it crashed or had to be stopped. An attached console
    /// can't see its kernel's status, so it exits 0.
    pub fn run(&mut self) -> Result<i32> {
        // Shut down even after an error, so R runs `.Last` and a crash's kept
        // log is mentioned.
        let result = self.run_loop();
        self.screen.finish_line();
        let code = self.shutdown();
        result.map(|()| if matches!(self.origin, Origin::Attached(_)) { 0 } else { code })
    }

    fn run_loop(&mut self) -> Result<()> {
        // Too late to give up starting, and not meant for the first command.
        self.interrupted.store(false, Ordering::SeqCst);
        loop {
            self.pump()?;
            if let Some(job) = self.queue.pop_front() {
                if job.remember {
                    self.remember(&job.code);
                }
                // The window may have been resized while the line was typed.
                self.sync_plot_size();
                match self.execute_all(&job.code, job.location.as_ref(), true)? {
                    Outcome::KernelGone => break,
                    Outcome::Done { interrupted: true, .. } => self.discard_queue()?,
                    _ => {},
                }
                continue;
            }
            self.sync_width();
            self.screen.finish_line();
            if self.kernel_gone() {
                break;
            }
            let prompt = self.prompt.clone();
            // After a yield, the partially typed buffer is kept (by reedline,
            // or carried over to the new editor).
            self.new_prompt_after_output()?;
            let Some(editor) = self.editors.as_mut().and_then(|e| e.line.as_mut()) else {
                bail!("the interactive console has no line editor");
            };
            let signal = editor.read_line(&prompt)?;
            // At the prompt Ctrl-C is a key, and a signal (`kill -INT`) had
            // nothing to interrupt: it mustn't cancel the command that follows.
            self.interrupted.store(false, Ordering::SeqCst);
            // Only a yield leaves the prompt drawn; after Enter, Ctrl-C or
            // Ctrl-D, output goes below it and mustn't erase it.
            self.screen.drawn_prompt = matches!(signal, Signal::ExternalBreak(_)).then(|| DrawnPrompt {
                prompt: prompt.clone(),
                buffer: editor.current_buffer_contents().to_string(),
                cursor: editor.current_insertion_point(),
            });
            match signal {
                Signal::Success(code) => {
                    // An empty line is meaningful in the debugger (it steps).
                    if code.trim().is_empty() && !prompt.is_browser() {
                        continue;
                    }
                    self.running_typed_input = true;
                    let outcome = self.execute_all(&code, None, false);
                    self.running_typed_input = false;
                    if let Outcome::KernelGone = outcome? {
                        break;
                    }
                },
                Signal::ExternalBreak(_) => {},
                Signal::CtrlD => break,
                _ => {},
            }
        }
        Ok(())
    }

    /// After Ctrl-C stopped a queued job, drops the rest: what is queued and
    /// the IDE `execute` requests that arrived while it ran. They were meant
    /// to run after it and would fail without its results.
    fn discard_queue(&mut self) -> Result<()> {
        self.pump()?;
        let n = self.queue.len();
        self.queue.clear();
        if n > 0 {
            self.screen.finish_line();
            let noun = if n == 1 { "command" } else { "commands" };
            self.screen.write(&format!("[{n} queued {noun} discarded]"), Some(Color::DarkGray.normal()));
            self.screen.finish_line();
        }
        Ok(())
    }

    /// Handles IOPub traffic gathered while idle, then IDE requests.
    fn pump(&mut self) -> Result<()> {
        // What raised it is handled below; anything that arrives after this
        // raises it again. Left set (e.g. by output during an execute), it
        // would make the next `read_line` yield at once for nothing.
        self.wake.store(false, Ordering::SeqCst);
        self.drain_iopub()?;
        // Another client's code: its prompt has arrived along with its output.
        self.screen.release_debug(self.prompt.is_browser());
        let events = self.ide.as_ref().map(|ide| ide.take_events()).unwrap_or_default();
        for event in events {
            if event["type"] == "incompatible" {
                // The IDE speaks another protocol version and has closed the
                // channel; the console itself keeps working.
                let text = event["message"].as_str().unwrap_or("The IDE can't use this version of better.");
                self.screen.clear_prompt();
                self.screen.finish_line();
                self.screen.write(text, Some(Color::Red.normal()));
                self.screen.finish_line();
            } else if event["type"] == "execute"
                && let Some(code) = event["code"].as_str()
            {
                self.queue.push_back(Queued {
                    code: code.to_string(),
                    location: event.get("location").filter(|l| !l.is_null()).cloned(),
                    remember: true,
                });
            }
        }
        Ok(())
    }

    /// Shows queued code after the prompt, highlighted, as if it were typed.
    fn echo(&mut self, code: &str) {
        self.screen.clear_prompt();
        self.screen.finish_line();
        let prompt_style = if self.prompt.is_browser() { Color::Yellow } else { Color::Blue }.normal();
        let cont_style = Color::DarkGray.normal();
        let mut out = prompt_style.paint(&self.prompt.input).to_string();
        for (style, text) in self.echo_highlighter.highlight(code, 0).buffer {
            for (i, part) in text.split('\n').enumerate() {
                if i > 0 {
                    out.push('\n');
                    out.push_str(&cont_style.paint(&self.prompt.continuation).to_string());
                }
                out.push_str(&style.paint(part).to_string());
            }
        }
        println!("{out}");
        let _ = std::io::stdout().flush();
    }

    /// Draws a plot inline if the terminal can show images.
    fn show_image(&mut self, png_base64: &str) {
        self.screen.clear_prompt();
        self.screen.finish_line();
        match self.image_protocol {
            Some(protocol) => match inline_image(protocol, png_base64) {
                Ok(seq) => {
                    println!("{seq}");
                    let _ = std::io::stdout().flush();
                },
                Err(err) => {
                    self.screen.write(&format!("[plot: can't draw it: {err}]"), Some(Color::DarkGray.normal()));
                    self.screen.finish_line();
                },
            },
            None => {
                let hint = crate::plots::no_image_hint();
                self.screen.write(hint, Some(Color::DarkGray.normal()));
                self.screen.finish_line();
            },
        }
    }

    /// Standalone: interactive output (htmlwidgets, Shiny, help, files) goes to
    /// `$BROWSER`, or the system's default opener.
    fn open_externally(&mut self, target: &str, title: &str) {
        if !self.interactive() {
            // A batch run has no one to look at it, and a server could block it.
            self.screen.clear_prompt();
            self.screen.finish_line();
            self.screen.write(&format!("[{title}: not opened in a non-interactive run: {target}]"), Some(Color::DarkGray.normal()));
            return self.screen.finish_line();
        }
        let from_browser = std::env::var("BROWSER")
            .ok()
            .is_some_and(|b| browser_commands(&b, target).into_iter().any(|(program, args)| launch(&program, &args)));
        let ok = from_browser || open_with_system(target);
        self.screen.clear_prompt();
        self.screen.finish_line();
        let note = if ok {
            format!("[{title}: opened in your browser]")
        } else {
            format!("[{title}: open {target}]")
        };
        self.screen.write(&note, Some(Color::DarkGray.normal()));
        self.screen.finish_line();
    }

    fn remember(&mut self, code: &str) {
        if let Some(editor) = self.editors.as_mut().and_then(|e| e.line.as_mut()) {
            let _ = editor.history_mut().save(HistoryItem::from_command_line(code));
        }
    }

    /// After a yield, reedline draws its prompt again on the rows it had, if
    /// the cursor is still within them (`start..=start + lines drawn`), and
    /// clears everything below. Output that took that few rows, like the echo
    /// of code that prints nothing, would be painted over. reedline has no way
    /// to forget the old rows, so a fresh editor (with the same history and
    /// typed input) starts a new prompt below what was printed.
    fn new_prompt_after_output(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.screen.prompt_overwritten) {
            return Ok(());
        }
        let Some(editors) = self.editors.as_mut() else { return Ok(()) };
        let Some(old) = editors.line.take() else { return Ok(()) };
        let (buffer, cursor) = (old.current_buffer_contents().to_string(), old.current_insertion_point());
        // Dropped first, so its history is written out for the new one to read.
        drop(old);
        let mut editor = editors.factory.build()?;
        editor.run_edit_commands(&[
            EditCommand::InsertString(buffer),
            EditCommand::MoveToPosition { position: cursor, select: false },
        ]);
        editors.line = Some(editor);
        Ok(())
    }

    /// Non-interactive mode: run piped input, stopping at the first error.
    /// Returns the console's exit code: the session's own when it isn't 0
    /// (`q(status = N)`, or 1 for a crash or a stopped R), else 130 if Ctrl-C
    /// interrupted the script (`STATUS_CONTROL_C_EXIT` on Windows), 1 on an R
    /// error or if the output couldn't be written, or 0.
    pub fn run_script(&mut self, code: &str) -> Result<i32> {
        let result = self.execute_all(code, None, false);
        self.screen.finish_line();
        let session = self.shutdown();
        if self.screen.pipe_closed {
            // Quiet and successful, as for any filter whose reader left.
            return Ok(0);
        }
        if let Some(err) = self.screen.write_error.take() {
            self.screen.write(&format!("better: can't write the output: {err}"), Some(Color::LightRed.normal()));
            self.screen.finish_line();
            result?;
            return Ok(if session != 0 { session } else { 1 });
        }
        let script = match result? {
            Outcome::Done { interrupted: true, .. } => INTERRUPTED_EXIT_CODE,
            Outcome::Done { error, .. } => i32::from(error),
            Outcome::KernelGone => 0,
        };
        Ok(if session != 0 { session } else { script })
    }

    /// Runs each top-level expression in turn. `echo` shows each one after the
    /// prompt first, for code that wasn't typed here. Ctrl-C at any time stops
    /// it, also between two expressions or too late to interrupt the last one.
    fn execute_all(&mut self, code: &str, location: Option<&Value>, echo: bool) -> Result<Outcome> {
        let mut last = Outcome::Done { error: false, interrupted: false };
        for chunk in split_top_level(code) {
            if self.interrupted.load(Ordering::SeqCst) || self.screen.output_lost() {
                break;
            }
            if echo {
                self.echo(&chunk.text);
            }
            let location = location.map(|l| chunk_location(l, &chunk));
            last = self.execute(&chunk.text, location)?;
            if !matches!(last, Outcome::Done { error: false, interrupted: false }) {
                break;
            }
        }
        if let Outcome::Done { interrupted, .. } = &mut last {
            *interrupted |= self.interrupted.swap(false, Ordering::SeqCst);
        }
        Ok(last)
    }

    /// Runs one request. A file `location` gives R real srcrefs, so the
    /// debugger shows the editor's file and IDE breakpoints apply.
    fn execute(&mut self, code: &str, location: Option<Value>) -> Result<Outcome> {
        let client = self.client.clone();
        let client = client.lock().unwrap();
        let mut request = json!({
            "code": code,
            "silent": false,
            "store_history": true,
            "user_expressions": {},
            "allow_stdin": true,
            "stop_on_error": true,
        });
        if let Some(location) = location {
            request["positron"] = json!({ "code_location": location });
        }
        // Whatever the idle pump gathered while this was typed happened first.
        self.handle_idle_inbox();
        let msg_id = client.send(Channel::Shell, "execute_request", request)?;
        let (mut idle, mut reply) = (false, None::<Value>);
        let mut interrupted = false;
        // Ark drops an interrupt that arrives while R waits for input, and one
        // sent on the control channel can overtake the request on the shell
        // channel. So one sent before R took the request is sent again then.
        let (mut started, mut interrupt_again) = (false, false);

        while !(idle && reply.is_some()) {
            if self.interrupted.swap(false, Ordering::SeqCst) {
                interrupted = true;
                interrupt_again = !started;
                client.send(Channel::Control, "interrupt_request", json!({}))?;
            }
            if self.kernel_gone_with(&client) {
                return Ok(Outcome::KernelGone);
            }
            if self.screen.output_lost() {
                // The output goes nowhere any more: stop R's code, and let the
                // caller shut down gracefully.
                client.send(Channel::Control, "interrupt_request", json!({}))?;
                return Ok(Outcome::Done { error: false, interrupted: true });
            }
            if self.screen.held_debug.expired(Instant::now()) {
                self.screen.release_debug(false);
            }
            let channels = [Channel::Iopub, Channel::Stdin, Channel::Shell, Channel::Control];
            let Some((channel, msg)) = client.poll(&channels, Duration::from_millis(100))? else {
                continue;
            };
            let ours = msg.parent_id() == Some(msg_id.as_str());
            match (channel, msg.msg_type()) {
                (Channel::Iopub, "status") if ours => {
                    idle = msg.content["execution_state"] == "idle";
                },
                (Channel::Iopub, "execute_input") if ours => {
                    started = true;
                    if std::mem::take(&mut interrupt_again) {
                        client.send(Channel::Control, "interrupt_request", json!({}))?;
                    }
                },
                (Channel::Iopub, _) => self.handle_iopub(&msg),
                (Channel::Stdin, "input_request") => interrupted |= self.handle_input_request(&client, &msg)?,
                (Channel::Stdin, "rpc_request") => self.handle_rpc_request(&client, &msg)?,
                (Channel::Shell, "execute_reply") if ours => reply = Some(msg.content),
                _ => {},
            }
        }
        self.generation.advance();
        // The prompt R stopped at (from the UI comm) settles any held debugger lines.
        self.screen.release_debug(self.prompt.is_browser());
        let error = reply.is_some_and(|r| r["status"] != "ok");
        Ok(Outcome::Done { error, interrupted })
    }

    fn handle_iopub(&mut self, msg: &Message) {
        self.handle_iopub_from(msg, false);
    }

    /// `relayed`: the idle pump already gave `msg` to the plot relay.
    fn handle_iopub_from(&mut self, msg: &Message, relayed: bool) {
        if finishes_request(msg) {
            self.generation.advance();
        }
        let event = if relayed { PlotEvent::None } else { self.plots.handle(msg) };
        match event {
            PlotEvent::None => {},
            PlotEvent::Handled => return,
            PlotEvent::Image(png) => {
                self.show_image(&png);
                return;
            },
            PlotEvent::Open { target, title } => {
                self.open_externally(&target, &title);
                return;
            },
            PlotEvent::Note(note) => {
                self.screen.clear_prompt();
                self.screen.finish_line();
                self.screen.write(note, Some(Color::DarkGray.normal()));
                self.screen.finish_line();
                return;
            },
        }
        let c = &msg.content;
        match msg.msg_type() {
            "stream" => {
                let text = c["text"].as_str().unwrap_or_default();
                if c["name"] == "stderr" {
                    self.screen.write(text, Some(Color::LightRed.normal()));
                } else {
                    self.screen.write_stdout(text);
                }
            },
            "execute_result" | "display_data" => {
                let data = &c["data"];
                if let Some(png) = data["image/png"].as_str() {
                    self.show_image(png);
                } else if let Some(text) = data["text/plain"].as_str() {
                    self.screen.write(text, None);
                } else if let Some(mime) = data.as_object().and_then(|d| d.keys().next()) {
                    self.screen.write(&format!("[{mime} output: terminal rendering not implemented yet]"), Some(Color::DarkGray.normal()));
                }
                self.screen.finish_line();
            },
            "error" => {
                let traceback: Vec<&str> = c["traceback"]
                    .as_array()
                    .map(|t| t.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                self.screen.finish_line();
                let evalue = c["evalue"].as_str().unwrap_or_default();
                self.screen.write(evalue, Some(Color::LightRed.normal()));
                self.screen.finish_line();
                if traceback.len() > 1 {
                    self.screen.write(&traceback.join("\n"), Some(Color::DarkGray.normal()));
                    self.screen.finish_line();
                }
            },
            "comm_msg" if is_comm(self.dap_comm.as_deref(), msg) => {
                let data = &c["data"];
                match data["method"].as_str() {
                    Some(state @ ("start_debug" | "stop_debug")) => {
                        let state = if state == "start_debug" { "start" } else { "stop" };
                        if let Some(ide) = &self.ide {
                            let origin = if self.running_typed_input { "console" } else { "ide" };
                            ide.send(json!({ "type": "debug", "state": state, "origin": origin }));
                        }
                    },
                    // A step/continue clicked in the IDE, to be run at the browser prompt.
                    Some("execute") => {
                        if let Some(command) = data["params"]["command"].as_str() {
                            self.queue.push_back(Queued {
                                code: command.to_string(),
                                location: None,
                                remember: false,
                            });
                        }
                    },
                    _ => {},
                }
            },
            "comm_msg" if is_comm(self.ui_comm.as_deref(), msg) => {
                let data = &c["data"];
                match data["method"].as_str() {
                    Some("prompt_state") => {
                        let p = &data["params"];
                        if let Some(input) = p["input_prompt"].as_str() {
                            self.prompt.input = input.to_string();
                        }
                        if let Some(cont) = p["continuation_prompt"].as_str() {
                            self.prompt.continuation = cont.to_string();
                        }
                    },
                    Some("show_message") => {
                        let text = data["params"]["message"].as_str().unwrap_or_default();
                        self.screen.finish_line();
                        self.screen.write(text, Some(Color::Cyan.normal()));
                        self.screen.finish_line();
                    },
                    _ => {},
                }
            },
            _ => {},
        }
    }

    /// Answers a `readline()`-style request. Returns true if the user interrupted.
    fn handle_input_request(&mut self, client: &KernelClient, msg: &Message) -> Result<bool> {
        let prompt = msg.content["prompt"].as_str().unwrap_or_default();
        let password = msg.content["password"].as_bool().unwrap_or(false);
        self.screen.release_debug(false);
        // Piped mode has no editor to draw the prompt: it is output, after any
        // partial output line, and is answered with an empty line.
        if !self.interactive() {
            if prompt.is_empty() {
                self.screen.finish_line();
            } else {
                self.screen.emit(&format!("{prompt}\n"), None);
            }
        }
        // Re-draw any partial output line (e.g. `cat("Name? ")`) as part of the prompt.
        let full_prompt = format!("{}{}", self.screen.take_partial_line(), prompt);
        if self.interactive() && !full_prompt.is_empty() {
            print!("\r\x1b[2K");
        }

        let value = match self.editors.as_mut() {
            Some(_) if password => read_password(&full_prompt)?,
            Some(editors) => match editors.input.read_line(&InputPrompt(full_prompt))? {
                Signal::Success(line) => Some(line),
                Signal::CtrlD => Some(String::new()),
                _ => None,
            },
            // Piped mode: there is no one to answer.
            None => Some(String::new()),
        };
        match value {
            Some(value) => {
                client.send_with_parent(Channel::Stdin, "input_reply", json!({ "value": value }), msg.header.clone())?;
                Ok(false)
            },
            None => {
                client.send(Channel::Control, "interrupt_request", json!({}))?;
                Ok(true)
            },
        }
    }

    /// Positron frontend RPCs (e.g. `View()`, `rstudioapi` shims) arrive on
    /// stdin and block R until answered. `ask_for_password` (R's `askpass`
    /// option, `rstudioapi::askForPassword()`) is answered by prompting
    /// without echo; the others get an error. Hosted by the IDE or not, the
    /// request comes to the console, and the terminal is where the user types.
    fn handle_rpc_request(&mut self, client: &KernelClient, msg: &Message) -> Result<()> {
        let method = msg.content["method"].as_str().unwrap_or("this request");
        let reply = if method == "ask_for_password" && self.editors.is_some() {
            let prompt = msg.content["params"]["prompt"].as_str().unwrap_or_default();
            self.screen.release_debug(false);
            let full_prompt = format!("{}{}", self.screen.take_partial_line(), prompt);
            print!("\r\x1b[2K");
            password_rpc_reply(read_password(&full_prompt)?)
        } else if method == "ask_for_password" {
            rpc_error_reply("`ask_for_password` needs a terminal to prompt on, and the console's input is piped")
        } else {
            rpc_error_reply(&format!("`{method}` is not supported in the terminal console"))
        };
        client.send_with_parent(Channel::Stdin, "rpc_reply", reply, msg.header.clone())?;
        Ok(())
    }

    /// Handles IOPub traffic in the order it arrived: what the idle pump
    /// gathered, then what's still on the socket. The pump only gathers while
    /// it holds the client, so holding it here keeps it from slipping
    /// messages in between.
    fn drain_iopub(&mut self) -> Result<()> {
        let client = self.client.clone();
        let client = client.lock().unwrap();
        self.handle_idle_inbox();
        while let Some((_, msg)) = client.poll(&[Channel::Iopub], Duration::ZERO)? {
            self.handle_iopub(&msg);
        }
        Ok(())
    }

    /// Handles what the idle pump gathered. Call with the client locked.
    fn handle_idle_inbox(&mut self) {
        let gathered: Vec<(Message, bool)> = self.idle_inbox.lock().unwrap().drain(..).collect();
        for (msg, relayed) in &gathered {
            self.handle_iopub_from(msg, *relayed);
        }
    }

    /// Standalone with inline plots: sizes new plots to the terminal (see
    /// [`CommRelay::sync_terminal_size`]). The idle pump does this while the
    /// prompt waits; this catches a resize that happened since.
    fn sync_plot_size(&mut self) {
        self.plots.sync_terminal_size(&self.client.lock().unwrap());
    }

    fn sync_width(&mut self) {
        self.sync_plot_size();
        let width = terminal_width();
        if width == self.width {
            return;
        }
        self.width = width;
        let Some(comm_id) = self.ui_comm.clone() else { return };
        let client = self.client.lock().unwrap();
        let _ = client.comm_msg(
            &comm_id,
            json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "method": "call_method",
                "params": { "method": "setConsoleWidth", "params": [width] },
            }),
        );
    }

    fn interactive(&self) -> bool {
        self.screen.interactive()
    }

    fn kernel_exited(&mut self) -> bool {
        match &mut self.origin {
            Origin::Spawned(k) => k.has_exited(),
            Origin::Attached(_) => false,
        }
    }

    fn kernel_gone_with(&mut self, client: &KernelClient) -> bool {
        self.kernel_exited() || !client.is_alive()
    }

    fn kernel_gone(&mut self) -> bool {
        let client = self.client.clone();
        let client = client.lock().unwrap();
        self.kernel_gone_with(&client)
    }

    /// Why a kernel we spawned stopped, from its log, and where the log is.
    fn exit_details(&self) -> String {
        match &self.origin {
            Origin::Spawned(k) => match crate::arklog::failure_reason_in(&k.log_file) {
                Some(reason) => format!(": {reason} (log: {})", k.log_file.display()),
                None => format!(" (see {})", k.log_file.display()),
            },
            Origin::Attached(_) => String::new(),
        }
    }

    /// A kernel we spawned is shut down; an attached kernel is left running.
    /// Returns the exit code for how the session ended: R's status if it quit
    /// (`q(status = N)` included, silently), else 1, saying so: R crashed, R
    /// didn't quit in time and was stopped, or the attached kernel went away.
    fn shutdown(&mut self) -> i32 {
        let client = self.client.clone();
        let client = client.lock().unwrap();
        // Close the comms this console opened. An attached kernel outlives us,
        // and would otherwise keep their threads and state (and the help and
        // variables comms' watchers) for a client that is gone.
        let alive = match &mut self.origin {
            Origin::Spawned(kernel) => !kernel.has_exited(),
            Origin::Attached(_) => client.is_alive(),
        };
        if alive {
            let own = self.ui_comm.iter().chain(&self.dap_comm).chain(&self.lsp_comm).cloned();
            for comm_id in own.chain(self.plots.console_comms()) {
                let _ = client.send(Channel::Shell, "comm_close", json!({ "comm_id": comm_id, "data": {} }));
            }
        }
        match &mut self.origin {
            Origin::Spawned(kernel) => {
                let killed = !kernel.has_exited() && {
                    let _ = client.send(Channel::Control, "shutdown_request", json!({ "restart": false }));
                    kernel.stop(QUIT_GRACE)
                };
                let end = kernel.session_end(killed);
                kernel.clean_exit = end != SessionEnd::Crashed;
                match end {
                    SessionEnd::Quit(_) => {},
                    SessionEnd::Stopped => {
                        let msg = format!("R didn't quit within {} s; stopped it", QUIT_GRACE.as_secs());
                        eprintln!("{}", Color::Yellow.paint(msg));
                    },
                    SessionEnd::Crashed => {
                        let reason = crate::arklog::failure_reason_in(&kernel.log_file)
                            .map(|r| format!(": {r}"))
                            .unwrap_or_default();
                        let msg =
                            format!("R session ended abnormally{reason}; ark log kept at {}", kernel.log_file.display());
                        eprintln!("{}", Color::LightRed.paint(msg));
                    },
                }
                end.exit_code()
            },
            Origin::Attached(_) => {
                if client.is_alive() {
                    return 0;
                }
                eprintln!("{}", Color::LightRed.paint("The attached kernel stopped responding."));
                1
            },
        }
    }
}

impl Screen {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            color_out: wants_color(&std::io::stdout()),
            color_err: wants_color(&std::io::stderr()),
            out: Box::new(std::io::stdout()),
            err: Box::new(std::io::stderr()),
            line_open: false,
            partial_line: String::new(),
            partial_on_stderr: false,
            pipe_closed: false,
            write_error: None,
            held_debug: DebugHold::default(),
            drawn_prompt: None,
            prompt_overwritten: false,
        }
    }

    fn interactive(&self) -> bool {
        self.mode == Mode::Interactive
    }

    /// Erases the prompt left on screen after yielding mid-edit: every row of
    /// the buffer, and the menu and signature line below it. reedline leaves
    /// the cursor on the row of the insertion point, so go up to the first row
    /// of the prompt, then clear to the end of the screen.
    fn clear_prompt(&mut self) {
        if let Some(drawn) = self.drawn_prompt.take() {
            let up = rows_above_cursor(
                &drawn.prompt.input,
                &drawn.prompt.continuation,
                &drawn.buffer,
                drawn.cursor,
                terminal_width(),
            );
            if up > 0 {
                print!("\x1b[{up}A");
            }
            print!("\r\x1b[J");
            self.prompt_overwritten = true;
        }
    }

    fn write(&mut self, text: &str, style: Option<Style>) {
        // Anything else printed after them means they weren't debugger lines:
        // R prints those last, right before the browser prompt.
        self.release_debug(false);
        self.emit(text, style);
    }

    /// R's standard output. From a line that starts like a debugger line on,
    /// it's held until the prompt shows what it was.
    fn write_stdout(&mut self, text: &str) {
        let out = self.held_debug.feed(text, !self.line_open, Instant::now());
        self.emit(&out, None);
    }

    /// Prints held output: dimmed, without ark's own stepping lines, if R
    /// stopped in the browser (`at_browser`), otherwise as it came.
    fn release_debug(&mut self, at_browser: bool) {
        let Some(text) = self.held_debug.take() else {
            return;
        };
        if at_browser {
            self.emit(&shown_debug_lines(&text), Some(Color::DarkGray.normal()));
        } else {
            self.emit(&text, None);
        }
    }

    fn emit(&mut self, text: &str, style: Option<Style>) {
        if text.is_empty() {
            return;
        }
        self.clear_prompt();
        // In a batch run, what is styled (R's stderr, errors, messages, notes)
        // is not output: it goes to stderr.
        let to_err = !self.interactive() && style.is_some();
        let painted = match style {
            Some(style) if if to_err { self.color_err } else { self.color_out } => style.paint(text).to_string(),
            _ => text.to_string(),
        };
        self.put(to_err, &painted);
        self.partial_on_stderr = to_err;
        self.line_open = !text.ends_with('\n');
        if self.interactive() {
            match text.rfind('\n') {
                Some(i) => self.partial_line = text[i + 1..].to_string(),
                None => self.partial_line.push_str(text),
            }
        }
    }

    /// The open line's text, for a prompt that redraws it as its own.
    fn take_partial_line(&mut self) -> String {
        self.line_open = false;
        std::mem::take(&mut self.partial_line)
    }

    fn finish_line(&mut self) {
        if self.line_open {
            self.put(self.partial_on_stderr, "\n");
            self.line_open = false;
            self.partial_line.clear();
        }
    }

    /// A batch run's output has nowhere to go any more, so the script stops.
    fn output_lost(&self) -> bool {
        self.pipe_closed || self.write_error.is_some()
    }

    /// Writes and flushes to stdout or stderr, without panicking. In a batch
    /// run, a closed stdout (`| head`) is noted in `pipe_closed` and any other
    /// failure in `write_error`; a closed stderr is ignored. Interactive mode
    /// ignores them all.
    fn put(&mut self, to_err: bool, text: &str) {
        let out = if to_err { &mut self.err } else { &mut self.out };
        let result = out.write_all(text.as_bytes()).and_then(|()| out.flush());
        let Err(err) = result else { return };
        if self.interactive() {
            return;
        }
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            self.write_error.get_or_insert(err);
        } else if !to_err {
            self.pipe_closed = true;
        }
    }
}

/// Starts `program args` without waiting for it: a browser that isn't running
/// yet stays in the foreground until its window closes, and must neither block
/// the console nor read its keyboard. True if it started; a thread reaps it.
fn launch(program: &str, args: &[String]) -> bool {
    use std::process::{Command, Stdio};
    match Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        },
        Err(_) => false,
    }
}

/// The separator of `$BROWSER` entries. Not on Windows, where paths contain `:`.
#[cfg(not(windows))]
const BROWSER_SEPARATOR: char = ':';
#[cfg(windows)]
const BROWSER_SEPARATOR: char = ';';

/// The programs and arguments to try for `$BROWSER`, in order. It is a list of
/// entries; an entry containing `%s` is a command line with `%s` replaced by
/// the target, otherwise it is a program that takes the target as its argument.
fn browser_commands(browser: &str, target: &str) -> Vec<(String, Vec<String>)> {
    browser
        .split(BROWSER_SEPARATOR)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            if !entry.contains("%s") {
                return Some((entry.to_string(), vec![target.to_string()]));
            }
            let mut words = entry.split_whitespace().map(|w| w.replace("%s", target));
            words.next().map(|program| (program, words.collect()))
        })
        .collect()
}

/// Opens a URL or file with the system's default handler.
#[cfg(not(windows))]
fn open_with_system(target: &str) -> bool {
    launch(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }, &[target.to_string()])
}

/// Opens a URL or file with the system's default handler. Not `cmd /C start`:
/// cmd.exe would parse the target, and a `&` in a URL starts a new command.
/// The `open` crate passes it to PowerShell as data (an environment variable).
#[cfg(windows)]
fn open_with_system(target: &str) -> bool {
    open::that(target).is_ok()
}

/// The key that inserts a newline. Option-Enter is Alt-Enter's bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NewlineKey {
    Shift,
    Alt,
}

/// Whether the console can tell Shift-Enter from Enter, given whether the
/// terminal supports the kitty keyboard protocol: on Windows, where keys come
/// through the console API, and with the kitty protocol. Other terminals (e.g.
/// macOS Terminal, VTE's GNOME Terminal and Ptyxis) send it as plain Enter.
/// `hosted`: the IDE maps the key itself (VS Code sends ESC CR for it).
fn shift_enter_distinct(kitty: bool, hosted: bool) -> bool {
    cfg!(windows) || kitty || hosted
}

/// The newline key for `editing.newline`, and its name for the banner.
fn newline_key(setting: Newline, kitty: bool, hosted: bool) -> (NewlineKey, &'static str) {
    let option = if cfg!(target_os = "macos") { "Option-Enter" } else { "Alt-Enter" };
    match setting {
        Newline::Auto if shift_enter_distinct(kitty, hosted) => (NewlineKey::Shift, "Shift-Enter"),
        Newline::Auto => (NewlineKey::Alt, option),
        Newline::ShiftEnter => (NewlineKey::Shift, "Shift-Enter"),
        Newline::AltEnter => (NewlineKey::Alt, "Alt-Enter"),
        Newline::OptEnter => (NewlineKey::Alt, option),
    }
}

/// How many screen rows the cursor is below the first row of the prompt, for
/// a buffer drawn after `prompt` (and `continuation` on later lines) in a
/// terminal `width` columns wide, with the cursor at byte offset `cursor`.
fn rows_above_cursor(prompt: &str, continuation: &str, buffer: &str, cursor: usize, width: u16) -> usize {
    use unicode_width::UnicodeWidthStr;
    let width = usize::from(width).max(1);
    let cursor = cursor.min(buffer.len());
    let before = buffer.get(..cursor).unwrap_or(buffer);
    let lines: Vec<&str> = before.split('\n').collect();
    let mut rows = 0;
    for (i, line) in lines.iter().enumerate() {
        let lead = if i == 0 { prompt } else { continuation };
        let cols = lead.width() + line.width();
        if i + 1 < lines.len() {
            rows += cols.saturating_sub(1) / width + 1;
        } else {
            rows += cols / width;
        }
    }
    rows
}

fn terminal_width() -> u16 {
    crossterm::terminal::size().map(|(w, _)| w).unwrap_or(80)
}

/// Opens the history file, or, if it can't be read or written (invalid UTF-8,
/// no permission), an in-memory history for the session and a warning.
fn open_history(size: usize, path: PathBuf) -> (FileBackedHistory, Option<String>) {
    #[cfg(unix)]
    let created = create_history_file(&path).map_err(|e| e.to_string());
    #[cfg(not(unix))]
    let created: Result<(), String> = Ok(());
    let opened = created.and_then(|()| FileBackedHistory::with_file(size, path.clone()).map_err(|e| e.to_string()));
    match opened {
        Ok(history) => (history, None),
        Err(e) => (
            FileBackedHistory::new(size).expect("an in-memory history"),
            Some(format!("history file {} can't be used ({e}); history won't be saved this session", path.display())),
        ),
    }
}

/// Creates a missing history file readable only by its owner. Reedline would
/// create it with the default mode (0644 under a umask of 022), so it's made
/// here first with the mode set at creation. An existing file is left alone,
/// as are its mode and contents. Missing parent directories are created as
/// reedline would create them. If the path already exists (a dangling symlink
/// included), it isn't replaced, and reedline opens it as before.
#[cfg(unix)]
fn create_history_file(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match crate::kernel::create_private(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        created => created.map(drop),
    }
}

fn history_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("BETTER_HISTORY").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let dir = dirs::data_dir()?.join("better");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("history.txt"))
}

/// Puts the terminal back out of raw mode when dropped, so an early return
/// from `read_password` can't leave it raw.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// What a key does while a password is typed.
#[derive(Debug, PartialEq)]
enum PasswordKey {
    Submit,
    Cancel,
    Clear,
    Push(char),
    Pop,
    Ignore,
}

fn password_key(code: KeyCode, modifiers: KeyModifiers) -> PasswordKey {
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    match code {
        KeyCode::Enter => PasswordKey::Submit,
        KeyCode::Char('c') if ctrl => PasswordKey::Cancel,
        // As in the readline path, Ctrl-D ends the input.
        KeyCode::Char('d') if ctrl => PasswordKey::Submit,
        KeyCode::Char('u') if ctrl => PasswordKey::Clear,
        // Other chords are not text.
        KeyCode::Char(_) if ctrl || modifiers.contains(KeyModifiers::ALT) => PasswordKey::Ignore,
        KeyCode::Char(ch) => PasswordKey::Push(ch),
        KeyCode::Backspace => PasswordKey::Pop,
        _ => PasswordKey::Ignore,
    }
}

/// The `rpc_reply` to ark's `ask_for_password`: the entered string, or null
/// when the user cancelled (Ctrl-C), which `askpass` callers treat as "no
/// password given" and which is the reply type's `None`.
fn password_rpc_reply(value: Option<String>) -> Value {
    json!({ "result": value })
}

/// The `rpc_reply` that declines a request.
fn rpc_error_reply(message: &str) -> Value {
    json!({ "error": { "code": -32601, "message": message } })
}

/// Reads a line without echo. Returns None on Ctrl-C.
fn read_password(prompt: &str) -> Result<Option<String>> {
    use crossterm::event::{read, Event, KeyEvent, KeyEventKind};
    print!("{prompt}");
    std::io::stdout().flush()?;
    let raw = RawModeGuard::enable()?;
    let mut value = String::new();
    let result = loop {
        if let Event::Key(KeyEvent { code, modifiers, kind: KeyEventKind::Press, .. }) = read()? {
            match password_key(code, modifiers) {
                PasswordKey::Submit => break Some(value),
                PasswordKey::Cancel => break None,
                PasswordKey::Clear => value.clear(),
                PasswordKey::Push(ch) => value.push(ch),
                PasswordKey::Pop => {
                    value.pop();
                },
                PasswordKey::Ignore => {},
            }
        }
    };
    drop(raw);
    println!();
    Ok(result)
}

/// Whether to paint output sent to `stream`: only a terminal, and not when
/// `NO_COLOR` asks for none.
fn wants_color(stream: &impl IsTerminal) -> bool {
    stream.is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// Where output starts to look like R's debugger lines: a line starting with
/// one of their prefixes (`at_line_start`: the text starts a new line).
fn debug_lines_start(text: &str, at_line_start: bool) -> Option<usize> {
    let mut line_starts = at_line_start.then_some(0).into_iter().chain(text.match_indices('\n').map(|(i, _)| i + 1));
    line_starts.find(|&i| DEBUG_PREFIXES.iter().any(|p| text[i..].starts_with(p)))
}

/// The debugger lines worth showing. Ark steps over the calls it injects for
/// editor breakpoints (`.ark_auto_step()`, `.ark_breakpoint()`), and R prints
/// a line for each of those steps too; they're left out.
fn shown_debug_lines(text: &str) -> String {
    let mut messages: Vec<String> = Vec::new();
    for line in text.split_inclusive('\n') {
        match messages.last_mut() {
            Some(message) if !DEBUG_PREFIXES.iter().any(|p| line.starts_with(p)) => message.push_str(line),
            _ => messages.push(line.to_string()),
        }
    }
    messages.retain(|m| !m.contains(".ark_auto_step(") && !m.contains(".ark_breakpoint("));
    let cwd = std::env::current_dir().ok();
    let home = dirs::home_dir();
    messages.iter().map(|m| short_debug_location(m, cwd.as_deref(), home.as_deref())).collect()
}

/// `debug at file:///home/me/project/R/a.R#4: ...` as `debug at R/a.R#4: ...`:
/// code run from the editor has a `file://` URI, which reads better as a path
/// relative to the working directory (or the home directory).
fn short_debug_location(message: &str, cwd: Option<&std::path::Path>, home: Option<&std::path::Path>) -> String {
    let Some(rest) = message.strip_prefix("debug at file://") else {
        return message.to_string();
    };
    // The location ends at the first `#<line>: `.
    let Some(end) = rest.match_indices('#').map(|(i, _)| i).find(|&i| {
        let digits = rest[i + 1..].chars().take_while(char::is_ascii_digit).count();
        digits > 0 && rest[i + 1 + digits..].starts_with(": ")
    }) else {
        return message.to_string();
    };
    // A host other than localhost (`file://server/share`) isn't a local path, so
    // the message is left as it is.
    let Some(path) = url::Url::parse(&format!("file://{}", &rest[..end])).ok().and_then(|u| u.to_file_path().ok()) else {
        return message.to_string();
    };
    // Compare resolved paths too: on macOS `/var` and `/tmp` lead into `/private`.
    let paths = [Some(path.clone()), std::fs::canonicalize(&path).ok()];
    let under = |base: Option<&std::path::Path>| {
        let base = base?;
        let bases = [Some(base.to_path_buf()), std::fs::canonicalize(base).ok()];
        paths
            .iter()
            .flatten()
            .find_map(|p| bases.iter().flatten().find_map(|b| p.strip_prefix(b).ok().map(|r| r.display().to_string())))
    };
    let shown = if let Some(relative) = under(cwd) {
        relative
    } else if let Some(relative) = under(home) {
        format!("~/{relative}")
    } else {
        path.display().to_string()
    };
    format!("debug at {shown}{}", &rest[end..])
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use super::{locally_incomplete, password_key, password_rpc_reply, rows_above_cursor, PasswordKey, Screen};
    use super::{Config, KernelClient, Mode, Origin, Queued, Repl, INTERRUPTED_EXIT_CODE};
    use crossterm::event::{KeyCode, KeyModifiers};
    use nu_ansi_term::Color;
    use std::io::{Error, ErrorKind, Write};

    /// A stream that records what it's given, or fails once `fail` is set, when
    /// written to or (as a buffered one does) only when flushed.
    #[derive(Clone, Default)]
    struct Stream {
        written: Arc<Mutex<Vec<u8>>>,
        fail: Option<ErrorKind>,
        only_at_flush: bool,
    }

    impl Stream {
        fn failing(kind: ErrorKind) -> Self {
            Self { fail: Some(kind), ..Self::default() }
        }

        fn text(&self) -> String {
            String::from_utf8(self.written.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self.fail {
                Some(kind) if !self.only_at_flush => Err(Error::from(kind)),
                _ => self.written.lock().unwrap().write(buf),
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.fail.map_or(Ok(()), |kind| Err(Error::from(kind)))
        }
    }

    fn screen(mode: Mode, out: &Stream, err: &Stream) -> Screen {
        Screen {
            color_out: false,
            color_err: false,
            out: Box::new(out.clone()),
            err: Box::new(err.clone()),
            ..Screen::new(mode)
        }
    }

    #[test]
    fn a_failed_write_is_kept_once_and_stops_a_batch_run() {
        for only_at_flush in [false, true] {
            let out = Stream { only_at_flush, ..Stream::failing(ErrorKind::StorageFull) };
            let mut s = screen(Mode::Piped, &out, &Stream::default());
            assert!(!s.output_lost());
            s.write_stdout("[1] 42\n");
            assert!(s.output_lost() && !s.pipe_closed);
            // Later failures don't replace the first one.
            s.out = Box::new(Stream::failing(ErrorKind::PermissionDenied));
            s.write_stdout("more\n");
            assert_eq!(s.write_error.map(|e| e.kind()), Some(ErrorKind::StorageFull));
        }
    }

    #[test]
    fn a_failed_stderr_write_counts_too() {
        let mut s = screen(Mode::Piped, &Stream::default(), &Stream::failing(ErrorKind::StorageFull));
        s.write("a message\n", Some(Color::Red.normal()));
        assert!(s.output_lost() && s.write_error.is_some());
    }

    #[test]
    fn a_closed_pipe_is_not_a_write_error() {
        let closed = Stream::failing(ErrorKind::BrokenPipe);
        let mut s = screen(Mode::Piped, &closed, &Stream::default());
        s.write_stdout("x\n");
        assert!(s.pipe_closed && s.write_error.is_none());
        // A closed stderr doesn't stop the script.
        let mut s = screen(Mode::Piped, &Stream::default(), &closed);
        s.write("x\n", Some(Color::Red.normal()));
        assert!(!s.output_lost());
    }

    #[test]
    fn interactive_mode_ignores_write_failures() {
        for kind in [ErrorKind::StorageFull, ErrorKind::BrokenPipe] {
            let mut s = screen(Mode::Interactive, &Stream::failing(kind), &Stream::default());
            s.write_stdout("x\n");
            assert!(!s.output_lost());
        }
    }

    #[test]
    fn a_batch_run_closes_an_open_line_without_keeping_its_text() {
        let (out, err) = (Stream::default(), Stream::default());
        let mut s = screen(Mode::Piped, &out, &err);
        for _ in 0..1000 {
            s.write_stdout("0123456789");
        }
        assert!(s.line_open);
        assert_eq!(s.partial_line.capacity(), 0);
        s.finish_line();
        s.finish_line();
        assert_eq!(out.text(), "0123456789".repeat(1000) + "\n");
        // The newline goes to the stream the open line is on.
        s.write("done\nnote", Some(Color::Red.normal()));
        s.finish_line();
        assert_eq!(err.text(), "done\nnote\n");
        s.write_stdout("whole\n");
        assert!(!s.line_open);
    }

    #[test]
    fn interactive_mode_keeps_the_open_line_for_the_prompt() {
        let out = Stream::default();
        let mut s = screen(Mode::Interactive, &out, &Stream::default());
        s.write_stdout("first\nYour ");
        s.write_stdout("name? ");
        assert_eq!(s.take_partial_line(), "Your name? ");
        // The prompt took the line over, so there is none to close.
        s.finish_line();
        assert_eq!(out.text(), "first\nYour name? ");
    }

    #[test]
    fn local_check_finds_unfinished_input() {
        assert!(locally_incomplete("f <- function() {"));
        assert!(locally_incomplete("x <- c(1,"));
        assert!(locally_incomplete("if (x) {\n  1\n"));
        assert!(!locally_incomplete("x <- 1"));
        assert!(!locally_incomplete("f <- function() {}"));
        assert!(!locally_incomplete("x <- )\ny <- 2"));
    }

    #[test]
    fn password_reply_is_the_string_or_null() {
        assert_eq!(password_rpc_reply(Some("hunter2".into())), serde_json::json!({ "result": "hunter2" }));
        assert_eq!(password_rpc_reply(Some(String::new())), serde_json::json!({ "result": "" }));
        assert_eq!(password_rpc_reply(None), serde_json::json!({ "result": null }));
    }

    #[test]
    fn password_keys() {
        let (none, ctrl, alt) = (KeyModifiers::NONE, KeyModifiers::CONTROL, KeyModifiers::ALT);
        assert_eq!(password_key(KeyCode::Char('a'), none), PasswordKey::Push('a'));
        assert_eq!(password_key(KeyCode::Char('A'), KeyModifiers::SHIFT), PasswordKey::Push('A'));
        assert_eq!(password_key(KeyCode::Char('c'), ctrl), PasswordKey::Cancel);
        assert_eq!(password_key(KeyCode::Char('d'), ctrl), PasswordKey::Submit);
        assert_eq!(password_key(KeyCode::Char('u'), ctrl), PasswordKey::Clear);
        assert_eq!(password_key(KeyCode::Char('w'), ctrl), PasswordKey::Ignore);
        assert_eq!(password_key(KeyCode::Char('x'), alt), PasswordKey::Ignore);
        assert_eq!(password_key(KeyCode::Backspace, none), PasswordKey::Pop);
    }

    #[test]
    fn rows_above_cursor_counts_lines_and_wraps() {
        assert_eq!(rows_above_cursor("> ", "+ ", "", 0, 80), 0);
        assert_eq!(rows_above_cursor("> ", "+ ", "abc", 3, 80), 0);
        assert_eq!(rows_above_cursor("> ", "+ ", "a\nb\nc", 5, 80), 2);
        assert_eq!(rows_above_cursor("> ", "+ ", "a\nb\nc", 1, 80), 0);
        // 10 columns: "> " plus 18 characters wraps onto the third row.
        assert_eq!(rows_above_cursor("> ", "+ ", &"x".repeat(18), 18, 10), 2);
        assert_eq!(rows_above_cursor("> ", "+ ", &format!("{}\nb", "x".repeat(18)), 19, 10), 2);
    }

    use serde_json::{json, Value};

    use super::{
        open_history, chunk_location, debug_lines_start, is_browser_prompt, is_comm, shown_debug_lines, split_top_level, Message,
    };

    #[test]
    fn unreadable_history_file_falls_back_to_memory() {
        let dir = std::env::temp_dir().join(format!("better-history-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.txt");
        std::fs::write(&bad, [0xff, 0xfe, b'\n']).unwrap();
        let (_, warning) = open_history(100, bad.clone());
        assert!(warning.is_some_and(|w| w.contains("bad.txt")));
        let good = dir.join("good.txt");
        std::fs::write(&good, "1 + 1\n").unwrap();
        assert!(open_history(100, good).1.is_none());
        // A directory can't be opened as a file.
        assert!(open_history(100, dir.clone()).1.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn browser_variable_entries() {
        use super::browser_commands;
        let url = "http://x/?a=1&b=2";
        let one = |p: &str, a: &[&str]| (p.to_string(), a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(browser_commands("firefox", url), vec![one("firefox", &[url])]);
        assert_eq!(
            browser_commands("w3m:: firefox %s --new-tab :", url),
            vec![one("w3m", &[url]), one("firefox", &[url, "--new-tab"])]
        );
        assert_eq!(browser_commands("open -a Safari %s", url), vec![one("open", &["-a", "Safari", url])]);
        assert!(browser_commands("", url).is_empty());
    }

    fn texts(code: &str) -> Vec<String> {
        split_top_level(code).into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn splits_top_level_expressions() {
        assert_eq!(texts("Sys.sleep(5); print(1)"), vec!["Sys.sleep(5)", "print(1)"]);
        assert_eq!(
            texts("f <- function() {\n  a; b\n}\n# note\nf()"),
            vec!["f <- function() {\n  a; b\n}", "f()"]
        );
        // Unparseable input goes through whole so R reports the error.
        assert_eq!(texts("x <- ; y"), vec!["x <- ; y"]);
        // Browser commands like `n` and empty input stay intact.
        assert_eq!(texts("n"), vec!["n"]);
        assert_eq!(texts(""), vec![""]);
    }

    #[test]
    fn chunk_locations_are_shifted_into_the_file() {
        // Selection starts at line 10, byte column 4 of the file.
        let loc = json!({ "uri": "file:///p/a.R",
            "range": { "start": { "line": 10, "character": 4 }, "end": { "line": 12, "character": 5 } } });
        let chunks = split_top_level("a <- 1; f <- function() {\n  é\n}");
        let shifted: Vec<Value> = chunks.iter().map(|c| chunk_location(&loc, c)["range"].clone()).collect();
        assert_eq!(shifted[0], json!({ "start": { "line": 10, "character": 4 }, "end": { "line": 10, "character": 10 } }));
        // Second chunk ends on a later line: its end column is not shifted. "}" ends at byte 1.
        assert_eq!(shifted[1], json!({ "start": { "line": 10, "character": 12 }, "end": { "line": 12, "character": 1 } }));
    }

    #[test]
    fn finds_where_debugger_lines_start() {
        assert_eq!(debug_lines_start("Called from: g()\n", true), Some(0));
        assert_eq!(debug_lines_start("y is 2 \ndebug at #6: y * 2\n", true), Some(8));
        // Only at the start of a line.
        assert_eq!(debug_lines_start("Called from: g()\n", false), None);
        assert_eq!(debug_lines_start("x <- \"debug: no\"\n", true), None);
        assert_eq!(debug_lines_start("[1] 4\n", true), None);
    }

    #[test]
    fn leaves_out_arks_own_steps() {
        let held = "debug at /p/a.R#3: base::.ark_auto_step(base::.ark_breakpoint(browser(), \"u\", \"1\"))\n\
                    Called from: .ark_breakpoint(browser(), \"u\", \"1\")\n\
                    debug at /p/a.R#3: {\n    x <- 1\n}\n";
        assert_eq!(shown_debug_lines(held), "debug at /p/a.R#3: {\n    x <- 1\n}\n");
        assert_eq!(shown_debug_lines("Called from: g()\n"), "Called from: g()\n");
    }

    #[cfg(unix)]
    #[test]
    fn shortens_file_uris_in_debug_lines() {
        use std::path::Path;

        use super::short_debug_location;

        let (cwd, home) = (Some(Path::new("/home/me/proj")), Some(Path::new("/home/me")));
        let short = |m| short_debug_location(m, cwd, home);
        assert_eq!(short("debug at file:///home/me/proj/R/a.R#4: y * 2\n"), "debug at R/a.R#4: y * 2\n");
        assert_eq!(short("debug at file:///home/me/my%20code/a.R#12: f(x)\n"), "debug at ~/my code/a.R#12: f(x)\n");
        assert_eq!(short("debug at file:///tmp/a%23b.R#2: x\n"), "debug at /tmp/a#b.R#2: x\n");
        // Code typed at the console has no file; other lines are left alone.
        // Not a local path: a UNC host (on Windows it's a share), or no URL at all.
        if cfg!(unix) {
            assert_eq!(short("debug at file://server/share/a.R#1: x\n"), "debug at file://server/share/a.R#1: x\n");
        }
        assert_eq!(short("debug at #1: a\n"), "debug at #1: a\n");
        assert_eq!(short("Called from: g()\n"), "Called from: g()\n");
    }

    #[test]
    fn comm_matching_needs_an_open_comm() {
        let msg = |content: Value| Message { header: json!({ "msg_type": "comm_msg" }), parent_header: json!({}), content };
        let with_id = msg(json!({ "comm_id": "c" }));
        let without_id = msg(json!({}));
        assert!(is_comm(Some("c"), &with_id));
        assert!(!is_comm(Some("d"), &with_id));
        assert!(!is_comm(None, &with_id));
        assert!(!is_comm(None, &without_id));
        assert!(!is_comm(Some("c"), &without_id));
    }

    #[test]
    fn the_newline_key_follows_the_setting_and_the_terminal() {
        use super::{newline_key, Newline, NewlineKey};
        let option = if cfg!(target_os = "macos") { "Option-Enter" } else { "Alt-Enter" };
        let shift_works = |kitty, hosted| cfg!(windows) || kitty || hosted;
        for (kitty, hosted) in [(false, false), (true, false), (false, true), (true, true)] {
            let (key, name) = newline_key(Newline::Auto, kitty, hosted);
            if shift_works(kitty, hosted) {
                assert_eq!((key, name), (NewlineKey::Shift, "Shift-Enter"));
            } else {
                assert_eq!((key, name), (NewlineKey::Alt, option));
            }
            // An explicit setting ignores the terminal.
            assert_eq!(newline_key(Newline::ShiftEnter, kitty, hosted), (NewlineKey::Shift, "Shift-Enter"));
            assert_eq!(newline_key(Newline::AltEnter, kitty, hosted), (NewlineKey::Alt, "Alt-Enter"));
            assert_eq!(newline_key(Newline::OptEnter, kitty, hosted), (NewlineKey::Alt, option));
        }
    }

    #[test]
    fn debugger_output_is_held_from_its_first_line() {
        use super::{DebugHold, DEBUG_HOLD};
        use std::time::Instant;
        let t0 = Instant::now();
        let mut hold = DebugHold::default();
        // Ordinary output passes through.
        assert_eq!(hold.feed("hello\n", true, t0), "hello\n");
        assert!(hold.take().is_none());
        // Output before the debugger line is printed, the rest held.
        assert_eq!(hold.feed("out\ndebug at #1: x\n", true, t0), "out\n");
        // Everything after is held whatever it looks like.
        assert_eq!(hold.feed("more\n", true, t0), "");
        assert!(!hold.expired(t0 + DEBUG_HOLD));
        assert!(hold.expired(t0 + DEBUG_HOLD + std::time::Duration::from_millis(1)));
        assert_eq!(hold.take().as_deref(), Some("debug at #1: x\nmore\n"));
        assert!(hold.take().is_none() && !hold.expired(t0 + DEBUG_HOLD * 10));
        // A debugger-looking start in the middle of a line is not held.
        assert_eq!(hold.feed("debug at #1: x\n", false, t0), "debug at #1: x\n");
    }

    #[test]
    fn the_end_of_text_is_a_row_and_a_byte_column() {
        use super::end_point;
        assert_eq!(end_point(""), (0, 0));
        assert_eq!(end_point("abc"), (0, 3));
        assert_eq!(end_point("a\nbc"), (1, 2));
        assert_eq!(end_point("a\n"), (1, 0));
        assert_eq!(end_point("a\n\n\nééé"), (3, 6));
    }

    #[test]
    fn iopub_output_interrupts_line_editing() {
        use super::needs_main_loop;
        let plots = crate::plots::CommRelay::new(None);
        let msg = |t: &str, content: Value| Message { header: json!({ "msg_type": t }), parent_header: json!({}), content };
        for t in ["stream", "execute_result", "display_data", "error"] {
            assert!(needs_main_loop(&msg(t, json!({})), None, &plots), "{t}");
        }
        assert!(!needs_main_loop(&msg("status", json!({})), None, &plots));
        // The debugger's comm, only when it is the open one.
        let dap = msg("comm_msg", json!({ "comm_id": "dap" }));
        assert!(needs_main_loop(&dap, Some("dap"), &plots));
        assert!(!needs_main_loop(&dap, Some("other"), &plots));
        assert!(!needs_main_loop(&dap, None, &plots));
        // Anything else is up to the plot relay.
        let open = msg("comm_open", json!({ "comm_id": "p", "target_name": crate::jupyter::comm_target::PLOT }));
        assert!(needs_main_loop(&open, None, &plots));
    }

    #[test]
    fn detects_browser_prompts() {
        assert!(is_browser_prompt("Browse[1]> "));
        assert!(is_browser_prompt("Browse[12]> "));
        assert!(!is_browser_prompt("> "));
        assert!(!is_browser_prompt("Browse[]> "));
    }

    #[cfg(unix)]
    mod history_file {
        use super::super::open_history;
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};

        /// Names the history file for the child process that `new_file_under_umask_022` starts.
        const CHILD_PATH: &str = "BETTER_TEST_HISTORY_CHILD";

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn new_file_under_umask_022_is_owner_only() {
            // The umask is process-wide, so sh sets it for a child test process
            // instead of this threaded one.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.txt");
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(r#"umask 022; exec "$0" --exact repl::tests::history_file::child --nocapture"#)
                .arg(std::env::current_exe().unwrap())
                .env(CHILD_PATH, &path)
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(mode(&path), 0o600);
        }

        /// Does the work for `new_file_under_umask_022`. Does nothing when run
        /// by itself.
        #[test]
        fn child() {
            let Some(path) = std::env::var_os(CHILD_PATH) else { return };
            let (_, warning) = open_history(10, PathBuf::from(path));
            assert!(warning.is_none());
        }

        #[test]
        fn existing_file_keeps_mode_and_contents() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.txt");
            std::fs::write(&path, "ls\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let (_, warning) = open_history(10, path.clone());
            assert!(warning.is_none());
            assert_eq!(mode(&path), 0o644);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "ls\n");
        }

        #[test]
        fn missing_parent_directories_are_created() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("data").join("better").join("history.txt");
            let (_, warning) = open_history(10, path.clone());
            assert!(warning.is_none());
            assert_eq!(mode(&path), 0o600);
        }
    }

    /// When a test's Ctrl-C arrives.
    #[derive(Clone, Copy)]
    enum CtrlC {
        /// While the nth execute request (from 1) is being sent.
        Sending(usize),
        /// When the last message about the nth request has been received, so
        /// nothing is running and the next one hasn't been sent.
        After(usize),
    }

    /// A batch console on a fake kernel, and what that kernel is asked to do.
    fn console(ctrl_c: Option<CtrlC>) -> (Repl, mpsc::Receiver<String>) {
        let (info, log) = crate::jupyter::tests::executing_kernel();
        let mut client = KernelClient::connect(&info).unwrap();
        client.wait_ready(Some(Duration::from_secs(20)), || None, |_| {}).unwrap();
        let interrupted = Arc::new(AtomicBool::new(false));
        if let Some(ctrl_c) = ctrl_c {
            let flag = interrupted.clone();
            let (sent, finished) = (AtomicUsize::new(0), AtomicUsize::new(0));
            client.tap = Some(Box::new(move |msg_type, content| {
                let now = match (msg_type, ctrl_c) {
                    ("execute_request", CtrlC::Sending(n)) => sent.fetch_add(1, Ordering::SeqCst) + 1 == n,
                    // A request is over after both, in either order.
                    ("execute_reply", CtrlC::After(n)) => finished.fetch_add(1, Ordering::SeqCst) + 1 == 2 * n,
                    ("status", CtrlC::After(n)) if content["execution_state"] == "idle" => {
                        finished.fetch_add(1, Ordering::SeqCst) + 1 == 2 * n
                    },
                    _ => false,
                };
                if now {
                    flag.store(true, Ordering::SeqCst);
                }
            }));
        }
        let origin = Origin::Attached(PathBuf::new());
        let repl = Repl::new(client, origin, Mode::Piped, Config::load(None, &[]), interrupted, None, Arc::default());
        (repl, log)
    }

    fn queued(code: &str) -> Queued {
        Queued { code: code.into(), location: None, remember: false }
    }

    #[test]
    fn a_script_without_ctrl_c_runs_to_the_end() {
        let (mut repl, log) = console(None);
        assert_eq!(repl.run_script("one\ntwo\nthree").unwrap(), 0);
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one", "two", "three"]);
    }

    #[test]
    fn ctrl_c_before_the_first_expression_runs_none() {
        let (mut repl, log) = console(None);
        repl.interrupted.store(true, Ordering::SeqCst);
        assert_eq!(repl.run_script("one\ntwo").unwrap(), INTERRUPTED_EXIT_CODE);
        assert_eq!(log.try_iter().collect::<Vec<_>>(), [""; 0]);
    }

    #[test]
    fn ctrl_c_between_expressions_stops_the_script() {
        let (mut repl, log) = console(Some(CtrlC::After(1)));
        assert_eq!(repl.run_script("one\ntwo\nthree").unwrap(), INTERRUPTED_EXIT_CODE);
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one"]);
    }

    #[test]
    fn ctrl_c_after_the_last_expression_still_counts() {
        let (mut repl, log) = console(Some(CtrlC::After(2)));
        assert_eq!(repl.run_script("one\ntwo").unwrap(), INTERRUPTED_EXIT_CODE);
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one", "two"]);
    }

    #[test]
    fn ctrl_c_while_sending_interrupts_that_expression() {
        let (mut repl, log) = console(Some(CtrlC::Sending(2)));
        assert_eq!(repl.run_script("one\nbusy\nthree").unwrap(), INTERRUPTED_EXIT_CODE);
        // The first interrupt overtakes the request and is lost on ark, so it
        // is sent again once R runs the code.
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one", "interrupt while idle", "busy", "interrupt"]);
    }

    #[test]
    fn ctrl_c_just_after_a_queued_job_discards_the_rest() {
        let (mut repl, log) = console(Some(CtrlC::After(1)));
        repl.queue.extend(["one", "two", "three"].map(queued));
        // Ends with an error once the queue is empty: there is no line editor.
        assert!(repl.run_loop().is_err());
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one"]);
        assert!(!repl.interrupted.load(Ordering::SeqCst));
    }

    #[test]
    fn ctrl_c_meant_for_something_else_does_not_cancel_a_command() {
        // Left from startup.
        let (mut repl, log) = console(None);
        repl.interrupted.store(true, Ordering::SeqCst);
        repl.queue.push_back(queued("one"));
        assert!(repl.run_loop().is_err());
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one"]);
        // Just after a command finished: it goes with that command.
        let (mut repl, log) = console(Some(CtrlC::After(1)));
        repl.execute_all("one", None, false).unwrap();
        repl.execute_all("two", None, false).unwrap();
        assert_eq!(log.try_iter().collect::<Vec<_>>(), ["one", "two"]);
    }
}
