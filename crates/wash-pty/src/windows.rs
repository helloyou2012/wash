//! Windows ConPTY backend built directly on the Win32 API.
//!
//! Call chain for a session:
//!
//! 1. `CreatePipe` twice: one pair for input (conin) and one for output
//!    (conout).
//! 2. `CreatePseudoConsole` with the ConPTY ends of both pipes; the parent
//!    keeps the host ends.
//! 3. `CreateProcessW` with `EXTENDED_STARTUPINFO_PRESENT` and a
//!    `STARTUPINFOEXW` whose attribute list carries
//!    `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`.
//! 4. A job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` contains the
//!    child and every descendant.
//! 5. A reader thread blocks in `ReadFile` on the conout host end and feeds
//!    the event hub; a waiter thread waits on the root process, then
//!    terminates the job, closes the pseudo console (which breaks the conout
//!    pipe and synchronously drains it), and records the exit code.
//!
//! The pseudo console handle is closed exactly once, through [`HpcCell`];
//! every other handle has a single owner ([`Platform`]) and is closed after
//! the worker threads have been joined.

use std::ffi::{c_void, OsStr, OsString};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_BROKEN_PIPE, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

use crate::config::PtyConfig;
use crate::error::PtyError;
use crate::event::Emitter;

const INFINITE: u32 = u32::MAX;
const ERROR_HANDLE_EOF: u32 = 38;

/// Wrapper making a raw Win32 handle `Send + Sync`. Lifetime is managed by
/// [`Platform`] and the worker threads; handles are never closed through this
/// wrapper.
#[derive(Clone, Copy)]
struct RawHandle(HANDLE);

// SAFETY: Win32 handles are kernel object references that may be used from
// any thread. The wrapper does not implement Drop, so copying it cannot cause
// a double close.
unsafe impl Send for RawHandle {}
unsafe impl Sync for RawHandle {}

/// Exit status holder shared between the waiter and reader threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitStatus {
    Pending,
    Done(Option<i32>),
}

struct ExitState {
    status: Mutex<WaitStatus>,
    cv: Condvar,
}

impl ExitState {
    fn new() -> Self {
        Self {
            status: Mutex::new(WaitStatus::Pending),
            cv: Condvar::new(),
        }
    }

    fn set(&self, code: Option<i32>) {
        let mut guard = self.status.lock();
        if matches!(*guard, WaitStatus::Pending) {
            *guard = WaitStatus::Done(code);
            self.cv.notify_all();
        }
    }

    fn get(&self) -> Option<Option<i32>> {
        match *self.status.lock() {
            WaitStatus::Pending => None,
            WaitStatus::Done(code) => Some(code),
        }
    }

    fn wait_for(&self, timeout: std::time::Duration) -> Option<Option<i32>> {
        let mut guard = self.status.lock();
        match *guard {
            WaitStatus::Pending => {}
            WaitStatus::Done(code) => return Some(code),
        }
        let _ = self.cv.wait_for(&mut guard, timeout);
        match *guard {
            WaitStatus::Pending => None,
            WaitStatus::Done(code) => Some(code),
        }
    }
}

/// Owns the pseudo console handle and guarantees `ClosePseudoConsole` is
/// called exactly once. `ClosePseudoConsole` drains and closes the conout
/// pipe and closes the conin pipe, so it must run before the reader can see
/// EOF and before the session's drop finishes.
struct HpcCell {
    hpc: Mutex<Option<HPCON>>,
}

impl HpcCell {
    fn new(hpc: HPCON) -> Self {
        Self {
            hpc: Mutex::new(Some(hpc)),
        }
    }

    fn close(&self) {
        let taken = self.hpc.lock().take();
        if let Some(hpc) = taken {
            // SAFETY: `hpc` came from a successful CreatePseudoConsole and is
            // closed exactly once because it was taken out of the Option.
            unsafe { ClosePseudoConsole(hpc) };
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let coord = COORD {
            X: cols.max(1).min(i16::MAX as u16) as i16,
            Y: rows.max(1).min(i16::MAX as u16) as i16,
        };
        let guard = self.hpc.lock();
        let Some(hpc) = *guard else {
            return Err(PtyError::new("pseudo console is closed"));
        };
        // SAFETY: the handle is valid while the mutex is held and has not
        // been closed yet.
        let hr = unsafe { ResizePseudoConsole(hpc, coord) };
        if hr >= 0 {
            Ok(())
        } else {
            Err(PtyError::new(format!(
                "ResizePseudoConsole failed: HRESULT 0x{:08X}",
                hr as u32
            )))
        }
    }
}

impl Drop for HpcCell {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct Platform {
    pid: u32,
    process: RawHandle,
    job: RawHandle,
    hpc: Arc<HpcCell>,
    /// Serializes WriteFile calls; the handle itself is closed in `Drop`.
    input: Mutex<RawHandle>,
    emitter: Arc<Emitter>,
    shutdown: Arc<AtomicBool>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Platform {
    pub(crate) fn spawn(config: PtyConfig, emitter: Arc<Emitter>) -> Result<Self, PtyError> {
        let config = config.normalized();

        // ---- 1. Pipes -----------------------------------------------------
        let (pty_in_read, host_in_write) = create_pipe("conin")?;
        let (host_out_read, pty_out_write) = match create_pipe("conout") {
            Ok(pair) => pair,
            Err(e) => {
                close_handle(pty_in_read.0);
                close_handle(host_in_write.0);
                return Err(e);
            }
        };

        // ---- 2. Pseudo console -------------------------------------------
        let size = COORD {
            X: config.cols.min(i16::MAX as u16) as i16,
            Y: config.rows.min(i16::MAX as u16) as i16,
        };
        let mut hpc: HPCON = 0;
        // SAFETY: valid pipe handles and a valid out pointer.
        let hr = unsafe { CreatePseudoConsole(size, pty_in_read.0, pty_out_write.0, 0, &mut hpc) };
        if hr < 0 {
            let err = last_error();
            close_handle(pty_in_read.0);
            close_handle(host_in_write.0);
            close_handle(host_out_read.0);
            close_handle(pty_out_write.0);
            return Err(PtyError::new(format!(
                "CreatePseudoConsole failed: HRESULT 0x{:08X} (Windows error {})",
                hr as u32, err
            )));
        }
        let hpc_cell = Arc::new(HpcCell::new(hpc));

        // Launch the child with PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE. The PTY
        // ends of the pipes are closed once CreateProcessW has returned, as
        // in Microsoft's reference sequence for ConPTY.
        let spawned = spawn_child(&config, &hpc_cell);
        close_handle(pty_in_read.0);
        close_handle(pty_out_write.0);
        let (process, pid) = match spawned {
            Ok(v) => v,
            Err(e) => {
                hpc_cell.close();
                close_handle(host_in_write.0);
                close_handle(host_out_read.0);
                return Err(e);
            }
        };

        // ---- 3. Job object -----------------------------------------------
        let job = match create_kill_on_close_job() {
            Some(job) => {
                // Failure to assign (e.g. an enclosing job that forbids
                // nesting on older Windows) must not fail the spawn.
                // SAFETY: both handles are valid.
                let _ = unsafe { AssignProcessToJobObject(job.0, process.0) };
                job
            }
            None => RawHandle(std::ptr::null_mut()),
        };

        // ---- 4. Worker threads -------------------------------------------
        let exit_state = Arc::new(ExitState::new());
        let shutdown = Arc::new(AtomicBool::new(false));

        let waiter = {
            let exit_state = exit_state.clone();
            let emitter = emitter.clone();
            let hpc_cell = hpc_cell.clone();
            thread::Builder::new()
                .name("wash-pty-waiter".into())
                .spawn(move || waiter_loop(process, job, hpc_cell, exit_state, emitter))
        };
        let waiter = match waiter {
            Ok(handle) => handle,
            Err(e) => {
                terminate_process_and_job(process, job);
                hpc_cell.close();
                close_handle(host_in_write.0);
                close_handle(host_out_read.0);
                close_handle(process.0);
                close_handle(job.0);
                return Err(PtyError::new(format!(
                    "failed to start waiter thread: {}",
                    e
                )));
            }
        };

        let reader = {
            let emitter = emitter.clone();
            let exit_state = exit_state.clone();
            let shutdown = shutdown.clone();
            thread::Builder::new()
                .name("wash-pty-reader".into())
                .spawn(move || reader_loop(host_out_read, emitter, exit_state, shutdown))
        };
        let reader = match reader {
            Ok(handle) => handle,
            Err(e) => {
                terminate_process_and_job(process, job);
                hpc_cell.close();
                let _ = waiter.join();
                close_handle(host_out_read.0);
                close_handle(host_in_write.0);
                close_handle(process.0);
                close_handle(job.0);
                return Err(PtyError::new(format!(
                    "failed to start reader thread: {}",
                    e
                )));
            }
        };

        Ok(Self {
            pid,
            process,
            job,
            hpc: hpc_cell,
            input: Mutex::new(host_in_write),
            emitter,
            shutdown,
            threads: Mutex::new(vec![reader, waiter]),
        })
    }

    pub(crate) fn write(&self, bytes: &[u8]) -> Result<(), PtyError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let guard = self.input.lock();
        let handle = guard.0;
        let mut offset = 0usize;
        while offset < bytes.len() {
            let remaining = &bytes[offset..];
            let chunk_len = remaining.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;
            // SAFETY: `handle` is the open conin write end; buffer is valid
            // for `chunk_len` bytes.
            let ok = unsafe {
                WriteFile(
                    handle,
                    remaining.as_ptr(),
                    chunk_len,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(PtyError::new(format!(
                    "failed to write to pty: Windows error {}",
                    last_error()
                )));
            }
            if written == 0 {
                return Err(PtyError::new("write to pty made no progress"));
            }
            offset += written as usize;
        }
        Ok(())
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.hpc.resize(cols, rows)
    }

    pub(crate) fn kill(&self) -> Result<(), PtyError> {
        if self.emitter.is_exited() {
            return Ok(());
        }
        self.shutdown.store(true, Ordering::Release);
        if terminate_process_and_job(self.process, self.job) || self.emitter.is_exited() {
            Ok(())
        } else {
            Err(PtyError::new(format!(
                "failed to terminate pty process: Windows error {}",
                last_error()
            )))
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn terminate(&self) {
        let _ = self.kill();
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        // Make sure the root process is dead so the waiter unblocks.
        self.shutdown.store(true, Ordering::Release);
        let _ = terminate_process_and_job(self.process, self.job);

        // Join the workers before closing handles they still use.
        let handles = std::mem::take(&mut *self.threads.lock());
        for handle in handles {
            let _ = handle.join();
        }

        // Close the pseudo console (if the waiter did not already) and then
        // every handle this struct owns.
        self.hpc.close();
        close_handle(self.input.lock().0);
        close_handle(self.process.0);
        close_handle(self.job.0);
    }
}

fn create_pipe(which: &str) -> Result<(RawHandle, RawHandle), PtyError> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    // SAFETY: both out pointers are valid; NULL attributes means the handles
    // are not inheritable, which is what ConPTY wants.
    let ok = unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) };
    if ok == 0 {
        return Err(PtyError::new(format!(
            "CreatePipe({}) failed: Windows error {}",
            which,
            last_error()
        )));
    }
    Ok((RawHandle(read), RawHandle(write)))
}

fn close_handle(handle: HANDLE) {
    if !handle.is_null() {
        // SAFETY: caller transfers ownership of a valid handle exactly once.
        unsafe {
            CloseHandle(handle);
        }
    }
}

fn last_error() -> u32 {
    // SAFETY: GetLastError has no preconditions.
    unsafe { GetLastError() }
}

fn terminate_process_and_job(process: RawHandle, job: RawHandle) -> bool {
    let mut ok = false;
    if !job.0.is_null() {
        // SAFETY: job is a valid job handle for the lifetime of Platform.
        if unsafe { TerminateJobObject(job.0, 1) } != 0 {
            ok = true;
        }
    }
    if !process.0.is_null() {
        // SAFETY: process is a valid process handle for the lifetime of
        // Platform.
        if unsafe { TerminateProcess(process.0, 1) } != 0 {
            ok = true;
        }
    }
    ok
}

fn create_kill_on_close_job() -> Option<RawHandle> {
    // SAFETY: no attributes and no name.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return None;
    }
    // SAFETY: plain C struct; all-zero is a valid initial state.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: info is valid and correctly sized for the class used.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        close_handle(job);
        return None;
    }
    Some(RawHandle(job))
}

/// Owns the allocated process-thread attribute list and deletes it on drop.
struct AttrList {
    // `Vec<usize>` guarantees pointer alignment required by the API.
    _storage: Vec<usize>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    initialized: bool,
}

impl AttrList {
    fn new(console: HPCON) -> Result<Self, PtyError> {
        let mut size: usize = 0;
        // SAFETY: first call queries the required size; it is expected to fail
        // with ERROR_INSUFFICIENT_BUFFER.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(PtyError::new(format!(
                "InitializeProcThreadAttributeList(size query) failed: Windows error {}",
                last_error()
            )));
        }
        let words = size.div_ceil(size_of::<usize>());
        let mut storage = vec![0usize; words];
        let list = storage.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        // SAFETY: buffer is aligned and at least `size` bytes long.
        let ok = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) };
        if ok == 0 {
            return Err(PtyError::new(format!(
                "InitializeProcThreadAttributeList failed: Windows error {}",
                last_error()
            )));
        }
        // The list is initialized from here on and must be deleted even if
        // UpdateProcThreadAttribute fails, so Drop handles it.
        let this = Self {
            _storage: storage,
            list,
            initialized: true,
        };
        // SAFETY: list is initialized; passing the console handle by value as
        // documented for PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                this.list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as usize as *const c_void,
                size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            let err = last_error();
            return Err(PtyError::new(format!(
                "UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE) failed: Windows error {}",
                err
            )));
        }
        Ok(this)
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: list was successfully initialized by this struct.
            unsafe { DeleteProcThreadAttributeList(self.list) };
        }
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_wide().collect();
    v.push(0);
    v
}

/// Quote one argument for `CreateProcessW` / `CommandLineToArgvW`.
fn quote_arg_wide(arg: &OsStr) -> Vec<u16> {
    let units: Vec<u16> = arg.encode_wide().collect();
    let needs_quotes = units.is_empty()
        || units.iter().any(|&u| {
            u == b' ' as u16
                || u == b'\t' as u16
                || u == b'"' as u16
                || u == b'\n' as u16
                || u == b'\r' as u16
        });
    if !needs_quotes {
        return units;
    }
    let mut out = Vec::with_capacity(units.len() + 2);
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for u in units {
        if u == b'\\' as u16 {
            backslashes += 1;
        } else if u == b'"' as u16 {
            for _ in 0..backslashes * 2 + 1 {
                out.push(b'\\' as u16);
            }
            out.push(u);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(b'\\' as u16);
            }
            backslashes = 0;
            out.push(u);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push(b'\\' as u16);
    }
    out.push(b'"' as u16);
    out
}

/// Build the UTF-16 command line (program + args), NUL-terminated.
fn build_command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
    let mut out = quote_arg_wide(program);
    for arg in args {
        out.push(b' ' as u16);
        out.extend(quote_arg_wide(arg));
    }
    out.push(0);
    out
}

/// Build a sorted, NUL-separated, double-NUL-terminated environment block.
fn build_env_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    use std::collections::BTreeMap;
    let mut map: BTreeMap<String, Vec<u16>> = BTreeMap::new();
    for (key, value) in env {
        let sort_key = key.to_string_lossy().to_uppercase();
        let mut entry: Vec<u16> = key.encode_wide().collect();
        entry.push(b'=' as u16);
        entry.extend(value.encode_wide());
        // Later duplicates win, matching SetEnvironmentVariable semantics.
        map.insert(sort_key, entry);
    }
    let mut block = Vec::new();
    for entry in map.values() {
        block.extend_from_slice(entry);
        block.push(0);
    }
    // Terminating block: one NUL closes the last string, a second NUL ends
    // the block. For an empty environment this yields two NULs.
    block.push(0);
    block
}

fn spawn_child(config: &PtyConfig, hpc: &HpcCell) -> Result<(RawHandle, u32), PtyError> {
    let console = {
        let guard = hpc.hpc.lock();
        match *guard {
            Some(h) => h,
            None => return Err(PtyError::new("pseudo console is closed")),
        }
    };
    let attr_list = AttrList::new(console)?;

    let mut command_line = build_command_line(&config.program, &config.args);

    let env_block = config.env.as_ref().map(|env| build_env_block(env));
    let cwd_wide = config.cwd.as_ref().map(|p| to_wide_null(p.as_os_str()));

    // SAFETY: plain C structs, zero-initialized as required by the API.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Keep the child from inheriting the parent's standard handles (and
    // console); the ConPTY attribute supplies its own console handles.
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.lpAttributeList = attr_list.list;

    // SAFETY: plain C struct, zero-initialized.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let mut flags: u32 = EXTENDED_STARTUPINFO_PRESENT;
    let env_ptr: *const c_void = match &env_block {
        Some(block) => {
            flags |= CREATE_UNICODE_ENVIRONMENT;
            block.as_ptr() as *const c_void
        }
        None => std::ptr::null(),
    };
    let cwd_ptr = match &cwd_wide {
        Some(wide) => wide.as_ptr(),
        None => std::ptr::null(),
    };

    // lpApplicationName = NULL: CreateProcessW searches the usual locations
    // and takes argv[0] (the quoted program) from the command line.
    // SAFETY: all pointers are valid for the duration of the call; the
    // attribute list stays alive (owned by `attr_list`) until after return.
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0, // bInheritHandles = FALSE (ConPTY passes handles internally)
            flags,
            env_ptr,
            cwd_ptr,
            &si as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut pi,
        )
    };
    if ok == 0 {
        let err = last_error();
        return Err(PtyError::new(format!(
            "CreateProcessW failed for '{}': Windows error {}",
            config.program.to_string_lossy(),
            err
        )));
    }

    // The thread handle is not needed; the process handle is kept.
    close_handle(pi.hThread);
    Ok((RawHandle(pi.hProcess), pi.dwProcessId))
}

fn waiter_loop(
    process: RawHandle,
    job: RawHandle,
    hpc: Arc<HpcCell>,
    exit_state: Arc<ExitState>,
    emitter: Arc<Emitter>,
) {
    // SAFETY: process is a valid process handle until Platform::drop joins us.
    let _wait = unsafe { WaitForSingleObject(process.0, INFINITE) };
    let mut raw_code: u32 = 0;
    // SAFETY: valid process handle and out pointer.
    let got = unsafe { GetExitCodeProcess(process.0, &mut raw_code) };
    let code = if got != 0 {
        Some(raw_code as i32)
    } else {
        None
    };

    // Root process exited: terminate every descendant in the job and close
    // the pseudo console so the conout pipe breaks and the reader drains to
    // EOF. ClosePseudoConsole is synchronous; the reader thread is draining
    // concurrently, so this cannot deadlock.
    if !job.0.is_null() {
        // SAFETY: valid job handle; the process itself has already exited.
        let _ = unsafe { TerminateJobObject(job.0, 1) };
    }
    hpc.close();

    exit_state.set(code);
    emitter.mark_exited();
}

fn reader_loop(
    handle: RawHandle,
    emitter: Arc<Emitter>,
    exit_state: Arc<ExitState>,
    shutdown: Arc<AtomicBool>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut read: u32 = 0;
        // SAFETY: `handle` is the open conout read end, valid until
        // Platform::drop joins this thread; `buf` is valid for its length.
        let ok = unsafe {
            ReadFile(
                handle.0,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = last_error();
            if err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF {
                break;
            }
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            // Any other I/O error ends the stream; the waiter still reports
            // the process exit status below.
            break;
        }
        if read == 0 {
            break;
        }
        emitter.data(buf[..read as usize].to_vec());
    }

    // The waiter closes the pseudo console and records the status; wait for
    // it (bounded) so Exited is delivered after all Data, exactly once.
    let code = loop {
        if let Some(code) = exit_state.get() {
            break code;
        }
        if shutdown.load(Ordering::Acquire) {
            match exit_state.wait_for(std::time::Duration::from_millis(500)) {
                Some(code) => break code,
                None => break None,
            }
        }
        let _ = exit_state.wait_for(std::time::Duration::from_millis(50));
    };
    emitter.exited(code);
}
