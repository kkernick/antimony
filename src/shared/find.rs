//! Antimony's custom file-finder, crawling directories and indexing the results.

use crate::{
    fab::{get_cache, ldd, lib::ROOTS, write_cache},
    shared::{Map, Set, store::Object},
    timer,
};
use anyhow::Result;
use log::trace;
use rayon::prelude::*;
use std::{borrow::Cow, fs};

/// Each directory is indexed based on filetype, and a list of those files.
/// Sorted Vecs enable binary search for prefix/exact wildcard patterns.
pub type DirMap = Map<DirType, Vec<String>>;

/// The kind of entry in a `DirMap`.
#[derive(PartialEq, Eq, Hash, Copy, Clone, bitcode::Encode, bitcode::Decode)]
pub enum DirType {
    /// Files
    File = 0,

    /// Directories
    Dir = 1,

    /// Symlinks
    Link = 2,
}

/// What we're filter for;
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum WildcardFilter {
    Files,
    Directories,
}

/// Crawl a directory, collecting all files, directories, and symlinks
pub fn crawl_dir(dir: &str) -> Result<DirMap> {
    timer!(
        "::crawl_dir",
        if let Some(cached) = get_cache::<DirMap>(dir, Object::Search)? {
            Ok(cached)
        } else {
            let mut crawled: DirMap = Map::default();
            let entries = fs::read_dir(dir)?
                .par_bridge()
                .into_par_iter()
                .filter_map(|e| {
                    if let Ok(e) = e
                        && let Ok(t) = e.file_type()
                    {
                        Some((t, e.path().to_string_lossy().into_owned()))
                    } else {
                        None
                    }
                })
                .collect_vec_list();
            for result in entries {
                for (t, p) in result {
                    if t.is_file() {
                        crawled.entry(DirType::File).or_default().push(p);
                    } else if t.is_dir() {
                        crawled.entry(DirType::Dir).or_default().push(p);
                    } else if t.is_symlink() {
                        crawled.entry(DirType::Link).or_default().push(p);
                    }
                }
            }
            // Sort so we can more efficiently match wildcards.
            for listing in crawled.values_mut() {
                listing.sort_unstable();
            }
            Ok(write_cache(dir, crawled, Object::Search)?)
        }
    )
}

/// Recursive Crawler Runner.
fn crawler(dir: &str, max: usize, depth: usize) -> Result<DirMap> {
    if depth >= max {
        Ok(DirMap::default())
    } else {
        let mut crawled = crawl_dir(dir)?;
        if let Some(dirs) = crawled.get(&DirType::Dir) {
            let dir_crawl = dirs
                .into_par_iter()
                .filter_map(|d| crawler(d, max, depth.saturating_add(1)).ok())
                .collect_vec_list();

            for result in dir_crawl {
                for mut crawl in result {
                    if let Some(files) = crawl.remove(&DirType::File) {
                        crawled.entry(DirType::File).or_default().extend(files);
                    }
                    if let Some(dir) = crawl.remove(&DirType::Dir) {
                        crawled.entry(DirType::Dir).or_default().extend(dir);
                    }
                    if let Some(link) = crawl.remove(&DirType::Link) {
                        crawled.entry(DirType::Link).or_default().extend(link);
                    }
                }
            }
        }
        Ok(crawled)
    }
}

/// Recursive Crawl a Directory, such that all directories up to `max_depth`
/// are crawled on top of the root.
#[inline]
pub fn recursive_crawl(dir: &str, max_depth: Option<usize>) -> Result<DirMap> {
    timer!(
        "::recursive_crawl",
        crawler(dir, max_depth.unwrap_or(usize::MAX), 0)
    )
}

/// Extract the basename of a path (everything after the last `/`).
#[inline]
fn basename(s: &str) -> &str {
    s.rfind('/')
        .and_then(|i| i.checked_add(1))
        .map_or(s, |i| &s[i..])
}

/// Check if a given wildcard pattern matches a candidate.
/// This only matches four forms of wildcard:
/// 1. Prefix: "*test" matches "atest"
/// 2. Suffix: "libtest*"" matches "libtest.so"
/// 3. Inner: "*test*" matches "this is a test"
/// 4. Outer: "te*st" matches "tea test"
/// 5. Exact: "test" matches "test"
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::find::match_wildcard;
/// assert!(match_wildcard("*test", "atest"));
/// assert!(match_wildcard("libtest*", "libtest.so"));
/// assert!(match_wildcard("*test*", "this is a test"));
/// assert!(match_wildcard("test", "test"));
/// assert!(match_wildcard("te*st", "tea test"));
/// ```
#[allow(clippy::option_if_let_else, reason = "That is horrendous")]
#[must_use]
#[inline]
pub fn match_wildcard(wild: &str, name: &str) -> bool {
    timer!("::match_wildcard", {
        let name = if let Some(i) = name.rfind('/')
            && let Some(i) = i.checked_add(1)
        {
            &name[i..]
        } else {
            name
        };

        if let Some(suffix) = wild.strip_prefix('*') {
            if let Some(inner) = suffix.strip_suffix('*') {
                name.contains(inner)
            } else {
                name.ends_with(suffix)
            }
        } else if let Some(prefix) = wild.strip_suffix('*') {
            name.starts_with(prefix)
        } else if let Some((prefix, suffix)) = wild.split_once('*') {
            name.starts_with(prefix) && name.ends_with(suffix)
        } else {
            wild == name
        }
    })
}

/// Get all executable files in a directory. This is very expensive.
pub fn dir(dir: &str) -> Result<Set<String>> {
    timer!("::find::dir", {
        if let Ok(Some(libraries)) = get_cache::<Set<String>>(dir, Object::Directories) {
            return Ok(libraries.into_iter().collect());
        }
        let crawled = recursive_crawl(dir, None)?
            .remove(&DirType::File)
            .unwrap_or_default()
            .into_par_iter()
            .filter_map(|lib| ldd(&lib).ok())
            .flatten()
            .collect();
        Ok(write_cache(dir, crawled, Object::Directories)?)
    })
}

/// Find all matches for a batch of wildcard patterns.
///
/// Patterns are matched against the same set of roots, so each directory is
/// crawled once and all patterns are matched against it in a single pass.
/// This avoids redundant crawls and cache lookups when resolving many
/// patterns.s
pub fn wildcards(patterns: &[String], lib: bool, filter: WildcardFilter) -> Result<Set<String>> {
    let mut results: Map<&str, Set<String>> = Map::default();
    let object = if lib {
        Object::Libraries
    } else {
        Object::Binaries
    };

    // Resolve each pattern's (dir, base) pair up front.
    // For the lib case, dir starts empty and is resolved per-root below.
    // If the item is cached, add that to the results and don't add it to
    // resolved so it isn't evaluated.
    let resolved: Map<&str, (Cow<'_, str>, &str)> = patterns
        .iter()
        .filter_map(|pattern| {
            if let Ok(Some(cached)) = get_cache(pattern, object) {
                results.insert(pattern, cached);
                None
            } else {
                let mut dir: Cow<'_, str> = if lib {
                    Cow::Borrowed("")
                } else {
                    Cow::Borrowed("/usr/bin")
                };
                let mut base = pattern.as_str();

                if let Some(i) = base.rfind('/')
                    && let Some(i) = i.checked_add(1)
                {
                    let prefix = if lib { "" } else { dir.as_ref() };
                    dir = Cow::Owned(format!("{}/{}", prefix, &base[..i]));
                    base = &base[i..];
                }
                Some((pattern.as_str(), (dir, base)))
            }
        })
        .collect();

    trace!("{results:?}");
    if !resolved.is_empty() {
        // For the lib case, we match against every root.
        let roots: Vec<String> = if lib {
            ROOTS.iter().map(|s| s.to_string()).collect()
        } else {
            vec!["/usr/bin".to_owned()]
        };

        for root in &roots {
            // Determine which patterns apply to this root.
            let mut applicable: Vec<(&str, &str)> = Vec::new();
            for (pattern, (dir, base)) in &resolved {
                if !lib || dir.as_ref().is_empty() || dir.as_ref() == root {
                    applicable.push((pattern, base));
                }
            }

            // Crawl the root directory once.
            let crawled = crawl_dir(root)?;
            let listings = match filter {
                WildcardFilter::Files => {
                    let mut combined = crawled.get(&DirType::File).cloned().unwrap_or_default();
                    if let Some(links) = crawled.get(&DirType::Link) {
                        combined.extend(links.iter().cloned());
                    }
                    combined.sort_unstable();
                    combined
                }
                WildcardFilter::Directories => {
                    crawled.get(&DirType::Dir).cloned().unwrap_or_default()
                }
            };

            // Match all patterns against this listing.
            for (pattern, base) in applicable {
                let matched = match_patterns(base, &listings);
                results.entry(pattern).or_default().extend(matched);
            }
        }

        results = results
            .into_iter()
            .filter_map(|(pattern, result)| {
                // If we had to manually look up the data, write the cache
                if resolved.contains_key(pattern) {
                    write_cache(pattern, result, object)
                        .map_or_default(|result| Some((pattern, result)))

                // Otherwise, just return the cached data
                } else {
                    Some((pattern, result))
                }
            })
            .collect();
    }

    trace!("{results:?}");

    // Flatten down.
    Ok(results.into_values().flatten().collect())
}

/// Match a single pattern against a sorted listing of candidates.
///
/// For exact and suffixed patterns (The majority of wildcards we encounter),
/// we binary search the vector (Thus it must be sorted), to find the left-most
/// match, then iterate until we find a non-match to more efficiently search
/// directories. Other wildcards are still supported, but they don't have anything
/// better than plain exhaustive iteration.
#[inline]
fn match_patterns(base: &str, listings: &[String]) -> Set<String> {
    // For exact finds (e.g libtest.so), or suffixed (i.e libtest*),
    // we can use a faster binary search via partition_point.
    if !base.contains('*') || base.ends_with('*') {
        // Grab a prefix library if it exists.
        let prefix = base.strip_suffix('*').unwrap_or(base);

        // Binary search to the left-most match.
        let start = listings.partition_point(|s| basename(s) < prefix);

        // Iterate until we reach a non-map to find all candidates.
        let end = listings[start..]
            .iter()
            .position(|s| !basename(s).starts_with(prefix))
            .map_or(Some(listings.len()), |pos| start.checked_add(pos));

        end.map_or_default(|end| listings[start..end].iter().cloned().collect())

    // Otherwise, just use our old method of ripping through everything.
    } else {
        listings
            .par_iter()
            .filter(|name| match_wildcard(base, name))
            .cloned()
            .collect()
    }
}
