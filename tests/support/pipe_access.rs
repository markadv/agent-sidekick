//! Who a Windows named pipe admits, read the way another process would see it.

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Command;
use std::ptr::null_mut;

use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};
use widestring::U16CStr;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION,
    DACL_SECURITY_INFORMATION,
};

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// Panics unless a second listener on the pipe `name` is refused and the pipe's DACL holds
/// exactly one entry: an allow for the current user.
pub fn assert_pipe_admits_only_current_user(name: &str) {
    let second = ListenerOptions::new()
        .name(name.to_ns_name::<GenericNamespaced>().expect("pipe name converts"))
        .create_sync();
    assert_eq!(
        second.err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied),
        "a second listener on {name} is refused"
    );
    assert_eq!(pipe_dacl(name), vec![(ACCESS_ALLOWED_ACE_TYPE, current_user_sid())]);
}

/// The pipe's DACL as (ACE type, SID) pairs, read through a client handle.
fn pipe_dacl(name: &str) -> Vec<(u8, String)> {
    let client = OpenOptions::new()
        .read(true)
        .open(format!(r"\\.\pipe\{name}"))
        .expect("client opens the pipe");
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            client.as_raw_handle(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, 0, "GetSecurityInfo on {name}");
    let mut size = ACL_SIZE_INFORMATION { AceCount: 0, AclBytesInUse: 0, AclBytesFree: 0 };
    let read = unsafe {
        GetAclInformation(
            dacl,
            (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    assert_ne!(read, 0, "GetAclInformation: {}", io::Error::last_os_error());
    let entries = (0..size.AceCount)
        .map(|index| {
            let mut ace = null_mut();
            assert_ne!(unsafe { GetAce(dacl, index, &mut ace) }, 0, "GetAce {index}");
            let ace = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            let sid = (&ace.SidStart as *const u32).cast_mut().cast::<c_void>();
            (ace.Header.AceType, sid_string(sid))
        })
        .collect();
    unsafe { LocalFree(descriptor) };
    entries
}

fn sid_string(sid: *mut c_void) -> String {
    let mut text = null_mut();
    assert_ne!(unsafe { ConvertSidToStringSidW(sid, &mut text) }, 0, "ConvertSidToStringSidW");
    let sid = unsafe { U16CStr::from_ptr_str(text) }.to_string_lossy();
    unsafe { LocalFree(text.cast()) };
    sid
}

/// The current user's SID as `whoami` prints it, independent of the code under test.
fn current_user_sid() -> String {
    let output = Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output().expect("whoami runs");
    let line = String::from_utf8_lossy(&output.stdout);
    line.trim().rsplit(',').next().expect("whoami prints a SID").trim_matches('"').to_owned()
}
