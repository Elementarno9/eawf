//! Reading a secret the user types or pastes into the terminal, which does
//! not show it.

use std::io;

/// The longest line taken, in bytes. A terminal cuts a longer line without
/// a word: macOS keeps 1024 bytes of one, Linux 4096.
const LONGEST: usize = 1000;

/// Why no secret was read. No variant holds what was typed.
#[derive(Debug, thiserror::Error)]
pub enum SecretInputError {
    /// Standard input is no terminal, so nothing could hide the secret.
    #[error("standard input is no terminal")]
    NotTerminal,
    /// The user pressed Ctrl-C.
    #[error("the input was interrupted")]
    Interrupted,
    /// More followed the first line at once, as when a paste holds a line
    /// break, so the first line may be a part of the secret only.
    #[error("the input has more than one line")]
    MoreLines,
    /// The line is long enough that the terminal may have cut it.
    #[error("the line is longer than {LONGEST} bytes")]
    TooLong,
    /// The line is not valid Unicode.
    #[error("the line is not valid Unicode")]
    NotUnicode,
    /// The terminal cannot be set up, written or read.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Shows `prompt` on standard error and reads one line from the terminal
/// that is standard input, which shows nothing of it.
///
/// What was typed before the prompt is discarded. Ctrl-C ends the read
/// with an error rather than the process, whose end would leave the
/// terminal hiding its input. When this returns, however the read went,
/// the terminal is in its former mode and what was typed or pasted after
/// the line is discarded, so it does not reach the next program.
///
/// Returns the line without its line break; it is empty when the user
/// typed nothing or ended the input.
///
/// # Errors
///
/// Returns [`SecretInputError`]: standard input is no terminal, Ctrl-C was
/// pressed, more than one line was pasted, the line is too long or not
/// Unicode, or the terminal failed.
pub fn read_line(prompt: &str) -> Result<String, SecretInputError> {
    imp::read_line(&io::stdin(), &mut io::stderr(), prompt)
}

/// Returns `line` unless it is longer than [`LONGEST`].
fn whole(line: String) -> Result<String, SecretInputError> {
    if line.len() > LONGEST {
        return Err(SecretInputError::TooLong);
    }
    Ok(line)
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::{self, Read as _, Write};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd};

    use super::SecretInputError;

    /// How long the terminal stays silent after a line before the line
    /// counts as all there is, in tenths of a second.
    const QUIET: libc::cc_t = 2;

    /// The value of a control character that is switched off.
    const DISABLED: libc::cc_t = libc::_POSIX_VDISABLE;

    /// Reads one line from `terminal` after showing `prompt` on `screen`.
    pub(super) fn read_line(
        terminal: &impl AsFd,
        screen: &mut impl Write,
        prompt: &str,
    ) -> Result<String, SecretInputError> {
        let hidden = Hidden::new(terminal.as_fd())?;
        // Shown once the echo is off, so nothing typed at it appears.
        screen.write_all(prompt.as_bytes())?;
        screen.flush()?;
        let line = hidden.line();
        // The user's line break was not shown either. The answer counts
        // whether or not this one is.
        let _ = screen.write_all(b"\n");
        super::whole(String::from_utf8(line?).map_err(|_| SecretInputError::NotUnicode)?)
    }

    /// A terminal that shows no input until this is dropped.
    struct Hidden<'a> {
        terminal: BorrowedFd<'a>,
        former: libc::termios,
    }

    impl<'a> Hidden<'a> {
        fn new(terminal: BorrowedFd<'a>) -> Result<Self, SecretInputError> {
            let former = mode(terminal).map_err(|_| SecretInputError::NotTerminal)?;
            let hidden = Self { terminal, former };
            set_mode(terminal, libc::TCSAFLUSH, &hidden.by_line())?;
            Ok(hidden)
        }

        /// The mode that hands over whole lines and shows nothing. Ctrl-C
        /// ends a line in it instead of raising a signal.
        fn by_line(&self) -> libc::termios {
            let mut mode = self.former;
            mode.c_lflag |= libc::ICANON;
            mode.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ISIG);
            mode.c_cc[libc::VEOL] = self.former.c_cc[libc::VINTR];
            mode
        }

        /// Returns the bytes of one line without its line break.
        fn line(&self) -> Result<Vec<u8>, SecretInputError> {
            let interrupt = self.former.c_cc[libc::VINTR];
            let mut input = File::from(self.terminal.try_clone_to_owned()?);
            let mut line = Vec::new();
            loop {
                let count = read(&mut input, &mut line)?;
                if count > 0 && interrupt != DISABLED && line.last() == Some(&interrupt) {
                    return Err(SecretInputError::Interrupted);
                }
                if line.last() == Some(&b'\n') {
                    line.pop();
                    break;
                }
                if count == 0 {
                    break;
                }
            }
            if self.more(&mut input)? {
                return Err(SecretInputError::MoreLines);
            }
            Ok(line)
        }

        /// Whether anything but line breaks arrives before the terminal
        /// falls silent. Read byte by byte, because by lines the terminal
        /// holds back a last line that has no line break.
        fn more(&self, input: &mut File) -> io::Result<bool> {
            let mut by_byte = self.by_line();
            by_byte.c_lflag &= !libc::ICANON;
            by_byte.c_cc[libc::VMIN] = 0;
            by_byte.c_cc[libc::VTIME] = QUIET;
            set_mode(self.terminal, libc::TCSANOW, &by_byte)?;
            let mut rest = Vec::new();
            while read(input, &mut rest)? > 0 {}
            Ok(rest.iter().any(|byte| !matches!(byte, b'\n' | b'\r')))
        }
    }

    impl Drop for Hidden<'_> {
        fn drop(&mut self) {
            // A terminal that takes no mode any more is gone.
            let _ = set_mode(self.terminal, libc::TCSAFLUSH, &self.former);
        }
    }

    /// Appends what one read of `input` returns to `bytes` and returns how
    /// much that is.
    fn read(input: &mut File, bytes: &mut Vec<u8>) -> io::Result<usize> {
        let mut chunk = [0; 1024];
        loop {
            match input.read(&mut chunk) {
                Ok(count) => {
                    bytes.extend_from_slice(&chunk[..count]);
                    return Ok(count);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Returns the mode of `terminal`.
    #[allow(unsafe_code)]
    pub(super) fn mode(terminal: BorrowedFd<'_>) -> io::Result<libc::termios> {
        let mut mode = MaybeUninit::uninit();
        // SAFETY: the descriptor is open for the call, which writes one
        // structure into `mode`.
        if unsafe { libc::tcgetattr(terminal.as_raw_fd(), mode.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so it filled `mode`.
        Ok(unsafe { mode.assume_init() })
    }

    /// Gives `terminal` the mode `mode`, as `when` says: at once, or with
    /// the input nobody has read discarded.
    #[allow(unsafe_code)]
    fn set_mode(
        terminal: BorrowedFd<'_>,
        when: libc::c_int,
        mode: &libc::termios,
    ) -> io::Result<()> {
        loop {
            // SAFETY: the descriptor is open for the call, which reads one
            // structure that outlives it.
            if unsafe { libc::tcsetattr(terminal.as_raw_fd(), when, mode) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::io::{self, Write};
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        ERROR_OPERATION_ABORTED, ERROR_SUCCESS, GetLastError, HANDLE, SetLastError,
    };
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, FlushConsoleInputBuffer, GetConsoleMode,
        GetNumberOfConsoleInputEvents, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, ReadConsoleW,
        SetConsoleCtrlHandler, SetConsoleMode,
    };
    use windows_sys::core::BOOL;

    use super::SecretInputError;

    /// How long the console stays silent after a line before the line
    /// counts as all there is.
    const QUIET: Duration = Duration::from_millis(200);

    /// Reads one line from `console` after showing `prompt` on `screen`.
    pub(super) fn read_line(
        console: &impl AsRawHandle,
        screen: &mut impl Write,
        prompt: &str,
    ) -> Result<String, SecretInputError> {
        let hidden = Hidden::new(console.as_raw_handle())?;
        // Shown once the echo is off, so nothing typed at it appears.
        screen.write_all(prompt.as_bytes())?;
        screen.flush()?;
        let line = hidden.line();
        // The user's line break was not shown either. The answer counts
        // whether or not this one is.
        let _ = screen.write_all(b"\n");
        super::whole(String::from_utf16(&line?).map_err(|_| SecretInputError::NotUnicode)?)
    }

    /// A console that shows no input until this is dropped. Meanwhile
    /// Ctrl-C ends the read and not the process.
    struct Hidden {
        console: HANDLE,
        former: CONSOLE_MODE,
    }

    impl Hidden {
        #[allow(unsafe_code)]
        fn new(console: HANDLE) -> Result<Self, SecretInputError> {
            let former = mode(console).map_err(|_| SecretInputError::NotTerminal)?;
            let hidden = Self { console, former };
            // SAFETY: `outlive` is a function of this program, so it stays
            // valid until the drop takes it off the list.
            check(unsafe { SetConsoleCtrlHandler(Some(outlive), 1) })?;
            // SAFETY: the handle is a console's; the call takes no pointer.
            check(unsafe { FlushConsoleInputBuffer(console) })?;
            let by_line =
                (former | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT) & !ENABLE_ECHO_INPUT;
            // SAFETY: as above.
            check(unsafe { SetConsoleMode(console, by_line) })?;
            Ok(hidden)
        }

        /// Returns the UTF-16 units of one line without its line break.
        #[allow(unsafe_code)]
        fn line(&self) -> Result<Vec<u16>, SecretInputError> {
            let mut line = Vec::new();
            while line.last() != Some(&u16::from(b'\n')) {
                let mut chunk = [0_u16; 1024];
                let mut count = 0;
                // SAFETY: the call writes at most the 1024 units `chunk`
                // holds and one u32, both owned by this frame. The error
                // is cleared first because a read that Ctrl-C ends
                // succeeds and is told apart by it alone.
                let (read, ended) = unsafe {
                    SetLastError(ERROR_SUCCESS);
                    let read = ReadConsoleW(
                        self.console,
                        chunk.as_mut_ptr().cast(),
                        1024,
                        &raw mut count,
                        ptr::null(),
                    );
                    (read, GetLastError())
                };
                if ended == ERROR_OPERATION_ABORTED {
                    return Err(SecretInputError::Interrupted);
                }
                check(read)?;
                if count == 0 {
                    break;
                }
                line.extend(chunk.iter().take(count as usize));
            }
            while line.last().is_some_and(|unit| line_break(*unit)) {
                line.pop();
            }
            if self.more()? {
                return Err(SecretInputError::MoreLines);
            }
            Ok(line)
        }

        /// Whether a key other than Enter arrives before the console falls
        /// silent. Every key is taken from the console.
        #[allow(unsafe_code)]
        fn more(&self) -> io::Result<bool> {
            let mut found = false;
            loop {
                thread::sleep(QUIET);
                let mut waiting = 0;
                // SAFETY: the call writes one u32 owned by this frame.
                check(unsafe { GetNumberOfConsoleInputEvents(self.console, &raw mut waiting) })?;
                // The read below would wait for an event.
                if waiting == 0 {
                    return Ok(found);
                }
                let mut events = vec![INPUT_RECORD::default(); waiting as usize];
                // SAFETY: the call writes at most the `waiting` records
                // `events` holds and one u32 owned by this frame.
                check(unsafe {
                    ReadConsoleInputW(self.console, events.as_mut_ptr(), waiting, &raw mut waiting)
                })?;
                let mut typed = events
                    .iter()
                    .take(waiting as usize)
                    .filter_map(unit)
                    .peekable();
                // Released keys and mouse moves are no input.
                if typed.peek().is_none() {
                    return Ok(found);
                }
                found |= typed.any(|unit| !line_break(unit));
            }
        }
    }

    impl Drop for Hidden {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: the handle is a console's and the calls take no
            // pointer; `outlive` is a function of this program. A console
            // that refuses them is gone.
            unsafe {
                FlushConsoleInputBuffer(self.console);
                SetConsoleMode(self.console, self.former);
                SetConsoleCtrlHandler(Some(outlive), 0);
            }
        }
    }

    /// Tells the system that Ctrl-C and Ctrl-Break are dealt with, so it
    /// does not end the process; the read under way ends instead.
    #[allow(unsafe_code)]
    unsafe extern "system" fn outlive(event: u32) -> BOOL {
        BOOL::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }

    /// Returns the UTF-16 unit `event` types; `None` for a released key, a
    /// key without a character and an event of no key.
    #[allow(unsafe_code)]
    fn unit(event: &INPUT_RECORD) -> Option<u16> {
        if u32::from(event.EventType) != KEY_EVENT {
            return None;
        }
        // SAFETY: the type says that the record is a key's, and either
        // reading of a key's character is a plain number.
        let (down, unit) = unsafe {
            let key = event.Event.KeyEvent;
            (key.bKeyDown != 0, key.uChar.UnicodeChar)
        };
        (down && unit != 0).then_some(unit)
    }

    fn line_break(unit: u16) -> bool {
        unit == u16::from(b'\r') || unit == u16::from(b'\n')
    }

    /// Returns the input mode of `console`.
    #[allow(unsafe_code)]
    pub(super) fn mode(console: HANDLE) -> io::Result<CONSOLE_MODE> {
        let mut mode = 0;
        // SAFETY: the call writes one u32 owned by this frame, and refuses
        // a handle that is no console's.
        check(unsafe { GetConsoleMode(console, &raw mut mode) })?;
        Ok(mode)
    }

    /// Returns the system's error when `done`, what a call returned, says
    /// it failed.
    fn check(done: BOOL) -> io::Result<()> {
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{self, Read as _, Write};
    use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::ptr;

    use super::{LONGEST, SecretInputError, imp};

    /// The two ends of a pseudo-terminal.
    struct Pty {
        user: File,
        terminal: File,
    }

    impl Pty {
        #[allow(unsafe_code)]
        fn new() -> Self {
            let (mut user, mut terminal) = (-1, -1);
            // SAFETY: the call writes two descriptors into this frame; null
            // stands for no name, the default mode and the default size.
            let opened = unsafe {
                libc::openpty(
                    &raw mut user,
                    &raw mut terminal,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            assert_eq!(opened, 0, "{}", io::Error::last_os_error());
            // SAFETY: `openpty` returned both just now, so nothing else
            // owns them.
            unsafe {
                Self {
                    user: File::from(OwnedFd::from_raw_fd(user)),
                    terminal: File::from(OwnedFd::from_raw_fd(terminal)),
                }
            }
        }

        /// The parts of the terminal's mode a read changes.
        fn mode(&self) -> (libc::tcflag_t, Vec<libc::cc_t>) {
            let mode = imp::mode(self.terminal.as_fd()).unwrap();
            let watched = libc::ECHO | libc::ECHONL | libc::ISIG | libc::ICANON;
            (mode.c_lflag & watched, mode.c_cc.to_vec())
        }

        /// Reads a line while the user types `keys` at the prompt, checks
        /// that the prompt found the echo off, and that the read left the
        /// former mode and no input behind.
        fn read(&self, keys: &[u8]) -> Result<String, SecretInputError> {
            let former = self.mode();
            assert_ne!(former.0 & libc::ECHO, 0, "the terminal starts with echo");
            let mut user = User {
                pty: self,
                keys,
                echo_at_prompt: None,
            };
            let line = imp::read_line(&self.terminal, &mut user, "secret: ");
            assert_eq!(user.echo_at_prompt, Some(false));
            assert_eq!(self.mode(), former);
            assert_eq!(self.pending(), 0);
            line
        }

        /// How many bytes the terminal holds for the next program.
        #[allow(unsafe_code)]
        fn pending(&self) -> libc::c_int {
            let mut count = 0;
            // SAFETY: the call writes one int owned by this frame.
            let asked =
                unsafe { libc::ioctl(self.terminal.as_raw_fd(), libc::FIONREAD, &raw mut count) };
            assert_eq!(asked, 0);
            count
        }
    }

    /// A screen whose user types `keys` once the prompt appears.
    struct User<'a> {
        pty: &'a Pty,
        keys: &'a [u8],
        echo_at_prompt: Option<bool>,
    }

    impl Write for User<'_> {
        fn write(&mut self, shown: &[u8]) -> io::Result<usize> {
            if self.echo_at_prompt.is_none() {
                self.echo_at_prompt = Some(self.pty.mode().0 & libc::ECHO != 0);
                (&self.pty.user).write_all(self.keys)?;
            }
            Ok(shown.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_line_is_read_with_the_echo_off() {
        let pty = Pty::new();
        assert_eq!(pty.read(b"made-up secret\n").unwrap(), "made-up secret");
        // The line break of the paste, then the user's own Enter.
        assert_eq!(pty.read(b"made-up\n\n").unwrap(), "made-up");
        assert_eq!(pty.read(b"\n").unwrap(), "");
        // Ctrl-D ends the input.
        assert_eq!(pty.read(b"\x04").unwrap(), "");
    }

    #[test]
    fn what_was_typed_before_the_prompt_is_discarded() {
        let pty = Pty::new();
        (&pty.user).write_all(b"early\n").unwrap();
        // The system hands the bytes over a moment later.
        while pty.pending() == 0 {
            std::thread::yield_now();
        }
        // A terminal shows the echo. On macOS the change of mode waits until
        // it has.
        let mut shown = [0];
        while shown != *b"\n" {
            (&pty.user).read_exact(&mut shown).unwrap();
        }
        assert_eq!(pty.read(b"made-up\n").unwrap(), "made-up");
    }

    #[test]
    fn a_second_line_is_refused_and_discarded_with_or_without_its_line_break() {
        let pty = Pty::new();
        for keys in [
            &b"first\nsecond"[..],
            b"first\nsecond\nthird\n",
            b"\nsecond",
        ] {
            let error = pty.read(keys).unwrap_err();
            assert!(matches!(error, SecretInputError::MoreLines), "{error:?}");
        }
    }

    #[test]
    fn control_c_ends_the_read_and_restores_the_mode() {
        let pty = Pty::new();
        for keys in [&b"\x03"[..], b"made-up\x03"] {
            let error = pty.read(keys).unwrap_err();
            assert!(matches!(error, SecretInputError::Interrupted), "{error:?}");
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn a_read_that_fails_restores_the_mode() {
        let pty = Pty::new();
        // SAFETY: the calls read and set the flags of an open descriptor
        // and take no pointer.
        unsafe {
            let fd = pty.terminal.as_raw_fd();
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        }
        // With no line there, a read that may not wait fails.
        let error = pty.read(b"").unwrap_err();
        assert!(
            matches!(&error, SecretInputError::Io(error) if error.kind() == io::ErrorKind::WouldBlock),
            "{error:?}"
        );
    }

    #[test]
    fn a_line_that_is_not_unicode_is_refused_and_restores_the_mode() {
        let error = Pty::new().read(b"\xff\n").unwrap_err();
        assert!(matches!(error, SecretInputError::NotUnicode), "{error:?}");
    }

    #[test]
    fn a_line_the_terminal_may_have_cut_is_refused() {
        let pty = Pty::new();
        let line = "m".repeat(LONGEST);
        assert_eq!(pty.read(format!("{line}\n").as_bytes()).unwrap(), line);
        let error = pty.read(format!("{line}m\n").as_bytes()).unwrap_err();
        assert!(matches!(error, SecretInputError::TooLong), "{error:?}");
    }

    #[test]
    fn a_pipe_is_no_terminal_and_gets_no_prompt() {
        let (reader, _writer) = io::pipe().unwrap();
        let mut screen = Vec::new();
        let error = imp::read_line(&reader, &mut screen, "secret: ").unwrap_err();
        assert!(matches!(error, SecretInputError::NotTerminal), "{error:?}");
        assert!(screen.is_empty());
    }
}

#[cfg(windows)]
#[cfg(test)]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::System::Console::{
        AllocConsole, ENABLE_ECHO_INPUT, FreeConsole, GetNumberOfConsoleInputEvents, INPUT_RECORD,
        INPUT_RECORD_0, KEY_EVENT, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, WriteConsoleInputW,
    };

    use super::{SecretInputError, imp};

    /// A screen whose user types `keys` once the prompt appears.
    struct User<'a> {
        console: &'a File,
        keys: &'a str,
        echo_at_prompt: Option<bool>,
    }

    impl Write for User<'_> {
        fn write(&mut self, shown: &[u8]) -> io::Result<usize> {
            if self.echo_at_prompt.is_none() {
                let mode = imp::mode(self.console.as_raw_handle())?;
                self.echo_at_prompt = Some(mode & ENABLE_ECHO_INPUT != 0);
                press(self.console, self.keys);
            }
            Ok(shown.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Presses and releases the key of each character of `keys`.
    #[allow(unsafe_code)]
    fn press(console: &File, keys: &str) {
        let events: Vec<INPUT_RECORD> = keys
            .encode_utf16()
            .flat_map(|unit| [(unit, 1), (unit, 0)])
            .map(|(unit, down)| INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: 0,
                        wVirtualScanCode: 0,
                        uChar: KEY_EVENT_RECORD_0 { UnicodeChar: unit },
                        dwControlKeyState: 0,
                    },
                },
            })
            .collect();
        let mut written = 0;
        // SAFETY: the call reads the records of `events` and writes one u32
        // owned by this frame.
        let done = unsafe {
            WriteConsoleInputW(
                console.as_raw_handle(),
                events.as_ptr(),
                events.len() as u32,
                &raw mut written,
            )
        };
        assert_ne!(done, 0, "{}", io::Error::last_os_error());
    }

    /// One test, because a process has one console.
    #[test]
    #[allow(unsafe_code)]
    fn a_line_is_read_with_the_echo_off_and_the_mode_is_restored() {
        // SAFETY: the calls take no argument. The test leaves the console
        // it may share with its parent and gets one of its own.
        let made = unsafe {
            FreeConsole();
            AllocConsole()
        };
        assert_ne!(made, 0, "{}", io::Error::last_os_error());
        let console = OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .unwrap();
        let former = imp::mode(console.as_raw_handle()).unwrap();
        assert_ne!(former & ENABLE_ECHO_INPUT, 0);
        for (keys, expected) in [
            ("made-up secret\r", Some("made-up secret")),
            ("made-up\r\r", Some("made-up")),
            ("\r", Some("")),
            ("first\rsecond", None),
            ("first\rsecond\r", None),
        ] {
            let mut user = User {
                console: &console,
                keys,
                echo_at_prompt: None,
            };
            let line = imp::read_line(&console, &mut user, "secret: ");
            assert_eq!(user.echo_at_prompt, Some(false), "{keys:?}");
            assert_eq!(imp::mode(console.as_raw_handle()).unwrap(), former);
            let mut waiting = 0;
            // SAFETY: the call writes one u32 owned by this frame.
            unsafe { GetNumberOfConsoleInputEvents(console.as_raw_handle(), &raw mut waiting) };
            assert_eq!(waiting, 0, "{keys:?}");
            if let Some(expected) = expected {
                assert_eq!(line.unwrap(), expected);
            } else {
                let error = line.unwrap_err();
                assert!(matches!(error, SecretInputError::MoreLines), "{error:?}");
            }
        }
    }

    #[test]
    fn a_pipe_is_no_terminal_and_gets_no_prompt() {
        let (reader, _writer) = io::pipe().unwrap();
        let mut screen = Vec::new();
        let error = imp::read_line(&reader, &mut screen, "secret: ").unwrap_err();
        assert!(matches!(error, SecretInputError::NotTerminal), "{error:?}");
        assert!(screen.is_empty());
    }
}
