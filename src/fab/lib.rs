//! The Library Fabricator is most important of all, as it assembles the SOF.
//!
//! It also touches almost every other fabricator, and is
//! the central part of the most important path between bin-library-syscalls. It is also by the far the most complicated, as libraries
//! can encompass files, wildcards, directories, and binaries. They can be sourced from just about anywhere on the system (i.e. /usr/bin,
//! or /usr/share/application), and it needs to determine which files should be placed in the SOF, and what to do with their dependencies.
//! It relies on LDD to determine ELF dependencies (i.e. .so files), and Find to scour directories. Everything is aggressively cached, and
//! even more aggressively parallelized.

use crate::{
    fab::{find_folders, get_libraries, in_lib, localize_home},
    shared::{
        StaticHash, ThreadSet,
        config::CONFIG_FILE,
        confined_join, create_parent, create_path,
        env::{AT_HOME, CACHE_DIR, HOME},
        find::{self, WildcardFilter},
        sortvec::SortVec,
        store::{CACHE_STORE, Object},
        utility,
    },
    timer,
};
use anyhow::{Result, anyhow};
use dashmap::iter_set::OwningIter;
use heck::ToTitleCase;
use landlock::ruleset::Filesystem;
use log::{Level, error, warn};
use rayon::prelude::*;
use spawn::Spawner;
use std::{
    borrow::Cow,
    fs::{self, File},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use user::{Mode, as_effective};

/// Roots to search for files and directories
pub static ROOTS: LazyLock<ThreadSet<String>> = LazyLock::new(|| {
    parse_cache("/etc/ld.so.cache").map_or_else(
        |_| ThreadSet::default(),
        |mut roots| {
            if let Some(cached) = &CONFIG_FILE.library_roots {
                roots.merge(cached.clone());
            }

            roots
                .into_iter()
                .filter(|root| !root.is_empty() && root != "/")
                .map(|root| {
                    if root.ends_with('/') {
                        root
                    } else {
                        format!("{root}/")
                    }
                })
                .collect()
        },
    )
});

/// Parse the host ld.so.cache to extract roots
#[allow(clippy::arithmetic_side_effects)]
fn parse_cache(filepath: &str) -> Result<SortVec<String>> {
    let roots = if let Ok(bytes) = CACHE_STORE.borrow().bytes("ld.so", Object::Library) {
        bitcode::decode(bytes.as_slice())?
    } else {
        let mut file = File::open(filepath)?;
        let mut data = Vec::default();
        file.read_to_end(&mut data)?;

        let magic_new = b"glibc-ld.so.cache1.1";
        let h = data
            .windows(magic_new.len())
            .position(|window| window == magic_new)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Modern glibc cache format not found.",
                )
            })?;

        let size = 20 + 4 + 4 + 5 * 4;
        let libs = data
            .get(h + 20..h + 24)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "Truncated glibc cache header.")
            })
            .map(|count| u32::from_le_bytes(count.try_into().unwrap_or([0; 4])))?;
        let offset = h + size;
        let entry_size = 24;

        let mut roots: SortVec<String> = (0..libs)
            .into_par_iter()
            .map(|i| offset + (i as usize * entry_size))
            .filter(|c| c + entry_size <= data.len())
            .filter_map(|c| {
                let val_idx =
                    u32::from_le_bytes([data[c + 8], data[c + 9], data[c + 10], data[c + 11]])
                        as usize;
                let ptr = offset + val_idx;
                let tail = data.get(ptr..)?;
                let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
                if let Ok(path) = str::from_utf8(&tail[..end])
                    && path.starts_with('/')
                    && let Some(parent) = Path::new(path).parent()
                    && let Ok(canon) = parent.canonicalize()
                    && canon.exists()
                {
                    Some(canon.to_string_lossy().to_string())
                } else {
                    None
                }
            })
            .collect();

        for auxiliary in ["/usr/lib64", "/usr/libexec"] {
            let path = Path::new(auxiliary);
            if path.exists()
                && !path.is_symlink()
                && let Ok(canon) = path.canonicalize()
            {
                roots.insert(canon.to_string_lossy().into_owned());
            }
        }
        CACHE_STORE
            .borrow()
            .dump("ld.so", Object::Library, bitcode::encode(&roots).as_slice())?;
        roots
    };
    Ok(roots)
}

/// Add a file to the SOF.
/// This function must be run underneath an effective UID
///
/// ## Errors
/// If the path cannot be resolved, or the file cannot be added to the SOF.
#[inline]
pub fn add_sof(sof: &Path, library: &str, cache: &Path) -> Result<()> {
    let sof_path = confined_join(sof, library)?;
    create_parent(sof_path.as_path())?;

    let path: Cow<'_, Path> = Cow::Owned(PathBuf::from(library));
    let canon = if path.is_symlink() {
        Cow::Owned(fs::canonicalize(path.as_ref())?)
    } else {
        Cow::Borrowed(path.as_ref())
    };

    if let Err(e) = fs::hard_link(canon.as_ref(), &sof_path)
        && e.kind() != ErrorKind::AlreadyExists
    {
        warn!(
            "Failed to hardlink {} => {}: {e}",
            canon.display(),
            sof_path.display()
        );

        // If we cannot hard-link directly, then we created a shared source
        // of library copies within the CACHE_DIR, then hard-link from that.
        //
        // This reduces redundancy between profiles, and since shared exists
        // in the CACHE_DIR, hard links will work.
        let shared_path = &confined_join(&cache.join("shared"), library)?;

        // Copy will always overwrite, so we need to check if it exists
        if !shared_path.exists()
            && let Err(e) = fs::copy(canon.as_ref(), shared_path)
        {
            // Only create the parent if we actually need to.
            if e.kind() == ErrorKind::NotFound {
                create_parent(shared_path.as_path())?;
                fs::copy(canon.as_ref(), shared_path)?;
            } else {
                return Err(e.into());
            }
        }
        fs::hard_link(shared_path, &sof_path)?;
    }

    Ok(())
}

/// Write the libraries to the provide SOF path.
///
/// For `SetUID` systems, we delegate writing to the privileged writer. Otherwise,
/// we use a simple loop.
pub fn write_sof(sof: &Path, cache: &Path, libraries: &[String]) -> Result<()> {
    if *user::SETUID {
        let code = Spawner::abs(utility("writer"))
            .new_privileges(true)
            .mode(Mode::Effective)
            .error(spawn::StreamMode::Log(Level::Warn))
            .output(spawn::StreamMode::Log(Level::Info))
            .args([sof.to_string_lossy(), cache.to_string_lossy()])
            .args(libraries)
            .spawn()?
            .wait()?;
        if code != 0 {
            return Err(anyhow!("Failed to create SOF via writer: {code}"));
        }
    } else {
        let failures = libraries
            .par_iter()
            .filter(|lib| {
                if let Err(e) = add_sof(sof, lib, cache) {
                    error!("Failed to add {} to SOF: {e}", lib.as_str());
                    true
                } else {
                    false
                }
            })
            .count();
        if failures > 0 {
            return Err(anyhow!("Failed to add {failures} libraries to the SOF"));
        }
    }
    Ok(())
}

/// Mount the roots created in the SOF into the sandbox.
#[inline]
pub fn mount_roots(sof: &str, handle: &Spawner) -> Result<()> {
    ROOTS.iter().try_for_each(|root| -> Result<()> {
        let path = PathBuf::from(format!("{sof}{}", root.as_str()));
        if path.exists() {
            if sof.is_empty() {
                handle.args_i(["--ro-bind", &path.display().to_string(), root.as_ref()]);
            } else {
                handle.args_i([
                    "--overlay-src",
                    &path.display().to_string(),
                    "--tmp-overlay",
                    root.as_ref(),
                ]);
            }
        }
        Ok(())
    })?;

    for root in [
        ("/usr/lib64/", "/usr/lib"),
        ("/lib/", "/usr/lib"),
        ("/lib64/", "/usr/lib64"),
    ] {
        if !ROOTS.contains(root.0) {
            handle.args_i(["--symlink", root.1, root.0.trim_suffix('/')]);
        }
    }

    Ok(())
}

/// Resolve any wildcards in the given set.
#[inline]
fn resolve_wildcards(
    set: SortVec<String>,
    filter: WildcardFilter,
) -> OwningIter<String, StaticHash> {
    let mut resolved = ThreadSet::<String>::default();

    let (wildcards, flat): (SortVec<_>, SortVec<_>) = timer!(
        "::wildcard::partition",
        set.into_par_iter().partition(|e| e.contains('*'))
    );

    timer!("::wildcard::localize", {
        flat.into_par_iter().for_each(|e| {
            if e.starts_with('/') {
                resolved.insert(e);
            } else if e.starts_with('~') {
                resolved.insert(e.replacen('~', HOME.as_str(), 1));
            } else {
                for root in ROOTS.iter() {
                    let path = format!("{}/{e}", root.as_str());
                    if Path::new(&path).exists() {
                        resolved.insert(path);
                        if filter == WildcardFilter::Files {
                            break;
                        }
                    }
                }
            }
        });
    });

    timer!("::wildcard::resolve", {
        if let Ok(results) = find::wildcards(wildcards.as_slice(), true, filter) {
            resolved.extend(results);
        }
    });

    resolved.into_iter()
}

/// Generate the libraries for a program.
#[allow(clippy::too_many_lines)]
pub fn fabricate(info: &mut super::FabInfo) -> Result<()> {
    let no_sof = info
        .profile
        .libraries
        .as_ref()
        .is_some_and(|libraries| libraries.no_sof.unwrap_or(false));

    ROOTS.iter().for_each(|lib_root| {
        for norm in [
            Cow::Borrowed(info.name),
            Cow::Owned(info.name.to_title_case()),
            Cow::Owned(info.name.to_lowercase()),
        ] {
            let name = format!("{}/{}", lib_root.as_str(), norm);
            if Path::new(&name).exists() {
                if no_sof {
                    info.handle.args_i(["--ro-bind", &name, &name]);
                } else if Path::new(&name).is_dir() {
                    info.profile
                        .libraries
                        .get_or_insert_default()
                        .directories
                        .get_or_insert_default()
                        .insert(name);
                } else {
                    info.profile
                        .libraries
                        .get_or_insert_default()
                        .files
                        .get_or_insert_default()
                        .insert(name);
                }
            }
        }
    });

    // Each is sent to the library fabricator, in case they contain anything,
    // and are then mounted directly.
    for path in find_folders(info.name) {
        if no_sof {
            info.handle.args_i(["--ro-bind", &path, &path]);
        } else {
            info.profile
                .libraries
                .get_or_insert_default()
                .directories
                .get_or_insert_default()
                .insert(path);
        }
    }

    let allowed = Filesystem::ReadFile | Filesystem::ReadDir | Filesystem::Execute;

    if no_sof {
        mount_roots("", info.handle)?;
    } else {
        let files: ThreadSet<String> = ThreadSet::default();
        let directories: ThreadSet<String> = ThreadSet::default();

        if let Some(binaries) = &info.profile.binaries {
            timer!("::binaries", {
                binaries
                    .par_iter()
                    .for_each(|binary| match get_libraries(binary) {
                        Ok(libraries) => {
                            for lib in libraries {
                                {
                                    let _ = files.insert(lib);
                                }
                            }
                        }
                        Err(e) => warn!("Could not get libraries for {binary}: {e}"),
                    });
            });
        }

        if let Some(mut libraries) = info.profile.libraries.take() {
            if libraries.scan_home.unwrap_or(false)
                && let Some(home) = &info.profile.home
            {
                timer!("::lib::home", {
                    let home_dir = home.path(info.name);
                    if home_dir.exists() {
                        let home_str = home_dir.to_string_lossy();
                        directories.insert(home_str.into_owned());
                    }
                });
            }

            if let Some(d) = libraries.directories.take() {
                timer!(
                    "::lib::directories",
                    resolve_wildcards(d, WildcardFilter::Directories)
                        .par_bridge()
                        .for_each(|e| {
                            if let Ok(libraries) = find::dir(&e) {
                                libraries.into_par_iter().for_each(|lib| {
                                    let _ = files.insert(lib);
                                });
                            }
                            directories.insert(e);
                        })
                );
            }

            if let Some(f) = libraries.files.take() {
                timer!(
                    "::lib::files",
                    resolve_wildcards(f, WildcardFilter::Files)
                        .par_bridge()
                        .for_each(|file| {
                            if let Ok(libraries) = get_libraries(&file) {
                                libraries.into_par_iter().for_each(|lib| {
                                    let _ = files.insert(lib);
                                });
                            }
                            files.insert(file);
                        })
                );
            }
        }

        let sof = info.sys_dir.join("sof");
        let cache = timer!("::setup", {
            as_effective!(Result<PathBuf>, {
                let cache = CACHE_DIR.join(".lib");
                create_path(cache.as_path())?;
                create_path(sof.as_path())?;

                // We do need the cache on disk in case we need to use a shared SOF source.
                if !cache.starts_with(AT_HOME.as_path()) {
                    let shared = cache.join("shared");
                    create_path(shared.as_path())?;
                }
                Ok(cache)
            })?
        });

        if !files.is_empty() {
            timer!("::write_files", {
                let libraries: SortVec<_> = files
                    .par_iter()
                    .filter(|library| {
                        if in_lib(library) {
                            true
                        } else {
                            info.handle.args_i([
                                if library.starts_with("/home/") {
                                    "--bind"
                                } else {
                                    "--ro-bind"
                                },
                                library,
                                library,
                            ]);
                            false
                        }
                    })
                    .map(|lib| lib.to_owned())
                    .collect();

                write_sof(&sof, &cache, &libraries)?;
            });

            let sof_str = sof.to_string_lossy();
            timer!("::mount_roots", mount_roots(&sof_str, info.handle))?;
        }

        if !directories.is_empty() {
            timer!("::mount_directories", {
                for dir in directories.iter() {
                    let local = localize_home(dir.as_ref());
                    let home = dir.starts_with("/home/");

                    if in_lib(dir.as_ref()) {
                        let sof_path = sof.join(dir.trim_prefix('/'));
                        as_effective!({ create_path(sof_path.as_path()) })?;
                    } else if !home && let Some(policy) = info.policy {
                        policy.update(dir.as_str(), allowed);
                    }

                    info.handle
                        .args_i([if home { "--bind" } else { "--ro-bind" }, &dir, &local]);
                }
            });
        }
    }
    if let Some(policy) = info.policy {
        for root in ROOTS.iter() {
            policy.update(root.as_str(), allowed);
        }
    }

    Ok(())
}
