# Autonomous improvement log

## Final summary
15 commits, then stopped as the loop prompt says. Nothing pushed, tagged, released or version-bumped.
- **Search features (no UI):** type shortcuts `audio:` `video:` `pic:` `doc:` `zip:` `exe:` `code:`; `count:N`;
  rolling dates `dm:past3days` / `last2weeks`; size words `size:tiny` ... `gigantic`; `distinct:` with a bad field
  no longer empties the results.
- **Speed:** name wildcards without a regex: `*.jpg` ~45 -> ~11 ms, `win*` ~27 -> ~10 ms, `*win*` ~31 -> ~14 ms,
  `*.j?g` ~48 -> ~29 ms. Service start does ~500 ms less CPU work: cache name check ~32 -> ~6 ms, name sort
  (`from_parts`) ~690 -> ~220 ms. Restart-to-ready over the pipe stayed ~2.7 s: dominated elsewhere.
- **Code health:** one `windows` crate (0.61) instead of two (34 -> 28 `windows*` packages in the lock); one
  UTF-16 helper instead of five copies; 11 clippy lints fixed by hand (51 -> 40, the rest are style).
- **Tried and dropped:** `path:` speed-ups (three ways, none faster); clippy's automatic fixes (break the build).
- **Not changed on purpose:** the 15 MB change log replayed at start (~460 ms) folds into the snapshot only once
  it outgrows half of it: that's the SSD-write saving, working as designed.

Branch `autonomous`, started from `audit-fixes` on 2026-11-24. Rules: one change per commit, build + tests pass,
verified in the real app/service where it applies. Nothing pushed, tagged or released.

## Waiting on user
- (none yet)

## Ideas needing approval
Decided after the loop (the user left the choice to me):
- **In-app help for the new shortcuts: not added.** The help is per-switch right-click popups and a date picker;
  no operator (`ext:`, `size:`, `path:`) is listed in the app, so this would be a new help section, new UI. The
  README's operator table documents all the new ones.
- **`Canvas::banded`: removed** (5a922d8), with the banded paint mode it switched on (`bands`, the band loop in
  `paint_main`): nothing had made a banded canvas since the smoother-tabs commit. The GDI path for PCs with no
  monitor keeps `begin_band`/`end_band`. The build has no warnings left.
- **`path:` speed: left as is.** ~150 ms answers fine, and the next step costs tens of MB of memory.

## Rounds

### 1. Type shortcuts: `audio:` `video:` `pic:` `doc:` `zip:` `exe:` `code:`
- **What:** Everything's type macros, typed in the query, expand to the same extensions as the type filter buttons
  (`CATS` in `main.rs`, so the two can't drift). Also `image:`, `music:`, `archive:` and the filters' own names.
  In the engine (`application/search.rs`), so the GUI, `--cli` and the service all have them.
- **Why:** on the gaps list; the filters existed only as buttons.
- **Skipped first:** clippy's automatic fixes (style only) broke the build and rolled back; hand-fixing 50 style
  warnings across the codebase wasn't worth the churn. The unwraps outside tests were all reviewed: none can fail
  (lock unwraps under `panic = abort`, constant regexes, never-empty stacks).
- **Commit:** 6c610ff
- **Verified:** unit test (matches, negation `!exe:`, `audio:x` stays text); real service reinstalled and queried
  over the pipe: `audio:` = 6472 hits, same as the spelled-out `ext:mp3;wav;…`; `zip: !exe:` 16820; `pic: size:>10mb` 164.

### 2. `count:N` caps a query's results
- **What:** Everything's `count:`. A thin wrapper around `Catalog::search` pulls it out, cuts the page to the first N
  and the total to N, so every internal path (the cached view, folder listings, several drives) gets it alike. A bad
  number (`count:abc`) is dropped, the rest of the query still runs.
- **Idle check first:** the GUI, the service and the Save-dialog watcher used 0 s of CPU over 30 s idle; nothing to do there.
- **Found on the way:** my first version capped the total inside the function and missed its early returns (page 2
  said 6472); moved to the wrapper. Also found `distinct:bogus` matches nothing instead of being dropped: next round.
- **Commit:** 2195c8e
- **Verified:** unit test; real service reinstalled, `audio: count:10` -> total 10, 10 hits; offset 5 -> 5 hits;
  offset 20 -> 0; with `distinct:ext` -> 7; `count:abc` -> all 6472; `count:0` -> 0.

### 3. `distinct:`/`unique:` with no field or an unknown one no longer empties the results
- **What:** the operator was dropped from the query only when its field was valid; otherwise the whole word stayed
  in and was searched as text, which no name contains. So typing `unique:` (before the field) blanked the list.
- **Commit:** 9c5d7c1
- **Verified:** real service reinstalled: `audio: distinct:bogus` and `audio: unique:` -> 6472 (all audio, as the
  operator's own comment and test promised); `audio: distinct:ext` still 7. The "before" of 0 is from reading the
  code (the uncleaned query), not measured.

### 4. One `windows` crate (0.61) instead of two (0.58 + 0.61 renamed `windows61`)
- **What:** the Direct2D code used `windows` 0.61 as `windows61`, everything else 0.58. Everything is now on 0.61;
  the 0.58 copy and its dependency tree are gone. 10 call sites changed for 0.61's API (optional handles take `None`,
  `BOOL` args are `bool`, `HBITMAP` -> `HGDIOBJ` via `.into()`, `PROPERTYKEY` moved to `Foundation`).
- **Numbers:** `windows*` packages in Cargo.lock 34 -> 28; release exe 10,527,232 -> 10,526,208 bytes; Cargo.lock -60 lines.
- **Verified:** build (only the old `banded` warning), 181 tests; throwaway in-process test of the changed paths:
  `thumbnail_here` still returns valid PNGs (exe icon 8.3 KB, photo 12.5 KB, folder 6.6 KB; exercises
  `GetObjectW`/`DeleteObject`), known folders resolve (6/6, Downloads and Desktop exist). The Media Foundation
  `SetLoop`/`SetMuted` and `D3D11CreateDevice` edits are type-only (same values passed); not exercised live.
- **Commit:** c6d8238

### 5. Rolling date spans: `dm:past3days`, `dm:last2weeks`, `dm:pastmonth`
- **What:** Everything's `past`/`last` + optional number + unit (minute, hour, day, week, month, year; plural or
  not) for `dm:`/`dc:`/`da:`: from that long ago up to now, and with `<`/`>` like any date. `lastweek` alone is still
  the calendar week. An unknown unit matches nothing, like any other bad date.
- **Looked at first, nothing to fix:** the .lnk `GetPath` buffer (links store MAX_PATH paths), service request and
  hit-count caps (already bounded), every settings/session save (all via `write_safe`), tab-handoff temp files
  (deleted on read), clippy's non-style lints (the one "identical blocks" is a deliberate Explorer-rule list).
- **Verified:** unit test; real service reinstalled, before -> after: `dm:past3days` 0 -> 62,279, `dm:pastweek`
  0 -> 169,678 (vs `thisweek`, since Monday, 28,785), `dm:last2weeks` 0 -> 385,645, `dm:pasthour` 0 -> 3,200,
  `dm:<past3days` 0 -> 2,623,407 (with `past3days`, every dated entry), `dm:pastfortnight` 0 -> 0.
- **Commit:** 317fda3

### 6. Size words: `size:empty` `tiny` `small` `medium` `large` `huge` `gigantic`
- **What:** Everything's size keywords with its bounds (0; up to 10 KB; 10-100 KB; 100 KB-1 MB; 1-16 MB; 16-128 MB;
  over 128 MB), case-insensitive. Anything else still goes through the number parser (a bad word matches nothing).
- **Verified:** unit test; real service reinstalled, before -> after, each against the same span spelled out:
  `size:empty` 0 -> 26,498 (= `size:0`), `size:tiny` 0 -> 1,551,665 (= `size:1..10kb`), `size:gigantic` 0 -> 495
  (= `size:>128mb`), `size:huge` 0 -> 4,016 (`16mb..128mb` is 4,039: the 23 files of exactly 16 MB are `large`, as
  in Everything), `size:enormous` 0 -> 0.
- **Commit:** 136c79e

### 7. One null-terminated UTF-16 helper (`crate::wz`) instead of five copies plus inline ones
- **What:** `wide`/`wz` was defined separately in `native.rs`, `shell.rs`, `shellbags.rs`, `elevation.rs` and
  `service/pipe.rs`, and spelled out inline 9 more times (closures in `extract.rs`/`update.rs`, `direct.rs`,
  `icons.rs`, `security.rs`). Now one `pub fn wz` in `main.rs`; the old names are `use crate::wz as wide`.
  Same output byte for byte. 11 files, -9 lines; 4 `use std::iter::once` imports gone.
- **Not touched:** clippy's remaining suggestions are style only (`is_multiple_of`, collapsible ifs, `return`s);
  left as they are to avoid churn in `native.rs`.
- **Verified:** build (only the old `banded` warning), 183 tests; `--cli --status` and a `--cli` query through the
  pipe client; service reinstalled (its pipe DACL string goes through `wz` now) and queried as a real standard user
  via `runas /trustlevel:0x20000`: answered.
- **Commit:** 0edaee2

### 8. `*.jpg`-style name patterns are a suffix check instead of a regex: ~45 ms -> ~11 ms
- **What:** a name glob that is `*` + a literal (no other wildcard) was compiled to `^[^\\]*\.jpg$` and run
  over all 2.7M names. It is now an `ends_with` on the same pre-folded name (`TextKind::Suffix`), so case and
  diacritics folding are exactly as before. Every other glob still goes through the regex.
- **Found by:** timing 11 query shapes over the pipe (2 runs each, cached view dodged). Slowest besides this:
  `path:system32` ~150 ms (builds every full path); left for a later round.
- **Numbers (service, ms, 2 runs):** `*.jpg` 64.6/44.2 -> 10.6/13.6; `*.JPG` 52.9/46.1 -> 12.1/9.5; `*.tar.gz`
  41.8/46.4 -> 9.8/11.2; `*report.pdf` 38.9/35.8 -> 9.3/11.6; control `*.j?g` (still regex) 38.8/51.3 -> 46.6/48.4.
  Totals identical (37,827 / 37,827 / 18 / 0 / 37,827).
- **Verified:** unit test (suffix chosen, case-insensitive, `a.jpg.txt` excluded, `*` and `*.j?g` unchanged); 184
  tests; service reinstalled and timed.
- **Commit:** 94dd46f

### 9. `path:` searches (~130-150 ms): three tries, none faster, all reverted (no commit of code)
- **Measured:** in-process on a copy of the real C: index (2.73M entries, 366k folders), 5 runs each, median:
  `path:system32` 150 ms, `path:zzqqxx` (no hits) 132 ms, `win` 13 ms. So nearly all of it is putting paths
  together, not matching. Entries come in disk order, so the per-chunk folder cache builds 1.13M folder paths
  (11.3M names walked) for 366k folders.
- **Tried:** (1) skip the hash lookup while the folder repeats: 153-160 ms, no change. (2) each folder's path
  from its parent's cached one (checked equal to `build_path` for all 365,907 folders, both cases): 190-225 ms,
  slower (every ancestor goes into the table). (3) chunk size 8K/32K/64K/128K: 147-189 ms, noise.
- **Next, if wanted:** a profiler run to see where the time actually goes; an index-wide folder-path table
  would cost tens of MB of memory, so not without asking.

### 10. Name wildcards that still need a regex drop a `*` at either end (`*.j?g` ~48 -> ~29 ms)
- **What:** a name has no `\`, so a leading `^[^\\]*` or trailing `[^\\]*$` in a name glob's regex constrains
  nothing; without them the regex engine searches for the literal part instead of trying every start.
  `*.j?g` -> `\.j.g$`, `re?ort*` -> `^re.ort`. Path globs are untouched.
- **Numbers (service, ms, before 2 runs -> after 2 runs x2 passes):** `*.j?g` 88.2/48.4 -> 34.5/27.7, 46.1/29.9;
  `*setup?.exe` 41.7/42.0 -> 24.6/23.7, 22.0/24.9; `re?ort*` 34.6/28.4 -> 25.2/23.8, 27.1/30.0; `*r?port*`
  46.3/41.8 -> 33.6/38.0, 36.7/37.3; `win*` 34.5/31.4 -> 28.2/28.3, 30.7/36.0. Totals identical (37,827 / 0 /
  1,569 / 4,115 / 18,725 / 4,805). Leading-star patterns gain ~40%, the rest 10-20% (near noise).
- **Verified:** unit test (anchoring kept: `*.j?g` rejects `a.jpg.txt`, `re?ort*` rejects `my report.pdf`,
  `a*b` rejects `a-b-c`); 184 tests; service reinstalled and timed.
- **Commit:** 1411c3c

### 11. `win*` and `*win*` are string tests too (~27 -> ~10 ms, ~31 -> ~14 ms)
- **What:** round 8's suffix check, extended: a name glob whose only stars are at its ends is a `starts_with`
  (`win*`), an `ends_with` (`*.jpg`) or the plain substring finder (`*win*`, the same as typing `win`). Same
  pre-folded name, so case and diacritics are as before. Anything with `?` or an inner `*` keeps the regex.
- **Numbers (service, ms, 2 runs; after measured twice):** `win*` 55.3/27.3 -> 9.6/10.6, 12.3/11.4; `*win*`
  32.0/31.5 -> 14.2/14.6, 14.9/14.5; `report*` 23.9/29.1 -> 9.1/9.7, 9.7/11.2; `*report*` 30.7/29.5 -> 14.8/15.0,
  14.0/15.5; control `win` 15.0/14.3 -> 16.0/14.8. Totals identical (18,725 / 158,784 / 1,569 / 3,985).
- **Verified:** unit test (`Win*` is a prefix and case-insensitive, rejects `darwin`; `**win*` is the plain
  finder); 184 tests; service reinstalled and timed.
- **Commit:** a59eacb

### 12. The cache's name check (added in the audit fixes) runs in parallel: ~32 -> ~6 ms per service start
- **What:** `names_fit` checks every entry's name offsets and UTF-8 before a cached index is trusted; it was a
  plain `iter().all`, now `par_iter().all` (rayon was already used by the index). One word.
- **Numbers (in-process, copy of the real C: cache, 2.73M entries, 7 runs each, 2 passes):** `names_fit` median
  32.2 / 31.6 ms -> 6.5 / 5.9 ms; whole `load_from` 184 / 185 ms -> 149 / 153 ms.
- **Verified:** the bad-cache test (`names_past_the_arena_or_not_utf8_are_caught`) and all 184 tests; service
  reinstalled: running, `--cli --status` ready with 2,739,780 entries, a query answered.
- **Commit:** da5816d

### 13. The name sort at load and on rebuilds is a merge sort: `from_parts` ~690 -> ~223 ms per service start
- **What:** `live_name_order` used `par_sort_unstable_by`; now `par_sort_by`. Entries already sit in name order
  except those added since the last rebuild, and the merge sort runs along what's already sorted; the unstable
  sort gained nothing from that. One word, plus the comment.
- **Numbers (in-process, fresh copy of the live C: cache + its 15 MB change log, 2.74M entries, 2 runs each):**
  `from_parts` 669 / 715 ms -> 222 / 224 ms (its sort alone ~400 -> ~19 ms); on shuffled input the two sorts
  tie (~540 ms), so nothing gets slower. Load (~330 ms) and log replay (~460 ms) unchanged.
- **End to end:** service restart-to-ready over the pipe 3045 / 2714 ms -> 2726 / 2712 ms: within noise, so that
  time is dominated by something outside this path (journal catch-up, service start). The CPU saved is real.
- **Verified:** 184 tests; service reinstalled, ready, `win*`, `*.jpg`, `path:system32`, `size:gigantic` answered
  with the same totals as before.
- **Commit:** b3cb128

### 14. Hand-fixed clippy lints that had an unambiguous fix (51 -> 40 warnings)
- **What:** needless `return`s and a `match` on `Ok(_) => return` in `main` become one `if ... is_err()`; a
  no-op `..SearchOptions::default()`; a `match` used as an equality test; `&` on values passed straight on;
  `.into()` to the same type; `[path.clone()]` -> `slice::from_ref`; a redundant closure; `sort_by` -> `sort_by_key`.
  13 lines in, 21 out. Left: `chunks_exact` -> `as_chunks` (the automatic fix broke the build), complex-type and
  variant-size notes, and the `native_drop` `if` with identical blocks, which mirrors Explorer's rules on purpose.
- **Verified:** build with no new warnings, 184 tests; `--cli` search and `--status` answered (`ready 2740293`).
  `native.rs` is stored with CRLF: sed stripped them once, so it was restored and edited byte-exact.
- **Commit:** (this one)
