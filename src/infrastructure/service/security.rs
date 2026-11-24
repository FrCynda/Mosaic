//! The named pipe's access control. The service runs as LocalSystem and indexes
//! every volume, so the pipe must let a *non-elevated* user connect while
//! excluding anonymous/remote callers.

use std::iter::once;
use std::mem::size_of;
use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

const SDDL_REVISION_1: u32 = 1;

/// DACL: Authenticated Users get generic read+write (duplex request/response);
/// SYSTEM and Administrators get full control. No Everyone (`WD`) or Anonymous
/// (`AN`) ACE. No owner/group clause, so the owner defaults to the creating
/// principal — LocalSystem for the service — which avoids needing
/// `SeRestorePrivilege` to set an explicit owner (and lets the in-process test
/// create the pipe as a standard user).
const PIPE_SDDL: &str = "D:(A;;GRGW;;;AU)(A;;GA;;;SY)(A;;GA;;;BA)";

/// Owns a security descriptor plus a `SECURITY_ATTRIBUTES` referencing it, for
/// passing to `CreateNamedPipeW`. Frees the descriptor on drop.
pub struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attrs: SECURITY_ATTRIBUTES,
}

// The descriptor is owned exclusively and only read (during pipe creation on the
// owning thread), so moving the value across threads is sound.
unsafe impl Send for PipeSecurity {}

impl PipeSecurity {
    /// Build the pipe security from the fixed SDDL.
    pub fn new() -> Result<Self, String> {
        let wide: Vec<u16> = PIPE_SDDL.encode_utf16().chain(once(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `wide` is a valid null-terminated SDDL string; `descriptor` is
        // a valid out-pointer the call fills with a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "failed to build pipe security descriptor (error {})",
                unsafe { GetLastError() }
            ));
        }
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        Ok(Self { descriptor, attrs })
    }

    /// Pointer to the `SECURITY_ATTRIBUTES`, valid for `&self`'s lifetime.
    pub fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        &self.attrs
    }
}

/// May `client` read the contents of `path`? The service reads every file as SYSTEM; this keeps a content search
/// from telling a user which words are in files they couldn't open themselves. Checks the file's own DACL (the
/// caller's traverse privilege skips the folders above); fails closed when the descriptor can't be read.
pub fn can_read(client: &super::pipe::ClientToken, path: &str) -> bool {
    use windows_sys::Win32::Security::{
        AccessCheck, GetFileSecurityW, DACL_SECURITY_INFORMATION, GENERIC_MAPPING, GROUP_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PRIVILEGE_SET,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_DATA,
    };
    let w: Vec<u16> = path.encode_utf16().chain(once(0)).collect();
    let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    // SAFETY: a NUL-terminated path; the descriptor buffer is sized by the first call and u64-aligned.
    unsafe {
        let mut len = 0u32;
        GetFileSecurityW(w.as_ptr(), info, ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return false;
        }
        let mut sd = vec![0u64; (len as usize).div_ceil(8)];
        if GetFileSecurityW(w.as_ptr(), info, sd.as_mut_ptr().cast(), len, &mut len) == 0 {
            return false;
        }
        let mapping = GENERIC_MAPPING {
            GenericRead: FILE_GENERIC_READ,
            GenericWrite: FILE_GENERIC_WRITE,
            GenericExecute: FILE_GENERIC_EXECUTE,
            GenericAll: FILE_ALL_ACCESS,
        };
        let mut privs: PRIVILEGE_SET = std::mem::zeroed();
        let mut privs_len = size_of::<PRIVILEGE_SET>() as u32;
        let (mut granted, mut status) = (0u32, 0i32);
        AccessCheck(sd.as_mut_ptr().cast(), client.0, FILE_READ_DATA, &mapping, &mut privs, &mut privs_len, &mut granted, &mut status) != 0
            && status != 0
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: `descriptor` was allocated by the conversion call above.
        unsafe {
            LocalFree(self.descriptor as _);
        }
    }
}
