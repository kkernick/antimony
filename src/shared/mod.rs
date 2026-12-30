#![allow(clippy::missing_errors_doc)]

pub mod cache;
pub mod config;
pub mod edit;
pub mod env;
pub mod feature;
pub mod find;
pub mod landlock;
pub mod network;
pub mod profile;
pub mod seccomp;
pub mod sortvec;
pub mod store;
pub mod which;

use crate::shared::{
    config::CONFIG_FILE,
    env::{AT_HOME, SESSION_BUS},
    sortvec::SortVec,
};
use anyhow::bail;
use console::Term;
use dashmap::{DashMap, DashSet};
use foldhash::fast::{FixedState, FoldHasher};
use log::{Level, Record};
use nix::unistd::{Whence, lseek, read};
use notify::{level_name, level_urgency};
use spawn::Spawner;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, metadata},
    hash::BuildHasher,
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process,
};
use user::USER;

#[derive(Default, Copy, Clone)]
pub struct StaticHash;
impl BuildHasher for StaticHash {
    type Hasher = FoldHasher<'static>;
    fn build_hasher(&self) -> Self::Hasher {
        FixedState::with_seed(0).build_hasher()
    }
}

pub type Set<T> = HashSet<T, StaticHash>;
pub type ThreadSet<T> = DashSet<T, StaticHash>;
pub type Map<K, V> = HashMap<K, V, StaticHash>;
pub type ThreadMap<K, V> = DashMap<K, V, StaticHash>;

/// Create a path. Returns whether the path was new (true) or not (false)
#[inline]
pub fn create_path<'a>(path: impl Into<&'a Path>) -> Result<bool, io::Error> {
    let p = path.into();
    match fs::create_dir(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(p)?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// Create the parent directory of a path
#[inline]
pub fn create_parent<'a>(path: impl Into<&'a Path>) -> Result<bool, io::Error> {
    path.into()
        .parent()
        .map_or_else(|| Err(ErrorKind::NotFound.into()), create_path)
}

/// Remove a file
#[inline]
pub fn remove_file<'a>(path: impl Into<&'a Path>) -> Result<bool, io::Error> {
    match fs::remove_file(path.into()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remove a directory
#[inline]
pub fn remove_directory<'a>(path: impl Into<&'a Path>) -> Result<bool, io::Error> {
    match fs::remove_dir_all(path.into()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write `content` to `path` atomically.
pub fn atomic_write(path: &Path, content: &[u8]) -> Result<(), io::Error> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let tmp = path.with_file_name(format!(
        "{}.{}.tmp",
        file_name.to_string_lossy(),
        process::id()
    ));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Confirm a simple yes/no question
#[inline]
pub fn confirm(question: &str) -> Result<bool, io::Error> {
    let term = Term::stdout();
    if !term.is_term() {
        log::warn!("{question}? (y/N): not a terminal; assuming no");
        return Ok(false);
    }
    term.write_line(&format!("{question}? (y/N): "))?;
    let response = loop {
        let response = term.read_char()?.to_ascii_lowercase();
        if response == 'y' {
            break true;
        } else if response == 'n' {
            break false;
        }
    };
    Ok(response)
}

#[macro_export]
macro_rules! confirm {
    ($($arg:tt)*) => {
        $crate::shared::confirm(&format!($($arg)*))
    };
}

/// Extend an optional collection, merging the right-hand side into the left.
pub fn extend_option<A, T: Extend<A> + IntoIterator<Item = A>>(
    lhs: &mut Option<T>,
    rhs: Option<T>,
) {
    match lhs {
        Some(env) => {
            if let Some(val) = rhs {
                env.extend(val);
            }
        }
        None => *lhs = rhs,
    }
}

/// Extend an optional collection, merging the right-hand side into the left.
pub fn extend_sortvec<T: Ord>(lhs: &mut Option<SortVec<T>>, rhs: Option<SortVec<T>>) {
    match lhs {
        Some(env) => {
            if let Some(val) = rhs {
                env.merge(val);
            }
        }
        None => *lhs = rhs,
    }
}

pub fn extend_cmdline<A, X>(lhs: &mut Option<X>, rhs: Option<Vec<A>>)
where
    X: Extend<A> + IntoIterator<Item = A> + FromIterator<A>,
{
    match lhs {
        Some(env) => {
            if let Some(val) = rhs {
                env.extend(val);
            }
        }
        None if let Some(r) = rhs
            && !r.is_empty() =>
        {
            *lhs = Some(r.into_iter().collect());
        }
        _ => {}
    }
}

pub fn sortvec_cmdline<T: Ord>(lhs: &mut Option<SortVec<T>>, rhs: Option<Vec<T>>) {
    match lhs {
        Some(env) => {
            if let Some(val) = rhs {
                env.merge(val.into());
            }
        }
        None if let Some(r) = rhs
            && !r.is_empty() =>
        {
            *lhs = Some(r.into_iter().collect());
        }
        _ => {}
    }
}

/// Check that the Real User is privileged. This is used to allow modifying the
/// Antimony system, it does not correlate to actual administrative access.
///
/// Privileged users are specified in the /etc/antimony.{toml/d}
pub fn privileged() -> bool {
    if CONFIG_FILE.is_privileged() {
        true
    } else if let Ok(meta) = metadata(AT_HOME.as_path()) {
        meta.uid() == USER.real.as_raw()
    } else {
        false
    }
}

/// Get the path to a utility.
#[inline]
pub fn utility(util: &str) -> String {
    AT_HOME
        .join("utilities")
        .join(format!("antimony-{util}"))
        .to_string_lossy()
        .into_owned()
}

/// Our notify logger implementation. Because Antimony runs `SetUID`, we have to
/// spawn a separate process to access the user bus.
#[must_use]
pub fn logger(record: &Record, level: Level) -> bool {
    let result = || -> anyhow::Result<()> {
        let code = Spawner::abs(utility("notify"))
            .mode(user::Mode::Real)
            .env("DBUS_SESSION_BUS_ADDRESS", SESSION_BUS.as_str())
            .args([
                "--title",
                &format!("{}: {}", level_name(level), record.target()),
                "--body",
                &format!("{}", record.args()),
                "--urgency",
                &format!("{}", level_urgency(level)),
            ])
            .spawn()?
            .wait_blocking()?;
        if code != 0 {
            Err(anyhow::anyhow!("Failed to notify"))
        } else {
            Ok(())
        }
    }();
    result.is_ok()
}

/// Join a user-supplied path onto a base directory
pub fn confined_join(base: &Path, p: &str) -> Result<PathBuf, io::Error> {
    let joined = base.join(p.trim_start_matches('/'));
    let cleaned = path_clean::clean(joined.as_path());
    if !cleaned.starts_with(base) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refused path {p:?}"),
        ));
    }
    Ok(cleaned)
}

/// Validate a user-supplied name before using it as a single path component.
pub fn validate_name(name: &str) -> anyhow::Result<()> {
    if name.contains('/') || name == "." || name == ".." {
        bail!("Invalid name: {name:?}")
    }
    Ok(())
}

/// Get where direct files should be placed.
#[inline]
pub fn direct_path(file: &str, sys_dir: &Path) -> Result<PathBuf, io::Error> {
    confined_join(&sys_dir.join("direct"), file)
}

/// Check whether `path` is a mount point by reading an open mountinfo file.
///
/// The file position is rewound before every read, so the same descriptor
/// can be reused for repeated checks.
///
/// ## Errors
///
/// If mountinfo cannot be read
pub fn mounted(file: &fs::File, path: &str) -> anyhow::Result<bool> {
    lseek(file, 0, Whence::SeekSet)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = read(file, &mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let mounts = String::from_utf8(buf)?;
    Ok(mounts
        .lines()
        .any(|line| line.split_whitespace().nth(4) == Some(path)))
}

#[cfg(debug_assertions)]
#[allow(clippy::absolute_paths)]
pub static TIME_MAP: std::sync::LazyLock<ThreadMap<&'static str, std::num::Saturating<u128>>> =
    std::sync::LazyLock::new(ThreadMap::default);

/// Debug macro to record how long something took, but only in developer builds.
/// On release builds, this does nothing.
#[macro_export]
macro_rules! timer {
    ($name:literal, $body:block) => {{
        #[cfg(debug_assertions)]
        {
            use std::ops::AddAssign;
            let start = std::time::Instant::now();
            let result = $body;
            let elapsed = start.elapsed().as_micros();
            $crate::shared::TIME_MAP
                .entry($name)
                .or_default()
                .value_mut()
                .add_assign(elapsed);
            result
        }

        #[cfg(not(debug_assertions))]
        $body
    }};

    ($name:literal, $expr:expr) => {{
        #[cfg(debug_assertions)]
        {
            use std::ops::AddAssign;
            let start = std::time::Instant::now();
            let result = $expr;
            let elapsed = start.elapsed().as_micros();
            $crate::shared::TIME_MAP
                .entry($name)
                .or_default()
                .value_mut()
                .add_assign(elapsed);
            result
        }

        #[cfg(not(debug_assertions))]
        $expr
    }};
}
pub use timer;
