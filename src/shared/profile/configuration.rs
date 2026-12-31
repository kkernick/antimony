use {
    crate::shared::{
        Map, SortVec,
        profile::{Profile, files, home, hooks, ipc, lib::Libraries, ns::Namespaces, seccomp},
    },
    bitcode::{Decode, Encode},
    serde::{Deserialize, Serialize},
};

/// A specialized profile for configurations.
#[derive(Deserialize, Serialize, Default, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct Configuration {
    pub path: Option<String>,
    pub notes: Option<String>,
    pub dir: Option<String>,
    pub lockdown: Option<bool>,
    pub landlock: Option<bool>,
    pub id: Option<String>,
    pub features: Option<SortVec<String>>,
    pub conflicts: Option<SortVec<String>>,
    pub inherits: Option<Vec<String>>,
    pub aliases: Option<SortVec<String>>,
    pub home: Option<home::Home>,
    pub seccomp: Option<seccomp::Seccomp>,
    pub ipc: Option<ipc::Ipc>,
    pub files: Option<files::Files>,
    pub binaries: Option<SortVec<String>>,
    pub libraries: Option<Libraries>,
    pub devices: Option<SortVec<String>>,
    pub namespaces: Option<Namespaces>,
    pub environment: Option<Map<String, String>>,
    pub preserve_env: Option<bool>,
    pub arguments: Option<Vec<String>>,
    pub hooks: Option<hooks::Hooks>,
    pub sandbox_args: Option<Vec<String>>,
    pub ignored_exit_codes: Option<SortVec<i32>>,
}
impl Configuration {
    /// Promote a `Configuration` to a `Profile`
    #[must_use]
    pub fn to_profile(self) -> Profile {
        Profile {
            name: String::default(),
            path: self.path,
            notes: self.notes,
            dir: self.dir,
            lockdown: self.lockdown,
            landlock: self.landlock,
            id: self.id,
            features: self.features,
            conflicts: self.conflicts,
            inherits: self.inherits,
            aliases: self.aliases,
            home: self.home,
            seccomp: self.seccomp,
            ipc: self.ipc,
            files: self.files,
            binaries: self.binaries,
            libraries: self.libraries,
            devices: self.devices,
            namespaces: self.namespaces,
            environment: self.environment,
            preserve_env: self.preserve_env,
            arguments: self.arguments,
            configuration: None,
            hooks: self.hooks,
            sandbox_args: self.sandbox_args,
            ignored_exit_codes: self.ignored_exit_codes,
        }
    }
}
