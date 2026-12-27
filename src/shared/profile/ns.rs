use bitcode::{Decode, Encode};
use clap::ValueEnum;
use landlock::ruleset::NamespaceType;
use serde::{Deserialize, Serialize};

use crate::{
    cli,
    shared::{SortVec, extend_sortvec},
};

/// All namespaces besides ALL
pub static NAMESPACES: [Namespace; 6] = [
    Namespace::User,
    Namespace::Ipc,
    Namespace::Pid,
    Namespace::Net,
    Namespace::Uts,
    Namespace::CGroup,
];

/// Namespaces. By default, none are shared. You will likely not need to use these
/// directly, as they are included in relevant features.
#[derive(PartialEq, Eq, Deserialize, Serialize, Clone, Debug, Default, Decode, Encode)]
#[serde(deny_unknown_fields)]
pub struct Namespaces {
    /// The set of namespaces that should be shared from the host, rather than creating
    /// an isolated namespace for the sandbox.
    pub shared: Option<SortVec<Namespace>>,

    /// The set of namespaces that the sandbox should be permitted to create.
    pub permitted: Option<SortVec<Namespace>>,
}
impl Namespaces {
    /// Merge two Namespaces.
    pub fn merge(&mut self, ns: Self) {
        extend_sortvec(&mut self.permitted, ns.permitted);
        extend_sortvec(&mut self.shared, ns.shared);
    }

    /// Construct a Namespace from the command line.
    pub fn from_args(args: &mut cli::run::Args) -> Option<Self> {
        let mut ns: Option<Self> = None;
        if let Some(shared) = args.shared_ns.take() {
            ns.get_or_insert_default().shared = Some(shared.into_iter().collect());
        }
        if let Some(permitted) = args.permitted_ns.take() {
            ns.get_or_insert_default().permitted = Some(permitted.into_iter().collect());
        }
        ns
    }
}

/// Namespaces. By default, none are shared. You will likely not need to use these
/// directly, as they are included in relevant features.
#[derive(
    Eq,
    Hash,
    PartialOrd,
    Ord,
    PartialEq,
    Deserialize,
    Serialize,
    ValueEnum,
    Clone,
    Copy,
    Debug,
    Decode,
    Encode,
)]
#[serde(deny_unknown_fields)]
pub enum Namespace {
    /// Enable all namespaces
    All = 0,

    /// The user namespace is needed to create additional sandboxes (Such as chromium)
    User = 1,

    /// Allow the sandbox to communicate to other processes outside the sandbox.
    /// This is not required for the Proxy.
    Ipc = 2,

    /// Share the Pid namespace, so the process can see all running processes within
    /// the /proc directory.
    Pid = 3,

    /// Use the network feature instead.
    Net = 4,

    /// Enable the UTS namespace.
    Uts = 5,

    /// Allow the sandbox to be managed/manage the system C-Groups.
    CGroup = 6,
}
impl std::fmt::Display for Namespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => write!(f, "All"),
            Self::User => write!(f, "User"),
            Self::Ipc => write!(f, "Ipc"),
            Self::Pid => write!(f, "Pid"),
            Self::Net => write!(f, "Net"),
            Self::Uts => write!(f, "Uts"),
            Self::CGroup => write!(f, "Cgroup"),
        }
    }
}
impl From<Namespace> for NamespaceType {
    fn from(val: Namespace) -> Self {
        match val {
            Namespace::All => Self::all(),
            Namespace::User => Self::User,
            Namespace::Ipc => Self::Ipc,
            Namespace::Pid => Self::Pid,
            Namespace::Net => Self::Net,
            Namespace::Uts => Self::Uts,
            Namespace::CGroup => Self::CGroup,
        }
    }
}
impl Namespace {
    #[must_use]
    pub const fn unshare(&self) -> &'static str {
        match self {
            Self::User => "--unshare-user",
            Self::Ipc => "--unshare-ipc",
            Self::Pid => "--unshare-pid",
            Self::Net => "--unshare-net",
            Self::Uts => "--unshare-uts",
            Self::CGroup => "--unshare-cgroup",
            Self::All => "--unshare-all",
        }
    }
}
