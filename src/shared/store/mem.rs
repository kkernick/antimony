//! The Memory Backend.
//!
//! This is not a backend in-and-of-itself. Instead, it wraps an existing backend and caches requests
//! to the disk. This has three large advantages:
//!
//! 1. On refresh, we can set read to false, and the profile will need to recreate all records from
//!    scratch. This avoids the prior clumsy approach of simply deleting all cached records, even
//!    those the profile doesn't recreate. It sees an empty store, regardless of what is present on
//!    disk, and then flushes the update records (And ONLY the updated records)
//! 2. On global refresh, the cache can be built cooperatively, then flushed in one operation. Rather
//!    than each profile reading/writing to disk, and using costly disk reads to use the work of a
//!    prior profile, everything is cached in memory, and the entire cache is dumped at the very end.
//!    When you run `antimony refresh`, everything is done in memory until the final flush.
//! 3. On regular runs, profiles can fetch cached records from disk, and subsequent reads will be
//!    cached--only a single disk fetch is needed for any given record.
//!
//! If you haven't already gathered, disk IO is one of the most expensive parts of both the hot and
//! cold paths, so doing as little as possible is hugely advantageous. The abstract nature of this
//! backend (And Backends in general) made slightly more sense when there was more than just File
//! for the principal backends, but more Backends may be created in the future, so the dynamic nature
//! of the Memory Cache will remain until I see fit to change it :)

use crate::shared::{
    Map, Set,
    cache::{self, CacheStatic},
    store::{BackingStore, CACHE_STORE, OBJECTS, Object},
};
use dashmap::DashMap;
use std::{io, sync::LazyLock};

/// A mapping of names to bytes
type Table = Map<String, Vec<u8>>;

#[inline]
pub fn flush() {
    if let Err(e) = CACHE_STORE.borrow().flush() {
        log::warn!("Failed to flush cache: {e}");
    }
}

/// The cache store.
static CACHE: CacheStatic<String, DashMap<Object, Table>> = LazyLock::new(DashMap::default);

/// The front end to the cache.
static MEM_STORE: LazyLock<cache::Cache<String, DashMap<Object, Table>>> =
    LazyLock::new(|| cache::Cache::new(&CACHE));

/// The Memory Store
pub struct Store {
    /// The name of the store we are caching.
    name: String,

    /// The actual store
    backend: Box<dyn BackingStore + Send + Sync>,
}
impl Store {
    /// Construct a new Memory Store
    ///
    /// The Memory Store always acts as as write-cache. dump/store will write into
    /// memory, with an explicit call to `Store::flush()` required to write to the
    /// underlying disk.
    ///
    /// It can *also* act as a read-cache. Whether reads fall through to the
    /// underlying backend is controlled live by `super::cache_read`, so a
    /// refresh can disable disk reads without re-initializing the store.
    #[must_use]
    pub fn new(name: &str, backend: Box<dyn BackingStore + Send + Sync>) -> Self {
        if MEM_STORE.get(name).is_none() {
            let db = MEM_STORE.insert(name.to_owned(), DashMap::default());
            for object in super::OBJECTS {
                db.insert(object, Map::default());
            }
        }
        Self {
            name: name.to_owned(),
            backend,
        }
    }

    /// Flush the memory store
    ///
    /// ## Errors
    /// If any record could not be flushed to the underlying store.
    pub fn flush(&self) -> Result<(), super::Error> {
        OBJECTS
            .into_iter()
            .try_for_each(|object| -> Result<(), super::Error> {
                if let Ok(map) = self.get(object) {
                    self.backend.bulk(
                        map.into_iter()
                            .filter_map(|name| {
                                self.bytes(&name, object)
                                    .map_or(None, |content| Some((name, content)))
                            })
                            .collect(),
                        object,
                    )?;
                }
                Ok(())
            })
    }
}
impl super::BackingStore for Store {
    #[inline]
    fn fetch(&self, name: &str, object: Object) -> Result<String, super::Error> {
        let bytes = String::from_utf8(self.bytes(name, object)?)?;
        Ok(bytes)
    }

    fn bytes(&self, name: &str, object: Object) -> Result<Vec<u8>, super::Error> {
        if let Some(db) = MEM_STORE.get(&self.name)
            && let Some(value) = db.entry(object).or_default().get(name)
        {
            return Ok(value.clone());
        }

        if !super::cache_read() {
            return Err(super::Error::Mem("No such value"));
        }

        match self.backend.bytes(name, object) {
            Ok(bytes) => {
                self.dump(name, object, &bytes)?;
                Ok(bytes)
            }
            // Only treat a missing file as absence; propagate real I/O errors.
            Err(super::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                Err(super::Error::Mem("No such value"))
            }
            Err(e) => Err(e),
        }
    }

    fn get(&self, object: Object) -> Result<Set<String>, super::Error> {
        MEM_STORE.get(&self.name).map_or_else(
            || {
                if super::cache_read()
                    && let Ok(disk) = self.backend.get(object)
                {
                    Ok(disk)
                } else {
                    Err(super::Error::Mem("No such object"))
                }
            },
            |db| Ok(db.entry(object).or_default().keys().cloned().collect()),
        )
    }

    #[inline]
    fn store(&self, name: &str, object: Object, content: &str) -> Result<(), super::Error> {
        self.dump(name, object, content.as_bytes())
    }

    fn bulk(
        &self,
        entries: Map<String, Vec<u8>>,
        object: super::Object,
    ) -> Result<(), super::Error> {
        entries
            .iter()
            .try_for_each(|(name, content)| self.dump(name, object, content))
    }

    fn dump(&self, name: &str, object: Object, content: &[u8]) -> Result<(), super::Error> {
        MEM_STORE
            .get(&self.name)
            .map_or(Err(super::Error::Mem("No such value")), |db| {
                db.entry(object)
                    .or_default()
                    .insert(name.to_owned(), Vec::from(content));
                Ok(())
            })
    }

    fn exists(&self, name: &str, object: Object) -> bool {
        if let Some(db) = MEM_STORE.get(&self.name)
            && let Some(table) = db.get_mut(&object)
            && table.contains_key(name)
        {
            true
        } else {
            super::cache_read() && self.backend.exists(name, object)
        }
    }

    #[inline]
    fn remove(&self, name: &str, object: Object) -> Result<(), super::Error> {
        MEM_STORE
            .get(&self.name)
            .map_or(Err(super::Error::Mem("No such value")), |db| {
                db.entry(object).or_default().remove(name);
                Ok(())
            })
    }

    #[inline]
    fn flush(&self) -> Result<(), super::Error> {
        Self::flush(self)
    }

    fn purge(&self, object: Object) -> Result<(), super::Error> {
        MEM_STORE
            .get(&self.name)
            .map_or(Err(super::Error::Mem("No such value")), |db| {
                db.remove(&object);
                Ok(())
            })
    }
}
