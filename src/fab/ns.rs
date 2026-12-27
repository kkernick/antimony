//! Construct namespaces.

use crate::shared::{
    profile::ns::{NAMESPACES, Namespace},
    sortvec::SortVec,
};
use landlock::ruleset::Permission;
use spawn::SpawnError;
use std::ops::BitOrAssign;

pub fn fabricate(info: &mut super::FabInfo) -> Result<(), SpawnError> {
    let namespaces = info.profile.namespaces.take().unwrap_or_default();
    let mut shared = namespaces.shared.unwrap_or_else(SortVec::new);

    if shared.contains(&Namespace::All) {
        shared = SortVec::from(NAMESPACES.into());
    }
    for ns in NAMESPACES {
        if !shared.contains(&ns) {
            info.handle.arg_i(ns.unshare());
        }
    }

    let permitted = namespaces.permitted.unwrap_or_else(SortVec::new);
    if !permitted.contains(&Namespace::User) {
        info.handle
            .args_i(["--disable-userns", "--assert-userns-disabled"]);
    }
    if let Some(policy) = info.policy {
        policy.permissions.bitor_assign(Permission::Namespace);
        for p in permitted {
            policy
                .namespaces
                .get_or_insert_default()
                .bitor_assign(p.into());
        }
    }

    Ok(())
}
