//! Who a search is answered for. The service indexes every file on the machine as SYSTEM; what it sends back must
//! be no more than the asking user could find by browsing. Platform-free: the Windows side is
//! `infrastructure::service::access`.

/// The folders one viewer may list.
pub trait Visibility: Sync {
    /// Identifies what this viewer can see, so cached results are never shared with another.
    fn key(&self) -> u64;
    /// Whether the viewer may list folder `record` of `drive`; `path` builds its path (`C:\`, `C:\dir`) when the
    /// answer isn't already known.
    fn lists(&self, drive: char, record: u32, path: &dyn Fn() -> String) -> bool;
}
