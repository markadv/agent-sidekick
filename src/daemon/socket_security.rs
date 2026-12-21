use std::io;
#[cfg(windows)]
use std::path::Path;

use interprocess::local_socket::{
    tokio::Listener,
    ListenerOptions, Name,
};

#[cfg(windows)]
pub(crate) fn pipe_name(socket: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(socket.to_string_lossy().as_bytes());
    let hex: String = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect();
    format!("agent-sidekick-{hex}")
}

/// Every sidekick listener; a Windows pipe admits only the current user (interprocess sets FILE_FLAG_FIRST_PIPE_INSTANCE).
pub(crate) fn listen(name: Name<'_>) -> io::Result<Listener> {
    let options = ListenerOptions::new().name(name);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        use widestring::U16CString;
        let sid = current_user_sid()?;
        // An explicit owner, since an elevated token's default owner is BUILTIN\Administrators; connect checks it.
        let sddl = U16CString::from_str(format!("O:{sid}D:P(A;;GA;;;{sid})")).map_err(io::Error::other)?;
        options.security_descriptor(SecurityDescriptor::deserialize(&sddl)?)
    };
    options.create_tokio()
}

#[cfg(windows)]
fn process_user_sid(process: windows_sys::Win32::Foundation::HANDLE) -> io::Result<String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::OpenProcessToken;

    let mut token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut size = 0u32;
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut size) };
    // usize words keep TOKEN_USER's pointer field aligned.
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let filled = unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), size, &mut size) };
    let filled_error = io::Error::last_os_error();
    unsafe { CloseHandle(token) };
    if filled == 0 {
        return Err(filled_error);
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

/// The owner SID of a kernel object, such as the client end of a sidekick pipe.
#[cfg(windows)]
pub(crate) fn object_owner_sid(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;

    let mut owner = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(handle, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut descriptor)
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let sid = sid_string(owner);
    unsafe { LocalFree(descriptor.cast()) };
    sid
}

#[cfg(windows)]
fn sid_string(sid: windows_sys::Win32::Security::PSID) -> io::Result<String> {
    use std::ptr::null_mut;
    use widestring::U16CStr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { U16CStr::from_ptr_str(text) }.to_string_lossy();
    unsafe { LocalFree(text.cast()) };
    Ok(sid)
}

#[cfg(windows)]
pub(crate) fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    process_user_sid(unsafe { GetCurrentProcess() })
}
