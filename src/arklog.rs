//! Finding why the kernel stopped, in ark's log, so the console can say so
//! instead of only pointing at the file (for example "Unsupported R version
//! 4.1.2. Ark requires R >= 4.2.0").
//!
//! The VS Code extension does the same in `src/arkLog.ts`; keep the two alike.
//! Both are tested against the sample logs in `tests/fixtures/ark-log/`, which
//! the extension repository holds an identical copy of (`reasons.json` says
//! what each gives).

use std::io::{Read, Seek, SeekFrom};
use std::ops::Deref;
use std::path::{Path, PathBuf};

/// Longest reason shown; longer ones are cut with an ellipsis.
const MAX_CHARS: usize = 400;

/// The message of `line` if it's an `ERROR` line of the log, else `None`.
///
/// A log line is `<timestamp> <LEVEL>  <message>`, so `ERROR` has to be its
/// second word, after a timestamp: an `INFO` line that mentions `ERROR`, or a
/// continuation line of an earlier message, isn't one.
fn error_message(line: &str) -> Option<&str> {
    let (time, rest) = line.trim_start().split_once(char::is_whitespace)?;
    if !time.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let message = rest.trim_start().strip_prefix("ERROR")?;
    (message.is_empty() || message.starts_with(char::is_whitespace)).then_some(message)
}

/// Whether `line` is the one ark logs when it panics.
fn is_panic(line: &str) -> bool {
    error_message(line).is_some_and(|m| m.trim_start().starts_with("Panic! In file '"))
}

/// Whether the log `log` records a panic, which is what a kernel that failed
/// leaves in it. Other `ERROR` lines can be harmless, so they don't tell a
/// crash from a requested exit.
pub fn has_panic(log: &str) -> bool {
    log.lines().any(is_panic)
}

/// Where the code quoted in `Error evaluating '<code>': <R error>` ends in
/// `message`, whose `Error evaluating '` is at `start`: the index of the `'`
/// of the `': ` that closes it. It's the first one outside the code's strings
/// and brackets, so an R error that has `': ` in it keeps its text.
fn end_of_quoted_code(message: &str, start: usize) -> Option<usize> {
    let bytes = message.as_bytes();
    let (mut depth, mut quote) = (0usize, None::<u8>);
    let mut i = start + "Error evaluating '".len();
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') if b == b'\\' => i += 1,
            Some(q) if b == q => quote = None,
            Some(_) => {},
            None => match b {
                b'"' | b'`' => quote = Some(b),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b'\'' if depth == 0 && bytes[i + 1..].starts_with(b": ") => return Some(i),
                _ => {},
            },
        }
        i += 1;
    }
    None
}

/// The reason in ark's log `log`: the message of its first panic, else of its
/// last `ERROR` line, on one line.
///
/// A panic looks like `<time> ERROR  Panic! In file '…' at line N: <message>`,
/// and the message can go on over the following lines until a blank line or a
/// backtrace. When R code failed, the message quotes all of that code
/// (`Error evaluating '<code>': <R error>`); the code is left out.
pub fn failure_reason(log: &str) -> Option<String> {
    let lines: Vec<&str> = log.lines().collect();
    let reason = match lines.iter().position(|l| is_panic(l)) {
        Some(start) => {
            let first = error_message(lines[start])?.trim_start();
            let first = match first.find("' at line ").and_then(|i| first[i..].find(": ").map(|j| i + j + 2)) {
                Some(i) => &first[i..],
                None => first,
            };
            let mut parts = vec![first];
            for line in &lines[start + 1..] {
                let t = line.trim();
                if t.is_empty() || t == "Backtrace:" || t == "R backtrace:" {
                    break;
                }
                parts.push(line);
            }
            parts.join("\n")
        },
        None => lines.iter().rev().find_map(|l| error_message(l))?.to_string(),
    };
    let mut reason = reason;
    if let Some(start) = reason.find("Error evaluating '")
        // Code that never closes falls back to the last `': `.
        && let Some(end) = end_of_quoted_code(&reason, start).or_else(|| reason.rfind("': ").filter(|&e| e > start))
    {
        reason.replace_range(start..end + 3, "");
    }
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return None;
    }
    Some(match reason.char_indices().nth(MAX_CHARS) {
        Some((i, _)) => format!("{}…", &reason[..i]),
        None => reason,
    })
}

/// A kernel's log file, and how long it was when the kernel was started.
///
/// ark appends to its log, and `--log` can name a file that an earlier session
/// wrote to, so only what this session added tells why it stopped.
pub struct ArkLog {
    path: PathBuf,
    /// The file's length before the kernel started.
    start: u64,
}

impl ArkLog {
    /// The log at `path`, for a kernel that is about to be started.
    pub fn new(path: PathBuf) -> Self {
        let start = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self { path, start }
    }

    /// What the kernel has written to the log, if it can be read. A log that's
    /// shorter than it was was replaced, so all of it is the kernel's.
    fn read(&self) -> Option<String> {
        let mut file = std::fs::File::open(&self.path).ok()?;
        let start = if file.metadata().ok()?.len() < self.start { 0 } else { self.start };
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

impl Deref for ArkLog {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for ArkLog {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// [`failure_reason`] of what the kernel wrote to `log`, if it can be read.
pub fn failure_reason_in(log: &ArkLog) -> Option<String> {
    failure_reason(&log.read()?)
}

/// [`has_panic`] of what the kernel wrote to `log`; false if it can't be read.
pub fn has_panic_in(log: &ArkLog) -> bool {
    log.read().is_some_and(|text| has_panic(&text))
}

#[cfg(test)]
mod tests {
    use super::{failure_reason, failure_reason_in, has_panic, has_panic_in, ArkLog};
    use std::path::PathBuf;

    // The sample logs are trimmed from real ones of `better` 0.2.0-rc.1
    // (2026-11-21) or made up in their format. The extension's tests
    // (`src/test/suite/arkLog.test.ts`) read an identical copy of them and of
    // `reasons.json`, so the two parsers give the same reasons.
    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ark-log")
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(fixtures().join(name)).unwrap()
    }

    #[test]
    fn every_sample_log_gives_its_reason() {
        let reasons: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&fixture("reasons.json")).unwrap();
        assert!(reasons.len() >= 10);
        let mut files: Vec<_> = std::fs::read_dir(fixtures())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".log"))
            .collect();
        files.sort();
        let mut named: Vec<_> = reasons.keys().cloned().collect();
        named.sort();
        assert_eq!(files, named, "every sample log has an expected reason and vice versa");
        for (name, reason) in &reasons {
            assert_eq!(failure_reason(&fixture(name)).as_deref(), reason.as_str(), "{name}");
        }
    }

    #[test]
    fn only_a_panic_is_a_crash_sign() {
        assert!(has_panic(&fixture("unsupported-r.log")));
        assert!(has_panic(&fixture("quoted-code.log")));
        assert!(!has_panic(&fixture("error-without-panic.log")));
        assert!(!has_panic(&fixture("info-mentions-error.log")));
        assert!(!has_panic(&fixture("clean.log")));
        // Not from a line that only mentions one.
        assert!(!has_panic("  2026-11-27T10:00:00Z  INFO  said: Panic! In file 'x' at line 1: no\n"));
    }

    #[test]
    fn a_log_with_crlf_line_ends_is_read() {
        assert_eq!(
            failure_reason(&fixture("unsupported-r.log").replace("\r\n", "\n").replace('\n', "\r\n")).as_deref(),
            Some("Unsupported R version 4.1.2. Ark requires R >= 4.2.0")
        );
    }

    #[test]
    fn the_end_of_quoted_code_is_found_in_the_message_around_it() {
        let reason = |code: &str, error: &str| {
            failure_reason(&format!("2026-11-27T10:00:00Z ERROR  Panic! In file 'x' at line 1: Error evaluating '{code}': {error}\n"))
        };
        // The code's own `': ` (in a string or in a backtick name) isn't its end.
        assert_eq!(reason("f(\"a': b\")", "bad 'x': y").as_deref(), Some("bad 'x': y"));
        assert_eq!(reason("`a': b`(1)", "bad").as_deref(), Some("bad"));
        assert_eq!(reason("f(\"a\\\"')': b\")", "bad").as_deref(), Some("bad"));
        // Code that never balances falls back to the last `': `.
        assert_eq!(reason("f(", "bad 'x': y").as_deref(), Some("y"));
    }

    #[test]
    fn long_reasons_are_cut() {
        let log = format!("2026-11-27T10:00:00Z ERROR  Panic! In file 'x' at line 1: {}\n", "é".repeat(1000));
        let reason = failure_reason(&log).unwrap();
        assert_eq!(reason.chars().count(), 401);
        assert!(reason.ends_with('…'));
    }

    #[test]
    fn a_reused_log_is_read_from_where_the_kernel_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ark.log");
        // An earlier session's crash, then (as ark appends) this session's,
        // including a byte that isn't UTF-8.
        std::fs::write(&path, fixture("unsupported-r.log")).unwrap();
        let log = ArkLog::new(path.clone());
        assert_eq!(failure_reason_in(&log), None);
        assert!(!has_panic_in(&log));

        let mut now = std::fs::read(&path).unwrap();
        now.extend_from_slice(b"  2026-11-27T10:00:00Z  INFO  \xff started\n");
        now.extend_from_slice(fixture("no-r-home.log").as_bytes());
        std::fs::write(&path, now).unwrap();
        assert_eq!(
            failure_reason_in(&log).as_deref(),
            Some("Can't set up `R_HOME`: Can't find R or `R_HOME`: No such file or directory (os error 2)")
        );
        assert!(has_panic_in(&log));

        // A log that was replaced by a shorter one is all this session's.
        std::fs::write(&path, "  2026-11-27T10:00:00Z ERROR  Can't connect\n").unwrap();
        assert_eq!(failure_reason_in(&log).as_deref(), Some("Can't connect"));
        // One that doesn't exist (yet) gives nothing.
        assert_eq!(failure_reason_in(&ArkLog::new(dir.path().join("none.log"))), None);
    }
}
