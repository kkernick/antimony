use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::{
    cli,
    shared::{Set, extend_option},
};

/// SECCOMP definition
#[derive(Default, Deserialize, Serialize, PartialEq, Eq, Clone, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Seccomp {
    /// The policy to use
    pub policy: Option<Policy>,

    /// SECCOMP rules to allow
    pub allowed: Option<Set<String>>,

    /// SECCOMP rules to deny via EPERM.
    pub denied: Option<Set<String>>,
}
impl Seccomp {
    pub fn merge(&mut self, seccomp: Self) {
        if self.policy.is_none() {
            self.policy = seccomp.policy;
        }
        extend_option(&mut self.allowed, seccomp.allowed);
        extend_option(&mut self.denied, seccomp.denied);
    }

    pub fn from_args(args: &mut cli::run::Args) -> Option<Self> {
        let mut seccomp: Option<Self> = None;
        if let Some(policy) = args.seccomp.take() {
            seccomp.get_or_insert_default().policy = Some(policy);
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
#[derive(Hash, Deserialize, Serialize, PartialEq, Eq, Copy, Clone, ValueEnum, Default, Debug)]
#[serde(deny_unknown_fields)]
pub enum Policy {
    /// Disable SECCOMP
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
