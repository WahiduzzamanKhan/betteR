//! betteR console: a terminal R console that drives an `ark` kernel (built in) over
//! Jupyter, with tree-sitter highlighting and LSP-backed completion.

mod arklog;
mod assist;
mod config;
mod help_box;
mod highlight;
mod ide;
mod jupyter;
mod kernel;
mod kernel_mode;
mod lsp;
mod plots;
mod proxy;
mod repl;
mod startup;
#[cfg(unix)]
mod typeahead;

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::json;

use crate::jupyter::{Channel, ConnectionInfo, KernelClient};
use crate::repl::{Origin, Repl};

const USAGE: &str = "\
better — modern R console backed by ark

USAGE:
    better [OPTIONS]

OPTIONS:
    -f, --connection-file <PATH>  Attach to a running kernel instead of starting one
        --ark <PATH>              Use a separate ark binary instead of the built-in kernel
        --log <PATH>              Write the launched kernel's log here (ignored with -f)
        --no-lsp                  Disable LSP-backed completion
        --set <KEY=VALUE>         Override a setting, e.g. --set completion.accept=enter (repeatable)
        --config <PATH>           Read settings from this file (default: ~/.config/better/config.toml,
                                  %APPDATA%\\better\\config.toml on Windows; or $BETTER_CONFIG)
        --print-config            Show the settings in use and where each comes from
        --reset-config            Reset the config file to the defaults, keeping a .bak (--yes: don't ask)
        --lsp-stdio               Bridge ark's LSP to stdin/stdout for an editor (needs -f)
        --ide <PORT>              Connect to a host IDE on 127.0.0.1:<PORT> (Run Selection, debugger,
                                  completion); its token must be in BETTER_IDE_TOKEN
        --kernel                  Run as the R kernel (used internally; needs --connection-file)
        --shutdown                End the session of the kernel at --connection-file, as q() would
    -h, --help                    Show this help
    -V, --version                 Show version

Piped stdin (e.g. `echo 'summary(mtcars)' | better`) runs the input and exits.";

struct Args {
    connection_file: Option<PathBuf>,
    log: Option<PathBuf>,
    lsp_stdio: bool,
    shutdown: bool,
    ide_port: Option<u16>,
    /// `--config`, `--set`, and `--no-lsp` / `--ark` as the settings they set.
    settings: config::Args,
    print_config: bool,
    reset_config: bool,
    yes: bool,
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        connection_file: None,
        log: None,
        lsp_stdio: false,
        shutdown: false,
        ide_port: None,
        settings: config::Args::default(),
        print_config: false,
        reset_config: false,
        yes: false,
    };
    let mut it = std::env::args_os().skip(1);
    while let Some(os_arg) = it.next() {
        let arg = os_arg.to_string_lossy().into_owned();
        let mut os_value = || it.next().with_context(|| format!("{arg} needs a value"));
        if args.settings.take(os_arg.to_str().unwrap_or_default(), &mut os_value)? {
            continue;
        }
        let mut value = || -> Result<String> {
            let v = os_value()?;
            v.into_string().map_err(|v| anyhow::anyhow!("{arg} needs text, not {v:?}"))
        };
        match os_arg.to_str().unwrap_or_default() {
            "-f" | "--connection-file" => args.connection_file = Some(os_value()?.into()),
            "--ark" => args.settings.flags.push(config::Flag {
                flag: "--ark",
                key: "startup.ark".into(),
                value: os_value()?.into_string().map_err(|v| anyhow::anyhow!("--ark needs text, not {v:?}"))?,
            }),
            "--log" => args.log = Some(os_value()?.into()),
            "--no-lsp" => args.settings.flags.push(config::Flag {
                flag: "--no-lsp",
                key: "completion.lsp".into(),
                value: "false".into(),
            }),
            "--print-config" => args.print_config = true,
            "--reset-config" => args.reset_config = true,
            "--yes" => args.yes = true,
            "--lsp-stdio" => args.lsp_stdio = true,
            "--shutdown" => args.shutdown = true,
            "--ide" => {
                let port = value()?;
                args.ide_port = Some(port.parse().with_context(|| format!("--ide needs a port number, not `{port}`"))?);
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            },
            "-V" | "--version" => {
                println!("better {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            },
            _ => bail!("unknown argument `{arg}`\n\n{USAGE}"),
        }
    }
    Ok(Some(args))
}

/// Asks the kernel to end its session. Ark interrupts any running code, then
/// lets R quit as at the end of its input: R runs `.Last` and exit finalizers
/// and removes its temp directory, unlike when its process is killed (on
/// Windows, Node's `kill()` always kills outright). Returns once ark has
/// accepted; the kernel process exits shortly after.
fn request_shutdown(client: &KernelClient, timeout: Duration) -> Result<()> {
    let id = client.send(Channel::Control, "shutdown_request", json!({ "restart": false }))?;
    let deadline = Instant::now() + timeout;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Some((_, msg)) = client.poll(&[Channel::Control], left)? else {
            continue;
        };
        if msg.msg_type() == "shutdown_reply" && msg.parent_id() == Some(id.as_str()) {
            if msg.content["status"] != "ok" {
                bail!("the kernel refused to shut down: {}", msg.content);
            }
            return Ok(());
        }
    }
    bail!("the kernel didn't answer the shutdown request within {timeout:?}")
}

fn main() {
    if kernel_mode::requested() {
        if let Err(err) = kernel_mode::run() {
            eprintln!("better --kernel: {err:#}");
            std::process::exit(1);
        }
        return;
    }
    match run() {
        Ok(code) => std::process::exit(code),
        Err(err) if err.is::<repl::StartupInterrupted>() => {
            eprintln!("better: {err}");
            std::process::exit(repl::INTERRUPTED_EXIT_CODE);
        },
        Err(err) => {
            eprintln!("better: {err:#}");
            std::process::exit(1);
        },
    }
}

fn run() -> Result<i32> {
    let Some(args) = parse_args()? else {
        return Ok(0);
    };

    if args.lsp_stdio {
        let path = args.connection_file.as_ref().context("--lsp-stdio needs --connection-file")?;
        proxy::run(&ConnectionInfo::read(path)?)?;
        return Ok(0);
    }

    if args.shutdown {
        let path = args.connection_file.as_ref().context("--shutdown needs --connection-file")?;
        let client = KernelClient::connect(&ConnectionInfo::read(path)?)?;
        request_shutdown(&client, kernel::QUIT_GRACE)?;
        return Ok(0);
    }

    let config_path = config::path(args.settings.config.clone());
    if args.reset_config {
        let path = config_path.context("can't tell where the config file goes: no home directory")?;
        return Ok(if config::reset(&path, args.yes)? { 0 } else { 1 });
    }
    let explicit_config = config::is_explicit_path(&args.settings.config);
    if explicit_config && let Some(path) = config_path.as_ref().filter(|p| !p.exists()) {
        eprintln!("better: the config file {} doesn't exist; using the defaults (it isn't created)", path.display());
    }
    if args.log.is_some() && args.connection_file.is_some() {
        eprintln!("better: --log is ignored with -f: the session was started elsewhere, so its log is wherever that was told to put it");
    }
    let mut settings = config::Config::load(config_path.clone(), &args.settings.flags);
    if args.ide_port.is_some() {
        settings.hosted();
    }
    if args.print_config {
        settings.print_warnings();
        print!("{}", settings.describe());
        return Ok(0);
    }
    // First start: create the template, which covers every way of installing.
    // Not for a file that was named: a mistyped path shouldn't leave directories.
    if let Some(path) = config_path.as_ref().filter(|_| !explicit_config) {
        config::write_template_if_missing(path);
    }
    settings.print_warnings();

    // A piped script is read, and checked, before the kernel is started.
    let script = if std::io::stdin().is_terminal() { None } else { Some(read_script()?) };

    // Ctrl-C outside of line editing (i.e. while R is busy) interrupts the
    // kernel rather than killing the console. While the console starts, it
    // gives up (`StartupInterrupted`).
    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let flag = interrupted.clone();
        ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))?;
    }

    let (info, origin) = match &args.connection_file {
        Some(path) => (ConnectionInfo::read(path)?, Origin::Attached(path.clone())),
        None => {
            let program = kernel::KernelProgram::from_flag(settings.ark())?;
            let (kernel, info) = kernel::spawn(&program, args.log.clone(), &settings)?;
            #[cfg(unix)]
            kernel.exit_on_termination()?;
            (info, Origin::Spawned(kernel))
        },
    };
    // Checked before connecting, so a missing token fails fast and clearly.
    let ide = match args.ide_port {
        Some(port) => {
            let token = std::env::var("BETTER_IDE_TOKEN")
                .ok()
                .filter(|t| !t.is_empty())
                .context("--ide needs the IDE's token in the BETTER_IDE_TOKEN environment variable")?;
            Some((port, token))
        },
        None => None,
    };
    let client = KernelClient::connect(&info)?;
    // From before the banner, so keys typed as soon as it shows are kept too.
    #[cfg(unix)]
    let _typeahead = typeahead::Typeahead::keep();
    let mut repl = Repl::start(client, origin, settings, interrupted, ide)?;

    match script {
        None => repl.run(),
        Some(code) => repl.run_script(&code),
    }
}

/// Reads the script on stdin. A leading UTF-8 byte order mark is dropped, and
/// text that isn't UTF-8 is an error that says where.
fn read_script() -> Result<String> {
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).context("can't read the script from standard input")?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec()).map_err(|err| {
        anyhow::anyhow!("the script on standard input isn't valid UTF-8 (first bad byte at offset {})", err.utf8_error().valid_up_to())
    })
}
