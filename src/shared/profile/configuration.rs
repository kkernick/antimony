use crate::shared::{
    Map, SortVec,
    profile::{Profile, files, home, hooks, ipc, lib::Libraries, ns::Namespaces, seccomp},
};
use bitcode::{Decode, Encode};
use serde::{Deserialize, Serialize};

/// A specialized profile for configurations.
#[derive(Deserialize, Serialize, Default, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct Configuration {
    /// The path to the application
    pub path: Option<String>,

    /// Persistent info about a profile. This isn't used anywhere, and simply exists to persist a description about
    /// a profile, particularly any useful information or required setup. Treat it like a documentation block at the
    /// top of the file.
    pub notes: Option<String>,

    /// The path to start within inside the sandbox.
    pub dir: Option<String>,

    /// Run in lockdown mode.
    pub lockdown: Option<bool>,

    /// Explicitly specify whether to use lockdown.
    ///
    /// Antimony opportunistically enables lockdown if it can. You should use this if:
    ///     1. You need to disable landlock (i.e running bwrap internally)
    ///     2. You want to assert landlock, fatally erroring if it could not be used.
    pub landlock: Option<bool>,

    /// The ID of the application is a unique identifier that, when not defined,
    /// defaults to the name of the binary. It should be the name of the associated
    /// .desktop file installed in /usr/share/applications used to launch the
    /// program normally.
    ///
    /// It's used in two ways:
    ///     1.  It's used as the Internal Flatpak ID. Gnome sources the icon for an application
    ///         by loading the desktop file with the same name as the ID (With the .desktop)
    ///         extension. If it cannot find such a desktop file, it will return a generic icon.
    ///         Other desktop environments, such as KDE, will use the icon defined in the .desktop
    ///         file that was launched originally. This means that the internal ID is irrelevant
    ///         when running under KDE.
    ///     2.  For integration.
    pub id: Option<String>,

    /// Features the sandbox uses.
    pub features: Option<SortVec<String>>,

    /// Features that should be excluded from running under the profile.
    pub conflicts: Option<SortVec<String>>,

    /// A list of profiles to use as a foundation for missing values.
    ///
    /// Missing values inherit those from the inherited profiles,
    /// conflicting values take the profile's, not the inherited.
    ///
    /// This can be used to create multiple variants of a single profiles, such as
    /// versions of an editor (Zed Preview inherits Zed), a baseline configuration
    /// (`LibreOffice`), or different variants (A version of Chromium using the Home,
    /// and another without any home for a clean variant).
    ///
    /// path and id cannot be inherited. However,
    /// inherit itself is recursive, so if a profile inherits a profile, and that profile
    /// inherits something else, the top-level profile will inherit both.
    ///
    /// When this value is not defined, it will default to only the user Default Profile.
    /// If you define inherits, if you do not put "default" in the list, the profile will
    /// exclude the default profile (In case you need to exempt a profile
    /// from the Default Profile). You can define inherits to [] if you just want to exempt
    /// the Profile from the Default.
    pub inherits: Option<Vec<String>>,

    /// Configuration for the profile's home.
    pub home: Option<home::Home>,

    /// The SECCOMP policy dictates whether to use SECCOMP to constrain the sandbox.
    pub seccomp: Option<seccomp::Seccomp>,

    /// IPC communication through D-Bus mediated via xdg-dbus-proxy.
    pub ipc: Option<ipc::Ipc>,

    /// Files passed to the sandbox. System files are canonicalized at the sandbox root,
    /// Home files are canonicalized at /home/antimony
    pub files: Option<files::Files>,

    /// Binaries needed in the sandbox.
    pub binaries: Option<SortVec<String>>,

    /// Libraries needed in the sandbox. They can be listed as:
    /// 1. Files (eg /usr/lib/lib.so)
    /// 2. Directories (eg /usr/lib/mylib) to which all contents will be resolved
    /// 3. Wildcards (eg lib*), which can match directories and files.
    pub libraries: Option<Libraries>,

    /// Devices needed in the sandbox, at /dev.
    pub devices: Option<SortVec<String>>,

    /// Namespaces, such as User and Net.
    pub namespaces: Option<Namespaces>,

    /// Environment Variable Keypairs
    pub environment: Option<Map<String, String>>,

    /// Preserve the system environment.
    pub preserve_env: Option<bool>,

    /// Arguments to pass to the sandboxed application directly.
    pub arguments: Option<Vec<String>>,

    /// Hooks are either embedded shell scripts, or paths to executables that are run in coordination with the profile.
    pub hooks: Option<hooks::Hooks>,

    /// Arguments to pass to Bubblewrap directly before the program. This could be actual bubblewrap arguments,
    /// or a wrapper for the sandbox.
    pub sandbox_args: Option<Vec<String>>,

    /// Some profiles can return error codes that don't actually indicate errors.
    /// For example, Antimony will return error code 2 on --help, and keepassxc will
    /// return error codes on devel builds. Antimony can optionally ignore such
    /// codes, rather than notifying.
    pub ignored_exit_codes: Option<SortVec<i32>>,
}
impl Configuration {
    /// Promote a `Configuration` to a `Profile`
    #[must_use]
    pub fn to_profile(self) -> Profile {
        Profile {
            path: self.path,
            notes: self.notes,
            dir: self.dir,
            lockdown: self.lockdown,
            landlock: self.landlock,
            id: self.id,
            features: self.features,
            conflicts: self.conflicts,
            inherits: self.inherits,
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
