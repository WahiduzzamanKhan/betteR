//! `better --kernel`: runs ark, built into this binary, as the session's R
//! kernel. The console (and the VS Code extension) start the session by
//! launching this same executable in kernel mode, so `better` is the only
//! program needed besides R itself. Mirrors ark's own `main`.

use anyhow::{bail, Context, Result};
use ark::console::SessionMode;
use ark::repos::DefaultRepos;

/// True if this process was started in kernel mode.
pub fn requested() -> bool {
    std::env::args_os().nth(1).is_some_and(|a| a == "--kernel")
}

/// Never returns on success: ark runs R's event loop until the session ends.
pub fn run() -> Result<()> {
    let mut connection_file = None;
    let mut log_file = None;
    let mut session_mode = SessionMode::Console;
    let mut record_startup = true;
    // Conda's R needs Windows' standard DLL search order (which includes `PATH`)
    // to find its libraries. Ark's flag, or this variable so that a console or
    // the VS Code extension can ask for it without knowing the kernel's arguments.
    #[cfg(windows)]
    let mut standard_dll_search = std::env::var("BETTER_STANDARD_DLL_SEARCH").is_ok_and(|v| v == "1");
    // `--config` and `--set`: the extension starts the kernel itself, and
    // passes `startup.r_home` when it's set in VS Code.
    let mut settings = crate::config::Args::default();
    let mut args = std::env::args_os().skip(2);
    while let Some(arg) = args.next() {
        let arg_name = arg.to_string_lossy().into_owned();
        let mut os_value = || args.next().with_context(|| format!("{arg_name} needs a value"));
        if settings.take(arg.to_str().unwrap_or_default(), &mut os_value)? {
            continue;
        }
        let mut value = || -> Result<String> {
            let v = os_value()?;
            v.into_string().map_err(|v| anyhow::anyhow!("{arg_name} needs text, not {v:?}"))
        };
        match arg.to_str().unwrap_or_default() {
            // ark's own spelling is accepted too, so callers can treat both alike.
            "--connection-file" | "--connection_file" | "-f" => connection_file = Some(value()?),
            "--log" => log_file = Some(value()?),
            // From a console that starts its own kernel; see `startup`.
            "--no-startup-record" => record_startup = false,
            #[cfg(windows)]
            "--standard-dll-search-order" => standard_dll_search = true,
            "--session-mode" => {
                session_mode = match value()?.as_str() {
                    "console" => SessionMode::Console,
                    "notebook" => SessionMode::Notebook,
                    "background" => SessionMode::Background,
                    other => bail!("unknown session mode `{other}`"),
                }
            },
            _ => bail!("unknown kernel argument `{arg_name}`"),
        }
    }
    let connection_file = connection_file.context("--kernel needs --connection-file")?;

    // Only `startup.r_home` matters here. ark and the Linux check below find R
    // through `R_HOME`, so the setting is passed on as that variable (from the
    // environment, it's there already).
    let config = crate::config::Config::load(crate::config::path(settings.config), &settings.flags);
    config.print_warnings();
    if let Some(home) = config.r_home() {
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("R_HOME", home) };
    } else if std::env::var_os("R_HOME").is_some_and(|h| h.is_empty()) {
        // Unset, as far as the settings go; ark would take "" as a path.
        // SAFETY: as above.
        unsafe { std::env::remove_var("R_HOME") };
    }

    #[cfg(target_os = "linux")]
    ensure_r_lib_on_loader_path()?;

    // Both must happen on the main thread before any other thread exists.
    ark::panic::mark_r_thread();
    ark::signals::initialize_signal_block();

    #[cfg(windows)]
    ignore_ctrl_break();

    ark::logger::init(log_file.as_deref(), None);
    ark::traps::register_trap_handlers();
    ark::panic::install();
    #[cfg(unix)]
    crate::kernel::exit_when_parent_dies(std::path::Path::new(&connection_file));

    let (connection, registration) = amalthea::kernel::read_connection(&connection_file);
    // Before R starts, so `.Rprofile` output is caught for consoles that attach later.
    if record_startup
        && let Ok(info) = crate::jupyter::ConnectionInfo::read(std::path::Path::new(&connection_file))
    {
        crate::startup::record(&info, std::path::Path::new(&connection_file));
    }
    // Before R's libraries are loaded, as in ark's `main`.
    #[cfg(windows)]
    if standard_dll_search {
        harp::sys::library::set_use_standard_dll_search_path(true);
    }
    // Same R arguments as ark: no workspace save/restore prompts.
    let r_args = vec!["--no-save".into(), "--no-restore-data".into(), "--interactive".into()];
    ark::start::start_kernel(connection, registration, r_args, None, session_mode, true, DefaultRepos::Auto);
    Ok(())
}

/// Ctrl-Break reaches every process attached to a Windows console, and
/// `CREATE_NEW_PROCESS_GROUP` (see `kernel.rs`) only shields from Ctrl-C. A
/// handler that claims the event keeps it from ending the kernel. Handlers run
/// last-registered first, so one R installs later takes precedence.
#[cfg(windows)]
fn ignore_ctrl_break() {
    const CTRL_BREAK_EVENT: u32 = 1;
    unsafe extern "system" fn handler(ctrl_type: u32) -> i32 {
        i32::from(ctrl_type == CTRL_BREAK_EVENT)
    }
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    // SAFETY: registers a handler that only compares its argument.
    unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
}

/// R's package libraries (e.g. `utils.so`) link to `libR.so` by name, and on
/// Linux the loader finds it only via `LD_LIBRARY_PATH`, which R's own launcher
/// sets and ark expects its caller to set. The loader reads it at process
/// start, so if `$R_HOME/lib` is missing, add it and restart this process.
#[cfg(target_os = "linux")]
fn ensure_r_lib_on_loader_path() -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;

    let r_home = match std::env::var_os("R_HOME").filter(|h| !h.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => match std::process::Command::new("R").arg("RHOME").output() {
            Ok(out) if out.status.success() => PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()),
            // ark reports a missing R itself.
            _ => return Ok(()),
        },
    };
    let lib = r_home.join("lib");
    let current = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
    let mut paths: Vec<PathBuf> = std::env::split_paths(&current).filter(|p| !p.as_os_str().is_empty()).collect();
    if paths.contains(&lib) {
        return Ok(());
    }
    paths.insert(0, lib);
    let err = std::process::Command::new(std::env::current_exe().context("locating the better binary")?)
        .args(std::env::args_os().skip(1))
        .env("LD_LIBRARY_PATH", std::env::join_paths(paths)?)
        .env("R_HOME", &r_home)
        .exec();
    Err(err).context("restarting the kernel with R's library path")
}
