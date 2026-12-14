//! A folder only SYSTEM and administrators can reach, for data gathered from every user's files (the content
//! index). `%ProgramData%` lets any user read what's there, and create it first.

use std::ffi::c_void;
use std::io;
use std::iter::once;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

/// Owned by Administrators; SYSTEM and Administrators only, passed on to what's inside, nothing from the parent.
const ADMINS_ONLY: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// Owners trusted to have set a folder's permissions: SYSTEM, Administrators.
const ADMINS: [&str; 2] = ["S-1-5-18", "S-1-5-32-544"];
const REPARSE_POINT: u32 = 0x400;

/// Make `dir` SYSTEM's and administrators' alone ([`ensure_with`]). Only they can: anyone else is refused before
/// anything is touched.
pub fn ensure(dir: &Path) -> io::Result<()> {
    if !is_admin() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "only SYSTEM or an administrator may hold this folder"));
    }
    ensure_with(dir, ADMINS_ONLY, &ADMINS)
}

fn is_admin() -> bool {
    let mut admins = [0u64; 9]; // SECURITY_MAX_SID_SIZE, aligned
    let mut size = std::mem::size_of_val(&admins) as u32;
    let mut member = 0;
    // SAFETY: the buffer holds any SID; a null token asks about the calling thread's own.
    unsafe {
        CreateWellKnownSid(WinBuiltinAdministratorsSid, null_mut(), admins.as_mut_ptr().cast(), &mut size) != 0
            && CheckTokenMembership(null_mut(), admins.as_mut_ptr().cast(), &mut member) != 0
            && member != 0
    }
}

/// `dir`, a real folder whose owner is one of `owners` and whose permissions are its own (not inherited) — kept as
/// it is when it already is one, else removed with all it holds and made anew with `sddl`.
fn ensure_with(dir: &Path, sddl: &str, owners: &[&str]) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_attributes() & REPARSE_POINT != 0 => {
            // the link itself, never what it points at
            std::fs::remove_dir(dir).or_else(|_| std::fs::remove_file(dir))?;
        }
        Ok(m) if m.is_dir() => {
            if locked(dir, owners) {
                return Ok(());
            }
            // moved aside first: whoever made it may have left it so it can't be emptied, and the name must be free
            let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            let mut aside = dir.as_os_str().to_owned();
            aside.push(format!(".untrusted-{since}"));
            std::fs::rename(dir, &aside)?;
            let _ = std::fs::remove_dir_all(&aside); // does not follow links inside either
        }
        Ok(_) => std::fs::remove_file(dir)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    create(dir, sddl) // fails if someone made it in between: better no index than theirs
}

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(once(0)).collect()
}

/// Whether `dir`'s owner is one of `owners` and its permissions don't come from the parent: only they, or an
/// administrator, can have made it so.
fn locked(dir: &Path, owners: &[&str]) -> bool {
    let path = wide(dir);
    // SAFETY: `path` is null-terminated; the descriptor and the SID string are each freed once.
    unsafe {
        let (mut owner, mut sd): (PSID, *mut c_void) = (null_mut(), null_mut());
        let parts = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        if GetNamedSecurityInfoW(path.as_ptr(), SE_FILE_OBJECT, parts, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd) != 0 {
            return false;
        }
        let (mut control, mut revision) = (0, 0);
        let protected = GetSecurityDescriptorControl(sd, &mut control, &mut revision) != 0 && control & SE_DACL_PROTECTED != 0;
        let mut text: *mut u16 = null_mut();
        let trusted = ConvertSidToStringSidW(owner, &mut text) != 0 && {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            owners.contains(&sid.as_str())
        };
        LocalFree(sd);
        protected && trusted
    }
}

fn create(dir: &Path, sddl: &str) -> io::Result<()> {
    let (path, sddl) = (wide(dir), wide(sddl));
    // SAFETY: both strings are null-terminated; the descriptor is freed once, after its last use.
    unsafe {
        let mut sd: *mut c_void = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let made = if CreateDirectoryW(path.as_ptr(), &attributes) != 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
        LocalFree(sd);
        made
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::service::access::tests::Scratch;

    fn my_sid() -> String {
        let out = std::process::Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().rsplit(',').next().unwrap().trim_matches('"').to_string()
    }

    /// The permissions, as `icacls` prints them, one entry a line.
    fn acl(dir: &Path) -> String {
        let out = std::process::Command::new("icacls").arg(dir).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn only(me: &str) -> (String, [&str; 1]) {
        (format!("O:{me}D:P(A;OICI;FA;;;{me})"), [me])
    }

    #[test]
    fn a_new_folder_is_reachable_by_its_owners_alone() {
        let s = Scratch::new("locked-new");
        let (dir, me) = (s.0.join("index"), my_sid());
        let (sddl, owners) = only(&me);
        ensure_with(&dir, &sddl, &owners).unwrap();
        let acl = acl(&dir);
        assert_eq!(acl.matches(":(").count(), 1, "{acl}");
        assert!(!acl.contains("(I)"), "inherited: {acl}");
    }

    #[test]
    fn a_locked_folder_is_kept_with_what_it_holds() {
        let s = Scratch::new("locked-kept");
        let (dir, me) = (s.0.join("index"), my_sid());
        let (sddl, owners) = only(&me);
        ensure_with(&dir, &sddl, &owners).unwrap();
        std::fs::write(dir.join("seg"), "x").unwrap();
        ensure_with(&dir, &sddl, &owners).unwrap();
        assert!(dir.join("seg").exists());
    }

    #[test]
    fn a_folder_left_open_is_made_anew() {
        let s = Scratch::new("locked-open");
        let (dir, me) = (s.0.join("index"), my_sid());
        std::fs::create_dir(&dir).unwrap(); // as an earlier version did: whatever the parent allows
        std::fs::write(dir.join("planted"), "x").unwrap();
        let (sddl, owners) = only(&me);
        ensure_with(&dir, &sddl, &owners).unwrap();
        assert!(!dir.join("planted").exists());
        assert!(!acl(&dir).contains("(I)"));
    }

    #[test]
    fn a_folder_that_refuses_to_be_emptied_is_moved_aside() {
        let s = Scratch::new("locked-stubborn");
        let (dir, me) = (s.0.join("index"), my_sid());
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("planted"), "x").unwrap();
        crate::infrastructure::service::access::tests::deny_read(&dir); // can't be listed, so not deleted
        let (sddl, owners) = only(&me);
        ensure_with(&dir, &sddl, &owners).unwrap();
        assert!(!dir.join("planted").exists());
        assert!(!acl(&dir).contains("(I)"));
    }

    #[test]
    fn a_junction_in_its_place_is_removed_not_followed() {
        let s = Scratch::new("locked-junction");
        let (dir, target, me) = (s.0.join("index"), s.0.join("target"), my_sid());
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("precious"), "x").unwrap();
        let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&dir).arg(&target).output().unwrap().status.success();
        assert!(ok);
        let (sddl, owners) = only(&me);
        ensure_with(&dir, &sddl, &owners).unwrap();
        assert!(target.join("precious").exists());
        assert!(!dir.join("precious").exists());
    }

    #[test]
    fn a_folder_someone_else_owns_is_not_trusted() {
        let s = Scratch::new("locked-owner");
        let (dir, me) = (s.0.join("index"), my_sid());
        let (sddl, owners) = only(&me);
        ensure_with(&dir, &sddl, &owners).unwrap();
        std::fs::write(dir.join("planted"), "x").unwrap();
        ensure_with(&dir, &sddl, &["S-1-5-18"]).unwrap(); // only SYSTEM's would be kept
        assert!(!dir.join("planted").exists());
    }
}
