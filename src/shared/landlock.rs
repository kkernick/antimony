//! Landlock policy format

use crate::shared::Map;
use landlock::{
    rule,
    ruleset::{self, Capability, Filesystem, NamespaceType, Permission, Ruleset},
};
use serde::{Deserialize, Serialize};
use std::{io::ErrorKind, ops::BitOrAssign, path::PathBuf, sync::LazyLock};

pub static WX: LazyLock<Filesystem> = LazyLock::new(|| {
    Filesystem::ReadFile
        | Filesystem::ReadDir
        | Filesystem::WriteFile
        | Filesystem::MakeDir
        | Filesystem::Truncate
        | Filesystem::Refer
        | Filesystem::RemoveDir
        | Filesystem::RemoveFile
        | Filesystem::MakeReg
        | Filesystem::MakeSym
        | Filesystem::Execute
});
pub static RX: LazyLock<Filesystem> =
    LazyLock::new(|| Filesystem::ReadFile | Filesystem::ReadDir | Filesystem::Execute);

pub static RW: LazyLock<Filesystem> = LazyLock::new(|| {
    Filesystem::ReadFile
        | Filesystem::ReadDir
        | Filesystem::WriteFile
        | Filesystem::MakeDir
        | Filesystem::Truncate
        | Filesystem::Refer
        | Filesystem::RemoveDir
        | Filesystem::RemoveFile
        | Filesystem::MakeReg
        | Filesystem::MakeSym
});

pub static RO: LazyLock<Filesystem> = LazyLock::new(|| Filesystem::ReadFile | Filesystem::ReadDir);

/// A serialized Landlock Policy for how the Landlock Ruleset should be constructed
#[derive(Deserialize, Serialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct LandlockPolicy {
    /// Top level attribute flags
    pub flags: Option<ruleset::Flag>,

    /// Top level attribute flags
    pub scopes: Option<ruleset::Scope>,

    /// FS attributes the Policy should regulate. Note you only need to provide
    /// this field for attributes not mentioned in `paths`--as those are added
    /// automatically.
    pub fs_domain: ruleset::Filesystem,

    /// Network attributes the Policy should regulate. Note you only need to provide
    /// this field for attributes not mentioned in `ports`--as those are added
    /// automatically.
    pub net_domain: ruleset::Network,

    /// CAP/NS permission domains.
    pub permissions: Permission,

    /// Namespace types the Policy should regulate.
    pub namespaces: Option<NamespaceType>,

    /// Capability types the Policy should regulate.
    pub capabilities: Option<Capability>,

    /// Paths
    pub paths: Option<Map<String, ruleset::Filesystem>>,

    /// Ports
    pub ports: Option<Map<u16, ruleset::Network>>,
}
impl LandlockPolicy {
    pub fn construct_ruleset(self) -> Result<Ruleset, landlock::Error> {
        let mut ruleset = Ruleset::new()?;

        if let Some(flag) = self.flags
            && let Err(e) = ruleset.add_flag(flag)
        {
            match e {
                landlock::Error::Unsupported => {}
                _ => return Err(e),
            }
        }

        if let Some(scope) = self.scopes
            && let Err(e) = ruleset.add_scope(scope)
        {
            match e {
                landlock::Error::Unsupported => {}
                _ => return Err(e),
            }
        }

        if let Err(e) = ruleset.handled_fs(self.fs_domain) {
            match e {
                landlock::Error::Unsupported => {}
                _ => return Err(e),
            }
        }

        if let Err(e) = ruleset.handled_net(self.net_domain) {
            match e {
                landlock::Error::Unsupported => {}
                _ => return Err(e),
            }
        }

        if let Err(e) = ruleset.handled_permissions(self.permissions) {
            match e {
                landlock::Error::Unsupported => {}
                _ => return Err(e),
            }
        }

        if let Some(paths) = self.paths {
            for (path, attr) in paths {
                if !path.is_empty() {
                    match rule::Path::new(&path) {
                        Ok(mut rule) => {
                            if let Err(e) = rule.allow(attr) {
                                match e {
                                    landlock::Error::Unsupported => {}
                                    _ => return Err(e),
                                }
                            }

                            ruleset.add_rule(rule);
                        }
                        Err(landlock::Error::Io(e)) if e.kind() == ErrorKind::NotFound => {
                            eprintln!("Cannot create rule for {path}, as it does not exist.");
                        }
                        Err(landlock::Error::Io(e)) if e.kind() == ErrorKind::PermissionDenied => {
                            eprintln!(
                                "Cannot create rule for {path}; we are not permitted to create its non-existent parents, or open it. DAC cannot be overridden by Landlock"
                            );
                        }
                        Err(e) => {
                            return Err(e);
                        }
                    }
                }
            }
        }

        if let Some(ports) = self.ports {
            for (net, attr) in ports {
                let mut rule = rule::Net::new(net);
                if let Err(e) = rule.allow(attr) {
                    match e {
                        landlock::Error::Unsupported => {}
                        _ => return Err(e),
                    }
                }
                ruleset.add_rule(rule);
            }
        }

        if let Some(namespaces) = self.namespaces
            && namespaces.supported()
        {
            ruleset.add_rule(rule::Namespace::new(namespaces));
        }
        if let Some(cap) = self.capabilities
            && cap.supported()
        {
            ruleset.add_rule(rule::Capability::new(cap));
        }

        Ok(ruleset)
    }

    pub fn update(&mut self, path: impl Into<PathBuf>, permissions: Filesystem) {
        let path = path.into();
        let dest = if path.is_file() {
            path.parent()
        } else {
            Some(path.as_ref())
        };

        if let Some(parent) = dest {
            let dir = parent.to_string_lossy().into_owned();
            let paths = self.paths.get_or_insert_default();
            paths
                .entry(dir)
                .and_modify(|p| {
                    p.bitor_assign(permissions);
                })
                .or_insert(permissions);
        }
    }
}
