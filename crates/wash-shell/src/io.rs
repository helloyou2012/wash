//! I/O targets used by the shell so that redirections, pipelines, command
//! substitution and capture work uniformly for builtins and external
//! processes.

use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::sync::{Arc, Mutex};

/// Shared cursor over in-memory input. Clones of an `InTarget::Data` share
/// the same buffer position (just as duplicated file descriptors share a
/// file offset), so restoring a saved IO set does not rewind consumed input.
#[derive(Debug)]
pub struct DataBuf {
    pub data: Vec<u8>,
    pub pos: usize,
}

/// Standard input source.
#[derive(Debug)]
pub enum InTarget {
    /// Process stdin.
    Inherit,
    File(File),
    Pipe(PipeReader),
    /// In-memory data with a shared read cursor.
    Data(Arc<Mutex<DataBuf>>),
    Null,
}

impl Clone for InTarget {
    fn clone(&self) -> Self {
        match self {
            InTarget::Inherit => InTarget::Inherit,
            InTarget::File(f) => match f.try_clone() {
                Ok(c) => InTarget::File(c),
                Err(_) => InTarget::Null,
            },
            InTarget::Pipe(r) => match r.try_clone() {
                Ok(c) => InTarget::Pipe(c),
                Err(_) => InTarget::Null,
            },
            InTarget::Data(buf) => InTarget::Data(Arc::clone(buf)),
            InTarget::Null => InTarget::Null,
        }
    }
}

impl InTarget {
    pub fn data(bytes: impl Into<Vec<u8>>) -> Self {
        InTarget::Data(Arc::new(Mutex::new(DataBuf {
            data: bytes.into(),
            pos: 0,
        })))
    }

    /// Read one byte (used by `read`, which peeks until delimiter).
    fn read_one_raw(&mut self) -> io::Result<Option<u8>> {
        let mut b = [0u8; 1];
        let n = match self {
            InTarget::Inherit => io::stdin().read(&mut b)?,
            InTarget::File(f) => f.read(&mut b)?,
            InTarget::Pipe(p) => p.read(&mut b)?,
            InTarget::Data(buf) => {
                let mut buf = buf.lock().unwrap();
                if buf.pos >= buf.data.len() {
                    0
                } else {
                    b[0] = buf.data[buf.pos];
                    buf.pos += 1;
                    1
                }
            }
            InTarget::Null => 0,
        };
        Ok(if n == 0 { None } else { Some(b[0]) })
    }

    /// Read bytes up to and including `delim` (or EOF). Returns an empty
    /// vector at EOF.
    pub fn read_until(&mut self, delim: u8) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            match self.read_one_raw()? {
                None => break,
                Some(b) => {
                    out.push(b);
                    if b == delim {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Read up to `n` bytes or until `delim` (inclusive). An empty vector at EOF.
    pub fn read_until_n(&mut self, delim: u8, n: Option<usize>) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            if let Some(limit) = n {
                if out.len() >= limit {
                    break;
                }
            }
            match self.read_one_raw()? {
                None => break,
                Some(b) => {
                    out.push(b);
                    if b == delim {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }


    /// Read up to `buf.len()` bytes from the current position, advancing the
    /// cursor. Used by adapters that present a shell input target as
    /// `std::io::Read` (for example the in-process tool bridge).
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self {
            InTarget::Inherit => io::stdin().read(buf),
            InTarget::File(f) => f.read(buf),
            InTarget::Pipe(p) => p.read(buf),
            InTarget::Data(shared) => {
                let mut d = shared.lock().unwrap();
                let n = (d.data.len() - d.pos).min(buf.len());
                buf[..n].copy_from_slice(&d.data[d.pos..d.pos + n]);
                d.pos += n;
                Ok(n)
            }
            InTarget::Null => Ok(0),
        }
    }

    pub fn read_all_bytes(&mut self) -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        match self {
            InTarget::Inherit => {
                io::stdin().read_to_end(&mut buf)?;
            }
            InTarget::File(f) => {
                f.read_to_end(&mut buf)?;
            }
            InTarget::Pipe(p) => {
                p.read_to_end(&mut buf)?;
            }
            InTarget::Data(shared) => {
                let mut d = shared.lock().unwrap();
                buf.extend_from_slice(&d.data[d.pos..]);
                d.pos = d.data.len();
            }
            InTarget::Null => {}
        }
        Ok(buf)
    }

    /// Read a whole line as UTF-8 (lossy), including the newline. `None` at EOF.
    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        let bytes = self.read_until(b'\n')?;
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    pub fn is_tty(&self) -> bool {
        match self {
            InTarget::Inherit => {
                #[cfg(unix)]
                {
                    unsafe { libc::isatty(0) == 1 }
                }
                #[cfg(windows)]
                {
                    handle_is_console(windows_sys::Win32::System::Console::STD_INPUT_HANDLE)
                }
                #[cfg(not(any(unix, windows)))]
                {
                    false
                }
            }
            _ => false,
        }
    }
}

impl Read for InTarget {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut n = 0;
        while n < buf.len() {
            match self.read_one_raw()? {
                Some(b) => {
                    buf[n] = b;
                    n += 1;
                }
                None => break,
            }
        }
        Ok(n)
    }
}

/// Standard output / error destination.
#[derive(Debug)]
pub enum OutTarget {
    Stdout,
    Stderr,
    File(File),
    Pipe(PipeWriter),
    Capture(Arc<Mutex<Vec<u8>>>),
    Null,
}

impl Clone for OutTarget {
    fn clone(&self) -> Self {
        match self {
            OutTarget::Stdout => OutTarget::Stdout,
            OutTarget::Stderr => OutTarget::Stderr,
            OutTarget::File(f) => match f.try_clone() {
                Ok(c) => OutTarget::File(c),
                Err(_) => OutTarget::Null,
            },
            OutTarget::Pipe(w) => match w.try_clone() {
                Ok(c) => OutTarget::Pipe(c),
                Err(_) => OutTarget::Null,
            },
            OutTarget::Capture(b) => OutTarget::Capture(Arc::clone(b)),
            OutTarget::Null => OutTarget::Null,
        }
    }
}

impl OutTarget {
    pub fn capture_buffer() -> Arc<Mutex<Vec<u8>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    pub fn capture() -> (OutTarget, Arc<Mutex<Vec<u8>>>) {
        let buf = Self::capture_buffer();
        (OutTarget::Capture(Arc::clone(&buf)), buf)
    }

    /// Write bytes, ignoring broken-pipe errors (the shell treats SIGPIPE-like
    /// failures on builtin output as non-fatal).
    pub fn write_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            OutTarget::Stdout => {
                let stdout = io::stdout();
                let mut lock = stdout.lock();
                match lock.write_all(data).and_then(|_| lock.flush()) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    Err(e) => Err(e),
                }
            }
            OutTarget::Stderr => {
                let stderr = io::stderr();
                let mut lock = stderr.lock();
                match lock.write_all(data).and_then(|_| lock.flush()) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    Err(e) => Err(e),
                }
            }
            OutTarget::File(f) => match f.write_all(data) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                Err(e) => Err(e),
            },
            OutTarget::Pipe(p) => match p.write_all(data) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                Err(e) => Err(e),
            },
            OutTarget::Capture(buf) => {
                buf.lock().unwrap().extend_from_slice(data);
                Ok(())
            }
            OutTarget::Null => Ok(()),
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        match self {
            OutTarget::Stdout => io::stdout().flush(),
            OutTarget::Stderr => io::stderr().flush(),
            OutTarget::File(f) => f.flush(),
            OutTarget::Pipe(p) => p.flush(),
            OutTarget::Capture(_) | OutTarget::Null => Ok(()),
        }
    }

    pub fn is_tty(&self) -> bool {
        match self {
            OutTarget::Stdout => {
                #[cfg(unix)]
                {
                    unsafe { libc::isatty(1) == 1 }
                }
                #[cfg(windows)]
                {
                    handle_is_console(windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE)
                }
                #[cfg(not(any(unix, windows)))]
                {
                    false
                }
            }
            OutTarget::Stderr => {
                #[cfg(unix)]
                {
                    unsafe { libc::isatty(2) == 1 }
                }
                #[cfg(windows)]
                {
                    handle_is_console(windows_sys::Win32::System::Console::STD_ERROR_HANDLE)
                }
                #[cfg(not(any(unix, windows)))]
                {
                    false
                }
            }
            _ => false,
        }
    }
}

/// Whether the given standard handle refers to a real console (ConPTY or a
/// classic console window) rather than a pipe or file.
#[cfg(windows)]
fn handle_is_console(std_id: u32) -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle};
    // SAFETY: GetStdHandle has no preconditions; GetConsoleMode reads/writes
    // only the local `mode` out parameter.
    unsafe {
        let handle = GetStdHandle(std_id);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode: u32 = 0;
        GetConsoleMode(handle, &mut mode) != 0
    }
}

/// Enable virtual-terminal processing on the process's stdout/stderr console
/// handles so ANSI escape sequences written by the shell (including the
/// `clear` builtin) are interpreted by Windows consoles and ConPTY.
#[cfg(windows)]
pub(crate) fn enable_virtual_terminal_processing() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };
    for std_id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle has no preconditions; GetConsoleMode /
        // SetConsoleMode only access the local `mode` value and the handle.
        unsafe {
            let handle = GetStdHandle(std_id);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut mode: u32 = 0;
            if GetConsoleMode(handle, &mut mode) != 0 {
                let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

/// The three standard streams of a shell execution context.
#[derive(Debug, Clone)]
pub struct IoSet {
    pub stdin: InTarget,
    pub stdout: OutTarget,
    pub stderr: OutTarget,
}

impl Default for IoSet {
    fn default() -> Self {
        Self {
            stdin: InTarget::Inherit,
            stdout: OutTarget::Stdout,
            stderr: OutTarget::Stderr,
        }
    }
}

impl Write for OutTarget {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_bytes(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        OutTarget::flush(self)
    }
}
