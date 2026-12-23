//! Keeps keys typed ahead (while R runs, or before the first prompt) as the
//! keys they were.
//!
//! Reedline puts the terminal in raw mode only while it reads a line, and
//! restores the mode it found when it returns. In the terminal's usual cooked
//! mode, keys typed meanwhile pass through the line discipline: it echoes them
//! into R's output (ESC as `^[`) and turns CR into LF. Reedline then reads
//! Enter as Ctrl-J, and Shift-Enter (ESC CR, as VS Code sends it) as
//! Ctrl-Alt-J, which inserts a `j`. So for the whole interactive session the
//! terminal's input is kept as raw mode has it: no line editing, no echo, no
//! CR translation. Output processing and Ctrl-C's SIGINT are left alone, so
//! R's output and interrupts work as before. (Windows consoles deliver keys
//! typed ahead as key events, unchanged.)

/// Restores the terminal's mode when dropped.
pub struct Typeahead {
    original: libc::termios,
}

impl Typeahead {
    /// None if stdin is not a terminal (or its mode can't be changed).
    pub fn keep() -> Option<Self> {
        // SAFETY: tcgetattr and tcsetattr only read and write the termios
        // struct passed to them; fd 0 is not closed while the console runs.
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return None;
            }
            let mut mode = original;
            input_as_raw(&mut mode);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &mode) != 0 {
                return None;
            }
            Some(Self { original })
        }
    }
}

impl Drop for Typeahead {
    fn drop(&mut self) {
        // SAFETY: as in `keep`.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

/// The input half of raw mode: bytes arrive one at a time, unechoed and
/// untranslated. Signals (ISIG) and output processing (OPOST) stay on.
fn input_as_raw(mode: &mut libc::termios) {
    mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
    mode.c_iflag &= !(libc::ICRNL | libc::INLCR | libc::IGNCR);
    mode.c_cc[libc::VMIN] = 1;
    mode.c_cc[libc::VTIME] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_is_raw_but_signals_and_output_processing_stay() {
        // SAFETY: an all-zero termios is a valid value.
        let mut mode: libc::termios = unsafe { std::mem::zeroed() };
        mode.c_lflag = libc::ICANON | libc::ECHO | libc::IEXTEN | libc::ISIG;
        mode.c_iflag = libc::ICRNL | libc::IXON;
        mode.c_oflag = libc::OPOST | libc::ONLCR;
        input_as_raw(&mut mode);
        assert_eq!(mode.c_lflag, libc::ISIG);
        assert_eq!(mode.c_iflag, libc::IXON);
        assert_eq!(mode.c_oflag, libc::OPOST | libc::ONLCR);
        assert_eq!((mode.c_cc[libc::VMIN], mode.c_cc[libc::VTIME]), (1, 0));
    }
}
