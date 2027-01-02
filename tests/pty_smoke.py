"""Phase 1 interactive smoke test: drives the real `better` binary in a PTY.

Usage: uv run --with pexpect python tests/pty_smoke.py [path/to/better]
On Windows (a ConPTY, as Windows Terminal uses):
       uv run --with pywinpty python tests/pty_smoke.py [path\\to\\better.exe]
"""

import atexit
import json
import os
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from pathlib import Path

WINDOWS = sys.platform == "win32"
if WINDOWS:
    from winpty import PtyProcess
else:
    import pexpect

ROOT = Path(__file__).resolve().parents[1]
BIN = sys.argv[1] if len(sys.argv) > 1 else str(ROOT / ("target/debug/better.exe" if WINDOWS else "target/debug/better"))
# Failure details include what the console printed; the Windows CI console is cp1252.
sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace")
ANSI = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][A-Z0-9]|\r")

# Reedline enables bracketed paste each time it starts reading a line.
READY = r"\x1b\[\?2004h"
TOP = r"\x1b\[34m> "
BROWSE = (READY, r"Browse\[1\]> ")

results = {}


def free_ports(n):
    """n distinct free ports: all sockets stay bound until every port is read."""
    socks = [socket.socket() for _ in range(n)]
    try:
        for s in socks:
            s.bind(("127.0.0.1", 0))
        return [s.getsockname()[1] for s in socks]
    finally:
        for s in socks:
            s.close()

# Every temp dir lives under one root, removed at exit (atexit runs after an
# early failure too; the kernels registered below are killed before it).
TMP_ROOT = tempfile.mkdtemp(prefix="better-smoke-")
atexit.register(shutil.rmtree, TMP_ROOT, ignore_errors=True)
KERNELS = []


def mkdtemp():
    return tempfile.mkdtemp(dir=TMP_ROOT)


def read_text(path):
    with open(path) as f:
        return f.read()


def kill_kernels():
    for k in KERNELS:
        if k.poll() is None:
            k.kill()
            k.wait()


atexit.register(kill_kernels)


def start_kernel(cwd):
    """A standalone kernel (as the extension starts it) in `cwd`; (process, connection file)."""
    session = mkdtemp()
    conn = os.path.join(session, "kernel.json")
    with open(conn, "w") as f:
        json.dump({**dict(zip(("shell_port", "iopub_port", "stdin_port", "control_port", "hb_port"), free_ports(5))),
                   "ip": "127.0.0.1", "key": "smoke", "transport": "tcp", "signature_scheme": "hmac-sha256"}, f)
    kernel = subprocess.Popen([BIN, "--kernel", "--connection_file", conn, "--log", os.path.join(session, "ark.log")],
                              cwd=cwd, env=isolated_env())
    KERNELS.append(kernel)
    return kernel, conn


def wait_for_file(path, timeout=60):
    """Polls until `path` exists; whether it did."""
    deadline = time.time() + timeout
    while time.time() < deadline and not os.path.exists(path):
        time.sleep(0.1)
    return os.path.exists(path)

# No run may read or write the user's own config file: each console gets a
# config path in a fresh temp dir (where its first start writes the template),
# and `XDG_CONFIG_HOME` points elsewhere too.
def isolated_env(extra=None):
    # The default config path is under XDG_CONFIG_HOME, or APPDATA on Windows.
    config_home = mkdtemp()
    return {**os.environ, "XDG_CONFIG_HOME": config_home, "APPDATA": config_home,
            "BETTER_CONFIG": os.path.join(config_home, "better", "config.toml"), **(extra or {})}


# What the tests below assume unless they say otherwise.
SETTINGS = {"startup.inline_plots": "iterm"}

# Records what the console asks the browser to open, instead of opening it.
OPENED = os.path.join(mkdtemp(), "opened.txt")
if WINDOWS:
    FAKE_BROWSER = os.path.join(os.path.dirname(OPENED), "browser.cmd")
    with open(FAKE_BROWSER, "w") as f:
        f.write(f'@echo off\r\n>>"{OPENED}" echo %~1\r\n')
else:
    FAKE_BROWSER = os.path.join(os.path.dirname(OPENED), "browser")
    with open(FAKE_BROWSER, "w") as f:
        f.write(f'#!/bin/sh\necho "$1" >> {OPENED}\n')
    os.chmod(FAKE_BROWSER, 0o755)


class Pty:
    """The console in a pseudo-terminal: a Unix PTY, or a Windows ConPTY."""

    def __init__(self, args, cwd, env):
        if WINDOWS:
            self.p = PtyProcess.spawn([BIN, *args], cwd=cwd, env=env, dimensions=(40, 120))
            # ConPTY reads block, so a thread feeds a queue that can be polled.
            self.chunks = queue.Queue()
            threading.Thread(target=self._pump, daemon=True).start()
        else:
            self.p = pexpect.spawn(BIN, list(args), dimensions=(40, 120), encoding="utf-8", env=env, cwd=cwd)
        self.pid = self.p.pid
        self.eof = False

    def _pump(self):
        while True:
            try:
                self.chunks.put(self.p.read(65536))
            except EOFError:
                self.chunks.put(None)
                return

    def send(self, text):
        if WINDOWS:
            self.p.write(text)
        else:
            self.p.send(text)

    def read(self, timeout):
        """What arrived within `timeout` seconds; "" if nothing did, None at EOF."""
        if self.eof:
            return None
        if WINDOWS:
            try:
                chunk = self.chunks.get(timeout=timeout)
            except queue.Empty:
                return ""
        else:
            try:
                chunk = self.p.read_nonblocking(65536, timeout=timeout)
            except pexpect.TIMEOUT:
                return ""
            except pexpect.EOF:
                chunk = None
        if chunk is None:
            self.eof = True
        return chunk

    def wait(self, timeout=15):
        """Waits for the console to exit; its exit status, or None if it didn't."""
        deadline = time.time() + timeout
        while time.time() < deadline and self.read(0.1) is not None:
            pass
        if WINDOWS:
            while self.p.isalive() and time.time() < deadline:
                time.sleep(0.1)
            return None if self.p.isalive() else self.p.exitstatus
        if self.p.isalive():
            return None
        self.p.close()
        return self.p.exitstatus


def command_line(pid):
    """The process's full command line, as other users of the machine can see it."""
    if WINDOWS:
        query = f"(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine"
        return subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout
    return subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True).stdout


class Term:
    """Drives the console, answering cursor-position queries as a terminal does
    (reedline sends them on Unix). At startup the console asks (on Unix) whether
    the terminal supports the kitty keyboard protocol: the primary device
    attributes query is always answered, the kitty one only with `kitty`."""

    def __init__(self, args=(), cwd=None, env=None, kitty=False, settings=SETTINGS):
        self.kitty = kitty
        env = isolated_env({"BETTER_HISTORY": os.path.join(mkdtemp(), "history.txt"),
                            "BROWSER": FAKE_BROWSER, **(env or {})})
        args = [a for k, v in settings.items() for a in ("--set", f"{k}={v}")] + list(args)
        self.p = Pty(args, cwd, env)
        self.raw = ""
        self.buf = ""  # read, but not yet matched by `expect`
        # The cursor row reported to cursor-position queries: always 1, or,
        # once set, moved down by each newline printed since.
        self.row = None

    def _take(self, chunk):
        parts = chunk.split("\x1b[6n")
        for i, part in enumerate(parts):
            if self.row is not None:
                self.row += part.count("\n")
            if i < len(parts) - 1:
                self.p.send(f"\x1b[{self.row or 1};1R")
        if WINDOWS:
            return
        if self.kitty:
            for _ in range(chunk.count("\x1b[?u")):
                self.p.send("\x1b[?0u")
        for _ in range(chunk.count("\x1b[c")):
            self.p.send("\x1b[?62;22c")

    def expect(self, *patterns, timeout=30):
        """Matches `patterns` in order."""
        deadline = time.time() + timeout
        return all(self._expect_one(p, deadline) for p in patterns)

    def _expect_one(self, pattern, deadline):
        while True:
            m = re.search(pattern, self.buf)
            if m:
                self.raw += self.buf[: m.end()]
                self.buf = self.buf[m.end() :]
                return True
            left = deadline - time.time()
            if left <= 0:
                return False
            chunk = self.p.read(min(left, 0.1))
            if chunk is None:
                return False
            self._take(chunk)
            self.buf += chunk

    def idle(self, seconds):
        """Waits like a user would, collecting what the console prints."""
        self.raw += self.buf
        self.buf = ""
        end = time.time() + seconds
        while time.time() < end:
            chunk = self.p.read(0.05)
            if chunk is None:
                return
            self._take(chunk)
            self.raw += chunk

    def send(self, text):
        self.p.send(text)

    def quit(self):
        """Ctrl-D; the console's exit status, or None if it didn't exit (then it's killed)."""
        self.send("\x04")
        status = self.p.wait()
        if status is None:
            self.p.p.terminate(force=True)
        return status

    def clear_line(self):
        """Closes any completion menu and empties the input line."""
        self.send("\x1b")
        self.send("\x15")
        self.idle(0.5)

    def run(self, line, until=None, timeout=30):
        """Sends a line; by default waits until reedline is reading the next top-level line."""
        self.raw = ""
        self.send(line + "\r")
        ok = self.expect(*(until or (READY, TOP)), timeout=timeout)
        return ok, ANSI.sub("", self.raw)


ROW_COUNTS = {}


def menu_rows(raw):
    """The `print.*` suggestion rows of the last menu drawn (each draw starts
    with a cursor save)."""
    frames = [f for f in raw.split("\x1b7") if "╭" in f]
    return re.findall(r"│(print\.[\w.]*) +\{base\} *│", ANSI.sub("", frames[-1])) if frames else []


def check(name, ok, detail=""):
    results[name] = ok
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail!r}]" if not ok else ""), flush=True)


# Without the kitty protocol, Unix terminals send Shift-Enter as plain Enter;
# Windows reports it through the console API.
NEWLINE_KEY = "Shift-Enter" if WINDOWS else "Option-Enter" if sys.platform == "darwin" else "Alt-Enter"

MENU = "╭"

# Shift-Enter: a newline even though `11 + 1` is complete, so nothing runs
# until Enter. As the kitty keyboard protocol reports it, or on Windows as
# ConPTY's win32-input-mode key event (Enter key down, with Shift held). In a
# session of its own: once ConPTY has seen one win32-input-mode key, it reads
# later control characters (Ctrl-U) as plain letters.
SHIFT_ENTER = "\x1b[13;28;13;1;16;1_" if WINDOWS else "\x1b[13;2u"
KITTY_ALT = "\x1b[13;3u"
# On Windows, Alt-Enter as a win32-input-mode key event (Alt held: LEFT_ALT_PRESSED).
WIN32_ALT_ENTER = "\x1b[13;28;13;1;2;1_"
ALT_ENTER = "\x1b\r"


def newline_case(t, key):
    """Types `11 + 1` and `key`: "newline" if that inserted a newline (then
    runs it with `22 + 1`), "runs" if it ran the line."""
    t.raw = ""
    t.send("11 + 1" + key)
    t.idle(1)
    if "[1] 12" in ANSI.sub("", t.raw):
        t.expect(READY, TOP, timeout=5)
        return "runs"
    ok, out = t.run("22 + 1")
    return "newline" if ok and "[1] 12" in out and "[1] 23" in out else "neither: " + out


def iterm_png_width(raw):
    """The width of the last PNG drawn with the iTerm2 protocol in `raw`."""
    import base64, struct
    found = re.findall(r"\x1b\]1337;File=[^:]*:([A-Za-z0-9+/=]+)", raw)
    return struct.unpack(">I", base64.b64decode(found[-1])[16:20])[0] if found else None


TEMPLATE_LINES = ("[completion]", "# min_chars = 3", "# delay_ms = 0", "# accept = \"tab\"", "# size = 10000")


def piped(code, args=(), env=None):
    """Runs `code` through the console's piped mode: a full start, then exit."""
    return subprocess.run([BIN, *args], input=code, capture_output=True, text=True, timeout=120,
                          env=env or isolated_env(), encoding="utf-8", errors="replace")


def slow_profile(seconds, marker):
    """A project whose `.Rprofile` prints `marker`, records R's pid, then sleeps."""
    project = mkdtemp()
    pid_file = os.path.join(project, "r.pid")
    with open(os.path.join(project, ".Rprofile"), "w") as f:
        f.write(f"writeLines(as.character(Sys.getpid()), {json.dumps(pid_file)})\n"
                f'cat("{marker}\\n")\nSys.sleep({seconds})\ncat("{marker} done\\n")\n')
    return project, pid_file


def process_alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return True


INTERRUPTED = 0xC000013A if WINDOWS else 130

OLD_LOG = ("  2026-11-20T08:00:00.000001Z ERROR  Panic! In file '/x/start.rs' at line 55: Unsupported R version 4.1.2\n"
           "Backtrace:\n\n  2026-11-20T08:00:00.000002Z ERROR  Can't connect\n")


from contextlib import contextmanager


def rprofile_project():
    """A project whose `.Rprofile` prints, and writes `ready` when done."""
    project = mkdtemp()
    with open(os.path.join(project, ".Rprofile"), "w") as f:
        f.write('cat("profile stdout\\n")\nmessage("profile message")\n'
                f'writeLines("done", {json.dumps(os.path.join(project, "ready").replace(chr(92), "/"))})\n')
    return project


@contextmanager
def running_kernel(cwd):
    """A standalone kernel in `cwd`, killed on the way out; yields its connection file."""
    kernel, conn = start_kernel(cwd)
    try:
        yield conn
    finally:
        kernel.kill()
        kernel.wait()


@contextmanager
def ready_kernel():
    """A standalone kernel past its `.Rprofile`, as the extension's console finds it."""
    project = rprofile_project()
    with running_kernel(project) as conn:
        wait_for_file(os.path.join(project, "ready"))
        yield conn


# Every section below starts its own console (or kernel) from a clean state, so
# a failure in one doesn't change what the next one sees.


def startup_and_editing():
    """Banner, execution, history, highlighting, multiline input, Alt-Enter."""
    t = Term()
    check("startup banner + prompt", t.expect("Ctrl-D quits", READY, TOP, timeout=60))
    check(f"banner advertises {NEWLINE_KEY} for a newline", f"{NEWLINE_KEY} newline" in ANSI.sub("", t.raw),
          ANSI.sub("", t.raw))

    t.run("x <- 42")
    ok, out = t.run("x * 2")
    check("execute", ok and "[1] 84" in out, out)

    t.run('cat("hist_marker_text\\n")')
    t.raw = ""
    t.send('cat("hist_m')
    t.idle(1)
    check("history suggestion shown in grey", "arker_text" in ANSI.sub("", t.raw), ANSI.sub("", t.raw))
    t.clear_line()

    t.raw = ""
    t.send("if (TRUE) print('hi') # c")
    t.expect(r"# c", timeout=5)
    check("syntax highlighting emits colors", "\x1b[" in t.raw and "if" in ANSI.sub("", t.raw), t.raw[-200:])
    t.send("\x03")  # Ctrl-C at the prompt clears the line
    t.expect(READY, timeout=5)

    t.raw = ""
    t.send("f <- function(a) {\r")
    check("multiline continuation prompt", t.expect(r"\+ ", timeout=10), ANSI.sub("", t.raw))
    t.send("a + 1\r")
    t.expect(r"\+ ", timeout=10)
    t.run("}")
    ok, out = t.run("f(1)")
    check("multiline function works", ok and "[1] 2" in out, out)

    if not WINDOWS:
        # Alt-Enter (ESC CR, also what the VS Code extension sends for Shift-Enter
        # where the terminal can't report it): a newline, so nothing runs until Enter.
        t.raw = ""
        t.send("11 + 1\x1b\r")
        t.idle(1)
        ran_early = "[1] 12" in ANSI.sub("", t.raw)
        ok, out = t.run("22 + 1")
        check("Alt-Enter inserts a newline", not ran_early and ok and "[1] 12" in out and "[1] 23" in out, out)

        # Typed ahead while R is busy: the keys wait, unechoed and untranslated,
        # for the next prompt. In the terminal's cooked mode, ESC CR would echo as
        # `^[` and arrive as ESC LF, which reedline reads as Ctrl-Alt-J (a `j`).
        t.raw = ""
        t.send("Sys.sleep(2)\r")
        t.expect(r"\x1b\[\?2004l", timeout=10)
        t.idle(0.5)
        t.send("33 + 1\x1b\r44 + 1\r")
        ok = t.expect(READY, TOP, READY, TOP, timeout=20)
        out = ANSI.sub("", t.raw + t.buf)
        check("keys typed while R is busy keep Alt-Enter's newline",
              ok and "^[" not in out and "[1] 34" in out and "[1] 45" in out and "not found" not in out, out)
    t.quit()


def completion():
    """Tab and as-you-type completion, signatures, help, redefinitions."""
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.run("y <- mtcars")
    t.raw = ""
    t.send("y$cy\t")
    t.idle(1.5)
    ok, out = t.run("")
    check("tab completes live data frame column (y$cy -> y$cyl)", "y$cyl" in out and "[1] 6 6 4" in out, out)

    t.run("print_me_please <- function(a, b = 2) a + b")
    t.raw = ""
    t.send("print_me\t")
    t.idle(1.5)
    ok, out = t.run("1)")
    check("tab completes session-defined function", ok and "[1] 3" in out, out)

    # Completion as you type: a popup after three characters of a name (or right
    # after `$`, `@`, `::`), with what each suggestion is; Tab takes one, Enter
    # always runs the line as typed.
    t.raw = ""
    t.send("print_m")
    t.idle(1.5)
    out = ANSI.sub("", t.raw)
    check("completion pops up as you type", MENU in t.raw and "print_me_please" in out, out)
    # A function without a help page is described by its signature.
    check("suggestion without help shows its signature", "print_me_please(a, b = 2)" in out, out)
    t.clear_line()

    # Beside a suggestion: its help, fetched as it's selected.
    t.raw = ""
    t.send("base::mea")
    t.idle(2)
    out = ANSI.sub("", t.raw)
    check("suggestions list their package in a second column", re.search(r"│mean +\{base\}│", out) is not None, out[-600:])
    check("suggestion shows its help page", "mean(x, trim = 0, na.rm = FALSE, ...)" in out and "Arithmetic Mean" in out, out[-600:])
    check(
        "help keeps its line breaks and colours",
        re.search(r"│ mean\(x, \.\.\.\) +│", out) is not None
        and re.search(r"│ Arithmetic Mean +│", out) is not None
        and "\x1b[36mmean(x, ...)" in t.raw,
        out[-800:],
    )
    t.raw = ""
    t.send("\x1b[B")
    t.idle(1.5)
    check("next suggestion shows its own help", "Date Class" in ANSI.sub("", t.raw), ANSI.sub("", t.raw)[-600:])
    t.clear_line()

    # `print.` has dozens of matches in base: 5 rows show (max_suggestions), and
    # moving past the last one scrolls.
    t.raw = ""
    t.send("print.")
    t.idle(2)
    first = menu_rows(t.raw)
    t.raw = ""
    for _ in range(6):
        t.send("\x1b[B")
        t.idle(0.4)
    scrolled = menu_rows(t.raw)
    ROW_COUNTS["default"] = (len(first), len(scrolled))
    check("max_suggestions default: 5 suggestion rows with more matches", len(first) == 5, first)
    check("the menu scrolls past its last row", len(scrolled) == 5 and scrolled != first, (first, scrolled))
    t.clear_line()

    t.raw = ""
    t.send("pr")
    t.idle(1)
    check("no popup for a one- or two-letter name", MENU not in t.raw, ANSI.sub("", t.raw))
    t.clear_line()

    t.raw = ""
    # `c` is too short for a popup of its own; ConPTY delivers keys one at a time,
    # so a longer name would legitimately show one before the string starts.
    t.send('c("print_m')
    t.idle(1)
    check("no popup inside a string", MENU not in t.raw, ANSI.sub("", t.raw))
    t.clear_line()

    # Reedline hands the completer the line only up to the cursor, so the
    # string is still open; file paths must be offered anyway.
    paths = mkdtemp().replace("\\", "/")
    Path(paths, "unique_name.csv").touch()
    t.raw = ""
    t.send(f'nchar("{paths}/uniq')
    t.idle(1)
    t.send("\t")
    t.idle(1.5)
    t.send("\t")
    t.idle(1)
    ok, out = t.run('")')
    check("Tab completes a file path in an unclosed string", ok and "unique_name.csv" in out, out)

    t.raw = ""
    t.send("y$")
    t.idle(1.5)
    check("popup right after $", MENU in t.raw and "mpg" in ANSI.sub("", t.raw), ANSI.sub("", t.raw))
    t.clear_line()

    t.raw = ""
    t.send("print_m")
    t.idle(1.5)
    ok, out = t.run("")
    check("Enter runs the line, not the suggestion", ok and "print_m" in out and "not found" in out, out)

    # The signature of the call around the cursor, below the input.
    t.raw = ""
    t.send("print_me_please(1, ")
    t.idle(1.5)
    out = ANSI.sub("", t.raw)
    check("signature shown under the input", "print_me_please(a, b = 2)" in out, out)
    check("current argument highlighted", "\x1b[1mb = 2" in t.raw, t.raw[-300:])
    t.clear_line()
    # Brackets and commas in a special operator's name are not code.
    t.raw = ""
    t.send("print_me_please(x %(,% y, ")
    t.idle(1.5)
    check("signature ignores punctuation in a %op%", "\x1b[1mb = 2" in t.raw, t.raw[-300:])
    t.clear_line()

    # Completion, signatures and help are asked again after code runs: a lookup
    # made before a command mustn't hide what the command defined. Typing the
    # command itself (`fresh_two <- 2`) narrows the earlier answer for `fresh_`.
    t.run("fresh_one <- 1")
    t.run("sig_fn <- function(a) a")
    for keys in ("sig_fn(", "sig_f", "fresh_"):
        t.send(keys)
        t.idle(1.5)
        t.clear_line()
    t.run("sig_fn <- function(a, second_arg) a")
    t.run("fresh_two <- 2")
    t.raw = ""
    t.send("fresh_")
    t.idle(1.5)
    out = ANSI.sub("", t.raw)
    check("completion offers a name defined since the last lookup", "fresh_two" in out, out)
    t.clear_line()
    t.raw = ""
    t.send("sig_fn(")
    t.idle(1.5)
    out = ANSI.sub("", t.raw)
    check("signature follows a redefined function", "sig_fn(a, second_arg)" in out, out)
    t.clear_line()
    t.raw = ""
    t.send("sig_f")
    t.idle(1.5)
    out = ANSI.sub("", t.raw)
    check("suggestion help follows a redefined function", "sig_fn(a, second_arg)" in out, out)
    t.clear_line()
    t.quit()


def history_search():
    """Ctrl-R."""
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.run("x <- 42")
    t.run("x * 2")
    # Ctrl-R: typed letters go to the search term, Enter takes the match.
    t.raw = ""
    t.send("\x12")
    t.send("x * ")
    t.idle(1)
    t.send("\r")
    t.idle(0.5)
    ok, out = t.run("")
    check("Ctrl-R finds a history entry and Enter runs it", ok and "[1] 84" in out, out)
    t.quit()


def readline_browser_help():
    """readline(), browser(), ?help and a browser that stays open."""
    t = Term()
    t.expect(READY, TOP, timeout=60)
    ok, out = t.run('name <- readline("Name? ")', until=(r"Name\? ",))
    check("readline() input_request prompt", ok, out)
    t.run("Ada")
    ok, out = t.run("name")
    check("readline() value returned", ok and '"Ada"' in out, out)

    t.run("g <- function() { z <- 5; browser(); z * 2 }")
    ok, out = t.run("g()", until=BROWSE)
    check("browser() switches prompt to Browse[1]>", ok, out)
    ok, out = t.run("z", until=BROWSE)
    check("browser() evaluates in frame", ok and "[1] 5" in out, out)
    ok, out = t.run("c")
    check("browser() continue returns to top level", ok and "[1] 10" in out, out)

    ok, out = t.run("?mean")
    # The console doesn't wait for the browser, so the record may land a moment later.
    deadline = time.time() + 5
    while time.time() < deadline and "/library/base/html/mean.html" not in (read_text(OPENED) if os.path.exists(OPENED) else ""):
        time.sleep(0.1)
    opened = read_text(OPENED) if os.path.exists(OPENED) else ""
    check("?mean opens the R help page in the browser", ok and "/library/base/html/mean.html" in opened, opened)
    t.quit()
    # A browser that stays open (Firefox started from here, w3m) must not block the console.
    if not WINDOWS:
        slow = os.path.join(os.path.dirname(OPENED), "slow_browser")
        with open(slow, "w") as f:
            f.write(f'#!/bin/sh\necho "$1" >> {OPENED}.slow\nsleep 30\n')
        os.chmod(slow, 0o755)
        ts = Term(env={"BROWSER": slow})
        ts.expect("Ctrl-D quits", timeout=60)
        ts.idle(0.5)
        ok, out = ts.run("?mean", timeout=10)
        ok2, out2 = ts.run("1 + 1", timeout=5)
        check("a browser that stays open doesn't block the console", ok and ok2 and "[1] 2" in out2, out + out2)
        ts.quit()


def plots_and_interrupt():
    """Inline plots, View(), Ctrl-C, Ctrl-D."""
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.run("x <- 42")
    ok, out = t.run("plot(1:3)")
    check("plot drawn inline (iTerm2 image protocol)", ok and "\x1b]1337;File=inline=1" in t.raw, out[-200:])


    if not WINDOWS:
        # The terminal's pixel size (as TIOCGWINSZ reports it) sizes new plots, and
        # a resize sends it again.
        import fcntl, struct, termios
        def set_pixels(w, h):
            fcntl.ioctl(t.p.p.child_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, w, h))
        for w, h in ((1000, 800), (500, 400)):
            set_pixels(w, h)
            t.idle(0.3)
            t.raw = ""
            ok, out = t.run("plot(1:3)")
            check(f"inline plot is {w} px wide when the terminal is {w}x{h} px", ok and iterm_png_width(t.raw) == w,
                  str(iterm_png_width(t.raw)))
        set_pixels(0, 0)

    ok, out = t.run("View(mtcars)")
    check("View() says it needs the VS Code extension", ok and "only works in VS Code" in out, out[-200:])

    t.raw = ""
    t.send("Sys.sleep(30); print('not interrupted')\r")
    t.idle(1.5)
    t.raw = ""
    start = time.time()
    t.send("\x03")
    ok = t.expect(READY, timeout=10)
    check("Ctrl-C interrupts running R code", ok and time.time() - start < 5 and '[1] "not interrupted"' not in t.raw,
          ANSI.sub("", t.raw))

    ok, out = t.run("x")
    check("session survives interrupt", ok and "[1] 42" in out, out)
    if not WINDOWS:
        # At the prompt Ctrl-C is a key; a signal there has nothing to interrupt.
        os.kill(t.p.pid, signal.SIGINT)
        t.idle(0.5)
        ok, out = t.run("x + 1")
        check("a SIGINT at the prompt doesn't cancel the next command", ok and "[1] 43" in out, out)
    status = t.quit()
    check("Ctrl-D exits cleanly", status == 0, status)


def shift_enter_windows_terminal():
    """Shift-Enter and Sixel plots, as in Windows Terminal."""
    # Also a session in Windows Terminal (`WT_SESSION`), with nothing else that
    # would pick an image protocol, so plots must come out as Sixel.
    t = Term(env={"WT_SESSION": "pty-smoke", "BETTER_INLINE_IMAGES": "", "TERM_PROGRAM": "", "LC_TERMINAL": "",
                  "KITTY_WINDOW_ID": ""}, kitty=True, settings={**SETTINGS, "startup.inline_plots": "auto"})
    ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
    check("banner advertises Shift-Enter where the terminal reports it", ok and "Shift-Enter newline" in ANSI.sub("", t.raw),
          ANSI.sub("", t.raw))
    t.raw = ""
    t.send("11 + 1" + SHIFT_ENTER)
    t.idle(1)
    ran_early = "[1] 12" in ANSI.sub("", t.raw)
    ok, out = t.run("22 + 1")
    check("Shift-Enter inserts a newline", not ran_early and ok and "[1] 12" in out and "[1] 23" in out, out)
    if not WINDOWS:
        check("auto with the kitty protocol: Alt-Enter runs the line", newline_case(t, KITTY_ALT) == "runs")

    t.raw = ""
    ok, out = t.run("plot(1:3)")
    sixel = re.search(r"\x1bP[0-9;]*q\"1;1;(\d+);(\d+)", t.raw)
    check("plot drawn as Sixel in Windows Terminal", ok and sixel and "\x1b\\" in t.raw[sixel.end():], out[-200:])
    t.quit()


def rprofile_own_kernel():
    """.Rprofile output when the console starts its own kernel."""
    project = rprofile_project()
    t = Term(cwd=project)
    ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
    out = ANSI.sub("", t.raw)
    check(".Rprofile output shown once (own kernel)",
          ok and out.count("profile stdout") == 1 and out.count("profile message") == 1, out)
    t.quit()


def history_file():
    """Unusable and empty BETTER_HISTORY."""
    bad_history = os.path.join(mkdtemp(), "history.txt")
    with open(bad_history, "wb") as f:
        f.write(b"1 + 1\n\xff\xfe\n")
    t = Term(env={"BETTER_HISTORY": bad_history})
    ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
    out = ANSI.sub("", t.raw)
    check("invalid UTF-8 history file: console starts and warns", ok and "history won't be saved" in out, out)
    t.raw = ""
    ok, out = t.run("2 + 2")
    check("invalid UTF-8 history file: warns once, session goes on",
          ok and "[1] 4" in out and "history won't be saved" not in out, out)
    t.quit()

    t = Term(env={"BETTER_HISTORY": ""})
    ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
    check("empty BETTER_HISTORY is treated as unset", ok and "history won't be saved" not in ANSI.sub("", t.raw),
          ANSI.sub("", t.raw))
    t.quit()


def rprofile_replay():
    """.Rprofile output replayed when attaching to a running kernel."""
    project = rprofile_project()
    ready = os.path.join(project, "ready")
    with running_kernel(project) as conn:
        check("the standalone kernel finished its .Rprofile", wait_for_file(ready))
        t = Term(["--connection-file", conn])
        ok = t.expect("Ctrl-D quits", "profile stdout", "profile message", READY, TOP, timeout=60)
        check(".Rprofile output replayed when attaching later", ok, ANSI.sub("", t.raw))
        t.quit()


def lsp_stdio():
    """--lsp-stdio."""
    with ready_kernel() as conn:
        lsp = subprocess.Popen([BIN, "--lsp-stdio", "-f", conn], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, env=isolated_env())
        KERNELS.append(lsp)  # killed at exit if the check below fails early
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": None, "rootUri": None, "capabilities": {}}})
        reply = b""
        try:
            lsp.stdin.write(f"Content-Length: {len(body)}\r\n\r\n{body}".encode())
            lsp.stdin.flush()
            # The server may log before it answers: read until the reply arrives.
            lsp_out = queue.Queue()

            def pump_lsp():
                while chunk := lsp.stdout.read1(65536):
                    lsp_out.put(chunk)

            threading.Thread(target=pump_lsp, daemon=True).start()
            deadline = time.time() + 60
            while b'"capabilities"' not in reply and time.time() < deadline:
                reply += lsp_out.get(timeout=max(0.1, deadline - time.time()))
        except (OSError, queue.Empty):
            pass
        check("--lsp-stdio answers an initialize request", reply.startswith(b"Content-Length:") and b'"capabilities"' in reply, reply[:200])
        lsp.kill()
        lsp.wait()


def hosted_ide():
    """Console hosted by an IDE."""
    with ready_kernel() as conn:
        token = os.urandom(16).hex()
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen(1)
            server.settimeout(60)
            # Hosted, the extension binds the newline key itself and sends ESC CR.
            t = Term(["--connection-file", conn, "--ide", str(server.getsockname()[1])], env={"BETTER_IDE_TOKEN": token})
            try:
                ide, _ = server.accept()
                ide_lines = ide.makefile("r", encoding="utf-8")
                hello = json.loads(ide_lines.readline())
            except (OSError, ValueError) as e:
                ide, hello = None, repr(e)
            check("hosted console sends hello with its token and protocol first",
                  hello == {"type": "hello", "token": token, "protocol": 1}, hello)
            argv = command_line(t.p.pid)
            check("IDE token is not on the console's command line", argv.strip() != "" and token not in argv, argv)
            ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
            check("banner advertises Shift-Enter when the host maps it", ok and "Shift-Enter newline" in ANSI.sub("", t.raw),
                  ANSI.sub("", t.raw))
            # The IDE learns the prompt at startup too, before any code runs.
            startup = []
            if ide:
                ide.settimeout(30)
                try:
                    while not startup or startup[-1].get("type") != "prompt_state":
                        startup.append(json.loads(ide_lines.readline()))
                except (OSError, ValueError) as e:
                    startup.append(repr(e))
            check("hosted console relays the startup prompt_state to the IDE",
                  bool(startup) and isinstance(startup[-1], dict) and startup[-1].get("type") == "prompt_state"
                  and startup[-1]["params"]["input_prompt"].startswith(">"), startup[-3:])
            if ide:
                t.raw = ""
                ide.sendall((json.dumps({"type": "execute", "code": 'cat("from the IDE\\n")'}) + "\n").encode())
                ok = ok and t.expect(r"from the IDE\r?\n", READY, TOP)
            check("hosted console runs code the IDE sends", ok, ANSI.sub("", t.raw)[-300:])
            check("hosted: ESC CR inserts a newline", newline_case(t, ALT_ENTER) == "newline")
            if ide and not WINDOWS:
                # Code that prints nothing: its echo is the only line printed, and the
                # next prompt must start below it rather than be drawn over it (#4).
                # The prompt is on row 1 as far as the console knows; from here the
                # terminal reports the cursor's real row.
                t.raw = ""
                t.row = 1
                ide.sendall((json.dumps({"type": "execute", "code": "df <- mtcars"}) + "\n").encode())
                ok = t.expect(r"df \S*<-\S* mtcars\r?\n", READY, TOP)
                # Rows the cursor is moved to after the echo, to draw the prompt.
                rows = set(re.findall(r"\x1b\[(\d+);\d+H", t.raw.split("mtcars", 1)[-1]))
                t.row = None
                check("IDE code that prints nothing stays echoed above the next prompt",
                      ok and rows == {"2"}, (rows, t.raw[-300:]))
                # Ctrl-C during an IDE job drops the rest of a queued Run Selection (#18),
                # including `execute` requests that arrive while the job runs.
                t.raw = ""
                for code in ("Sys.sleep(60)", 'cat("queued-one\\n")', 'cat("queued-two\\n")'):
                    ide.sendall((json.dumps({"type": "execute", "code": code}) + "\n").encode())
                t.expect(r"Sys\S*\.sleep", timeout=30)
                time.sleep(1)
                t.send("\x03")
                ok = t.expect(r"queued command", READY, TOP, timeout=30)
                t.idle(1)
                out = ANSI.sub("", t.raw)
                check("Ctrl-C during an IDE job discards the queued commands",
                      ok and "discarded" in out and "queued-one" not in out.replace('cat("queued-one', "") and "queued-two" not in out.replace('cat("queued-two', ""), out[-400:])
                os.kill(t.p.pid, signal.SIGINT)
                t.idle(0.5)
                t.raw = ""
                ide.sendall((json.dumps({"type": "execute", "code": 'cat("after", "SIGINT\\n")'}) + "\n").encode())
                check("hosted: a SIGINT at the prompt doesn't cancel the next IDE command",
                      t.expect(r"after SIGINT\r?\n", READY, TOP), ANSI.sub("", t.raw)[-300:])
            t.quit()
            if ide:
                ide.close()


def hosted_newline_setting():
    """editing.newline when hosted comes only from --set."""
    token = os.urandom(16).hex()
    with ready_kernel() as conn:
        newline_env = isolated_env({"BETTER_IDE_TOKEN": token})
        os.makedirs(os.path.dirname(newline_env["BETTER_CONFIG"]))
        with open(newline_env["BETTER_CONFIG"], "w") as f:
            f.write('[editing]\nnewline = "alt_enter"\n')
        for flags, banner in (({}, "Shift-Enter"), ({"editing.newline": "alt_enter"}, "Alt-Enter")):
            with socket.socket() as server:
                server.bind(("127.0.0.1", 0))
                server.listen(1)
                server.settimeout(60)
                t = Term(["--connection-file", conn, "--ide", str(server.getsockname()[1])], env=newline_env,
                         settings={**SETTINGS, **flags})
                try:
                    ide, _ = server.accept()
                except OSError:
                    ide = None
                ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
                out = ANSI.sub("", t.raw)
                how = "with --set editing.newline=alt_enter" if flags else 'with newline = "alt_enter" only in the file'
                check(f"hosted {how}: banner names {banner}", ok and f"{banner} newline" in out, out)
                t.quit()
                if ide:
                    ide.close()


def incompatible_ide():
    """An IDE speaking another protocol."""
    token = os.urandom(16).hex()
    with ready_kernel() as conn:
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen(1)
            server.settimeout(60)
            t = Term(["--connection-file", conn, "--ide", str(server.getsockname()[1])], env={"BETTER_IDE_TOKEN": token})
            try:
                ide, _ = server.accept()
                ide.makefile("r", encoding="utf-8").readline()
                ide.sendall((json.dumps({"type": "incompatible", "message": "smoke: update the extension"}) + "\n").encode())
                ide.close()
            except OSError as e:
                print("incompatible IDE:", repr(e))
            ok = t.expect("smoke: update the extension", READY, TOP, timeout=60)
            check("console shows the IDE's incompatible message", ok, ANSI.sub("", t.raw)[-300:])
            t.idle(1)
            ok, out = t.run("1 + 1")
            check("console keeps working after an incompatible IDE", ok and "[1] 2" in out, out[-300:])
            t.quit()


def config_template():
    """The config template and --reset-config."""
    # First start: the template is written at the default location, under
    # XDG_CONFIG_HOME (no BETTER_CONFIG); a second start leaves an edited file alone.
    env = isolated_env()
    del env["BETTER_CONFIG"]
    config = os.path.join(env["XDG_CONFIG_HOME"], "better", "config.toml")
    r = piped("1 + 1", env=env)
    written = read_text(config) if os.path.exists(config) else ""
    check("first start writes the config template", r.returncode == 0 and all(l in written for l in TEMPLATE_LINES),
          (r.returncode, r.stderr[-300:], written))
    with open(config, "w") as f:
        f.write("[completion]\nmin_chars = 3\n")
    r = piped("1 + 1", env=env)
    check("a second start leaves an edited config alone", read_text(config) == "[completion]\nmin_chars = 3\n",
          read_text(config))

    r = subprocess.run([BIN, "--reset-config", "--yes"], capture_output=True, text=True, env=env, timeout=30)
    backup = config + ".bak"
    check("--reset-config --yes writes the template and keeps a .bak",
          r.returncode == 0 and all(l in read_text(config) for l in TEMPLATE_LINES)
          and read_text(backup) == "[completion]\nmin_chars = 3\n" and backup in r.stdout,
          (r.returncode, r.stdout, r.stderr))

    # A named config file that doesn't exist is reported and not created (#26).
    _cfg = os.path.join(tempfile.mkdtemp(), "sub", "c.toml")
    r = piped("1 + 1", ["--config", _cfg])
    check("a missing --config file is warned about and not created",
          r.returncode == 0 and "doesn't exist" in r.stderr and not os.path.exists(os.path.dirname(_cfg)),
          (r.returncode, r.stderr[-300:]))


def startup_r_home():
    """startup.r_home."""
    # startup.r_home reaches the kernel the console starts (it can't start R there).
    r = piped("1 + 1", ["--set", "startup.r_home=/nonexistent/R"])
    check("startup.r_home is used for the kernel", r.returncode == 1 and "/nonexistent/R" in r.stderr, r.stderr[-400:])


def piped_exit_status():
    """Piped q(status = N)."""
    # Exit status (#13): the console exits with the session's status.
    r = piped('cat("before\\n"); q(status = 3); cat("after\\n")')
    check("piped q(status = 3) exits 3, without a crash message",
          r.returncode == 3 and "before" in r.stdout and "after" not in r.stdout and "abnormally" not in r.stderr,
          (r.returncode, r.stdout[-300:], r.stderr[-300:]))


def piped_streams():
    """Piped mode: stdout, stderr, no browser, non-UTF-8 input, closed stdout."""
    # Piped mode (#12): stdout is only R's output, free of escapes; errors, notes and
    # prompts go where a script expects them; nothing is opened.
    open(OPENED, "w").close()
    r = piped('cat("out\\n")\ncat("err\\n", file = stderr())\nx <- readline("Name? ")\nplot(1:3)\n'
              'utils::browseURL("http://example.invalid/")\nstop("boom")\n',
              env=isolated_env({"BROWSER": FAKE_BROWSER, "NO_COLOR": ""}), args=["--set", "startup.inline_plots=iterm"])
    check("piped stdout holds R's stdout and prompts, no escapes",
          r.returncode == 1 and "out" in r.stdout and "Name?" in r.stdout and "\x1b" not in r.stdout
          and "err" not in r.stdout and "boom" not in r.stdout, (r.returncode, r.stdout[-300:]))
    check("piped stderr holds R's stderr, errors and notes, plain",
          "err" in r.stderr and "boom" in r.stderr and "not opened" in r.stderr and "\x1b" not in r.stderr
          and "]1337" not in r.stdout, r.stderr[-400:])
    check("piped mode opens no browser", not os.path.exists(OPENED) or read_text(OPENED).strip() == "",
          read_text(OPENED) if os.path.exists(OPENED) else "")
    r = subprocess.run([BIN], input=b'x <- "\xff"\n', capture_output=True, timeout=60, env=isolated_env())
    check("a non-UTF-8 script fails up front, with the offset",
          r.returncode == 1 and b"isn't valid UTF-8" in r.stderr and b"offset" in r.stderr, r.stderr[-300:])
    if not WINDOWS:
        p = subprocess.Popen([BIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=isolated_env())
        p.stdin.write(b'for (i in 1:100000) cat("line", i, "\\n")\n')
        p.stdin.close()
        p.stdout.readline()
        p.stdout.close()
        err = p.stderr.read()
        check("a closed stdout ends the run quietly, with status 0",
              p.wait(timeout=60) == 0 and b"panicked" not in err, err[-300:])


def piped_write_failure():
    """Piped output that can't be written (a full disk)."""
    if WINDOWS:
        return

    env = isolated_env()
    del env["BETTER_CONFIG"]  # its missing file would be a warning on stderr

    def run(script, command, out, both=False):
        """`better` started by the shell `command`, with stdout (and stderr, if `both`) on `out`."""
        return subprocess.run(["sh", "-c", command, BIN], input=script, stdout=out, text=True, timeout=120,
                              stderr=subprocess.STDOUT if both else subprocess.PIPE, env=env)

    # Appending beyond the file size limit fails on any Unix; the file is sparse.
    limited = os.path.join(mkdtemp(), "out")
    with open(limited, "w") as f:
        f.truncate(64 << 20)
    cases = [("a file at its size limit", limited, "a", 'trap "" XFSZ; ulimit -f 65536; exec "$0"', "File too large")]
    if sys.platform == "linux":
        cases.append(("/dev/full", "/dev/full", "w", 'exec "$0"', "No space left on device"))
    for name, path, mode, command, reason in cases:
        marker = os.path.join(mkdtemp(), "ran")
        with open(path, mode) as out:
            r = run(f'for (i in 1:50) print(i)\ninvisible(file.create("{marker}"))\n', command, out)
            check(f"output to {name} that can't be written is reported once, exit 1",
                  r.returncode == 1 and r.stderr.count("can't write the output") == 1 and reason in r.stderr
                  and "panicked" not in r.stderr, (r.returncode, r.stderr[-300:]))
            check(f"the rest of the script doesn't run after a failed write to {name}", not os.path.exists(marker))
            r = run("print(42)\n", command, out, both=True)
            check(f"stdout and stderr both on {name}: exit 1", r.returncode == 1, r.returncode)
            r = run("x <- 1\n", command, out)
            check(f"a script that prints nothing to {name} exits 0", r.returncode == 0 and r.stderr == "",
                  (r.returncode, r.stderr[-300:]))


def piped_open_line():
    """Piped mode: output that doesn't end in a newline."""
    r = piped('cat("Your "); x <- readline("name? "); cat("a"); cat("b")\n')
    check("a piped readline() prompt continues the open line, which isn't printed again",
          r.returncode == 0 and r.stdout == "Your name? \nab\n", (r.returncode, r.stdout[-300:]))


def piped_last():
    """.Last in piped mode."""
    _quiet = isolated_env()
    del _quiet["BETTER_CONFIG"]
    r = piped(".Last <- function() Sys.sleep(4)\n1 + 1", env=_quiet)
    check("a .Last that takes 4 s finishes, exit 0", r.returncode == 0 and r.stderr.strip() == "",
          (r.returncode, r.stderr[-300:]))
    start = time.time()
    r = piped(".Last <- function() Sys.sleep(60)\n1 + 1")
    check("a .Last that doesn't end is stopped after 5 s, with its own message, exit 1",
          r.returncode == 1 and "R didn't quit within 5 s; stopped it" in r.stderr and "abnormally" not in r.stderr
          and time.time() - start < 40, (r.returncode, r.stderr[-300:]))


def piped_sigint():
    """Ctrl-C on a piped script."""
    if not WINDOWS:
        # Ctrl-C reaches the console alone here; it interrupts R, as in a terminal.
        p = subprocess.Popen([BIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                             env=isolated_env())
        p.stdin.write('cat("started\\n"); Sys.sleep(30); cat("not interrupted\\n")\n')
        p.stdin.close()
        started = p.stdout.readline()
        time.sleep(0.5)
        p.send_signal(signal.SIGINT)
        try:
            out, err = p.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            p.kill()
            out, err = p.communicate()
        check("a piped script interrupted with Ctrl-C exits 130",
              "started" in started and p.returncode == 130 and "not interrupted" not in out, (p.returncode, out, err))

        # Many short expressions, so that Ctrl-C can land between two of them (#104).
        ends = []
        for i in range(5):
            p = subprocess.Popen([BIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                 env=isolated_env())
            p.stdin.write('cat("started\\n")\n' + "invisible(0)\n" * 3000 + 'cat("not interrupted\\n")\n')
            p.stdin.close()
            p.stdout.readline()
            time.sleep(0.1 + i * 0.013)
            p.send_signal(signal.SIGINT)
            try:
                out, err = p.communicate(timeout=60)
            except subprocess.TimeoutExpired:
                p.kill()
                out, err = p.communicate()
            ends.append((p.returncode, out, err[-300:]))
        check("Ctrl-C among many short expressions stops the script, exit 130",
              all(code == 130 and "not interrupted" not in out for code, out, _ in ends), ends)


def interactive_exit_status():
    """Interactive q(status = N) and an R crash."""
    # Interactive: q(status = N), and a crash (R's process killed).
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.send("q(status = 4)\r")
    status = t.p.wait()
    check("interactive q(status = 4) exits 4, without a crash message",
          status == 4 and "abnormally" not in ANSI.sub("", t.raw + t.buf), (status, ANSI.sub("", t.raw + t.buf)))
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.raw = ""
    # Windows defines only SIGINT and SIGTERM: `tools::SIGKILL` is NA there, and
    # pskill silently ignores it. Any defined signal is TerminateProcess(pid, 1).
    t.send(f"tools::pskill(Sys.getpid(), tools::{'SIGTERM' if WINDOWS else 'SIGKILL'})\r")
    # On Windows, a killed process exits 1 like `q(status = 1)`, so only the status tells.
    crashed = t.expect("R session ended abnormally", timeout=30) if not WINDOWS else True
    status = t.p.wait()
    check("the console exits 1 when R crashes", crashed and status == 1, (status, ANSI.sub("", t.raw + t.buf)))


def slow_profile_ctrl_c():
    """Ctrl-C during a slow .Rprofile."""
    project, pid_file = slow_profile(120, "slow profile")
    t = Term(cwd=project)
    ok = t.expect("slow profile", "waiting for R to start", timeout=60)
    start = time.time()
    t.send("\x03")
    gave_up = t.expect("interrupted during startup", timeout=20)
    status = t.p.wait(timeout=30)
    out = ANSI.sub("", t.raw)
    INTERRUPTED = 0xC000013A if WINDOWS else 130
    check("Ctrl-C during a slow .Rprofile gives up, exit 130",
          ok and gave_up and status == INTERRUPTED and "slow profile done" not in out
          and time.time() - start < 20, (status, out[-400:]))
    if not WINDOWS:
        r_pid = int(read_text(pid_file).strip())
        deadline = time.time() + 10
        while process_alive(r_pid) and time.time() < deadline:
            time.sleep(0.2)
        check("Ctrl-C during startup ends the R session", not process_alive(r_pid), r_pid)


def killed_console():
    """A killed console takes R with it."""
    # A console that is killed (#19) takes R with it and leaves no connection file
    # (it holds the HMAC key). SIGTERM is handled; SIGKILL can't be, so the kernel
    # notices that its console is gone. Not on Windows, which has neither signal.
    if not WINDOWS:
        for sig in (signal.SIGTERM, signal.SIGKILL):
            project, pid_file = slow_profile(120, "killed profile")
            tmp = mkdtemp()
            t = Term(cwd=project, env={"TMPDIR": tmp})
            ok = t.expect("killed profile", "waiting for R to start", timeout=60)
            r_pid = int(read_text(pid_file).strip())
            had_key = any(os.path.exists(os.path.join(tmp, d, "kernel.json")) for d in os.listdir(tmp))
            os.kill(t.p.pid, sig)
            deadline = time.time() + 15
            while process_alive(r_pid) and time.time() < deadline:
                time.sleep(0.2)
            left = [d for d in os.listdir(tmp) if os.path.exists(os.path.join(tmp, d, "kernel.json"))]
            check(f"{sig.name} on the console ends R and removes the connection file",
                  ok and had_key and not process_alive(r_pid) and not left, (r_pid, left))
            t.p.p.close(force=True)


def hosted_slow_profile():
    """Hosted, with a slow .Rprofile."""
    token = os.urandom(16).hex()
    project, _ = slow_profile(40, "slow hosted profile")
    with running_kernel(project) as conn:
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen(1)
            server.settimeout(60)
            t = Term(["--connection-file", conn, "--ide", str(server.getsockname()[1])], env={"BETTER_IDE_TOKEN": token})
            ide_msgs = []
            try:
                ide, _ = server.accept()
                ide_lines = ide.makefile("r", encoding="utf-8")

                def read_ide():
                    try:
                        for line in ide_lines:
                            ide_msgs.append(json.loads(line))
                    except (OSError, ValueError):
                        pass

                threading.Thread(target=read_ide, daemon=True).start()
            except OSError:
                ide = None
            waited = t.expect("waiting for R", timeout=30)
            ok = t.expect("Ctrl-D quits", "slow hosted profile", "slow hosted profile done", READY, TOP, timeout=90)
            out = ANSI.sub("", t.raw)
            check("hosted console waits for a 40 s .Rprofile, with a note",
                  waited and ok and "ark_dap" not in out and "unavailable" not in out, out[-600:])
            check("hosted console shows that .Rprofile's output once", out.count("slow hosted profile\n") == 1
                  and out.count("slow hosted profile done") == 1, out[-600:])
            check("hosted console reports the debugger's port after a slow .Rprofile",
                  any(m.get("type") == "dap_port" for m in ide_msgs), [m.get("type") for m in ide_msgs])
            if ide:
                t.raw = ""
                ide.sendall((json.dumps({"type": "execute", "code": 'cat("after the slow profile\\n")'}) + "\n").encode())
                ok = t.expect(r"after the slow profile\r?\n", READY, TOP)
            check("hosted console runs IDE code after a slow .Rprofile", ide is not None and ok, ANSI.sub("", t.raw)[-300:])
            t.quit()
            if ide:
                ide.close()


def reused_log():
    """A reused --log."""
    # A log that an earlier session wrote to (`--log` reused) doesn't tell how this one ended.
    OLD_LOG = ("  2026-11-20T08:00:00.000001Z ERROR  Panic! In file '/x/start.rs' at line 55: Unsupported R version 4.1.2\n"
               "Backtrace:\n\n  2026-11-20T08:00:00.000002Z ERROR  Can't connect\n")
    with tempfile.TemporaryDirectory() as d:
        reused = os.path.join(d, "ark.log")
        with open(reused, "w") as f:
            f.write(OLD_LOG)
        r = piped("q(status = 3)", ["--log", reused])
        check("q(status = 3) with a reused --log that holds an old panic exits 3, without a crash message",
              r.returncode == 3 and "abnormally" not in r.stderr, (r.returncode, r.stderr[-300:]))
        if not WINDOWS:
            r = piped("tools::pskill(Sys.getpid(), tools::SIGKILL)", ["--log", reused])
            check("a crash with a reused --log doesn't report the old panic",
                  r.returncode == 1 and "R session ended abnormally" in r.stderr and "Unsupported R version" not in r.stderr,
                  (r.returncode, r.stderr[-300:]))


def print_config():
    """--print-config and BETTER_SHIFT_ENTER."""
    r = subprocess.run([BIN, "--print-config", "--set", "completion.popup=tab"], capture_output=True, text=True,
                       env=isolated_env({"BETTER_SHIFT_ENTER": "1"}), timeout=30)
    check("deprecated BETTER_SHIFT_ENTER still works, with a warning",
          re.search(r'editing\.newline = "shift_enter" +# env BETTER_SHIFT_ENTER', r.stdout) is not None
          and "BETTER_SHIFT_ENTER is deprecated: use the setting `editing.newline`" in r.stderr,
          (r.stdout, r.stderr))
    check("--print-config shows where each value came from",
          re.search(r'completion\.popup = "tab" +# flag --set', r.stdout) is not None
          and re.search(r"history\.size = 10000 +# default", r.stdout) is not None, r.stdout)


def config_file_settings():
    """A config file with several settings and some mistakes."""
    # A config file with several settings, and some mistakes.
    env = isolated_env()
    os.makedirs(os.path.dirname(env["BETTER_CONFIG"]))
    with open(env["BETTER_CONFIG"], "w") as f:
        f.write('[startup]\nbanner = false\ninline_plots = "iterm"\n\n[completion]\nmin_chars = 3\naccept = "enter"\n'
                'colour = "red"\ndelay_ms = 5000\nmax_suggestions = 2\n\n[history]\nsuggestions = false\n')
    t = Term(env=env, settings={})
    ok = t.expect(READY, TOP, timeout=60)
    out = ANSI.sub("", t.raw)
    check("bad config entries print a warning and the console still starts",
          ok and "unknown setting `completion.colour`" in out and "`completion.delay_ms` must be a whole number from 0 to 2000"
          in out and env["BETTER_CONFIG"] in out, out)
    check("startup.banner = false hides the banner", ok and "Ctrl-D quits" not in out and "ark " not in out, out)

    t.run("print_me_please <- function(a, b = 2) a + b")
    t.raw = ""
    t.send("pr")
    t.idle(1)
    check("min_chars = 3: no menu after 2 characters", MENU not in t.raw, ANSI.sub("", t.raw))
    t.raw = ""
    t.send("i")
    t.idle(1.5)
    check("min_chars = 3: a menu after 3", MENU in t.raw and "print" in ANSI.sub("", t.raw), ANSI.sub("", t.raw))
    t.clear_line()
    # Not ending in a name: with accept = "enter", Enter would take a suggestion.
    t.run("df <- mtcars[1:3, ]")
    t.raw = ""
    t.send("df$")
    t.idle(1.5)
    check("min_chars = 3: a menu right after df$", MENU in t.raw and "mpg" in ANSI.sub("", t.raw), ANSI.sub("", t.raw))
    t.clear_line()
    t.raw = ""
    t.send("print.")
    t.idle(2)
    rows = menu_rows(t.raw)
    ROW_COUNTS["max_suggestions = 2"] = len(rows)
    check("max_suggestions = 2 shows 2 suggestion rows", len(rows) == 2, rows)
    t.clear_line()

    t.raw = ""
    t.send("print_me")
    t.idle(1.5)
    t.send("\r")
    t.idle(1)
    ok, out = t.run("1)")
    check('completion.accept = "enter" takes a suggestion with Enter', ok and "[1] 3" in out, out)

    t.run('cat("hist_marker_text\\n")')
    t.raw = ""
    t.send('cat("hist_m')
    t.idle(1)
    check("history.suggestions = false shows no grey suggestion", "arker_text" not in ANSI.sub("", t.raw),
          ANSI.sub("", t.raw))
    t.clear_line()
    t.quit()


def delay_ms_1000():
    """completion.delay_ms = 1000."""
    # completion.delay_ms, from the command line. A long delay here, so a slow CI
    # machine taking a few hundred ms to echo a key doesn't count as a pause.
    t = Term(settings={"completion.delay_ms": "1000"})
    t.expect("Ctrl-D quits", READY, TOP, timeout=60)
    t.run("print_me_please <- function(a, b = 2) a + b")
    t.raw = ""
    for ch in "print_m":
        t.send(ch)
        t.idle(0.06)
    typing = t.raw
    t.idle(3)
    check("delay_ms = 1000: no menu while typing quickly", MENU not in typing, ANSI.sub("", typing))
    check("delay_ms = 1000: a menu after the pause", MENU in t.raw and "print_me_please" in ANSI.sub("", t.raw),
          ANSI.sub("", t.raw))
    t.clear_line()
    t.quit()


def delay_ms_300():
    """completion.delay_ms = 300."""
    # Keys typed around the moment a 300 ms timer fires.
    t = Term(settings={"completion.delay_ms": "300"})
    t.expect("Ctrl-D quits", READY, TOP, timeout=60)
    for i, ch in enumerate("zz_slow_name <- 7"):
        t.send(ch)
        t.idle(0.3 + (-0.03, -0.01, 0.0, 0.01, 0.03)[i % 5])
    t.send("\x1b")
    t.idle(0.3)
    ok, out = t.run("")
    ok, out = t.run("zz_slow_name")
    check("delay_ms = 300: no key lost", ok and "[1] 7" in out, out)
    t.quit()


def newline_setting():
    """editing.newline."""
    # editing.newline: only the chosen key inserts a newline; the others run the
    # line. Without the kitty protocol, Shift-Enter arrives as Enter, so only
    # Alt-Enter (ESC CR, also Option-Enter's bytes) can be sent; with it, both.
    # On Windows, keys come through the console API, so Shift-Enter is always
    # told apart from Enter (no kitty protocol there): both keys are sent as
    # ConPTY's win32-input-mode key events, and also Alt-Enter as ESC CR (what
    # the VS Code extension sends), first, before any win32-input-mode key.
    OPTION = "Option-Enter" if sys.platform == "darwin" else "Alt-Enter"
    if WINDOWS:
        cases = [
            ("shift_enter", False, "Shift-Enter", {"Shift-Enter": "newline", "Alt-Enter": "runs"}),
            ("alt_enter", False, "Alt-Enter", {"Alt-Enter (ESC CR)": "newline", "Alt-Enter": "newline",
                                               "Shift-Enter": "runs"}),
            ("opt_enter", False, OPTION, {"Alt-Enter": "newline", "Shift-Enter": "runs"}),
        ]
        keys = {False: {"Alt-Enter (ESC CR)": ALT_ENTER, "Alt-Enter": WIN32_ALT_ENTER, "Shift-Enter": SHIFT_ENTER}}
    else:
        cases = [
            # (setting, kitty, banner key, {key sequence name: expected})
            ("shift_enter", False, "Shift-Enter", {"Alt-Enter": "runs"}),
            ("alt_enter", False, "Alt-Enter", {"Alt-Enter": "newline"}),
            ("opt_enter", False, OPTION, {"Alt-Enter": "newline"}),
            ("shift_enter", True, "Shift-Enter", {"Shift-Enter": "newline", "Alt-Enter": "runs"}),
            ("alt_enter", True, "Alt-Enter", {"Alt-Enter": "newline", "Shift-Enter": "runs"}),
            ("opt_enter", True, OPTION, {"Alt-Enter": "newline", "Shift-Enter": "runs"}),
        ]
        keys = {False: {"Alt-Enter": ALT_ENTER}, True: {"Alt-Enter": KITTY_ALT, "Shift-Enter": SHIFT_ENTER}}
    for value, kitty, banner, expected in cases:
        where = "kitty protocol" if kitty else "console API" if WINDOWS else "no kitty protocol"
        t = Term(settings={**SETTINGS, "editing.newline": value}, kitty=kitty)
        ok = t.expect("Ctrl-D quits", READY, TOP, timeout=60)
        out = ANSI.sub("", t.raw)
        check(f"newline = {value} ({where}): banner names {banner}", ok and f"{banner} newline" in out, out)
        warned = "can't tell" in out or "sends Shift-Enter as Enter" in out
        check(f"newline = {value} ({where}): warns only if Shift-Enter can't be told apart",
              warned == (value == "shift_enter" and not kitty and not WINDOWS), out)
        for name, want in expected.items():
            got = newline_case(t, keys[kitty][name])
            check(f"newline = {value} ({where}): {name} {'inserts a newline' if want == 'newline' else 'runs the line'}",
                  got == want, got)
        ok, out = t.run("33 + 1")
        check(f"newline = {value} ({where}): Enter runs the line", ok and "[1] 34" in out, out)
        t.quit()


def non_bmp_input():
    """Characters outside the BMP: on Windows, ConPTY hands them over as two
    UTF-16 key events (a surrogate pair) that must become one character."""
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.raw = ""
    ok, out = t.run('x <- "a😀b😀"; cat("cps:", utf8ToInt(x), "\\n")')
    check("non-BMP input (surrogate pair) arrives as one character",
          ok and "cps: 97 128512 98 128512" in out, out[-300:])
    ok, out = t.run('cat("echo:", x, "\\n")')
    check("non-BMP input prints back intact", ok and "echo: a😀b😀" in out, out[-300:])
    t.quit()


def password_prompt():
    """A password prompt (R's `askpass` option, as git2r, gert and
    rstudioapi::askForPassword() use it): the typed value isn't echoed and
    reaches R."""
    t = Term()
    t.expect(READY, TOP, timeout=60)
    t.raw = ""
    t.send('pw <- tryCatch(getOption("askpass")(paste0("Sec", "ret: ")), error = function(e) paste("ERR", conditionMessage(e)))\r')
    ok = t.expect(r"Secret: ", timeout=30)
    check("password prompt shown", ok, ANSI.sub("", t.raw)[-300:])
    t.raw = ""
    t.send("hunter2\r")
    ok = t.expect(READY, TOP, timeout=20)
    check("password prompt: typed value not echoed", ok and "hunter2" not in ANSI.sub("", t.raw), t.raw[-300:])
    ok, out = t.run('cat("pw:", identical(pw, "hunter2"), "\\n")')
    check("password prompt: value reaches R", ok and "pw: TRUE" in out, out)
    # Ctrl-C cancels: `askpass` returns NULL, the session carries on.
    t.raw = ""
    # The prompt text is built in R so the typed command's echo can't match it.
    t.send('pw <- getOption("askpass")(paste0("Ag", "ain: "))\r')
    ok = t.expect(r"Again: ", timeout=30)
    t.send("\x03")
    ok = ok and t.expect(READY, TOP, timeout=20)
    check("password prompt: Ctrl-C cancels cleanly", ok, ANSI.sub("", t.raw)[-300:])
    ok, out = t.run('cat("cancelled:", is.null(pw), "\\n")')
    check("password prompt: cancel gives NULL", ok and "cancelled: TRUE" in out, out)
    t.quit()


def kitty_plots():
    """Inline plots with the kitty graphics protocol, detected from kitty's TERM_PROGRAM."""
    t = Term(env={"TERM_PROGRAM": "kitty", "TMUX": "", "BETTER_INLINE_IMAGES": "", "LC_TERMINAL": "",
                  "WT_SESSION": ""}, settings={**SETTINGS, "startup.inline_plots": "auto"})
    t.expect(READY, TOP, timeout=60)
    t.raw = ""
    ok, out = t.run("plot(1:3)")
    first = t.raw.find("\x1b_Ga=T,f=100,")
    last = t.raw.rfind("\x1b_Gm=0;")
    check("plot drawn inline (kitty graphics protocol)",
          ok and first >= 0 and (last > first or "\x1b_Ga=T,f=100,m=0;" in t.raw)
          and "\x1b\\" in t.raw[max(first, last):] and "\x1b]1337;" not in t.raw, out[-200:])
    t.quit()


SECTIONS = [
    startup_and_editing,
    completion,
    history_search,
    readline_browser_help,
    plots_and_interrupt,
    shift_enter_windows_terminal,
    rprofile_own_kernel,
    history_file,
    rprofile_replay,
    lsp_stdio,
    hosted_ide,
    hosted_newline_setting,
    incompatible_ide,
    config_template,
    startup_r_home,
    piped_exit_status,
    piped_streams,
    piped_write_failure,
    piped_open_line,
    piped_last,
    piped_sigint,
    interactive_exit_status,
    slow_profile_ctrl_c,
    killed_console,
    hosted_slow_profile,
    reused_log,
    print_config,
    config_file_settings,
    delay_ms_1000,
    delay_ms_300,
    newline_setting,
    non_bmp_input,
    password_prompt,
    kitty_plots,
]


def main():
    for section in SECTIONS:
        try:
            section()
        except Exception as e:  # one section failing outright mustn't stop the rest
            traceback.print_exc()
            check(f"{section.__name__} ran to the end", False, repr(e))
    print("observed suggestion rows:", ROW_COUNTS)
    print()
    failed = [k for k, v in results.items() if not v]
    print(f"{len(results) - len(failed)}/{len(results)} passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
