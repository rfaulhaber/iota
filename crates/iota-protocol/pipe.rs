//! Who may use a daemon's named pipe on Windows, and whose pipe a client has
//! reached.
//!
//! Pipe names are one flat namespace for the whole machine, so another user can
//! create a name before the daemon does. The daemon therefore makes a pipe that
//! its own user owns and only that user can open, and a client reads the owner
//! before it sends anything. Nobody can give a pipe an owner they are not.

use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use interprocess::local_socket::Stream;
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use widestring::{U16CStr, U16CString};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The SID of the user this process runs as, in its `S-1-…` form.
pub(crate) fn current_user() -> io::Result<String> {
    let mut token = ptr::null_mut();
    // SAFETY: the pseudo-handle of the current process is always valid, and
    // `token` outlives the call.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `token` is an open handle that is ours.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };

    // The structure is followed by the SID it points to, at most 68 bytes. `u64`
    // gives the buffer the alignment `TOKEN_USER` needs.
    let mut buffer = [0u64; 32];
    let mut used = 0;
    // SAFETY: the pointer and size describe `buffer`, which outlives the call.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut used,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call filled `buffer` with a `TOKEN_USER` whose SID pointer
    // stays inside it.
    unsafe {
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        spell(user.User.Sid)
    }
}

/// A security descriptor for a pipe that `user` owns and nobody else can open.
/// The owner is named because an elevated process would otherwise make pipes
/// that belong to the Administrators group.
pub(crate) fn owned_by(user: &str) -> io::Result<SecurityDescriptor> {
    let text = U16CString::from_str(format!("O:{user}D:P(A;;GA;;;{user})"))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    SecurityDescriptor::deserialize(&text)
}

/// Refuse a pipe that belongs to someone other than `user`.
pub(crate) fn verify_owner(stream: &Stream, user: &str) -> io::Result<()> {
    let Stream::NamedPipe(pipe) = stream;
    let owner = owner(pipe.as_handle())?;
    if owner == user {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("the daemon's pipe belongs to another user ({owner})"),
    ))
}

fn owner(handle: BorrowedHandle<'_>) -> io::Result<String> {
    let mut sid: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: the handle is open, both out pointers outlive the call, and the
    // parts not asked for may be null.
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // SAFETY: the call succeeded, so `sid` points into `descriptor`, which the
    // system allocated for us to free and which is not used after that.
    unsafe {
        let owner = spell(sid);
        LocalFree(descriptor);
        owner
    }
}

/// `sid` in its `S-1-…` form.
///
/// # Safety
/// `sid` must point to a valid SID.
unsafe fn spell(sid: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: the caller vouches for `sid`, and `text` outlives the call.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `text` is a NUL-terminated string the
    // system allocated for us to free, and it is copied before that.
    unsafe {
        let spelled = U16CStr::from_ptr_str(text).to_string_lossy();
        LocalFree(text.cast());
        Ok(spelled)
    }
}
