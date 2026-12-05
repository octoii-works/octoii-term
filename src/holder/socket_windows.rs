use std::fs::OpenOptions;
use std::io;
use std::mem::size_of;
use std::os::windows::{
    fs::OpenOptionsExt,
    io::{AsRawHandle, IntoRawHandle},
};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use tokio::time::{self, Instant};
use windows_sys::Win32::{
    Foundation::ERROR_PIPE_BUSY,
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA, FileIdInfo,
        GetFileInformationByHandleEx, OPEN_EXISTING, READ_CONTROL, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT, SYNCHRONIZE,
    },
};

use crate::windows::{UserOnlySecurity, check, owned, verify_user_only, wide_z};

pub(crate) type ClientStream = NamedPipeClient;
pub(super) type ServerStream = NamedPipeServer;

pub(super) struct Listener {
    pipe: NamedPipeServer,
    name: String,
    security: UserOnlySecurity,
}

impl Listener {
    pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
        self.pipe.connect().await?;
        // Keep an instance alive across the swap to preserve the reserved name and DACL.
        let successor = server(&self.name, &self.security, false)?;
        Ok(std::mem::replace(&mut self.pipe, successor))
    }
}

pub(super) async fn bind_socket(path: PathBuf) -> io::Result<(Listener, ())> {
    let name = pipe_name(&path)?;
    let security = UserOnlySecurity::new(false)?;
    let pipe = server(&name, &security, true)?;
    Ok((
        Listener {
            pipe,
            name,
            security,
        },
        (),
    ))
}

fn server(name: &str, security: &UserOnlySecurity, first: bool) -> io::Result<NamedPipeServer> {
    let mut attrs = security.attributes();
    // SAFETY: attrs and its descriptor remain alive through pipe creation.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&mut attrs as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }
}

pub(crate) async fn connect_socket(path: &Path) -> io::Result<ClientStream> {
    let name = pipe_name(path)?;
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match open(&name) {
            Err(error) if busy(&error) && Instant::now() < deadline => {
                time::sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

pub(crate) async fn clean_stale_socket(path: &Path) -> io::Result<bool> {
    // The kernel removes the name when the last instance closes; nothing is unlinked.
    match pipe_name(path).and_then(|name| open(&name)) {
        Ok(_) => Ok(false),
        Err(error) if busy(&error) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
}

fn open(name: &str) -> io::Result<ClientStream> {
    let name = wide_z(name.as_ref())?;
    // Request only data access, synchronization and descriptor inspection.
    // GENERIC_WRITE would also request FILE_CREATE_PIPE_INSTANCE.
    // SAFETY: name is NUL-terminated, and the call creates a non-inheritable handle.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        )
    };
    // SAFETY: raw is a fresh handle if CreateFileW succeeded.
    let pipe = unsafe { owned(raw)? };
    verify_user_only(pipe.as_raw_handle())?;
    // SAFETY: The verified handle is an overlapped pipe and is transferred to Tokio.
    unsafe { NamedPipeClient::from_raw_handle(pipe.into_raw_handle()) }
}

fn pipe_name(path: &Path) -> io::Result<String> {
    use std::os::windows::ffi::OsStrExt;

    let endpoint = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "holder path requires an endpoint name",
        )
    })?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let directory = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)?;
    if !directory.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "holder endpoint parent must be a directory",
        ));
    }
    let mut id = FILE_ID_INFO::default();
    // SAFETY: The directory is open, and id is the documented output type for FileIdInfo.
    check(unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    })?;
    let mut digest = Sha256::new();
    digest.update(id.VolumeSerialNumber.to_le_bytes());
    digest.update(id.FileId.Identifier);
    for unit in endpoint.encode_wide() {
        let unit = if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) {
            unit + 32
        } else {
            unit
        };
        digest.update(unit.to_le_bytes());
    }
    Ok(format!(r"\\.\pipe\octoii-term-v1-{:x}", digest.finalize()))
}

#[cfg(test)]
#[tokio::test]
async fn an_unrestricted_pipe_cannot_receive_a_holder_token() {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        },
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("holder.1.sock");
    let name = pipe_name(&path).unwrap();
    let mut descriptor = null_mut();
    let wide = wide_z("D:P(A;;GA;;;WD)".as_ref()).unwrap();
    // SAFETY: The SDDL buffer is NUL-terminated and the descriptor output is writable.
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    })
    .unwrap();
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: The descriptor remains live through the native call.
    let pipe = unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                &name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
    };
    // SAFETY: The security descriptor was allocated by the Win32 SDDL parser.
    unsafe { LocalFree(descriptor) };
    let _pipe = pipe.unwrap();
    assert_eq!(
        connect_socket(&path).await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(bind_socket(path).await.is_err());
}
