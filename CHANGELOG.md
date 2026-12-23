# Changelog

All notable changes to this project will be documented in this file.

## [0.3.0] - 2026-12-23

### Features

- Show R's debugger location lines, dimmed (#3)
- Settings from config.toml and --set (#8)
- Size inline plots from the terminal's pixel size and update on resize (#67)

### Bug Fixes

- Echo code sent from the IDE when it prints nothing (#7)
- Ask ark again for completions, signatures and help after code runs (#37)
- Start $BROWSER without waiting for it or giving it the keyboard (#38)
- Random owner-only temp dir, files opened with create_new (#39)
- Fall back to in-memory history when the history file can't be used (#40)
- Help box and signature width and parsing bugs (#41)
- No unasked restart, respect startup.r_home, verify rustup-init (#42)
- Exit with the R session's status after a crash, q(status = N), a slow quit or Ctrl-C (#43)
- Standalone LSP requests keep their timeouts and survive late replies (#44)
- Keys typed while R runs keep Shift-Enter's newline, no stray j (#46)
- Read only this session's ark log, match its ERROR level precisely (#36) (#49)
- Decide inline image protocol from TERM_PROGRAM first; detect Ghostty and Konsole (#48)
- Ctrl-C aborts startup, and a slow .Rprofile no longer breaks the hosted console (#47)
- Ctrl-C discards the rest of a queued IDE Run Selection (#51)
- Killing the console no longer orphans R or leaves the HMAC key on disk (#52)
- Clear the whole prompt, not just the cursor row, when output arrives mid-edit (#53)
- Settings and command-line handling (empty r_home, --config, non-UTF-8 args, --set value, --log with -f) (#55)
- Close the comms the console opened when it exits (#56)
- Piped mode keeps stdout clean, survives a closed pipe and opens no browser (#58)
- Don't cache IDE replies that failed (#59)
- REPL input edge cases (validator fallback, read_password, Windows Ctrl-Break) (#61)
- Answer failed help lookups, close only known plots, route IDE requests by an explicit list (#62)
- Keep the kernel's stderr in its log instead of discarding it (#63)
- Fall back to standalone output when the IDE closes the channel (#64)
- Kernel and IDE message handling edge cases (#65)
- Bind all five connection ports at once so they are distinct (#68)
- Drop IDE requests that wait too long for R, answering them with an error so they never run later (#70)
- Use Cow<'static, str> for text settings, so each choice default is its real value (#78)
- Answer ask_for_password with a no-echo prompt (#87)
- Relay the startup prompt_state to the IDE

### Dependencies

- Bump ark to posit-dev/ark@ab6aa9a

## [0.2.0] - 2026-11-22

### Features

- Add terminal R console driving an ark kernel
- Add --lsp-stdio bridge to the kernel's LSP
- Add host IDE channel for code execution, debugging and completion
- Relay plot comms to the IDE and draw plots inline
- Forward htmlwidgets, viewer output and web apps
- Open external content with $BROWSER when set
- Show R help pages
- [**breaking**] Build ark into the better binary
- Relay ark's variables comm for the environment explorer
- Relay ark's data explorer comms
- Complete as you type, with help and signatures
- Draw completion help with line breaks and colour
- [**breaking**] Connect to the IDE over loopback TCP with a token
- Add better --shutdown to end a kernel's session cleanly
- Draw plots inline in Windows Terminal as Sixel
- Explain that View() needs the VS Code extension
- Send a protocol version in the hello and show an incompatible IDE's message
- Say why the kernel stopped, from its log

### Bug Fixes

- Report whether a debugger stop came from console input
- Find the ark dev build from the standalone repo layout
- Show .Rprofile output in consoles that attach after startup
- Put R's lib directory on LD_LIBRARY_PATH on Linux
- Create owner-only files without Unix-only APIs on other platforms
- Don't record startup output in a console's own kernel
- Show startup output that arrives before the kernel is ready
- Open links, find the username and handle Ctrl-C on Windows
- Send a valid root URI on Windows and for unusual paths
- Path completion, Ctrl-R search and Shift-Enter newline
- Keep emoji typed or pasted into the console
- Offer Alt-Enter in the banner where Shift-Enter can't be told apart

