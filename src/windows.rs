//! Shared Windows handle and private-object security primitives.

use std::ffi::{OsStr, c_void};
use std::io;
use std::mem::size_of;
use std::os::windows::{
    ffi::OsStrExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::ptr::{null, null_mut};

use windows_sys::{
    Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetTokenInformation,
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::{
            SystemServices::ACCESS_ALLOWED_ACE_TYPE,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::BOOL,
};

pub(crate) fn check(ok: BOOL) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Adopt a newly opened Win32 handle that uses NULL or INVALID_HANDLE_VALUE on failure.
///
/// # Safety
///
/// A successful handle must exclusively belong to the caller.
pub(crate) unsafe fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller transferred a fresh owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub(crate) fn wide_z(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows string contains NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: Each value owns a LocalAlloc allocation returned by Windows.
        unsafe { LocalFree(self.0) };
    }
}

struct UserSid(Vec<usize>);

impl UserSid {
    fn current() -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: GetCurrentProcess supplies a live pseudo-handle and token is writable.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        // SAFETY: OpenProcessToken transferred a handle on success.
        let token = unsafe { owned(token)? };
        let mut needed = 0;
        // SAFETY: The null-buffer query obtains the size of TokenUser.
        unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut needed)
        };
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || (needed as usize) < size_of::<TOKEN_USER>()
        {
            return Err(error);
        }
        let mut buffer = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        // SAFETY: buffer is word-aligned and can hold needed bytes.
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        })?;
        Ok(Self(buffer))
    }

    fn raw(&self) -> PSID {
        // SAFETY: TokenUser initialized the header and the SID points into the live buffer.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

pub(crate) struct UserOnlySecurity(LocalAllocation);

impl UserOnlySecurity {
    /// Explicit owner and a protected DACL with one allow ACE for the process user SID.
    pub(crate) fn new(inherit_children: bool) -> io::Result<Self> {
        let user = UserSid::current()?;
        let mut text = null_mut();
        // SAFETY: user is alive and text is writable.
        check(unsafe { ConvertSidToStringSidW(user.raw(), &mut text) })?;
        let _text = LocalAllocation(text.cast());
        // SAFETY: ConvertSidToStringSidW returns a NUL-terminated SID string.
        let len = (0..).take_while(|&n| unsafe { *text.add(n) } != 0).count();
        let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        let ace_flags = if inherit_children { "OICI" } else { "" };
        let sddl = wide_z(OsStr::new(&format!("O:{sid}D:P(A;{ace_flags};GA;;;{sid})")))?;
        let mut descriptor = null_mut();
        // SAFETY: The SDDL is NUL-terminated and descriptor is writable.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        Ok(Self(LocalAllocation(descriptor)))
    }

    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

/// Check an already opened kernel object before sending credentials or trusting
/// launcher metadata. Both the owner and the only allowed SID must be current.
pub(crate) fn verify_user_only(handle: HANDLE) -> io::Result<()> {
    let user = UserSid::current()?;
    let mut owner = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: handle is borrowed by the caller and the requested output fields are writable.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = LocalAllocation(descriptor);
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a Windows object restricted to the current user SID",
        )
    };
    // SAFETY: The descriptor owns the owner SID and DACL until it is freed.
    if owner.is_null() || acl.is_null() || unsafe { EqualSid(owner, user.raw()) } == 0 {
        return Err(denied());
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: acl is valid and info has the layout required by AclSizeInformation.
    check(unsafe {
        GetAclInformation(
            acl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    })?;
    if info.AceCount != 1 {
        return Err(denied());
    }
    let mut ace = null_mut();
    // SAFETY: The preceding query confirms the ACL contains the requested entry.
    check(unsafe { GetAce(acl, 0, &mut ace) })?;
    // SAFETY: GetAce returned an initialized ACE header within the owned descriptor.
    if unsafe { (*ace.cast::<windows_sys::Win32::Security::ACE_HEADER>()).AceType }
        != ACCESS_ALLOWED_ACE_TYPE as u8
    {
        return Err(denied());
    }
    let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
    // SAFETY: The standard ACCESS_ALLOWED_ACE embeds the SID at SidStart.
    if unsafe { EqualSid((&raw const (*ace).SidStart).cast_mut().cast(), user.raw()) } == 0 {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn anonymous_pipe() -> io::Result<(std::fs::File, std::fs::File)> {
    let mut read = null_mut();
    let mut write = null_mut();
    // SAFETY: Both output pointers are writable. Null attributes disable inheritance.
    check(unsafe {
        windows_sys::Win32::System::Pipes::CreatePipe(&mut read, &mut write, null(), 0)
    })?;
    // SAFETY: CreatePipe returned both owned handles on success.
    Ok((
        unsafe { owned(read)? }.into(),
        unsafe { owned(write)? }.into(),
    ))
}
