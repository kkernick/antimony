//! Antimony's which implementation.
//!
//! This implementation of `spawn::Which` uses Antimony's caching framework
//! to resolve frequently called items (Such as ldd)

use dashmap::DashMap;
use spawn::WhichError;
use std::{
    borrow::Cow,
    env,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use crate::shared::cache::{self, CacheStatic};

/// The User's PATH variable, removing ~/.local/bin to prevent
/// Antimony from using itself when a profile has been integrated.
pub static PATH: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
    let path = env::var("PATH").unwrap_or_else(|_| "/usr/bin".to_owned());
    path.split(':')
        .filter(|e| !e.contains("/.local/bin"))
        .map(PathBuf::from)
        .filter(|root| root.exists())
        .collect::<Vec<_>>()
});

/// The cache store.
static CACHE: CacheStatic<String, Cow<'static, str>> = LazyLock::new(DashMap::default);

/// The underlying cache, storing path -> resolved path lookups.
static WHICH: LazyLock<cache::Cache<String, Cow<'static, str>>> =
    LazyLock::new(|| cache::Cache::new(&CACHE));

/// Resolve the provided path in the environment's PATH variable.
///
/// If the path exists and starts with one of the PATH entries, it is returned as-is.
/// Otherwise, the path is searched for within each PATH entry.
///
/// ## Errors
/// `Error::NotFound`: If the path could not be found.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::which::which;
///
/// assert!(which("sh").is_ok());
///
/// assert!(which("no-such-command").is_err());
/// ```
pub fn which(path: &str) -> Result<&'static str, WhichError> {
    if let Some(resolved) = WHICH.get(path) {
        Ok(resolved)
    } else {
        let resolved = if let p = Path::new(path)
            && p.exists()
        {
            p.canonicalize()
                .map_err(|_| WhichError::NotFound(path.to_owned()))?
        } else {
            PATH.iter()
                .find_map(|root: &PathBuf| {
                    let candidate = root.join(path);
                    if candidate.exists() {
                        Some(candidate)
                    } else {
                        None
                    }
                })
                .ok_or_else(|| WhichError::NotFound(path.to_owned()))?
        };
        Ok(WHICH.insert(
            path.to_owned(),
            Cow::Owned(resolved.to_string_lossy().into_owned()),
        ))
    }
}

pub struct AntimonyWhich;
impl spawn::Which for AntimonyWhich {
    fn which(cmd: &str) -> Result<Cow<'static, str>, WhichError> {
        let path = which(cmd)?;
        Ok(Cow::Borrowed(path))
    }
}
