use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::{HANDLE, LocalFree},
    Globalization::lstrlenW,
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
        },
        GetTokenInformation, OWNER_SECURITY_INFORMATION, RevertToSelf, SECURITY_ATTRIBUTES,
        SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::{
        Pipes::ImpersonateNamedPipeClient,
        Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
    },
};

struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: each successful security API transfers one LocalFree allocation.
        unsafe {
            LocalFree(self.0);
        }
    }
}

unsafe fn sid_text(sid: *mut c_void) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: the caller keeps the token buffer or security descriptor alive.
    if sid.is_null() || unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = Local(text.cast());
    // SAFETY: ConvertSidToStringSidW returns a terminated UTF-16 string.
    let len = usize::try_from(unsafe { lstrlenW(text) }).map_err(io::Error::other)?;
    // SAFETY: the allocation stays live for the copy.
    String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).map_err(io::Error::other)
}

fn user(token: OwnedHandle) -> io::Result<String> {
    let mut storage = [0usize;
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
    let mut length = 0;
    // SAFETY: storage is pointer-aligned and large enough for TOKEN_USER and its SID.
    unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            size_of_val(&storage) as u32,
            &mut length,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        sid_text((*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

pub(super) fn current() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: the process pseudo-handle is valid and success returns a new token handle.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        user(OwnedHandle::from_raw_handle(token))
    }
}

pub(super) fn bind(name: &str, user: &str) -> io::Result<NamedPipeServer> {
    let sddl: Vec<u16> = format!("O:{user}D:P(A;;GA;;;{user})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: the string is terminated and the output pointer is writable.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let descriptor = Local(descriptor);
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: attributes and descriptor outlive the synchronous CreateNamedPipe call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attrs).cast())
    }
}

fn verify(actual: String, expected: &str) -> io::Result<()> {
    if actual != expected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn owner(pipe: &NamedPipeClient, expected: &str) -> io::Result<()> {
    let mut sid = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: both outputs are writable. The owner SID points into the live descriptor.
    unsafe {
        let code = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        let _allocation = Local(descriptor);
        verify(sid_text(sid)?, expected)
    }
}

pub(super) fn client(pipe: &NamedPipeServer, expected: &str) -> io::Result<()> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pipe has received the request. No callbacks, awaits or early returns
    // SAFETY: occur between acquiring the client identity and reverting this thread.
    unsafe {
        if ImpersonateNamedPipeClient(pipe.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
        let error = io::Error::last_os_error();
        if RevertToSelf() == 0 {
            std::process::abort();
        }
        if opened == 0 {
            return Err(error);
        }
        verify(user(OwnedHandle::from_raw_handle(token))?, expected)
    }
}
