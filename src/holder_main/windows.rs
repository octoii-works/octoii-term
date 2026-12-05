use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;

use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    System::Console::{
        FreeConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    },
};

use crate::{
    BOOTSTRAP_ACK, HolderAuthToken,
    windows::{check, owned},
};

pub(super) struct Bootstrap {
    input: File,
    output: File,
}

impl Bootstrap {
    pub(super) fn take() -> io::Result<Self> {
        // SAFETY: The dedicated holder has not started application threads.
        check(unsafe { FreeConsole() })?;
        let input = bootstrap_pipe(STD_INPUT_HANDLE)?;
        let output = bootstrap_pipe(STD_OUTPUT_HANDLE)?;
        if input == output {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "holder bootstrap pipes must be separate handles",
            ));
        }
        // SAFETY: The dedicated holder's standard handles are still stable.
        let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        let input = take_stream(STD_INPUT_HANDLE, input)?;
        let output = take_stream(STD_OUTPUT_HANDLE, output)?;
        // SAFETY: No application threads use stderr during dedicated startup.
        check(unsafe { SetStdHandle(STD_ERROR_HANDLE, null_mut()) })?;
        if !stderr.is_null()
            && stderr != INVALID_HANDLE_VALUE
            && stderr != input.as_raw_handle()
            && stderr != output.as_raw_handle()
        {
            // SAFETY: stderr is distinct from the owned input and output streams.
            drop(unsafe { owned(stderr)? });
        }
        Ok(Self { input, output })
    }

    pub(super) fn acknowledge(mut self, token: &HolderAuthToken) -> io::Result<()> {
        self.output.write_all(token.as_bytes())?;
        self.output.flush()?;
        drop(self.output);
        let mut ack = [0; 1];
        self.input.read_exact(&mut ack)?;
        if ack != [BOOTSTRAP_ACK] {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "holder credential custody was not confirmed",
            ));
        }
        Ok(())
    }
}

fn bootstrap_pipe(stream: STD_HANDLE) -> io::Result<HANDLE> {
    // SAFETY: The standard handle is stable during dedicated holder startup.
    let raw = unsafe { GetStdHandle(stream) };
    // SAFETY: Only inspect valid handles; the OS checks the object type.
    if raw.is_null() || raw == INVALID_HANDLE_VALUE || unsafe { GetFileType(raw) } != FILE_TYPE_PIPE
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "holder requires private bootstrap pipes",
        ));
    }
    Ok(raw)
}

fn take_stream(stream: STD_HANDLE, raw: HANDLE) -> io::Result<File> {
    // SAFETY: This dedicated process takes exclusive ownership of its standard handle.
    check(unsafe { SetStdHandle(stream, null_mut()) })?;
    Ok(unsafe { owned(raw)? }.into())
}
