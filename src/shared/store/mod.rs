#![allow(
    clippy::absolute_paths,
    clippy::missing_errors_doc,
    clippy::missing_docs_in_private_items
)]
//! Antimony can use different backends for its file and cache store.
//! By defining a common interface, they can be swapped out relatively easily,
//! and migrating from one to the other.

pub mod file;
pub mod mem;

use crate::shared::{
    Map, Set,
    env::{AT_CONFIG, CACHE_DIR, USER_NAME},
};
use clap::ValueEnum;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use std::{fmt, fs, io, path::PathBuf, string, sync::LazyLock};
use thiserror::Error;

pub static CACHE: Mutex<Option<bool>> = Mutex::new(None);

/// Whether the cache store should read through to disk.
pub fn cache_read() -> bool {
    CACHE.lock().unwrap_or(true)
}

pub struct Store {
    /// The underlying store we're pointing to.
    backing: Box<dyn BackingStore + Send + Sync>,
}
impl Store {
    pub fn init(t: StoreType) -> Self {
        let backing: Box<dyn BackingStore + Send + Sync> = match t {
            StoreType::System => Box::new(file::Store::new(&format!("{}", AT_CONFIG.display()))),

            StoreType::User => Box::new(file::Store::new(&format!(
                "{}/{}",
                AT_CONFIG.display(),
                USER_NAME.as_str()
            ))),
            StoreType::Cache => {
                let cache: Box<dyn BackingStore + Send + Sync> =
                    Box::new(file::Store::new(&format!("{}", CACHE_DIR.display())));

                if CACHE.lock().is_some() {
                    let name = format!("{}_cache", t.name());
                    Box::new(mem::Store::new(&name, cache))
                } else {
                    cache
                }
            }
        };
        Self { backing }
    }

    #[allow(clippy::should_implement_trait)]
    #[must_use]
    pub fn borrow(&self) -> &dyn BackingStore {
        self.backing.as_ref()
    }
}

pub static SYSTEM_STORE: LazyLock<Store> = LazyLock::new(|| Store::init(StoreType::System));
pub static USER_STORE: LazyLock<Store> = LazyLock::new(|| Store::init(StoreType::User));
pub static CACHE_STORE: LazyLock<Store> = LazyLock::new(|| Store::init(StoreType::Cache));

#[derive(PartialEq, Eq, Copy, Clone, Hash, ValueEnum)]
pub enum StoreType {
    System,
    User,
    Cache,
}
impl StoreType {
    const fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Cache => "memory",
        }
    }
}

/// Store errors
#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to initialize {0} store")]
    Init(&'static str),

    #[error("Memory Backend Error: {0}")]
    Mem(&'static str),

    #[error("I/O Error: {0}")]
    Io(#[from] io::Error),

    #[error("Failed to change user: {0}")]
    User(#[from] user::Error),

    #[error("Pulling raw bytes from this backend cannot be returned as a string: {0}")]
    UTF(#[from] string::FromUtf8Error),

    #[error("Malformed TOML: {0}")]
    Deserialize(#[from] toml::de::Error),
}

/// Each Object, for iteration.
pub static OBJECTS: [Object; 7] = [
    Object::Profile,
    Object::Feature,
    Object::Directory,
    Object::Library,
    Object::Binary,
    Object::Search,
    Object::Seccomp,
];

/// The kinds of things a backend can store.
#[derive(Copy, Clone, Default, PartialEq, Eq, Hash, ValueEnum, Debug)]
pub enum Object {
    #[default]
    Profile,
    Feature,
    Directory,
    Library,
    Binary,
    Search,
    Seccomp,
}
impl Object {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Profile => "profiles",
            Self::Feature => "features",
            Self::Directory => "directories",
            Self::Library => "libraries",
            Self::Binary => "binaries",
            Self::Search => "search",
            Self::Seccomp => "policy",
        }
    }

    /// The file extension for the object
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Profile | Self::Feature => "toml",
            Self::Directory | Self::Library | Self::Binary | Self::Search => "cache",
            Self::Seccomp => "policy",
        }
    }
}
impl fmt::Display for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

/// The abstraction layer that each backend must implement. This simply defines
/// an interface that Antimony can use to read/write to a backend.
pub trait BackingStore {
    /// Persist any buffered writes to the underlying backend.
    fn flush(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Fetch an object as a string.
    fn fetch(&self, name: &str, object: Object) -> Result<String, Error>;

    /// Fetch an object as raw bytes.
    fn bytes(&self, name: &str, object: Object) -> Result<Vec<u8>, Error>;

    /// Get all objects of a certain type
    fn get(&self, object: Object) -> Result<Set<String>, Error>;

    /// Check if an object exists.
    fn exists(&self, name: &str, object: Object) -> bool;

    /// Store a string into the data-store with the given name.
    fn store(&self, name: &str, object: Object, content: &str) -> Result<(), Error>;

    /// Store bytes into the data-store with the given name.
    fn dump(&self, name: &str, object: Object, content: &[u8]) -> Result<(), Error>;

    fn bulk(&self, entries: Map<String, Vec<u8>>, object: Object) -> Result<(), Error>;

    /// Remove an object from the data-store
    fn remove(&self, name: &str, object: Object) -> Result<(), Error>;

    /// Remove an an entire class of objects from the store
    fn purge(&self, object: Object) -> Result<(), Error>;
}

/// Load an object from the database.
pub fn load<T: DeserializeOwned + Default>(name: &str, object: Object) -> Result<T, Error> {
    // Try and load a file absolutely if the file is given.
    if std::path::Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(object.extension()))
    {
        let path = PathBuf::from(name);
        if path.exists() {
            return Ok(toml::from_slice(&fs::read(path)?)?);
        }
    }

    match USER_STORE.borrow().fetch(name, object) {
        Ok(str) => match toml::from_str(&str) {
            Ok(value) => return Ok(value),
            Err(e) => log::warn!("Failed to parse {name} from the user store: {e}"),
        },
        // A missing user entry is the normal case
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("Failed to load {name} from the user store: {e}"),
    }

    let str = SYSTEM_STORE.borrow().fetch(name, object)?;
    Ok(toml::from_str(&str)?)
}

#[cfg(test)]
mod tests {
    use crate::shared::{
        env::{AT_CONFIG, AT_HOME, PWD},
        store::{BackingStore, Object, file},
    };

    #[allow(clippy::needless_pass_by_value)]
    fn backend_test(store: Box<dyn BackingStore>) {
        let object = Object::Profile;
        for profile in store.get(object).expect("Failed to get profiles") {
            store
                .fetch(&profile, object)
                .expect("Failed to get profile");
        }

        let content = "This is a test!";
        store
            .store("test", object, content)
            .expect("Failed to store profile");

        assert!(store.exists("test", object));
        assert_eq!(
            store.fetch("test", object).expect("Failed to get profile"),
            content
        );

        store
            .remove("test", object)
            .expect("Failed to delete profile");
        assert!(!store.exists("test", object));
    }

    #[test]
    fn file_backend() {
        if AT_HOME.as_path() == PWD.as_path() && PWD.join("config").exists() {
            let store = file::Store::new(&format!("{}", AT_CONFIG.display()));
            backend_test(Box::new(store));
        }
    }
}
