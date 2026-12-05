//! Windows ConPTY and the kernel objects that own the launched process tree.

use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::{
    ffi::OsStrExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::ptr::{null, null_mut};
use std::sync::Arc;

use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_NO_DATA,
            ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, FILETIME, GENERIC_READ, GENERIC_WRITE,
            HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Globalization::{CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
            PIPE_ACCESS_OUTBOUND, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
            JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
                QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE,
            },
            Threading::{
                CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
                DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
                GetProcessTimes, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
                OpenProcess, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE, ResumeThread, STARTUPINFOEXW, TerminateProcess,
                UpdateProcThreadAttribute, WaitForSingleObject,
            },
        },
    },
    core::{BOOL, HRESULT},
};

use crate::{
    ProcessExit, ProcessIdentity, ProcessSignal, PtySize, TermSpawnSpec,
    windows::{UserOnlySecurity, owned},
};

use super::{ProcessError, Result};

const NO_POSIX_GROUP: i32 = 0;
const ORPHAN_EXIT_TIMEOUT_MS: u32 = 5_000;

/// Owns a ConPTY, its child handle, and an unnamed Job with kill-on-close.
#[derive(Debug)]
pub struct PtyProcess {
    resources: PtyResources,
    process: OwnedHandle,
    identity: ProcessIdentity,
}

#[derive(Debug)]
struct PtyResources {
    // Keep this order. Drop kills the Job and closes the local pipe ends
    // before closing the ConPTY, which may synchronously write final output.
    job: OwnedHandle,
    input: File,
    output: File,
    console: Option<Arc<Console>>,
}

impl PtyProcess {
    /// Launch an absolute executable with an explicit, case-insensitive
    /// environment. A supplied working directory must be absolute.
    pub fn spawn(spec: &TermSpawnSpec) -> Result<Self> {
        let size = dimensions(spec.size)?;
        if !spec.program.is_absolute()
            || !spec
                .program
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(ProcessError::Invalid(
                "Windows PTY program must be an absolute .exe path",
            ));
        }
        let program = wide_z(spec.program.as_os_str())?;
        let cwd = spec
            .cwd
            .as_ref()
            .map(|cwd| {
                if !cwd.is_absolute() {
                    return Err(ProcessError::Invalid(
                        "Windows PTY working directory must be absolute",
                    ));
                }
                wide_z(cwd.as_os_str())
            })
            .transpose()?;
        let mut command_line = command_line(spec)?;
        let environment = environment_block(spec)?;
        let job = create_job()?;
        let (input, console_input) = data_pipe(false)?;
        let (output, console_output) = data_pipe(true)?;
        let mut console = 0;
        // SAFETY: Both pipe handles and the writable HPCON slot are valid.
        hresult(unsafe {
            CreatePseudoConsole(
                size,
                console_input.as_raw_handle(),
                console_output.as_raw_handle(),
                0,
                &mut console,
            )
        })?;
        let resources = PtyResources {
            job,
            input,
            output,
            console: Some(Arc::new(Console(console))),
        };
        let mut child = PROCESS_INFORMATION::default();
        let spawned = (|| -> io::Result<()> {
            let job_list = [resources.job.as_raw_handle()];
            let mut attributes = AttributeList::new(2)?;
            // SAFETY: ConPTY takes a live HPCON value; the Job handle array outlives the list.
            unsafe {
                attributes.set(
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                    console as *const c_void,
                    size_of::<HPCON>(),
                )?;
                attributes.set(
                    PROC_THREAD_ATTRIBUTE_JOB_LIST,
                    job_list.as_ptr().cast(),
                    size_of::<HANDLE>(),
                )?;
            }
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.lpAttributeList = attributes.raw;
            // SAFETY: Strings are UTF-16 NUL-terminated, environment is double
            // terminated, attributes remain alive, and child is writable.
            check(unsafe {
                CreateProcessW(
                    program.as_ptr(),
                    command_line.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                    environment.as_ptr().cast(),
                    cwd.as_ref().map_or(null(), |path| path.as_ptr()),
                    &startup.StartupInfo,
                    &mut child,
                )
            })
        })();
        drop(console_input);
        drop(console_output);
        spawned?;
        // SAFETY: On success CreateProcessW returned two owned handles.
        let process = unsafe { OwnedHandle::from_raw_handle(child.hProcess) };
        let thread = unsafe { OwnedHandle::from_raw_handle(child.hThread) };
        let identity = identity_for(process.as_raw_handle(), child.dwProcessId)?;
        // SAFETY: This is the still-owned primary thread of the suspended child.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self {
            resources,
            process,
            identity,
        })
    }

    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// Write immediately available bytes. No operation remains in flight when
    /// the holder releases its controller/owner epoch lock.
    pub fn write_input(&self, bytes: &[u8]) -> Result<usize> {
        if self.resources.console.is_none() || !self.is_alive()? {
            return Err(ProcessError::ProcessChanged);
        }
        match (&self.resources.input).write(bytes) {
            Ok(0) if !bytes.is_empty() => Err(io::Error::from(io::ErrorKind::WouldBlock).into()),
            Err(error) if raw_is(&error, ERROR_NO_DATA) => {
                Err(io::Error::from(io::ErrorKind::WouldBlock).into())
            }
            result => Ok(result?),
        }
    }

    /// Drain only currently available bytes. A fully disconnected pipe returns EOF.
    pub fn read_output(&self, bytes: &mut [u8]) -> io::Result<usize> {
        match (&self.resources.output).read(bytes) {
            Err(error) if raw_is(&error, ERROR_NO_DATA) => {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
            Err(error) if disconnected(&error) => Ok(0),
            result => result,
        }
    }

    pub fn resize(&self, size: PtySize) -> Result<()> {
        (self.resize_job(size)?)()
    }

    // The holder runs this separately from the data pump. Some Windows
    // versions send resize messages through a synchronous ConPTY signal pipe.
    pub(crate) fn resize_job(
        &self,
        size: PtySize,
    ) -> Result<impl FnOnce() -> Result<()> + Send + 'static + use<>> {
        let size = dimensions(size)?;
        if !self.is_alive()? {
            return Err(ProcessError::ProcessChanged);
        }
        let console = self
            .resources
            .console
            .as_ref()
            .ok_or(ProcessError::ProcessChanged)?;
        let console = Arc::clone(console);
        Ok(move || {
            // SAFETY: The job retains the pseudoconsole across ResizePseudoConsole.
            Ok(hresult(unsafe { ResizePseudoConsole(console.0, size) })?)
        })
    }

    pub fn is_alive(&self) -> Result<bool> {
        Ok(!has_exited(self.process.as_raw_handle(), 0)?)
    }

    pub fn try_wait(&self) -> Result<Option<ProcessExit>> {
        if self.is_alive()? {
            return Ok(None);
        }
        let mut code = 0;
        // SAFETY: The original process handle remains owned and code is writable.
        check(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) })?;
        Ok(Some(ProcessExit {
            code: Some(code as i32),
            signal: None,
            output_discarded: false,
        }))
    }

    /// Request termination of all processes in this Job. Use active_processes
    /// to confirm that the job emptied; the leader's exit alone is insufficient.
    pub fn terminate_tree(&self, exit_code: u32) -> Result<()> {
        // SAFETY: The unnamed Job handle is exclusively owned by this process object.
        Ok(check(unsafe {
            TerminateJobObject(self.resources.job.as_raw_handle(), exit_code)
        })?)
    }

    pub fn active_processes(&self) -> Result<u32> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: The Job is open and accounting is the output type for this query.
        check(unsafe {
            QueryInformationJobObject(
                self.resources.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        })?;
        Ok(accounting.ActiveProcesses)
    }

    pub(crate) fn signal(&mut self, signal: ProcessSignal) -> Result<()> {
        match signal {
            ProcessSignal::Kill => self.terminate_tree(1),
            ProcessSignal::Terminate | ProcessSignal::Hangup => {
                self.close_console();
                Ok(())
            }
            _ => Err(ProcessError::Unsupported(
                "Windows ConPTY cannot signal a POSIX foreground job",
            )),
        }
    }

    /// Called by the holder while its output pump is still active. Older
    /// Windows releases can wait for output while closing the pseudoconsole.
    pub(crate) fn close_console(&mut self) {
        if let Some(console) = self.resources.console.take() {
            tokio::task::spawn_blocking(move || drop(console));
        }
    }
}

/// Clean up a recorded leader after losing its holder. The previous holder's
/// Job independently owns descendant cleanup. Hold the verified process
/// handle across termination, so a recycled PID cannot retarget the operation.
pub fn reap_orphan(identity: ProcessIdentity) -> Result<()> {
    if identity.pid == 0 || identity.start_time == 0 || identity.pgid != NO_POSIX_GROUP {
        return Err(ProcessError::Invalid("invalid Windows process identity"));
    }
    // SAFETY: The OS checks access to the PID and returns a new owned handle.
    let process = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            identity.pid,
        )
    };
    if process.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Err(ProcessError::ProcessChanged);
        }
        return Err(error.into());
    }
    // SAFETY: The successful OpenProcess call returned an owned handle.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let raw = process.as_raw_handle();
    if identity_for(raw, identity.pid)? != identity {
        return Err(ProcessError::ProcessChanged);
    }
    if !has_exited(raw, 0)? {
        // SAFETY: The handle still refers to the verified process.
        let terminated = check(unsafe { TerminateProcess(raw, 1) });
        if let Err(error) = terminated
            && !has_exited(raw, 0)?
        {
            return Err(error.into());
        }
        if !has_exited(raw, ORPHAN_EXIT_TIMEOUT_MS)? {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "Windows process did not exit").into(),
            );
        }
    }
    Ok(())
}

fn identity_for(process: HANDLE, pid: u32) -> io::Result<ProcessIdentity> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: process is borrowed from a live handle owner; all outputs are writable.
    check(unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) })?;
    Ok(ProcessIdentity {
        pid,
        start_time: (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime),
        // A Job's handle has no persistent numeric group identity.
        pgid: NO_POSIX_GROUP,
    })
}

fn has_exited(process: HANDLE, timeout_ms: u32) -> io::Result<bool> {
    // SAFETY: process is a valid handle with SYNCHRONIZE access.
    match unsafe { WaitForSingleObject(process, timeout_ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        status => Err(io::Error::other(format!(
            "unexpected Windows wait result {status}"
        ))),
    }
}

fn create_job() -> io::Result<OwnedHandle> {
    // SAFETY: Null arguments request an unnamed, non-inheritable Job.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateJobObjectW transferred the returned handle.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: The Job is open and limits has the required layout for this class.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

fn data_pipe(host_reads: bool) -> io::Result<(File, File)> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let nonce = u128::from_le_bytes(nonce);
    let name =
        crate::windows::wide_z(OsStr::new(&format!(r"\\.\pipe\octoii-conpty-{nonce:032x}")))?;
    let security = UserOnlySecurity::new(false)?;
    let (host_mode, peer_access) = if host_reads {
        (PIPE_ACCESS_INBOUND, GENERIC_WRITE)
    } else {
        (PIPE_ACCESS_OUTBOUND, GENERIC_READ)
    };
    // Only the holder is nonblocking. ConPTY opens the opposite end with the
    // default blocking wait mode required by CreatePseudoConsole.
    // SAFETY: name and its explicit security attributes live through CreateNamedPipeW.
    let host = unsafe {
        owned(CreateNamedPipeW(
            name.as_ptr(),
            host_mode | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            &security.attributes(),
        ))?
    };
    // SAFETY: The new pipe accepts exactly one local connection.
    let peer = unsafe {
        owned(CreateFileW(
            name.as_ptr(),
            peer_access,
            0,
            null(),
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        ))?
    };
    // SAFETY: host is synchronous and its peer has already connected.
    if let Err(error) = check(unsafe { ConnectNamedPipe(host.as_raw_handle(), null_mut()) })
        && !raw_is(&error, ERROR_PIPE_CONNECTED)
    {
        return Err(error);
    }
    Ok((host.into(), peer.into()))
}

fn raw_is(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

fn disconnected(error: &io::Error) -> bool {
    raw_is(error, ERROR_BROKEN_PIPE) || raw_is(error, ERROR_PIPE_NOT_CONNECTED)
}

fn dimensions(size: PtySize) -> Result<COORD> {
    if !size.is_valid() {
        return Err(ProcessError::Invalid("PTY size is out of bounds"));
    }
    Ok(COORD {
        X: size.cols as i16,
        Y: size.rows as i16,
    })
}

#[derive(Debug)]
struct Console(HPCON);

impl Drop for Console {
    fn drop(&mut self) {
        // SAFETY: This is the sole owner of the pseudoconsole handle.
        unsafe { ClosePseudoConsole(self.0) };
    }
}

pub(crate) struct AttributeList {
    pub(crate) raw: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}

impl AttributeList {
    pub(crate) fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: The documented null-buffer call returns the required size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        let error = io::Error::last_os_error();
        if bytes == 0 || error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
        let mut storage = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
        let raw = storage.as_mut_ptr().cast();
        // SAFETY: storage is word-aligned and contains at least bytes writable bytes.
        check(unsafe { InitializeProcThreadAttributeList(raw, count, 0, &mut bytes) })?;
        Ok(Self {
            raw,
            _storage: storage,
        })
    }

    /// # Safety
    ///
    /// The value must follow the Win32 contract for its attribute and remain
    /// valid until the attribute list is dropped.
    pub(crate) unsafe fn set(
        &mut self,
        attribute: u32,
        value: *const c_void,
        bytes: usize,
    ) -> io::Result<()> {
        // SAFETY: Callers provide the documented attribute value, valid until Drop.
        check(unsafe {
            UpdateProcThreadAttribute(
                self.raw,
                0,
                attribute as usize,
                value,
                bytes,
                null_mut(),
                null_mut(),
            )
        })
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: raw is initialized and still points into the owned storage.
        unsafe { DeleteProcThreadAttributeList(self.raw) };
    }
}

fn check(status: BOOL) -> io::Result<()> {
    if status != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn hresult(status: HRESULT) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else if (status as u32 >> 16) & 0x1fff == 7 {
        Err(io::Error::from_raw_os_error(status & 0xffff))
    } else {
        Err(io::Error::other(format!(
            "ConPTY returned HRESULT 0x{:08X}",
            status as u32
        )))
    }
}

fn wide_z(value: &OsStr) -> Result<Vec<u16>> {
    let mut value: Vec<_> = value.encode_wide().collect();
    if value.contains(&0) {
        return Err(ProcessError::Invalid("Windows launch string contains NUL"));
    }
    value.push(0);
    Ok(value)
}

pub(crate) fn command_line(spec: &TermSpawnSpec) -> Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let mut line = Vec::new();
    for arg in
        std::iter::once(spec.program.as_os_str()).chain(spec.args.iter().map(|arg| arg.as_os_str()))
    {
        if !line.is_empty() {
            line.push(b' ' as u16);
        }
        line.push(QUOTE);
        let mut slashes = 0;
        for ch in arg.encode_wide() {
            if ch == BACKSLASH {
                slashes += 1;
                continue;
            }
            if ch == 0 {
                return Err(ProcessError::Invalid("Windows argument contains NUL"));
            }
            let repeat = if ch == QUOTE {
                slashes * 2 + 1
            } else {
                slashes
            };
            line.extend(std::iter::repeat_n(BACKSLASH, repeat));
            line.push(ch);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n(BACKSLASH, slashes * 2));
        line.push(QUOTE);
    }
    line.push(0);
    if line.len() > 32_767 {
        return Err(ProcessError::Invalid(
            "Windows command line exceeds 32767 UTF-16 units",
        ));
    }
    Ok(line)
}

fn environment_block(spec: &TermSpawnSpec) -> Result<Vec<u16>> {
    let mut vars = Vec::with_capacity(spec.env.len());
    for (key, value) in &spec.env {
        let key = wide_z(key)?;
        if key.len() == 1 || key.contains(&(b'=' as u16)) {
            return Err(ProcessError::Invalid(
                "invalid Windows environment variable name",
            ));
        }
        vars.push((key, wide_z(value)?));
    }
    let compare = |left: &[u16], right: &[u16]| {
        // SAFETY: Both slices are NUL-terminated UTF-16 names.
        match unsafe { CompareStringOrdinal(left.as_ptr(), -1, right.as_ptr(), -1, 1) } {
            CSTR_LESS_THAN => std::cmp::Ordering::Less,
            CSTR_GREATER_THAN => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        }
    };
    vars.sort_by(|(left, _), (right, _)| compare(left, right));
    if vars
        .windows(2)
        .any(|pair| compare(&pair[0].0, &pair[1].0).is_eq())
    {
        return Err(ProcessError::Invalid(
            "duplicate Windows environment variable",
        ));
    }
    if vars.is_empty() {
        return Ok(vec![0, 0]);
    }
    let mut environment = Vec::new();
    for (mut key, value) in vars {
        *key.last_mut().expect("environment name terminator") = b'=' as u16;
        environment.extend(key);
        environment.extend(value);
    }
    environment.push(0);
    Ok(environment)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Read, Write};
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    const ROLE: &str = "OCTOII_CONPTY_TEST_ROLE";
    const TEST: &str = "process::windows::tests::conpty_io_identity_and_job_lifecycle";
    const TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn conpty_io_identity_and_job_lifecycle() -> Result<()> {
        let executable = std::env::current_exe()?;
        match std::env::var(ROLE).as_deref() {
            Ok("descendant") => {
                thread::sleep(TIMEOUT * 3);
                panic!("test descendant survived Job termination");
            }
            Ok("leader") => {
                let mut descendant = Command::new(executable)
                    .args(["--exact", TEST, "--nocapture"])
                    .env(ROLE, "descendant")
                    .spawn()?;
                let input = std::io::stdin().lock().lines().next().transpose()?;
                assert_eq!(input.as_deref(), Some("héllo"));
                println!("octoii conpty read succeeded");
                std::io::stdout().flush()?;
                let _ = descendant.wait()?;
                panic!("test leader survived Job termination");
            }
            _ => {}
        }

        let mut spec = TermSpawnSpec::new(executable);
        spec.args = ["--exact", TEST, "--nocapture"].map(Into::into).into();
        spec.env.insert(ROLE.into(), "leader".into());
        if let Some(root) = std::env::var_os("SystemRoot") {
            spec.env.insert("SystemRoot".into(), root);
        }
        let process = PtyProcess::spawn(&spec)?;
        assert!(process.identity().start_time > 0);
        let stale = ProcessIdentity {
            start_time: process.identity().start_time ^ 1,
            ..process.identity()
        };
        assert!(matches!(
            reap_orphan(stale),
            Err(ProcessError::ProcessChanged)
        ));
        assert!(process.is_alive()?);

        let mut output = process.resources.output.try_clone()?;
        let (found, marker) = mpsc::channel();
        let reader = thread::spawn(move || {
            const MARKER: &[u8] = b"octoii conpty read succeeded";
            let mut found = Some(found);
            let mut window = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let count = match output.read(&mut chunk) {
                    Err(error) if raw_is(&error, ERROR_NO_DATA) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) if disconnected(&error) => 0,
                    result => result?,
                };
                if count == 0 {
                    return Ok::<_, io::Error>(());
                }
                if found.is_some() {
                    window.extend_from_slice(&chunk[..count]);
                    if window.windows(MARKER.len()).any(|part| part == MARKER) {
                        let _ = found.take().unwrap().send(());
                    }
                    let keep_from = window.len().saturating_sub(MARKER.len() - 1);
                    window.drain(..keep_from);
                }
            }
        });
        process.resize(PtySize { cols: 92, rows: 30 })?;
        let input = "héllo\r".as_bytes();
        assert_eq!(process.write_input(input)?, input.len());
        marker
            .recv_timeout(TIMEOUT)
            .expect("read the ConPTY output");
        assert!(process.active_processes()? >= 2);
        process.terminate_tree(157)?;
        let deadline = Instant::now() + TIMEOUT;
        while process.active_processes()? != 0 {
            assert!(Instant::now() < deadline, "the Job did not empty");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            process.try_wait()?,
            Some(ProcessExit {
                code: Some(157),
                signal: None,
                output_discarded: false
            }),
        );
        drop(process);
        reader.join().expect("ConPTY output reader panicked")?;
        Ok(())
    }
}
