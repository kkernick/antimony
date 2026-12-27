use bitcode::{Decode, Encode};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::{
    cli,
    shared::{extend_sortvec, sortvec::SortVec},
};

/// SECCOMP definition
#[derive(Default, Deserialize, Serialize, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct Seccomp {
    /// Disable SECCOMP
    pub no_internal: Option<bool>,

    /// The policy to use
    pub policy: Option<Policy>,

    /// SECCOMP rules to allow
    pub allowed: Option<SortVec<String>>,

    /// SECCOMP rules to deny via EPERM.
    pub denied: Option<SortVec<String>>,
}
impl Seccomp {
    pub fn merge(&mut self, seccomp: Self) {
        if self.policy.is_none() {
            self.policy = seccomp.policy;
        }
        if self.no_internal.is_none() {
            self.no_internal = seccomp.no_internal;
        }
        extend_sortvec(&mut self.allowed, seccomp.allowed);
        extend_sortvec(&mut self.denied, seccomp.denied);
    }

    pub fn from_args(args: &mut cli::run::Args) -> Option<Self> {
        let mut seccomp: Option<Self> = None;
        if let Some(policy) = args.seccomp.take() {
            seccomp.get_or_insert_default().policy = Some(policy);
        }
        if let Some(internal) = args.no_internal_filter.take() {
            seccomp.get_or_insert_default().no_internal = Some(internal);
        }
        if let Some(allowed) = args.seccomp_allowed.take() {
            seccomp.get_or_insert_default().allowed = Some(allowed.into_iter().collect());
        }
        if let Some(denied) = args.seccomp_denied.take() {
            seccomp.get_or_insert_default().denied = Some(denied.into_iter().collect());
        }
        seccomp
    }
}

/// The SECCOMP Policy for the Profile
#[derive(
    Hash,
    Deserialize,
    Serialize,
    PartialEq,
    Eq,
    Copy,
    Clone,
    ValueEnum,
    Default,
    Debug,
    Decode,
    Encode,
)]
#[serde(deny_unknown_fields)]
pub enum Policy {
    /// Disable the first-layer SECCOMP filter
    #[default]
    Disabled = 0,

    /// Syscalls are logged to construct a policy for the profile.
    Permissive = 1,

    /// The policy is enforced: unrecognized syscalls return with EPERM.
    Enforcing = 2,

    /// The policy is enforced: unrecognized syscalls are presented to the user for decision.
    Notifying = 3,
}
impl std::fmt::Display for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "Disabled"),
            Self::Permissive => write!(f, "Permissive"),
            Self::Enforcing => write!(f, "Enforcing"),
            Self::Notifying => write!(f, "Notifying"),
        }
    }
}
