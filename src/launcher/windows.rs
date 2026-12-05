use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::mem::size_of;
use std::os::windows::{
    fs::{MetadataExt, OpenOptionsExt},
    io::{AsRawHandle, OwnedHandle},
};
use std::path::Path;
use std::ptr::{null, null_mut};

use tokio::fs::File as AsyncFile;
use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle, LOCKFILE_EXCLUSIVE_LOCK, LockFileEx, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS,
    },
    System::{
        IO::OVERLAPPED,
        Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS,
            EXTENDED_STARTUPINFO_PRESENT, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
        },
    },
};

use crate::{
    TermSpawnSpec,
    process::{AttributeList, command_line},
    windows::{UserOnlySecurity, anonymous_pipe, check, owned, verify_user_only, wide_z},
};

pub(super) struct Child(Option<OwnedHandle>);

impl Child {
    pub(super) async fn kill(&mut self) -> io::Result<()> {
        self.abort()
    }

    fn abort(&mut self) -> io::Result<()> {
        if let Some(handle) = self.0.take() {
            // SAFETY: This handle belongs to the just-launched bootstrap process.
            check(unsafe { TerminateProcess(handle.as_raw_handle(), 1) })?;
        }
        Ok(())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.abort();
    }
}

pub(super) fn launch(
    executable: &Path,
    arguments: Vec<OsString>,
) -> io::Result<(Child, AsyncFile, AsyncFile)> {
    let executable = std::path::absolute(executable)?;
    let application = wide_z(executable.as_os_str())?;
    let mut spec = TermSpawnSpec::new(executable);
    spec.args = arguments;
    let mut line = command_line(&spec).map_err(io::Error::other)?;
    let (stdin, input) = anonymous_pipe()?;
    let (output, stdout) = anonymous_pipe()?;
    let stderr = OpenOptions::new().write(true).open("NUL")?;
    let handles = [
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    for handle in handles {
        // SAFETY: Each handle is valid during the launch. Inheritance is restricted below.
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let mut attrs = AttributeList::new(1)?;
    // SAFETY: All handles are inheritable and the array outlives attrs and CreateProcessW.
    unsafe {
        attrs.set(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast(),
            size_of::<[HANDLE; 3]>(),
        )
    }?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attrs.raw;
    let mut child = PROCESS_INFORMATION::default();
    // SAFETY: The explicit application/command-line buffers and startup attributes
    // remain live. HANDLE_LIST restricts inheritance to the bootstrap streams.
    check(unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | DETACHED_PROCESS
                | CREATE_NEW_PROCESS_GROUP
                | CREATE_BREAKAWAY_FROM_JOB,
            null(),
            null(),
            &startup.StartupInfo,
            &mut child,
        )
    })?;
    // SAFETY: CreateProcessW transferred these two handles.
    let child_process = unsafe { owned(child.hProcess)? };
    drop(unsafe { owned(child.hThread)? });
    Ok((
        Child(Some(child_process)),
        AsyncFile::from_std(input),
        AsyncFile::from_std(output),
    ))
}

pub(super) fn release_child(mut child: Child) {
    // The successfully bootstrapped holder has its own lifetime. Windows has no waitpid duty.
    drop(child.0.take());
}

pub(super) struct Lock {
    _file: File,
    _directory: File,
}

pub(super) fn acquire_lock(path: &Path) -> io::Result<Lock> {
    let directory_name = wide_z(path.as_os_str())?;
    let security = UserOnlySecurity::new(true)?;
    // SAFETY: The descriptor and path remain live through creation.
    if let Err(error) =
        check(unsafe { CreateDirectoryW(directory_name.as_ptr(), &security.attributes()) })
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let directory = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "holder directory must be a local, non-reparse directory",
        ));
    }
    verify_user_only(directory.as_raw_handle())?;
    let file = private_file(&path.join("takeover.lock"), OPEN_ALWAYS)?;
    let mut range = OVERLAPPED::default();
    // SAFETY: The file is synchronous, and the range selects one byte at offset zero.
    check(unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut range,
        )
    })?;
    Ok(Lock {
        _file: file,
        _directory: directory,
    })
}

pub(super) fn clear_drain(directory: &Path) -> io::Result<()> {
    let tombstone = directory.join(".drained");
    atomic_replace(&directory.join("draining"), &tombstone)?;
    fs::remove_file(tombstone)
}

pub(super) fn write_generation(directory: &Path, name: &str, generation: u64) -> io::Result<()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let temp = directory.join(format!(".{name}.{:032x}.new", u128::from_le_bytes(nonce)));
    let mut file = private_file(&temp, CREATE_NEW)?;
    let written = writeln!(file, "{generation}").and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| atomic_replace(&temp, &directory.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn private_file(path: &Path, disposition: u32) -> io::Result<File> {
    let name = wide_z(path.as_os_str())?;
    let security = UserOnlySecurity::new(false)?;
    // SAFETY: Name and private security descriptor remain alive through creation.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &security.attributes(),
            disposition,
            FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    // SAFETY: raw is a fresh handle if CreateFileW succeeded.
    let file = File::from(unsafe { owned(raw)? });
    let metadata = file.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The file handle is open and info points to the required output struct.
    check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.nNumberOfLinks != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "holder metadata must be a regular file",
        ));
    }
    verify_user_only(file.as_raw_handle())?;
    Ok(file)
}

fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
    let from = wide_z(from.as_os_str())?;
    let to = wide_z(to.as_os_str())?;
    // SAFETY: Both paths are valid, terminated strings. Paths share the holder directory.
    check(unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    })
}
