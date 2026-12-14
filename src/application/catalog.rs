//! Aggregates one [`SearchIndex`] per volume into a single searchable catalog.
//! Each volume keeps its own MFT record numbering and path root; searches fan
//! out across volumes and merge into one globally-ranked result set.

use std::time::Instant;

use parking_lot::Mutex;
use rayon::prelude::*;

use crate::application::index::{name_cmp, Hit, NameKey, SearchIndex, SearchResult};
use crate::application::search::{extract_distinct, Matcher, SearchOptions, SortKey};
use crate::application::visibility::Visibility;

/// All indexed volumes.
#[derive(Default)]
pub struct Catalog {
    volumes: Vec<SearchIndex>,
    /// Bumped on every mutation, so a cached view never outlives the entries it points at.
    generation: u64,
    /// The last query's full ranked order: paging (scrolling) slices it instead of re-searching.
    view: Mutex<Option<View>>,
    /// The last few folder listings' orders (each pane's, Home): a live refresh asks again every couple of seconds
    /// while the disk is busy elsewhere, and gets these back unless something in the folder changed.
    listings: Mutex<std::collections::VecDeque<Listing>>,
    /// Indexes swapped in (`upsert_volume`).
    swaps: u64,
}

struct View {
    key: String,
    generation: u64,
    /// The index's rebuild epoch: positions from an older one point at other entries.
    epoch: u64,
    /// The index's change stamp the order is current with (see `SearchIndex::patch_all`).
    stamp: u64,
    order: Vec<u32>,
}

struct Listing {
    key: String,
    epoch: u64,
    /// The folders listed, and the index's change stamp when they were (see `SearchIndex::changed_under`).
    dirs: Vec<u32>,
    stamp: u64,
    order: Vec<u32>,
}
/// Listings kept, and the most entries one may hold (a drive root's `descendant`-sized listing isn't worth it).
const LISTINGS: usize = 8;
const LISTING_MAX: usize = 100_000;

impl Catalog {
    /// Insert a freshly-built volume index, replacing any prior index for the
    /// same drive.
    pub fn upsert_volume(&mut self, index: SearchIndex) {
        let drive = index.drive();
        self.generation += 1;
        self.listings.get_mut().clear(); // a new index counts its changes and epochs from zero again
        *self.view.get_mut() = None;
        self.swaps += 1;
        match self.volumes.iter_mut().find(|v| v.drive() == drive) {
            Some(slot) => *slot = index,
            None => self.volumes.push(index),
        }
    }

    /// Mutable access to a volume's index (used by its USN watcher).
    pub fn volume_mut(&mut self, drive: char) -> Option<&mut SearchIndex> {
        self.generation += 1;
        self.volumes.iter_mut().find(|v| v.drive() == drive)
    }

    /// Shared access to a volume's index (used by the cache saver).
    pub fn volume(&self, drive: char) -> Option<&SearchIndex> {
        self.volumes.iter().find(|v| v.drive() == drive)
    }

    /// Where every live, non-directory file is (volume, position) and each volume's rebuild epoch. The content scan
    /// reads the files from these in chunks (`files_at`): `all_files()` holds a ~120-byte path per file all at once,
    /// hundreds of MB over millions of files, for as long as the scan runs.
    pub fn file_positions(&self) -> (Vec<(u16, u32)>, Vec<u64>) {
        let mut refs = Vec::new();
        for (n, v) in self.volumes.iter().enumerate() {
            refs.extend(v.live_name_order().into_iter().filter(|&i| !v.hit(i).is_dir).map(|i| (n as u16, i)));
        }
        (refs, self.volumes.iter().map(|v| v.epoch()).collect())
    }

    /// The (path, mtime unix-seconds, size) of `refs`; `None` once an index was rebuilt since `file_positions`
    /// (its positions then point at other entries).
    pub fn files_at(&self, refs: &[(u16, u32)], epochs: &[u64]) -> Option<Vec<(String, i64, i64)>> {
        if self.volumes.iter().map(|v| v.epoch()).ne(epochs.iter().copied()) {
            return None;
        }
        Some(refs.iter().filter(|&&(n, i)| self.volumes[n as usize].contains(i)).map(|&(n, i)| {
            let h = self.volumes[n as usize].hit(i);
            (h.path, h.modified / 1000, h.size)
        }).collect())
    }

    /// Search every volume and return one merged, ranked, truncated result set.
    pub fn search(&self, opts: &SearchOptions) -> SearchResult {
        self.search_as(opts, None)
    }

    /// [`Self::search`] as `viewer` may see it (`None`: everything).
    pub fn search_as(&self, opts: &SearchOptions, viewer: Option<&dyn Visibility>) -> SearchResult {
        let start = Instant::now();
        // `distinct:`/`unique:` aggregates over the whole ranked result, not a per-entry test, so
        // it's pulled out of the query before compiling and applied after ranking below.
        let (query, distinct) = extract_distinct(&opts.query);
        let opts_owned;
        let opts = if distinct.is_some() {
            opts_owned = SearchOptions { query, ..opts.clone() };
            &opts_owned
        } else {
            opts
        };
        let matcher = match Matcher::compile(opts) {
            Ok(m) => m,
            Err(e) => return SearchResult::error(e, start.elapsed().as_millis()),
        };

        let contents = matcher.reads_contents();
        // what this viewer may see of a volume's ranked order; and a row as they may know it: a folder's total counts
        // files at any depth, seen or not
        let visible = |v: &SearchIndex, order: &mut Vec<u32>| {
            if let Some(vis) = viewer {
                v.retain_visible(order, vis, contents);
                if matches!(opts.sort, SortKey::Size) {
                    v.unrank_folder_sizes(order, opts);
                }
            }
        };
        let row = |v: &SearchIndex, i: u32| {
            let mut hit = v.hit(i);
            if viewer.is_some() && hit.is_dir {
                hit.size = -1;
            }
            hit
        };

        let mut result = match self.volumes.as_slice() {
            [] => SearchResult {
                total: 0,
                took_ms: 0,
                hits: Vec::new(),
                error: None,
                capped: false,
                stamp: None,
            },
            [only] => {
                // a listing's version: its stamp, told apart from a rescanned index's (which counts from zero again)
                let version = |stamp: u64| stamp ^ self.swaps << 48;
                let page = |order: &[u32], stamp: Option<u64>| SearchResult {
                    total: order.len(),
                    took_ms: 0,
                    hits: {
                        let mut rows: Vec<u32> = order.iter().skip(opts.offset).take(opts.limit).copied().filter(|&i| only.contains(i)).collect();
                        // an older order pages on as it was: what has since moved out of sight is left out here
                        if let Some(vis) = viewer {
                            only.retain_visible(&mut rows, vis, contents);
                        }
                        rows.iter().map(|&i| row(only, i)).collect()
                    },
                    error: None,
                    capped: false,
                    stamp: stamp.map(version),
                };
                // everything but the page window identifies the ranked order; a distinct field
                // changes what that order contains, so it must be part of the cache key too.
                let mut key = serde_json::to_string(&SearchOptions { offset: 0, limit: 0, ..opts.clone() }).unwrap_or_default();
                if let Some(f) = &distinct {
                    key += &format!("\0distinct={f}");
                }
                if let Some(vis) = viewer {
                    key += &format!("\0viewer={}", vis.key());
                }
                // Only a new or refreshed search (its first page) re-ranks after index changes; later pages reuse its
                // view, so disk churn (a re-rank every second or so) never stalls a scroll.
                // ponytail: rows can show a renamed/deleted entry until the next refresh (the UI re-runs on index change)
                let epoch = only.epoch();
                if let Some(v) = self.view.lock().as_mut().filter(|v| v.key == key && v.epoch == epoch) {
                    if opts.offset > 0 || v.generation == self.generation {
                        return page(&v.order, None);
                    }
                    // everything, by name (the empty search box): take in just what changed since
                    if matcher.matches_all() && matches!(opts.sort, SortKey::Name) && distinct.is_none() && only.patch_all(&mut v.order, v.stamp, opts) {
                        visible(only, &mut v.order); // the patch put back whatever changed, seen or not
                        (v.generation, v.stamp) = (self.generation, only.stamp());
                        return page(&v.order, None);
                    }
                }
                // a folder listing: the same order again unless something in or below the folder changed
                let dirs = if distinct.is_none() { only.listing_dirs(&matcher) } else { None };
                if let Some(dirs) = &dirs {
                    let mut ls = self.listings.lock();
                    if let Some(k) = ls.iter().position(|l| l.key == key && l.epoch == epoch && l.dirs == *dirs) {
                        if !only.changed_under(dirs, ls[k].stamp) {
                            let l = ls.remove(k).unwrap();
                            let res = page(&l.order, Some(l.stamp));
                            ls.push_back(l); // most recently used last
                            return res;
                        }
                        ls.remove(k);
                    }
                }
                let stamp = only.stamp();
                let mut order = only.ranked(opts, &matcher); // outside the lock: pages of the current view keep flowing
                visible(only, &mut order);
                if let Some(field) = &distinct {
                    order = dedup_order(order, field, |i| row(only, i));
                }
                let res = page(&order, dirs.as_ref().map(|_| stamp));
                if let Some(dirs) = dirs.filter(|_| order.len() <= LISTING_MAX) {
                    let mut ls = self.listings.lock();
                    if ls.len() == LISTINGS {
                        ls.pop_front();
                    }
                    ls.push_back(Listing { key: key.clone(), epoch, dirs, stamp, order: order.clone() });
                }
                // kept only when there are pages left to fetch: a result that fits in one page (the folder-icon
                // checks, `folder_kind`) would otherwise replace the list's view and make its next page re-rank
                if order.len() > opts.offset + opts.limit {
                    *self.view.lock() = Some(View { order, key, generation: self.generation, epoch, stamp });
                }
                res
            }
            // ponytail: no view cache across volumes (each page re-ranks); add a merged view if multi-drive scrolling lags
            many => {
                // each volume returns its top offset+limit; the merged list is then paged
                let mut per = opts.clone();
                per.limit = opts.offset + opts.limit;
                per.offset = 0;
                // distinct: each volume's own distinct rows (its plain top ones could all be one value), and every
                // value it has, for the total across volumes
                let ranked = |v: &SearchIndex| {
                    let mut order = v.ranked(opts, &matcher);
                    visible(v, &mut order);
                    order
                };
                let parts: Vec<(SearchResult, std::collections::HashSet<String>)> = many
                    .par_iter()
                    .map(|v| {
                        let mut order = ranked(v);
                        let keys = match &distinct {
                            Some(field) => {
                                order = dedup_order(order, field, |i| row(v, i));
                                order.iter().map(|&i| dedup_key(&row(v, i), field)).collect()
                            }
                            None => Default::default(),
                        };
                        let hits = order.iter().take(per.limit).map(|&i| row(v, i)).collect();
                        (SearchResult { total: order.len(), hits, ..Default::default() }, keys)
                    })
                    .collect();
                let mut total = parts.iter().map(|p| p.0.total).sum();
                let mut keys = std::collections::HashSet::new();
                let mut hits: Vec<Hit> = Vec::new();
                for (r, k) in parts {
                    hits.extend(r.hits);
                    keys.extend(k);
                }
                sort_hits(&mut hits, opts);
                if let Some(field) = &distinct {
                    dedup_hits(&mut hits, field);
                    total = keys.len(); // each value once, wherever it is
                }
                hits.drain(..opts.offset.min(hits.len()));
                hits.truncate(opts.limit);
                SearchResult {
                    total,
                    took_ms: 0,
                    hits,
                    error: None,
                    capped: false,
                    stamp: None,
                }
            }
        };

        result.took_ms = start.elapsed().as_millis();
        result
    }
}

/// Re-rank merged hits from multiple volumes by the requested column.
pub fn sort_hits(hits: &mut [Hit], opts: &SearchOptions) {
    if opts.folders_first {
        let asc = opts.ascending;
        let sort = opts.sort;
        // Directories first, then ordered within each group by the column.
        hits.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| ordered(hit_col_cmp(a, b, sort), asc))
        });
        return;
    }
    match opts.sort {
        SortKey::Name => hits.sort_by_cached_key(|h| NameKey(h.name.to_lowercase())),
        SortKey::Path => hits.sort_by_key(|h| h.path.to_lowercase()),
        SortKey::Size => hits.sort_by_key(|h| h.size),
        SortKey::Modified => hits.sort_by_key(|h| h.modified),
        SortKey::Created => hits.sort_by_key(|h| h.created),
        SortKey::Accessed => hits.sort_by_key(|h| h.accessed),
        SortKey::Ext => hits.sort_by_key(hit_ext),
        SortKey::Attributes => hits.sort_by_key(|h| h.attributes),
    }
    if !opts.ascending {
        hits.reverse();
    }
}

fn ordered(ord: std::cmp::Ordering, ascending: bool) -> std::cmp::Ordering {
    if ascending {
        ord
    } else {
        ord.reverse()
    }
}

/// Lowercased extension of a hit's name (after the last dot), or `""`. A leading
/// dot is a dotfile, not an extension, and directories have no extension —
/// matching the UI's Ext column so the sort agrees with what's displayed.
fn hit_ext(h: &Hit) -> String {
    if h.is_dir {
        return String::new();
    }
    match h.name.rfind('.') {
        Some(i) if i > 0 => h.name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// `distinct:field` key for one hit: `field` is `name` (case-insensitive), `ext`, or `size`.
fn dedup_key(h: &Hit, field: &str) -> String {
    match field {
        "ext" => hit_ext(h),
        "size" => h.size.to_string(),
        _ => h.name.to_lowercase(),
    }
}

/// Drop every hit after the first with a given `distinct:field` value, keeping ranked order.
fn dedup_hits(hits: &mut Vec<Hit>, field: &str) {
    let mut seen = std::collections::HashSet::new();
    hits.retain(|h| seen.insert(dedup_key(h, field)));
}

/// Same as `dedup_hits`, but over a single volume's ranked record order directly, so the caller
/// can cache the already-deduped order (see the view cache above) instead of re-deduping per page.
fn dedup_order(order: Vec<u32>, field: &str, hit: impl Fn(u32) -> Hit) -> Vec<u32> {
    let mut seen = std::collections::HashSet::new();
    order.into_iter().filter(|&i| seen.insert(dedup_key(&hit(i), field))).collect()
}

/// Compare two merged hits by a sort column, ascending.
fn hit_col_cmp(a: &Hit, b: &Hit, sort: SortKey) -> std::cmp::Ordering {
    match sort {
        SortKey::Name => name_cmp(&a.name.to_lowercase(), &b.name.to_lowercase()),
        SortKey::Path => a.path.to_lowercase().cmp(&b.path.to_lowercase()),
        SortKey::Size => a.size.cmp(&b.size),
        SortKey::Modified => a.modified.cmp(&b.modified),
        SortKey::Created => a.created.cmp(&b.created),
        SortKey::Accessed => a.accessed.cmp(&b.accessed),
        SortKey::Ext => hit_ext(a).cmp(&hit_ext(b)),
        SortKey::Attributes => a.attributes.cmp(&b.attributes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(name: &str, is_dir: bool) -> Hit {
        Hit {
            name: name.into(),
            path: format!("C:\\{name}"),
            size: if is_dir { -1 } else { 1 },
            modified: 0,
            created: 0,
            accessed: 0,
            attributes: 0,
            is_dir,
        }
    }

    fn opts(sort: SortKey, ascending: bool, folders_first: bool) -> SearchOptions {
        SearchOptions {
            sort,
            ascending,
            folders_first,
            ..SearchOptions::default()
        }
    }

    fn names(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.name.as_str()).collect()
    }

    /// May list every folder but those named.
    struct Deny(u64, &'static [&'static str]);

    impl Visibility for Deny {
        fn key(&self) -> u64 {
            self.0
        }
        fn lists(&self, _: char, _: u32, path: &dyn Fn() -> String) -> bool {
            !self.1.contains(&path().as_str())
        }
    }

    const BOB: Deny = Deny(1, &[r"C:\users\bob"]);
    const ALL: Deny = Deny(2, &[]);

    fn raw(record: u64, parent: u64, name: &str, is_dir: bool) -> crate::application::RawRecord {
        crate::application::RawRecord {
            record_no: record,
            parent_no: parent,
            seq: 0,
            parent_seq: 0,
            name: name.into(),
            is_dir,
            size: (!is_dir).then_some(10),
            modified_ft: 0,
            created_ft: 0,
            accessed_ft: 0,
            attributes: if is_dir { 0x10 } else { 0 },
        }
    }

    /// `users\bob\diary.txt`, `users\bob\deep\plan.txt`, `users\public.txt`, and an empty folder `users\bob\hollow`.
    fn volume(drive: char) -> SearchIndex {
        let mut v = SearchIndex::from_parts(drive, Vec::new(), Vec::new());
        for r in [
            raw(10, 5, "users", true),
            raw(11, 10, "bob", true),
            raw(12, 11, "diary.txt", false),
            raw(13, 11, "deep", true),
            raw(14, 13, "plan.txt", false),
            raw(15, 10, "public.txt", false),
            raw(16, 11, "hollow", true),
        ] {
            v.apply_upsert(r);
        }
        v
    }

    fn catalog(drives: &str) -> Catalog {
        let mut c = Catalog::default();
        drives.chars().for_each(|d| c.upsert_volume(volume(d)));
        c
    }

    fn ask(c: &Catalog, v: &Deny, query: &str) -> SearchResult {
        c.search_as(&SearchOptions { query: query.into(), limit: 100, ..SearchOptions::default() }, Some(v))
    }

    fn sorted(r: &SearchResult) -> Vec<&str> {
        let mut n = names(&r.hits);
        n.sort_unstable();
        n
    }

    #[test]
    fn nothing_below_an_unlistable_folder_is_found_or_counted() {
        let c = catalog("C");
        let r = ask(&c, &BOB, "");
        // `bob` itself is a name in `users`, which may be listed; nothing under it, at any depth
        assert_eq!(sorted(&r), ["bob", "public.txt", "users"]);
        assert_eq!(r.total, 3);
        assert_eq!(ask(&c, &BOB, "diary").total, 0);
        assert_eq!(ask(&c, &BOB, "plan").total, 0);
        assert_eq!(ask(&c, &BOB, r#"child:"C:\users\bob""#).total, 0);
    }

    #[test]
    fn one_viewers_cached_results_are_not_anothers() {
        let c = catalog("C");
        let page = |v: &Deny, offset| c.search_as(&SearchOptions { limit: 2, offset, ..SearchOptions::default() }, Some(v));
        assert_eq!(page(&ALL, 0).total, 7);
        assert_eq!(page(&BOB, 0).total, 3);
        assert_eq!(page(&BOB, 2).total, 3);
        assert_eq!(page(&ALL, 2).total, 7);
        let child = r#"child:"C:\users\bob""#;
        assert_eq!(ask(&c, &ALL, child).total, 3);
        assert_eq!(ask(&c, &BOB, child).total, 0);
    }

    #[test]
    fn files_made_after_the_view_was_ranked_stay_hidden() {
        let mut c = catalog("C");
        let first = |c: &Catalog| c.search_as(&SearchOptions { limit: 2, ..SearchOptions::default() }, Some(&BOB));
        assert_eq!(first(&c).total, 3);
        c.volume_mut('C').unwrap().apply_upsert(raw(20, 11, "new.txt", false));
        assert_eq!(first(&c).total, 3);
        assert_eq!(ask(&c, &BOB, "new").total, 0);
    }

    #[test]
    fn an_unlistable_folder_tells_neither_its_size_nor_whether_it_is_empty() {
        let c = catalog("C");
        let bob = ask(&c, &BOB, "bob");
        assert_eq!(bob.hits[0].size, -1);
        assert_eq!(c.search(&SearchOptions { query: "bob".into(), limit: 9, ..SearchOptions::default() }).hits[0].size, 20);
        // a folder above it totals what's inside `bob` too
        assert_eq!(ask(&c, &BOB, "users folder:").hits[0].size, -1);
        assert_eq!(ask(&c, &BOB, "!empty: bob").total, 0);
        assert_eq!(ask(&c, &BOB, "empty: bob").total, 0);
    }

    #[test]
    fn folder_totals_shape_neither_the_order_nor_the_count() {
        let mut c = catalog("C");
        for r in [raw(30, 5, "a-big", true), raw(31, 30, "x.bin", false), raw(32, 30, "y.bin", false), raw(33, 5, "b-small", true)] {
            c.volume_mut('C').unwrap().apply_upsert(r);
        }
        let by_size = |ascending, query: &str| c.search_as(&SearchOptions { query: query.into(), limit: 100, sort: SortKey::Size, ascending, ..SearchOptions::default() }, Some(&ALL));
        assert_eq!(names(&by_size(true, "folder: -").hits), ["a-big", "b-small"]);
        assert_eq!(names(&by_size(false, "folder: -").hits), ["b-small", "a-big"]);
        // every folder's size is unknown to them: one value
        assert_eq!(by_size(true, "folder: distinct:size").total, 1);
        assert_eq!(catalog("CD").search_as(&SearchOptions { query: "folder: distinct:size".into(), limit: 9, ..SearchOptions::default() }, Some(&ALL)).total, 1);
    }

    #[test]
    fn a_folder_moved_out_of_sight_takes_its_entries_from_later_pages() {
        let mut c = catalog("C");
        c.volume_mut('C').unwrap().apply_upsert(raw(40, 10, "work", true));
        c.volume_mut('C').unwrap().apply_upsert(raw(41, 40, "zz-notes.txt", false));
        let page = |c: &Catalog, offset| c.search_as(&SearchOptions { limit: 2, offset, ..SearchOptions::default() }, Some(&BOB));
        assert!(page(&c, 0).total > 2);
        c.volume_mut('C').unwrap().apply_upsert(raw(40, 11, "work", true)); // into `bob`
        let later: Vec<String> = (1..4).flat_map(|n| page(&c, n * 2).hits).map(|h| h.path).collect();
        assert!(later.iter().all(|p| !p.contains("zz-notes")), "{later:?}");
    }

    #[test]
    fn an_entry_whose_folders_are_unknown_is_not_shown() {
        let mut c = catalog("C");
        c.volume_mut('C').unwrap().apply_upsert(raw(50, 999, "stray.txt", false));
        c.volume_mut('C').unwrap().apply_upsert(raw(51, 998, "stray-dir", true));
        c.volume_mut('C').unwrap().apply_upsert(raw(52, 51, "stray-too.txt", false));
        assert_eq!(ask(&c, &BOB, "stray").total, 0);
    }

    /// A tree deeper than the walk's bound, with branches hanging off it, is cut short, never a crash.
    #[test]
    fn a_very_deep_tree_is_no_crash() {
        let mut v = SearchIndex::from_parts('C', Vec::new(), Vec::new());
        let depth = 4300u64;
        for n in 0..depth {
            v.apply_upsert(raw(100 + n, if n == 0 { 5 } else { 99 + n }, "d", true));
        }
        v.apply_upsert(raw(9000, 99 + depth, "probe", false));
        for k in 0..30 {
            // a side folder near the bottom: its walk up goes further than the deepest one's did
            v.apply_upsert(raw(10_000 + k, 100 + depth - 100 + k, "side", true));
            v.apply_upsert(raw(11_000 + k, 10_000 + k, "probe", false));
        }
        let mut c = Catalog::default();
        c.upsert_volume(v);
        assert!(ask(&c, &ALL, "probe").total <= 31);
    }

    #[test]
    fn distinct_and_several_drives_are_filtered_too() {
        assert_eq!(ask(&catalog("C"), &BOB, "distinct:ext").total, 2);
        let d = Deny(3, &[r"C:\users\bob", r"D:\users\bob"]);
        let c = catalog("CD");
        let r = ask(&c, &d, "txt");
        assert_eq!(sorted(&r), ["public.txt", "public.txt"]);
        assert_eq!(r.total, 2);
        assert_eq!(ask(&c, &d, "distinct:name txt").total, 1);
        assert!(ask(&c, &d, "bob").hits.iter().all(|h| h.size == -1));
    }

    #[test]
    fn folders_first_groups_dirs_then_sorts_within() {
        let mut hits = vec![
            hit("b.txt", false),
            hit("zdir", true),
            hit("a.txt", false),
            hit("adir", true),
        ];
        sort_hits(&mut hits, &opts(SortKey::Name, true, true));
        assert_eq!(names(&hits), ["adir", "zdir", "a.txt", "b.txt"]);
    }

    #[test]
    fn folders_first_keeps_dirs_on_top_when_descending() {
        let mut hits = vec![hit("b.txt", false), hit("adir", true), hit("a.txt", false)];
        sort_hits(&mut hits, &opts(SortKey::Name, false, true));
        // Dirs stay grouped on top; files within the group reverse.
        assert_eq!(names(&hits), ["adir", "b.txt", "a.txt"]);
    }

    #[test]
    fn ext_sort_orders_by_extension() {
        let mut hits = vec![
            hit("a.zip", false),
            hit("b.doc", false),
            hit("c.png", false),
        ];
        sort_hits(&mut hits, &opts(SortKey::Ext, true, false));
        assert_eq!(names(&hits), ["b.doc", "c.png", "a.zip"]);
    }

    #[test]
    fn extract_distinct_pulls_the_field_and_cleans_the_query() {
        let (rest, field) = extract_distinct("report distinct:ext memo");
        assert_eq!(rest, "report memo");
        assert_eq!(field.as_deref(), Some("ext"));

        let (rest, field) = extract_distinct("just a name search");
        assert_eq!(rest, "just a name search");
        assert!(field.is_none());

        // An unrecognised field drops the operator without touching the query's `name` field kind.
        let (rest, field) = extract_distinct("report distinct:bogus");
        assert_eq!(rest, "report");
        assert!(field.is_none());
    }

    #[test]
    fn dedup_hits_keeps_first_occurrence_by_field() {
        let mut hits = vec![hit("a.zip", false), hit("b.zip", false), hit("c.doc", false)];
        dedup_hits(&mut hits, "ext");
        assert_eq!(names(&hits), ["a.zip", "c.doc"]);

        let mut same_size = vec![
            Hit { size: 100, ..hit("a.txt", false) },
            Hit { size: 200, ..hit("b.txt", false) },
            Hit { size: 100, ..hit("c.txt", false) },
        ];
        dedup_hits(&mut same_size, "size");
        assert_eq!(names(&same_size), ["a.txt", "b.txt"]);
    }
}
