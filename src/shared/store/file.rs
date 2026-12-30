//! The File Backend.
//!
//! This is the default Backend for Antimony, where Configurations are stored as files
//! in `$AT_HOME/config`, and Caches are stored in `$AT_HOME/cache`.
//! This Backend is best for fast disks.

use crate::{
    fab::{POOL, POOL_INIT},
    shared::{Map, Set, atomic_write, confined_join, create_parent, store::Object},
};
use rayon::prelude::*;
use std::{fs, path::PathBuf, sync::atomic::Ordering};
use user::as_effective;

/// The File Store
pub struct Store {
    /// The path where files are stored
    path: String,
}
impl Store {
    /// Construct a new File Store
    #[must_use]
    pub fn new(path: &str) -> Self {
        Self {
            path: path.to_owned(),
        }
    }

    /// Get the path to an object
    #[inline]
    fn path(&self, name: &str, object: Object) -> Result<PathBuf, super::Error> {
        let base = PathBuf::from(format!("{}/{}", self.path, object.name()));
        let path = confined_join(&base, name)?;
        Ok(PathBuf::from(format!(
            "{}.{}",
            path.to_string_lossy(),
            object.extension()
        )))
    }

    /// Get the path of a category of object
    #[inline]
    fn root_path(&self, object: Object) -> PathBuf {
        PathBuf::from(format!("{}/{}", self.path, object.name()))
    }
}
impl super::BackingStore for Store {
    /// Fetch an object as a string.
    #[inline]
    fn fetch(&self, name: &str, object: Object) -> Result<String, super::Error> {
        Ok(fs::read_to_string(self.path(name, object)?)?)
    }

    /// Fetch an object as raw bytes.
    #[inline]
    fn bytes(&self, name: &str, object: Object) -> Result<Vec<u8>, super::Error> {
        Ok(fs::read(self.path(name, object)?)?)
    }

    #[inline]
    fn get(&self, object: Object) -> Result<Set<String>, super::Error> {
        Ok(fs::read_dir(self.root_path(object))?
            .filter_map(Result::ok)
            .filter_map(|file| {
                file.path()
                    .file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .collect())
    }

    #[inline]
    fn store(&self, name: &str, object: Object, content: &str) -> Result<(), super::Error> {
        self.dump(name, object, content.as_bytes())
    }

    #[inline]
    fn bulk(
        &self,
        entries: Map<String, Vec<u8>>,
        object: super::Object,
    ) -> Result<(), super::Error> {
        if POOL_INIT.load(Ordering::Relaxed) {
            POOL.install(|| {
                entries
                    .into_par_iter()
                    .try_for_each(|(name, content)| self.dump(&name, object, &content))
            })
        } else {
            entries
                .into_iter()
                .try_for_each(|(name, content)| self.dump(&name, object, &content))
        }
    }

    /// Store bytes into the data-store with the given name.
    #[inline]
    fn dump(&self, name: &str, object: super::Object, content: &[u8]) -> Result<(), super::Error> {
        as_effective!(Result<(), super::Error>, {
            let path = self.path(name, object)?;
            create_parent(path.as_path())?;
            atomic_write(path.as_path(), content)?;
            Ok(())
        })
    }

    /// Check if an object exists.
    #[inline]
    fn exists(&self, name: &str, object: super::Object) -> bool {
        self.path(name, object).is_ok_and(|path| path.exists())
    }

    /// Remove an object from the data-store
    #[inline]
    fn remove(&self, name: &str, object: super::Object) -> Result<(), super::Error> {
        let path = self.path(name, object)?;
        as_effective!({ fs::remove_file(path) })?;
        Ok(())
    }

    #[inline]
    fn purge(&self, object: Object) -> Result<(), super::Error> {
        as_effective!(Result<(), super::Error>, {
            fs::remove_dir_all(self.root_path(object))?;
            Ok(())
        })
    }
}
