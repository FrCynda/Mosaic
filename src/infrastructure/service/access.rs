//! The Windows side of `application::visibility`: the pipe client's own token, checked against the security
//! descriptor of each folder (and, for content search, each file) before it is named to them. The service reads the
//! descriptors as SYSTEM and asks `AccessCheck` what the client could do with them.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::iter::once;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

use crate::application::visibility::Visibility;

/// `FILE_LIST_DIRECTORY` on a folder, `FILE_READ_DATA` on a file: the same bit.
const READ: u32 = 1;

/// How long an answer about a folder is trusted. The journal watcher drops it at once when the folder's permissions
/// change ([`forget`]); this is for a volume it can't watch.
const TRUSTED_FOR: Duration = Duration::from_secs(600);
/// Folders remembered before starting over.
const REMEMBERED: usize = 2_000_000;

/// (drive, folder record) -> what each viewer was told: (viewer key, may list, when asked).
type Answers = HashMap<(char, u32), Vec<(u64, bool, Instant)>>;
static ANSWERS: LazyLock<RwLock<Answers>> = LazyLock::new(Default::default);
/// Counts remembered answers dropped: ranked results built before no longer stand.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// A pipe client, as far as what they may see.
pub struct Viewer {
    /// Their impersonation token (identification only: it can be asked about, not acted with).
    token: HANDLE,
    key: u64,
    unrestricted: bool,
    /// Folder path -> may list, for [`Self::reads`] within this request.
    paths: Mutex<HashMap<String, bool>>,
}

// SAFETY: a token handle is only read (`AccessCheck`), which any thread may do at once.
unsafe impl Send for Viewer {}
unsafe impl Sync for Viewer {}

impl Drop for Viewer {
    fn drop(&mut self) {
        // SAFETY: opened by `of_client`, closed once.
        unsafe { CloseHandle(self.token) };
    }
}

impl Viewer {
    pub fn of_client(pipe: HANDLE) -> Result<Viewer, String> {
        let failed = |what: &str| format!("could not tell who is searching ({what}: {})", std::io::Error::last_os_error());
        // SAFETY: a connected server pipe handle; the thread is itself again before anything else runs on it.
        let token = unsafe {
            if ImpersonateNamedPipeClient(pipe) == 0 {
                return Err(failed("impersonate"));
            }
            let mut token = null_mut();
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
            let error = failed("token");
            assert!(RevertToSelf() != 0, "stuck impersonating a client");
            if opened == 0 {
                return Err(error);
            }
            token
        };
        let mut viewer = Viewer { token, key: 0, unrestricted: false, paths: Default::default() };
        viewer.identify().ok_or_else(|| failed("identity"))?;
        Ok(viewer)
    }

    /// Fill in `key` and `unrestricted`. The key covers everything an access check looks at, so two tokens of one
    /// logon that may see different things (a sandboxed process) never share answers.
    fn identify(&mut self) -> Option<()> {
        let mut hash = DefaultHasher::new();
        let user = self.info(TokenUser)?;
        let groups = self.info(TokenGroups)?;
        let restricted = self.info(TokenRestrictedSids)?;
        let level = self.info(TokenIntegrityLevel)?;
        let container = self.info(TokenIsAppContainer)?;
        // SAFETY: each buffer holds the structure its class names, with SIDs inside the same buffer.
        unsafe {
            let user = (*(user.as_ptr() as *const TOKEN_USER)).User.Sid;
            hash_sid(user, &mut hash);
            for list in [&groups, &restricted] {
                let g = list.as_ptr() as *const TOKEN_GROUPS;
                let all = std::slice::from_raw_parts((*g).Groups.as_ptr(), (*g).GroupCount as usize);
                all.len().hash(&mut hash);
                for one in all {
                    hash_sid(one.Sid, &mut hash);
                    one.Attributes.hash(&mut hash);
                }
            }
            hash_sid((*(level.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid, &mut hash);
            (*(container.as_ptr() as *const u32)).hash(&mut hash);

            let mut admins = [0u64; 9]; // SECURITY_MAX_SID_SIZE, aligned
            let mut size = std::mem::size_of_val(&admins) as u32;
            let mut member = 0;
            if CreateWellKnownSid(WinBuiltinAdministratorsSid, null_mut(), admins.as_mut_ptr().cast(), &mut size) == 0
                || CheckTokenMembership(self.token, admins.as_mut_ptr().cast(), &mut member) == 0
            {
                return None;
            }
            // deny-only (an administrator who hasn't elevated) is not membership
            self.unrestricted = member != 0 || IsWellKnownSid(user, WinLocalSystemSid) != 0;
        }
        self.key = hash.finish();
        Some(())
    }

    /// `GetTokenInformation`, into a buffer aligned for the structures it returns.
    fn info(&self, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u64>> {
        let mut len = 0u32;
        // SAFETY: the first call asks for the size, the second fills a buffer of that size.
        unsafe {
            GetTokenInformation(self.token, class, null_mut(), 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
            (GetTokenInformation(self.token, class, buf.as_mut_ptr().cast(), len, &mut len) != 0).then_some(buf)
        }
    }

    /// Nothing to filter: SYSTEM, or an elevated administrator.
    pub fn unrestricted(&self) -> bool {
        self.unrestricted
    }

    /// Whether they could open the file at `path` and read it, having browsed there.
    pub fn reads(&self, path: &str) -> bool {
        if self.unrestricted {
            return true;
        }
        let folders = path.match_indices('\\').map(|(i, _)| {
            // the drive root keeps its backslash
            if i == 2 { &path[..3] } else { &path[..i] }
        });
        for folder in folders {
            let known = self.paths.lock().get(folder).copied();
            let may = known.unwrap_or_else(|| {
                let may = self.allows(folder);
                self.paths.lock().insert(folder.to_string(), may);
                may
            });
            if !may {
                return false;
            }
        }
        self.allows(path)
    }

    /// Whether the folder or file's security descriptor lets them read it. Anything that can't be read is a no.
    fn allows(&self, path: &str) -> bool {
        // past MAX_PATH, and names ending in a dot or space, need the literal form
        let wide: Vec<u16> = r"\\?\".encode_utf16().chain(path.encode_utf16()).chain(once(0)).collect();
        let parts = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
        let mapping = GENERIC_MAPPING { GenericRead: FILE_GENERIC_READ, GenericWrite: FILE_GENERIC_WRITE, GenericExecute: FILE_GENERIC_EXECUTE, GenericAll: FILE_ALL_ACCESS };
        // SAFETY: `wide` is null-terminated; `sd` is freed once; the out-pointers are valid for the call.
        unsafe {
            let mut sd: *mut c_void = null_mut();
            if GetNamedSecurityInfoW(wide.as_ptr(), SE_FILE_OBJECT, parts, null_mut(), null_mut(), null_mut(), null_mut(), &mut sd) != 0 {
                return false;
            }
            let mut privileges = [0u64; 32];
            let mut length = std::mem::size_of_val(&privileges) as u32;
            let (mut granted, mut status) = (0u32, 0);
            let ok = AccessCheck(sd, self.token, READ, &mapping, privileges.as_mut_ptr().cast(), &mut length, &mut granted, &mut status);
            LocalFree(sd);
            ok != 0 && status != 0
        }
    }
}

/// SAFETY: `sid` must be a valid SID.
unsafe fn hash_sid(sid: PSID, hash: &mut DefaultHasher) {
    if !sid.is_null() {
        std::slice::from_raw_parts(sid as *const u8, GetLengthSid(sid) as usize).hash(hash);
    }
}

impl Visibility for Viewer {
    fn key(&self) -> u64 {
        // a permission change above a listed folder touches nothing inside it: only the key says it happened
        self.key.wrapping_add(DROPPED.load(Ordering::Relaxed))
    }

    fn lists(&self, drive: char, record: u32, path: &dyn Fn() -> String) -> bool {
        if self.unrestricted {
            return true;
        }
        let known = ANSWERS.read().get(&(drive, record)).and_then(|a| a.iter().find(|a| a.0 == self.key).copied());
        if let Some((_, may, when)) = known {
            if when.elapsed() < TRUSTED_FOR {
                return may;
            }
        }
        let may = self.allows(&path());
        let mut answers = ANSWERS.write();
        if answers.len() >= REMEMBERED {
            answers.clear();
        }
        let a = answers.entry((drive, record)).or_default();
        a.retain(|a| a.0 != self.key && a.2.elapsed() < TRUSTED_FOR);
        a.push((self.key, may, Instant::now()));
        may
    }
}

/// The folder was made or deleted: its number names another now, so ask again next time. Ranked results need no
/// telling, the index's own change stamps cover what appears and goes.
pub fn forget(drive: char, record: u32) -> bool {
    ANSWERS.read().contains_key(&(drive, record)) && ANSWERS.write().remove(&(drive, record)).is_some()
}

/// The folder's permissions changed: ask again, and retire results ranked under the old answer.
pub fn permissions_changed(drive: char, record: u32) {
    if forget(drive, record) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::infrastructure::service::pipe::{connect, PipeServer};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// Held by tests that drop remembered answers (that changes every viewer's key) or compare keys.
    pub(crate) static SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// A scratch folder, its permissions put back and removed on drop.
    pub(crate) struct Scratch(pub PathBuf);

    impl Scratch {
        pub(crate) fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("mosaic-access-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            icacls(&self.0, &["/reset", "/T", "/C", "/Q"]);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn icacls(path: &Path, args: &[&str]) {
        let out = std::process::Command::new("icacls").arg(path).args(args).output().unwrap();
        assert!(out.status.success(), "icacls: {}", String::from_utf8_lossy(&out.stdout));
    }

    /// Takes reading (`RD`: listing a folder, reading a file) away from this user.
    pub(crate) fn deny_read(path: &Path) {
        let me = std::env::var("USERNAME").unwrap();
        icacls(path, &["/deny", &format!("{me}:(RD)")]);
    }

    /// This process as the service sees it when it connects.
    pub(crate) fn viewer(tag: &str) -> Viewer {
        let name = format!(r"\\.\pipe\att-test-access-{tag}-{}", std::process::id());
        let server_name = name.clone();
        let server = std::thread::spawn(move || {
            let mut conn = PipeServer::new(&server_name).unwrap().accept().unwrap();
            conn.read_exact(&mut [0u8; 1]).unwrap();
            conn.viewer().unwrap()
        });
        let mut client = connect(&name, Duration::from_secs(2)).unwrap();
        client.write_all(&[0]).unwrap();
        server.join().unwrap()
    }

    fn lists(v: &Viewer, record: u32, path: &Path) -> bool {
        v.lists('T', record, &|| path.to_str().unwrap().to_string())
    }

    #[test]
    fn a_folder_the_client_may_not_list_is_not_listable() {
        let s = Scratch::new("list");
        let private = s.0.join("private");
        std::fs::create_dir(&private).unwrap();
        deny_read(&private);
        let v = viewer("list");
        assert!(!v.unrestricted(), "run the tests unelevated");
        assert!(lists(&v, 1, &s.0));
        assert!(!lists(&v, 2, &private));
        assert!(!lists(&v, 3, &s.0.join("gone")));
    }

    #[test]
    fn reading_needs_the_file_and_every_folder_above_it() {
        let s = Scratch::new("read");
        let (private, open) = (s.0.join("private"), s.0.join("open.txt"));
        std::fs::create_dir(&private).unwrap();
        let (inside, secret) = (private.join("inside.txt"), s.0.join("secret.txt"));
        for f in [&open, &inside, &secret] {
            std::fs::write(f, "x").unwrap();
        }
        deny_read(&private);
        deny_read(&secret);
        let v = viewer("read");
        let reads = |p: &Path| v.reads(p.to_str().unwrap());
        assert!(reads(&open));
        assert!(!reads(&secret));
        assert!(!reads(&inside)); // the file itself still allows it
        assert!(!reads(&s.0.join("gone.txt")));
    }

    #[test]
    fn an_answer_is_kept_until_the_folder_changes() {
        let _one = SERIAL.lock();
        let s = Scratch::new("kept");
        let v = viewer("kept");
        assert!(lists(&v, 900, &s.0));
        deny_read(&s.0);
        assert!(lists(&v, 900, &s.0));
        forget('T', 900);
        assert!(!lists(&v, 900, &s.0));
    }

    #[test]
    fn a_dropped_answer_retires_results_cached_under_the_old_one() {
        let _one = SERIAL.lock();
        let s = Scratch::new("retire");
        let v = viewer("retire");
        assert!(lists(&v, 902, &s.0));
        let before = v.key();
        forget('T', 903); // never asked about: nothing was built on it
        assert_eq!(v.key(), before);
        forget('T', 902); // made or deleted: the index's own change stamps cover that
        assert_eq!(v.key(), before);
        assert!(lists(&v, 902, &s.0));
        permissions_changed('T', 902);
        assert_ne!(v.key(), before);
    }

    #[test]
    fn the_same_user_keeps_one_cache_key() {
        let _still = SERIAL.lock(); // other tests drop answers, which changes keys
        let (a, b) = (viewer("key-a"), viewer("key-b"));
        assert_eq!(a.key(), b.key());
        assert_ne!(a.key, 0);
    }
}
