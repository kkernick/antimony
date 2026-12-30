//! The Binary Fabricator determines all executables that are used by the program by analyzing
//! it underneath a specialized SECCOMP Notifier.
#![allow(clippy::missing_errors_doc)]

use crate::{
    fab::{
        ELF_MAGIC, FabInfo, elf_filter, get_cache, in_lib, lib::ROOTS, localize_path, write_cache,
    },
    shared::{
        Map, Set, ThreadSet, direct_path,
        find::{self, DirType, WildcardFilter},
        landlock::RX,
        profile::{Profile, files::FileMode},
        sortvec::SortVec,
        store::Object,
        utility,
        which::which,
    },
    timer,
};
use anyhow::{Context, Result};
use log::{debug, warn};
use path_clean::PathClean;
use rayon::prelude::*;
use spawn::{Spawner, StreamMode};
use std::{
    borrow::Cow,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use temp::Temp;

/// System folders for binaries.
pub static BINARY_ROOTS: LazyLock<SortVec<PathBuf>> = LazyLock::new(|| {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin", "/usr/libexec"]
        .into_iter()
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .collect()
});

pub static SPLIT_ROOT: LazyLock<bool> = LazyLock::new(|| fs::read_link("/usr/sbin").is_ok());

/// A `bilrost` struct for serializing.
#[derive(bitcode::Encode, bitcode::Decode, Default)]
struct Cache {
    /// What the binary was identified as.
    t: Type,

    /// What the binary needs.
    parse: Option<ParseReturn>,
}

/// The kind of thing we just analyzed.
#[derive(Eq, PartialEq, Default, bitcode::Encode, bitcode::Decode)]
pub enum Type {
    Elf = 0,
    File = 1,
    Script = 2,
    Link = 3,
    Directory = 4,
    Done = 5,

    #[default]
    None = 6,
}

/// Information returned from parse.
#[derive(Default, bitcode::Encode, bitcode::Decode, Debug)]
pub struct ParseReturn {
    /// ELF files, to be passed to the library fabricator.
    pub elf: SortVec<String>,

    /// Regular files, which act as heuristics for library folders.
    pub files: SortVec<String>,

    /// Script files, which need no further parsing, but must be mounted.
    pub scripts: SortVec<String>,

    /// Symlinks
    pub symlinks: SortVec<(String, String)>,

    /// Localized values
    pub localized: Map<String, String>,

    /// Library directories.
    pub directories: SortVec<String>,
}
impl ParseReturn {
    /// Construct a new object
    fn new() -> Self {
        Self::default()
    }

    /// Merge the contents of one `ParseReturn` into another.
    fn merge(&mut self, cache: &Self) {
        for elf in cache.elf.iter().cloned() {
            self.elf.insert(elf);
        }
        for script in cache.scripts.iter().cloned() {
            self.scripts.insert(script);
        }
        for file in cache.files.iter().cloned() {
            self.files.insert(file);
        }
        for dir in cache.directories.iter().cloned() {
            self.directories.insert(dir);
        }
        for (k, v) in cache.symlinks.iter().cloned() {
            self.symlinks.insert((k, v));
        }
        for (k, v) in &cache.localized {
            self.localized.insert(k.clone(), v.clone());
        }
    }
}

/// Check if a given path is within the binary roots.
#[must_use]
pub fn in_bin(path: &str) -> bool {
    let path = Path::new(path);
    BINARY_ROOTS.iter().any(|r| path.starts_with(r))
}

/// Check if a directory is an ancestor of (or equal to) any mounted root.
fn is_ancestor_of_root(dest: &str) -> bool {
    let dest = Path::new(dest);
    !dest.is_empty()
        && (BINARY_ROOTS.iter().any(|r| r.starts_with(dest))
            || ROOTS.iter().any(|root| root.starts_with(dest)))
}

/// Resolve the path of a binary, canonicalized to /usr/bin.
fn resolve_bin(path: &str) -> Result<Cow<'_, str>> {
    let resolved: Cow<'_, str> = if path.contains("..") {
        let path = Path::new(path)
            .canonicalize()?
            .to_string_lossy()
            .into_owned();
        Cow::Owned(path)
    } else if path.starts_with('/') {
        Cow::Borrowed(path)
    } else {
        Cow::Borrowed(which(path).with_context(|| path.to_owned())?)
    };

    if Path::new(resolved.as_ref()).starts_with("/bin") {
        Ok(Cow::Owned(format!("/usr{resolved}")))
    } else {
        Ok(resolved)
    }
}

/// Parses binaries, specifically for shell scripts.
#[allow(clippy::too_many_lines)]
fn parse(
    path: &str,
    instance: &Temp,
    done: Arc<ThreadSet<String>>,
    mut include_self: bool,
) -> Result<Cache> {
    // Avoid duplicate work
    if !done.insert(path.to_owned()) {
        return Ok(Cache {
            t: Type::Done,
            parse: None,
        });
    }

    let path: Cow<'_, str> = if *SPLIT_ROOT {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(
            path.strip_prefix("/sbin/")
                .map_or_else(|| path.to_owned(), |rest| format!("/bin/{rest}")),
        )
    };

    if let Ok(Some(cache)) = get_cache::<Cache>(&path, Object::Binary) {
        return Ok(cache);
    }

    let Ok(resolved) = resolve_bin(&path) else {
        return Ok(Cache::default());
    };

    let mut ret = ParseReturn::new();

    let dest = if Path::new(resolved.as_ref()).is_symlink()
        && let Ok(dest) = fs::canonicalize(resolved.as_ref())
        && let Ok(resolved) = resolve_bin(&dest.to_string_lossy())
    {
        Some(resolved.into_owned())
    } else {
        None
    };

    // Ensure it's a valid binary.
    let t = {
        if let Some(dest) = dest {
            if let Some(parsed) = parse(&dest, instance, done, true)?.parse {
                ret.merge(&parsed);
            }
            if include_self {
                if !in_bin(&dest)
                    && let Some(parent) = Path::new(&dest).parent()
                {
                    ret.directories
                        .insert(parent.to_string_lossy().into_owned());
                }

                ret.symlinks.insert((resolved.into_owned(), dest));
            }
            Type::Link
        } else {
            if in_lib(&path) {
                ROOTS.iter().for_each(|r| {
                    if let Some(parent) = resolve_dir(&path, r.as_ref())
                        && PathBuf::from(&parent).is_dir()
                    {
                        ret.directories.insert(parent);
                    }
                });
                include_self = false;
            }

            // Open it.
            let Ok(mut file) = File::open(resolved.as_ref()) else {
                return Ok(Cache::default());
            };

            // Get the magic.
            let mut magic = [0u8; 4];
            if file.read_exact(&mut magic).is_err() {
                return Ok(Cache {
                    t: Type::None,
                    parse: None,
                });
            }

            // ELF binaries are returned, as they are LDD'd by the library fabricator.
            if magic == ELF_MAGIC {
                if include_self {
                    ret.elf.insert(resolved.to_string());
                }
                Type::Elf
            }
            // Shell scripts are parsed, but they aren't added to the return since
            // LDD can't deal with them. Programs used in the script, however,
            // will be added if the themselves are ELF binaries.
            else if magic[0] == b'#' {
                if include_self {
                    ret.scripts.insert(resolved.to_string());
                }

                let mut binaries = Vec::new();
                // Rewind.

                file.seek(io::SeekFrom::Start(0))?;
                let reader = BufReader::new(file);
                let mut iter = reader.lines();

                // Grab the shebang
                let header = match iter.next() {
                    Some(line) => match line {
                        Ok(line) => line,
                        Err(_) => return Ok(Cache::default()),
                    },
                    None => return Ok(Cache::default()),
                };

                binaries.extend(
                    header
                        .split(' ')
                        .map(|token| token.trim_prefix("#!").to_owned()),
                );

                // Resolve shell commands for scripts
                if header.ends_with("sh") {
                    #[rustfmt::skip]
                    let out: SortVec<_> = Spawner::abs(utility("dumper"))
                        .args([
                            "run",
                            "--path", &resolved,
                            "--instance", &instance.full().to_string_lossy(),
                            "--filter", "execve",
                        ])
                        .output(StreamMode::Pipe)
                        .preserve_env(true)
                        .new_privileges(true)
                        .mode(user::Mode::Real)
                        .spawn()?
                        .output_all()?
                        .lines()
                        .filter(|path| in_bin(path) || in_lib(path))
                        .map(String::from)
                        .collect();
                    binaries.extend(out);
                }
                for bin in binaries {
                    let cache = parse(&bin, instance, Arc::clone(&done), true)?;
                    if let Some(parse) = cache.parse {
                        ret.merge(&parse);
                    }
                }

                Type::Script
            } else {
                if include_self {
                    ret.files.insert(resolved.to_string());
                }
                Type::File
            }
        }
    };

    write_cache(
        &path,
        Cache {
            t,
            parse: Some(ret),
        },
        Object::Binary,
    )
}

/// Get the immediate parent within /usr/lib.
#[inline]
fn resolve_dir(path: &str, root: &Path) -> Option<String> {
    let mut path = Path::new(&path);
    while let Some(parent) = path.parent() {
        if parent == root {
            return Some(path.to_string_lossy().into_owned());
        }
        path = parent;
    }
    None
}

/// Localization means pointing things in $HOME to /home/antimony, ensuring
/// that environment variables in the filename are properly resolved, and
/// that symlinks are properly managed. It also parses all intermediary files
/// (i.e. the destination to a symlink).
fn handle_localize(
    file: &str,
    instance: &Temp,
    home: bool,
    include_self: bool,
    done: Arc<ThreadSet<String>>,
) -> Result<ParseReturn> {
    let mut ret = ParseReturn::default();
    let file = which(file).unwrap_or(file);
    if let (Some(src), dst) = localize_path(file, home)? {
        if src == dst {
            if let Some(parsed) = parse(file, instance, done, include_self)?.parse {
                ret.merge(&parsed);
            }
        } else {
            let parsed = parse(&src, instance, Arc::clone(&done), false)?;
            if let Some(parsed) = parsed.parse {
                ret.merge(&parsed);
            }

            match parsed.t {
                Type::Script | Type::File | Type::Elf => {
                    ret.localized.insert(src.into_owned(), dst);
                }

                Type::Link => {
                    let (_, ldst) =
                        localize_path(&fs::canonicalize(src.as_ref())?.to_string_lossy(), home)?;

                    ret.merge(&handle_localize(&ldst, instance, home, false, done)?);
                    ret.symlinks.insert((src.into_owned(), ldst));
                }
                _ => {}
            }
        }
    } else if let Some(parsed) = parse(file, instance, done, true)?.parse {
        ret.merge(&parsed);
    }
    Ok(ret)
}

/// Collection takes all the binaries defined in the profiles, and parses them.
/// This includes resolving wildcards, and parsing files tagged as Executable
/// in the files header.
#[allow(
    clippy::missing_panics_doc,
    clippy::unwrap_used,
    reason = "The unwrapped Arc is only used in a scoped Rayon iterator."
)]
pub fn collect(
    profile: &Profile,
    name: &str,
    instance: &Temp,
    sys_dir: &Path,
) -> Result<ParseReturn> {
    let mut ret = ParseReturn::default();
    let resolved = Arc::new(ThreadSet::<String>::default());
    resolved.insert(profile.app_path(name).to_string());

    if let Some(binaries) = &profile.binaries {
        timer!("::collect::wildcard", {
            // Separate the wildcards from the files/dirs.
            let (wildcards, flat): (SortVec<_>, SortVec<_>) = binaries
                .clone()
                .into_par_iter()
                .partition(|e| e.contains('*'));

            flat.into_par_iter().for_each(|f| {
                resolved.insert(f);
            });

            if let Ok(cards) = find::wildcards(wildcards.as_slice(), false, WildcardFilter::Files) {
                for card in cards {
                    resolved.insert(card);
                }
            }
        });
    }

    let done = Arc::new(ThreadSet::default());

    // Read direct files so we can determine dependencies.
    timer!("::collect::files", {
        if let Some(files) = &profile.files {
            if let Some(user) = &files.user
                && let Some(x) = user.get(&FileMode::Executable)
            {
                x.par_iter()
                    .filter_map(|file| {
                        handle_localize(file, instance, true, true, Arc::clone(&done)).ok()
                    })
                    .collect::<Vec<_>>()
                    .iter()
                    .for_each(|parsed| ret.merge(parsed));
            }
            if let Some(resources) = &files.resources
                && let Some(x) = resources.get(&FileMode::Executable)
            {
                x.par_iter()
                    .filter_map(|file| {
                        handle_localize(file, instance, false, true, Arc::clone(&done)).ok()
                    })
                    .collect::<Vec<_>>()
                    .iter()
                    .for_each(|parsed| ret.merge(parsed));
            }
            if let Some(platform) = &files.platform
                && let Some(x) = platform.get(&FileMode::Executable)
            {
                x.par_iter()
                    .filter_map(|file| {
                        handle_localize(file, instance, false, true, Arc::clone(&done)).ok()
                    })
                    .collect::<Vec<_>>()
                    .iter()
                    .for_each(|parsed| ret.merge(parsed));
            }
            if let Some(direct) = &files.direct
                && let Some(x) = direct.get(&FileMode::Executable)
            {
                x.par_iter()
                    .filter_map(|(file, _)| {
                        let Ok(path) = direct_path(file, sys_dir) else {
                            log::warn!("Rejecting direct file {file}");
                            return None;
                        };
                        handle_localize(
                            &path.to_string_lossy(),
                            instance,
                            false,
                            false,
                            Arc::clone(&done),
                        )
                        .ok()
                    })
                    .collect::<Vec<_>>()
                    .iter()
                    .for_each(|parsed| ret.merge(parsed));
            }
        }
    });

    // Parse the binaries
    timer!("::collect::localization", {
        Arc::into_inner(resolved)
            .unwrap()
            .into_par_iter()
            .filter_map(|binary| {
                handle_localize(&binary, instance, false, true, Arc::clone(&done)).ok()
            })
            .collect::<Vec<_>>()
            .iter()
            .for_each(|parsed| {
                ret.merge(parsed);
            });
    });
    Ok(ret)
}

pub fn update_dirs(str: &str, directories: &mut SortVec<PathBuf>) {
    let path = Path::new(str);
    if path.is_dir() {
        directories.insert(path.to_owned());
    } else if let Some(parent) = path.parent() {
        directories.insert(parent.to_owned());
    }
}

/// Recursively walk a symlink to collect all directories that need to be imported to resolve it.
///
/// This exists because we sometimes run into multiple chained links, such as:
///
/// /usr/bin/awk -> /etc/alternatives/awk -> /usr/bin/gawk.
///
/// Using canonicalize on this would return us to /usr/bin, and we'd skip adding /etc/alternatives
/// entirely.
///
/// We use `SYMLOOP_MAX` (40) as an upper bound for traversal.
#[must_use]
pub fn walk_link(path: &Path, dirs: Set<PathBuf>) -> Set<PathBuf> {
    walk_link_inner(path, dirs, 40)
}

/// Bounded link walker.
fn walk_link_inner(path: &Path, mut dirs: Set<PathBuf>, remaining: usize) -> Set<PathBuf> {
    if remaining == 0 {
        return dirs;
    }

    if let Ok(mut link) = fs::read_link(path) {
        if !link.is_absolute()
            && let Some(parent) = path.parent()
        {
            link = parent.join(link).clean();
        }

        if let Some(dir) = link.parent() {
            let usr = Path::new("/usr").join(dir.trim_prefix("/"));
            if usr.exists() {
                dirs.insert(usr);
            } else {
                dirs.insert(dir.to_owned());
            }
        }
        walk_link_inner(&link, dirs, remaining.saturating_sub(1))
    } else {
        dirs
    }
}

/// Mount the system binary roots, including links to elsewhere on the file system
pub fn mount_host(
    binaries: &mut SortVec<String>,
    directories: &mut SortVec<PathBuf>,
    info: &mut FabInfo,
) {
    binaries.remove("/usr/bin");
    info.profile.libraries.get_or_insert_default().no_sof = Some(true);
    binaries.insert(info.profile.app_path(info.name).into_owned());

    // Find all real roots, filtering out symlinks, and mount them.
    let mut roots = Set::default();
    for path in directories.iter() {
        let rstr = path.to_string_lossy();

        if let Ok(mut src) = fs::read_link(path) {
            if !src.is_absolute()
                && let Some(parent) = path.parent()
            {
                src = parent.join(&src);
            }

            let str = src.to_string_lossy();
            if !directories.contains(&src) {
                info.handle
                    .args_i(["--overlay-src", &str, "--tmp-overlay", &str]);
                if let Some(policy) = info.policy {
                    policy.update(&src, *RX);
                }
            }
            info.handle.args_i(["--symlink", &str, &rstr]);
        } else {
            info.handle
                .args_i(["--overlay-src", &rstr, "--tmp-overlay", &rstr]);
            roots.insert(path.to_owned());
        }
    }

    // Grab all specified binaries that exist outside the binary roots
    for binary in binaries.iter() {
        if let Ok(localized) = localize_path(binary, false) {
            match localized {
                (Some(src), dest) if !in_bin(src.as_ref()) => {
                    info.handle.args_i(["--ro-bind", &src, &dest]);
                    update_dirs(&dest, directories);
                }
                (None, dest) => {
                    if let Ok(resolved) = which(binary) {
                        if dest == binary.as_str() && !in_bin(resolved) && !in_lib(resolved) {
                            info.handle.args_i(["--ro-bind", resolved, resolved]);
                        } else if !in_bin(&dest) && Path::new(&dest).is_absolute() && !in_lib(&dest)
                        {
                            info.handle.args_i(["--ro-bind", resolved, &dest]);
                        }
                    } else {
                        warn!("Could not resolve binary: {binary}");
                    }
                    update_dirs(&dest, directories);
                }
                _ => {}
            }
        }
    }

    // Crawl the binary folder to:
    // 1. Discover external directories that are linked to that need to be included.
    // 2. Discover ELF binaries to add to the SOF
    let external: SortVec<_> = roots
        .iter()
        // For each real root
        .filter_map(|root| {
            // Get all the links within it
            if let Ok(sys_binaries) = find::crawl_dir(&root.to_string_lossy())
                && let Some(links) = sys_binaries.get(&DirType::Link)
            {
                // For each link
                Some(
                    links
                        .iter()
                        // Get the entire symlink chain
                        .flat_map(|link| walk_link(Path::new(&link), Set::default()))
                        .collect::<Set<_>>()
                        .into_iter()
                        // Remove directories outside our roots
                        .filter(|dest| {
                            !is_ancestor_of_root(&dest.to_string_lossy())
                                && !ROOTS.iter().any(|root| dest.starts_with(root.as_path()))
                                && !BINARY_ROOTS.iter().any(|r| dest.starts_with(r))
                        })
                        .collect::<SortVec<_>>(),
                )
            } else {
                None
            }
        })
        .flatten()
        .collect::<SortVec<_>>();

    external.into_iter().for_each(|dest| {
        debug!("Add external binary path: {}", dest.display());
        let str = dest.to_string_lossy();
        info.handle.args_i(["--ro-bind", &str, &str]);

        if dest.is_file() && elf_filter(&str).unwrap_or_default() {
            binaries.insert(str.into_owned());
            if let Some(policy) = info.policy {
                policy.update(dest, *RX);
            }
        } else if let Some(policy) = info.policy {
            policy.update(dest, *RX);
        }
    });
}

/// Fabricate the binaries.
#[allow(
    clippy::missing_panics_doc,
    clippy::unwrap_used,
    reason = "The unwrapped Arc is only used in a scoped Rayon iterator."
)]
pub fn fabricate(info: &mut FabInfo) -> Result<()> {
    let mut binaries = info.profile.binaries.clone().unwrap_or_default();
    let mut directories: SortVec<PathBuf> = BINARY_ROOTS.clone();

    let skip = binaries.contains("/usr/bin");
    if skip {
        mount_host(&mut binaries, &mut directories, info);
    } else {
        update_dirs(
            &localize_path(&info.profile.app_path(info.name), false)?.1,
            &mut directories,
        );
        info.handle.args_i(["--dir", "/usr/bin"]);
        let bin_cache = format!("{}-bin", info.instance.name());
        let parsed = if let Ok(Some(parsed)) = get_cache(&bin_cache, Object::Binary) {
            parsed
        } else {
            let parsed = timer!(
                "::collect",
                collect(info.profile, info.name, info.instance, info.sys_dir)
            )?;
            write_cache(&bin_cache, parsed, Object::Binary)?
        };

        let elf_binaries = Arc::new(ThreadSet::default());

        // ELF files need to be processed by the library fabricator,
        // to use LDD on depends.
        for elf in parsed.elf {
            info.handle.args_i(["--ro-bind", &elf, &elf]);
            elf_binaries.insert(elf);
        }

        // Scripts are consumed here, and are only bound to the sandbox.
        for script in parsed.scripts {
            info.handle.args_i(["--ro-bind", &script, &script]);
        }

        for file in parsed.files {
            info.handle.args_i(["--ro-bind", &file, &file]);
        }

        for (src, dst) in parsed.localized {
            if elf_filter(&src)? {
                info.handle.args_i(["--ro-bind", &src, &dst]);

                elf_binaries.insert(src);
            }
        }

        if !parsed.directories.is_empty() {
            let libraries = info.profile.libraries.get_or_insert_default();
            timer!("::libraries", {
                parsed.directories.into_iter().for_each(|dir| {
                    if let Some(policy) = info.policy {
                        policy.update(dir.clone(), *RX);
                    }
                    let _ = libraries.directories.get_or_insert_default().insert(dir);
                });
            });
        }

        for (link, src) in parsed.symlinks {
            if !elf_binaries.contains(&src) {
                info.handle.args_i(["--ro-bind", &src, &src]);
                elf_binaries.insert(src.clone());
            }
            if !in_lib(&link) {
                info.handle.args_i(["--symlink", &src, &link]);
                if let Some(policy) = info.policy {
                    policy.update(link, *RX);
                    policy.update(src, *RX);
                }
            }
        }

        info.handle.args_i(["--symlink", "/usr/bin", "/bin"]);

        if !*SPLIT_ROOT {
            #[rustfmt::skip]
            info.handle.args_i([
                "--symlink", "/usr/bin", "/usr/sbin",
                "--symlink", "/usr/bin", "/sbin",
            ]);
        }

        info.profile.binaries = Some(Arc::into_inner(elf_binaries).unwrap().into_iter().collect());
    }

    if let Some(policy) = info.policy {
        for dir in directories {
            policy.update(dir, *RX);
        }
    }

    // Add the libraries for the reaper.
    info.profile
        .binaries
        .get_or_insert_default()
        .insert(utility("reaper"));

    Ok(())
}
