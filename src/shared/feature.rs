#![allow(clippy::missing_errors_doc, clippy::absolute_paths)]
//!  Features are miniature profiles used by the latter for common functionality.

use super::profile::ipc::Ipc;
use crate::shared::{
    Map, Set, edit, extend_option,
    profile::{
        self, Profile, files::Files, home, hooks::Hooks, lib::Libraries, ns::Namespaces,
        seccomp::SeccompPolicy,
    },
    store::{self, Object},
    which::AntimonyWhich,
};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use spawn::{Spawner, StreamMode};
use std::io;
use std::{hash::Hash, num::Saturating};
use thiserror::Error;

/// Errors reading feature files
#[derive(Debug, Error)]
pub enum Error {
    /// An error reading/writing/opening the file.
    #[error("Failed to read feature: {0}")]
    Io(#[from] io::Error),

    /// An error if the TOML is malformed.
    #[error("Malformed feature file: {0}")]
    Malformed(#[from] toml::de::Error),

    /// Store errors
    #[error("Failed to access feature store: {0}")]
    Store(#[from] store::Error),

    #[error("Invalid bus name: {0}")]
    InvalidBus(String),
}

/// A Feature
#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Feature {
    /// The name of the feature, such as wayland or pipewire.
    pub name: String,

    /// A description of what the feature is for.
    pub description: String,

    /// Persistent info about a feature. This isn't used anywhere, and simply exists to persist a description about
    /// a feature, particularly any useful information or required setup. Treat it like a documentation block at the
    /// top of the file.
    pub notes: Option<String>,

    /// An optional shell-script that must return 0 for
    /// the feature to be included. If it fails, the feature
    /// is skipped. Useful to ensure a required resource
    /// actually exists
    pub conditional: Option<String>,

    /// If the feature introduces a significant change to the sandbox, warn users.
    pub caveat: Option<String>,

    /// A list of other features this feature depends on.
    pub requires: Option<Set<String>>,

    /// A list of other features this feature conflicts with.
    pub conflicts: Option<Set<String>>,

    /// Configuration for the profile's home.
    pub home: Option<home::Home>,

    /// The SECCOMP policy dictates whether to use SECCOMP to constrain the sandbox.
    pub seccomp: Option<profile::seccomp::SeccompPolicy>,

    /// Explicitly specify whether to use landlock.
    pub landlock: Option<bool>,

    /// Required binaries
    pub binaries: Option<Set<String>>,

    /// Required devices.
    pub devices: Option<Set<String>>,

    /// Namespaces required.
    pub namespaces: Option<Namespaces>,

    /// Arguments to pass to Bubblewrap directly before the program. This could be actual bubblewrap arguments,
    /// or a wrapper for the sandbox.
    pub sandbox_args: Option<Vec<String>>,

    /// Environment variables to be set. Variables are resolved using standard bash $ENV syntax.
    pub environment: Option<Map<String, String>>,

    /// Preserve the system environment.
    pub preserve_env: Option<bool>,

    /// Required libraries
    pub libraries: Option<Libraries>,

    /// Any IPC busses needed.
    pub ipc: Option<Ipc>,

    /// Required files
    pub files: Option<Files>,

    /// Hooks for this feature. Keep in mind that Hooks have no guarantees on order outside
    /// of the profile/feature they are defined. They'll run within the order defined in
    /// here, but when they run in relation to other features and profiles you cannot
    /// count on.
    pub hooks: Option<Hooks>,

    /// Some profiles can return error codes that don't actually indicate errors.
    /// For example, Antimony will return error code 2 on --help, and keepassxc will
    /// return error codes on devel builds. Antimony can optionally ignore such
    /// codes, rather than notifying.
    pub ignored_exit_codes: Option<Set<i32>>,
}
impl Feature {
    /// Get a feature from its name.
    pub fn new(name: &str) -> Result<Self, Error> {
        store::load::<Self, Error>(name, Object::Feature)
    }

    /// Edit a feature.
    pub fn edit(feat: &str) -> Result<Option<String>, edit::Error> {
        edit::edit::<Self>(feat)
    }
}
impl PartialEq for Feature {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}
impl Eq for Feature {}
impl Hash for Feature {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

/// Replace {} names with the real values in the profile.
#[inline]
fn format(mut str: String, map: &Map<&str, String>) -> Result<String, Error> {
    for (key, val) in map {
        str = str.replace(key, val);
    }

    if str.contains('.') {
        Ok(str)
    } else {
        Err(Error::InvalidBus(str))
    }
}

/// Load a feature from the cache database. This prevents loading the same Feature multiple times.
#[inline]
fn load_feature<'a>(name: &str, db: &'a mut Map<String, Feature>) -> Result<&'a Feature, Error> {
    Ok(db.entry(name.to_owned()).or_insert(Feature::new(name)?))
}

/// Strike a feature from the feature list.
/// This function operates with the following logic:
///
/// 1. If this feature is currently required, it is removed from the requirement list *immediately*
/// 2. Every feature that this feature depends on is decremented in the requirement list.
/// 3. If those dependencies were only required by the stricken feature, they are also stricken.
///
/// This ensures that when a feature is deemed a conflict with another feature, both it, and any
/// dependencies that were only required by the now stricken feature, are removed.
///
/// Remember, conflicting features supersede everything else. No matter where a conflicting feature
/// is defined, it will be removed from the set regardless of where the conflict exists, how many
/// other features rely on, etc.
fn strike_feature(
    feature: &str,
    db: &mut Map<String, Feature>,
    features: &mut Map<String, Saturating<u32>>,
) -> Result<(), Error> {
    // If we required this feature
    if features.contains_key(feature) {
        info!("Striking feature: {feature}");

        // Remove the offending feature immediately.
        features.remove(feature);

        // Then, grab the features that this feature requires.
        if let Some(depends) = load_feature(feature, db)?.requires.clone() {
            for depend in depends {
                // For each, decrement the dependency count.
                if let Some(feat) = features.get_mut(&depend) {
                    *feat -= 1;

                    // If this feature was the only one requiring this dependency, strike it as well.
                    if *feat < Saturating(1) {
                        strike_feature(&depend, db, features)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Resolves features. This function recursively resolves each feature, and all the required features
/// it needs. It also excludes any conflicts, with intelligent dependency sorting.
fn resolve_feature(
    feature: &str,
    db: &mut Map<String, Feature>,
    features: &mut Map<String, Saturating<u32>>,
    blacklist: &mut Set<String>,
    searched: &mut Set<String>,
) -> Result<(), Error> {
    // If we haven't search this already.
    if !searched.contains(feature) && !blacklist.contains(feature) {
        // Add this feature to our feature list if it doesn't exit.
        *features.entry(feature.to_owned()).or_default() += 1;

        // Add to searched.
        searched.insert(feature.to_owned());

        // Get a copy of the required features, and conflicting features.
        let (requires, conflicts) = {
            match load_feature(feature, db) {
                Ok(feature) => (feature.requires.clone(), feature.conflicts.clone()),
                Err(e) => {
                    warn!("Could not load feature {feature}: {e}");
                    (None, None)
                }
            }
        };

        // Resolve the requirements.
        if let Some(requires) = requires {
            for require in requires {
                resolve_feature(&require, db, features, blacklist, searched)?;
            }
        }

        // Strike out conflicts.
        if let Some(conflicts) = conflicts {
            blacklist.extend(conflicts.clone());
            for conflict in conflicts {
                if features.contains_key(&conflict) {
                    strike_feature(&conflict, db, features)?;
                }
            }
        }
    }
    Ok(())
}

/// Resolve the final feature set, accounting for conflicts
fn resolve_features(
    features: &Set<String>,
    conflicts: &Set<String>,
) -> Result<Set<Feature>, Error> {
    let mut feature_list = Map::default();
    let mut searched = Set::default();
    let mut blacklist = conflicts.clone();
    let mut db = Map::default();

    for feat in features {
        resolve_feature(
            feat.as_str(),
            &mut db,
            &mut feature_list,
            &mut blacklist,
            &mut searched,
        )?;
    }

    Ok(feature_list
        .into_keys()
        .filter_map(|name| db.remove(&name))
        .collect())
}

/// Add the definitions of a feature to a profile.
#[allow(clippy::too_many_lines)]
fn add_feature(profile: &mut Profile, map: &Map<&str, String>, mut feature: Feature) {
    // Conditionals intentionally don't use any schema. It just runs the content through
    // bash. This lets you do something as simple requiring a certain file via `command`, or
    // something more complicated. It runs under the
    if let Some(condition) = feature.conditional.take() {
        let code = || -> anyhow::Result<i32> {
            let code = Spawner::which::<AntimonyWhich>("bash")?
                .args(["-c", &condition])
                .preserve_env(true)
                .output(StreamMode::Discard)
                .error(StreamMode::Discard)
                .spawn()?
                .wait()?;
            Ok(code)
        }();

        match code {
            Ok(code) => {
                if code != 0 {
                    warn!("Condition for feature {} not met", feature.name);
                }
            }
            Err(e) => {
                error!(
                    "Failed to check condition for feature {}: {e}",
                    feature.name
                );
            }
        }
    }

    // Caveats don't do anything more than warn. If a feature was truly dangerous enough to warrant an error,
    // it wouldn't be acceptable to use in Antimony at all. Remember, it can't be any worse than running the
    // application on the host directly. Even the broad features like `lib` and `bin` restrict access to
    // other processes, the possibility for root access, etc.
    if let Some(caveat) = feature.caveat.take() {
        warn!(
            "This profile uses a dangerous feature! {}: {}",
            feature.name, caveat
        );
    }

    profile.preserve_env = match profile.preserve_env {
        Some(false) | None => feature.preserve_env,
        Some(true) => Some(true),
    };

    if let Some(files) = feature.files.take() {
        let p_files = profile.files.get_or_insert_default();
        p_files.merge(files);
    }
    if let Some(ns) = feature.namespaces.take() {
        let p_ns = profile.namespaces.get_or_insert_default();
        p_ns.merge(ns);
    }

    extend_option(&mut profile.binaries, feature.binaries);
    extend_option(&mut profile.devices, feature.devices);
    extend_option(&mut profile.sandbox_args, feature.sandbox_args);
    extend_option(&mut profile.ignored_exit_codes, feature.ignored_exit_codes);

    if let Some(mut libraries) = feature.libraries.take() {
        let p_lib = profile.libraries.get_or_insert_default();
        let no_sof = libraries.no_sof.take();
        p_lib.no_sof = match p_lib.no_sof {
            Some(false) | None => no_sof,
            Some(true) => Some(true),
        };
        p_lib.merge(libraries);
    }

    if let Some(mut ipc) = feature.ipc.take() {
        let p_ipc = profile.ipc.get_or_insert_default();

        // Features, as the name implies, *add* functionality. Antimony
        // operates under a secure-default, so things need to be added.
        // Because single-values can conflict with each other, this
        // design choice is reflected in setting behavior.

        // Features can enable the global bus flags if they need it,
        // but they cannot try and restrict the bus if another feature/profile
        // has turned it on.
        let system_bus = ipc.system_bus.take();
        p_ipc.system_bus = match p_ipc.system_bus {
            Some(false) | None => system_bus,
            Some(true) => Some(true),
        };

        let user_bus = ipc.user_bus.take();
        p_ipc.user_bus = match p_ipc.user_bus {
            Some(false) | None => user_bus,
            Some(true) => Some(true),
        };

        let wayland = ipc.wayland.take();
        p_ipc.wayland = match p_ipc.wayland {
            Some(false) | None => wayland,
            Some(true) => Some(true),
        };

        // Conversely, if a feature or profile has explicitly set
        // disable to false for compatibility, you cannot enable it.
        let disable = ipc.disable.take();
        p_ipc.disable = match p_ipc.disable {
            Some(true) => {
                if disable.is_some() {
                    disable
                } else {
                    Some(true)
                }
            }
            Some(false) => Some(false),
            None => disable,
        };

        let no_flatpak = ipc.no_flatpak.take();
        p_ipc.no_flatpak = match p_ipc.no_flatpak {
            Some(true) => {
                if no_flatpak.is_some() {
                    no_flatpak
                } else {
                    Some(true)
                }
            }
            Some(false) => Some(false),
            None => no_flatpak,
        };

        let harden = ipc.harden.take();
        p_ipc.harden = match p_ipc.harden {
            Some(true) => {
                if harden.is_some() {
                    harden
                } else {
                    Some(true)
                }
            }
            Some(false) => Some(false),
            None => harden,
        };

        if let Some(network) = ipc.network.take() {
            p_ipc.network.get_or_insert_default().merge(network);
        }

        let format_all = |ipc_list: Option<Set<String>>| -> Option<Set<String>> {
            ipc_list.map(|ipc_list| {
                ipc_list
                    .into_iter()
                    .filter_map(|f| format(f, map).ok())
                    .collect()
            })
        };

        extend_option(&mut p_ipc.portals, ipc.portals);
        extend_option(&mut p_ipc.calls, ipc.calls);
        extend_option(&mut p_ipc.sockets, ipc.sockets);
        extend_option(&mut p_ipc.sees, format_all(ipc.sees));
        extend_option(&mut p_ipc.talks, format_all(ipc.talks));
        extend_option(&mut p_ipc.owns, format_all(ipc.owns));

        if let Some(ports) = ipc.network {
            let p_ports = p_ipc.network.get_or_insert_default();
            extend_option(&mut p_ports.bind, ports.bind);
            extend_option(&mut p_ports.connect, ports.connect);
        }
    }

    if let Some(home) = feature.home.take() {
        let p_home = profile.home.get_or_insert_default();
        p_home.merge(home);
    }

    extend_option(&mut profile.environment, feature.environment);

    if let Some(hooks) = feature.hooks.take() {
        let p_hooks = profile.hooks.get_or_insert_default();
        p_hooks.merge(hooks);
    }

    if let Some(policy) = feature.seccomp.take()
        && ((profile.seccomp.is_some() && policy == SeccompPolicy::Disabled)
            || profile.seccomp.is_none())
    {
        profile.seccomp = Some(policy);
    }

    if let Some(landlock) = feature.landlock.take()
        && profile.landlock.is_none()
    {
        profile.landlock = Some(landlock);
    }

    profile
        .features
        .get_or_insert_default()
        .insert(feature.name);
}

#[allow(clippy::literal_string_with_formatting_args)]
pub fn fabricate(profile: &mut Profile, name: &str) -> Result<(), Error> {
    let mut map = Map::default();
    map.insert("{name}", name.to_owned());
    map.insert("{desktop}", profile.desktop(name).to_string());

    if let Some(features) = &profile.features {
        for feature in resolve_features(features, profile.conflicts.get_or_insert_default())? {
            add_feature(profile, &map, feature);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::store::SYSTEM_STORE;

    #[test]
    #[allow(clippy::panic)]
    fn validate_features() {
        if let Ok(features) = SYSTEM_STORE.borrow().get(Object::Feature) {
            for feature in features {
                let store = SYSTEM_STORE.borrow();
                let _ = toml::from_str::<Feature>(
                    &store
                        .fetch(&feature, Object::Feature)
                        .expect("Failed to fetch"),
                )
                .unwrap_or_else(|_| panic!("Failed to read {feature}"));
            }
        }
    }
}
