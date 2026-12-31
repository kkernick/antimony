#![allow(
    clippy::absolute_paths,
    clippy::missing_docs_in_private_items,
    clippy::missing_errors_doc
)]
//! The Profile defines what application should be run, and what features it needs
//! to function properly. It's the core of Antimony, and has been separated into
//! separate files for readability.

pub mod configuration;
pub mod files;
pub mod home;
pub mod hooks;
pub mod ipc;
pub mod lib;
pub mod ns;
pub mod seccomp;

use {
    crate::{
        cli,
        shared::{
            Map, Set, SortVec, edit,
            env::HOME,
            extend_option, extend_sortvec, feature,
            find::basename,
            profile::{configuration::Configuration, lib::Libraries, ns::Namespaces},
            sortvec_cmdline,
            store::{self, CACHE_STORE, Object},
            which::which,
        },
    },
    bitcode::{Decode, Encode},
    foldhash::fast::FixedState,
    log::{error, info, warn},
    serde::{Deserialize, Serialize},
    std::{borrow::Cow, cell::RefCell, env, hash::BuildHasher, io, path::Path},
    thiserror::Error,
};

thread_local! {
    /// The chain of profile names currently being resolved via `inherits`.
    static RESOLVING_INHERITS: RefCell<Set<String>> = RefCell::new(Set::default());
}

/// Guard that marks a profile name as "being resolved" and removes it on
/// drop, preventing  cyclic `inherits` chains
struct InheritsGuard(String);
impl InheritsGuard {
    fn new(name: String) -> Self {
        RESOLVING_INHERITS.with(|r| {
            r.borrow_mut().insert(name.clone());
        });
        Self(name)
    }
}
impl Drop for InheritsGuard {
    fn drop(&mut self) {
        RESOLVING_INHERITS.with(|r| {
            r.borrow_mut().remove(&self.0);
        });
    }
}

/// An error for issues around Profiles.
#[derive(Debug, Error)]
pub enum Error {
    /// When a profile doesn't exist.
    #[error("No such profile: {0}")]
    NotFound(&'static str),

    /// When the profile cannot be Deserialized.
    #[error("Failed to deserialize profile: {0}")]
    Deserialize(#[from] toml::de::Error),

    /// When the profile cannot be Deserialized.
    #[error("Failed to deserialize profile: {0}")]
    Bitcode(#[from] bitcode::Error),

    /// When the profile cannot be Serialized.
    #[error("Failed to serialize profile: {0}")]
    Serialize(#[from] toml::ser::Error),

    /// Misc IO errors.
    #[error("I/O Error: {0}")]
    Io(#[from] io::Error),

    /// User errors.
    #[error("SetUID error: {0}")]
    User(#[from] user::Error),

    /// Errors resolving/creating paths.
    #[error("Path error: {0}")]
    Path(#[from] spawn::WhichError),

    /// Errors incorporating features.
    #[error("Feature error: {0}")]
    Feature(#[from] feature::Error),

    #[error("Profile Store Error: {0}")]
    Store(#[from] store::Error),
}

/// The definitions needed to sandbox an application.
#[derive(Deserialize, Serialize, Default, PartialEq, Eq, Clone, Debug, Encode, Decode)]
#[serde(deny_unknown_fields, default)]
pub struct Profile {
    /// The name of the profile. If not present, the argument passed
    /// to run/refresh is used (i.e chromium in antimony run chromium)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,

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

    /// Aliases are other names the application may go by, particularly between packages. It's
    /// used to resolve application resources. For example:
    /// electron-mail -> electronmail
    /// signal-desktop -> signal
    /// ungoogled-chromium -> chromium
    pub aliases: Option<SortVec<String>>,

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

    /// Configurations act as embedded profiles, inheriting the main one.
    pub configuration: Option<Map<String, Configuration>>,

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
impl Profile {
    /// Construct a profile from the command line.
    /// Technically, everything needed for a profile can be specified
    /// from the command line that is needed to run a profile, so
    /// this can be used to either supplement a profile, or run applications
    /// without profiles defined.
    ///
    /// You probably shouldn't use this as the default way of running stuff,
    /// however.
    pub fn from_args(args: &mut cli::run::Args) -> Result<Self, Error> {
        let mut profile = Self {
            name: args.name.clone(),
            path: args.path.take(),
            dir: args.dir.take(),
            lockdown: args.lockdown.take(),
            landlock: args.landlock.take(),
            preserve_env: args.preserve_env.take(),
            ..Default::default()
        };

        extend_option(&mut profile.inherits, args.inherits.take());
        extend_option(&mut profile.sandbox_args, args.sandbox_args.take());

        sortvec_cmdline(&mut profile.features, args.features.take());
        sortvec_cmdline(&mut profile.conflicts, args.conflicts.take());
        sortvec_cmdline(&mut profile.binaries, args.binaries.take());
        sortvec_cmdline(&mut profile.devices, args.devices.take());
        sortvec_cmdline(&mut profile.aliases, args.aliases.take());
        sortvec_cmdline(&mut profile.ignored_exit_codes, args.ignored_exit_codes.take());

        profile.libraries = lib::Libraries::from_args(args);
        profile.files = files::Files::from_args(args);
        profile.ipc = ipc::Ipc::from_args(args);
        profile.home = home::Home::from_args(args);
        profile.namespaces = ns::Namespaces::from_args(args);
        profile.seccomp = seccomp::Seccomp::from_args(args);

        if let Some(env) = args.envs.take() {
            let environment = profile.environment.get_or_insert_default();
            for pair in env {
                if let Some((key, value)) = pair.split_once('=') {
                    environment.insert(key.to_owned(), value.to_owned());
                } else if let Some(env) = pair.strip_prefix('$')
                    && let Ok(val) = env::var(env)
                {
                    environment.insert(env.to_owned(), val);
                } else {
                    warn!("Unrecognized environment variable: {pair}");
                }
            }
        }

        Ok(profile)
    }

    /// Load a new profile from all supported locations.
    #[allow(clippy::too_many_lines, clippy::needless_pass_by_value)]
    pub fn new(
        profile_name: &str,
        profile: Option<String>,
        config: &Option<String>,
        args: Option<&mut cli::run::Args>,
        foreign: bool,
    ) -> Result<(Self, String), Error> {
        let name = profile.as_ref().map_or(profile_name, |profile| profile.as_str());
        let mut p = match store::load::<Self>(name, Object::Profile) {
            Ok(p) => p,
            Err(store::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                if name == "default" {
                    return Ok((Self::default(), "default".to_owned()));
                } else if profile.is_some() {
                    return Err(Error::NotFound(name.to_owned().leak()));
                }
                info!("No profile: {name}, assuming binary");
                Self {
                    path: Some(which(name)?.to_owned()),
                    ..Default::default()
                }
            }
            Err(store::Error::Deserialize(e)) => {
                error!(
                    "Profile is malformed! It has either been edited externally, or you are using a profile incompatible with a new major version. Run edit and resolve any errors it reports."
                );
                return Err(e.into());
            }
            Err(e) => return Err(e.into()),
        };
        p.name = profile_name.into();

        if name == "default" {
            return Ok((p, "default".to_owned()));
        }

        if let Some(args) = args {
            let cmd_profile = Self::from_args(args)?;
            p = p.base(cmd_profile)?;

            let path = if profile.is_some() { profile_name } else { name };

            if !std::path::Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
                && p.path.is_none()
            {
                p.path = Some(which(&p.app_path())?.to_owned());
            }
        }

        let hash = format!("{}", p.hash(config));
        if let Ok(bytes) = CACHE_STORE.borrow().bytes(&hash, Object::Profile) {
            return Ok((bitcode::decode(bytes.as_slice())?, hash));
        }

        if let Some(path) = &p.path {
            if path.starts_with('~') {
                p.path = Some(path.replacen('~', HOME.as_str(), 1));
            } else if path.starts_with("$AT_HOME")
                && let Some(home) = &p.home
            {
                p.path = Some(path.replace("$AT_HOME", &home.path(name).to_string_lossy()));
            }
        }

        let app_path = p.app_path();
        let path = Path::new(app_path.as_ref());
        if !path.exists() {
            match which(app_path.as_ref()) {
                Ok(path) => p.path = Some(path.to_owned()),
                Err(_) =>
                    if !foreign {
                        return Err(Error::NotFound("Profile binary does not exist on system"));
                    },
            }
        }

        let inherits = p
            .inherits
            .take()
            .unwrap_or_else(|| std::iter::once("default").map(String::from).collect());

        // Break cyclic `inherits` chains instead of recursing until the stack
        // overflows.
        if RESOLVING_INHERITS.with(|r| r.borrow().contains(name)) {
            warn!("Cyclic profile inherits detected for {name}; ignoring further inheritance");
        } else {
            let _guard = InheritsGuard::new(name.to_owned());
            for inherit in inherits {
                p.merge(Self::new(&inherit, None, &None, None, true)?.0)?;
            }
        }

        if let Some(config) = config {
            if let Some(configuration) = &mut p.configuration {
                match configuration.remove(config) {
                    Some(conf) => {
                        let hooks = conf.hooks.clone();
                        p = p.base(conf.to_profile())?;
                        if let Some(hooks) = hooks
                            && !hooks.inherit.unwrap_or(true)
                        {
                            p.hooks = Some(hooks);
                        }
                    }
                    None => {
                        return Err(Error::NotFound("Configuration does not exist"));
                    }
                }
            } else {
                return Err(Error::NotFound("Profile does not have any configurations"));
            }
        }

        feature::fabricate(&mut p)?;
        CACHE_STORE
            .borrow()
            .dump(&hash, Object::Profile, bitcode::encode(&p).as_slice())?;
        Ok((p, hash))
    }

    /// Use another profile as the base for the caller.
    /// This function effectively inverts the logic of `merge`:
    /// The values in the source take precedent, either appending or
    /// overwriting the caller.
    pub fn base(mut self, mut source: Self) -> Result<Self, Error> {
        extend_option(&mut source.inherits, self.inherits.take());
        source.merge(self)?;
        Ok(source)
    }

    /// Merge the contents of one profile into another.
    /// The merging process follows two rules:
    ///     1.  If the caller has a value defined for single-value
    ///         options, the argument's value is ignored.
    ///     2.  For list values, the argument's values are either
    ///         taken if the caller has no value defined, or
    ///         the caller's list is appended with the contents
    ///         of the argument.
    pub fn merge(&mut self, profile: Self) -> Result<(), Error> {
        if self.name.is_empty() {
            self.name = profile.name;
        }
        if self.path.is_none() {
            self.path = profile.path;
        }
        if self.id.is_none() {
            self.id = profile.id;
        }
        if self.dir.is_none() {
            self.dir = profile.dir;
        }
        if self.lockdown.is_none() {
            self.lockdown = profile.lockdown;
        }
        if self.landlock.is_none() {
            self.landlock = profile.landlock;
        }
        if self.preserve_env.is_none() {
            self.preserve_env = profile.preserve_env;
        }

        if let Some(home) = profile.home {
            if let Some(s_home) = &mut self.home {
                s_home.merge(home);
            } else {
                self.home = Some(home);
            }
        }

        if let Some(files) = profile.files {
            if let Some(s_files) = &mut self.files {
                s_files.merge(files);
            } else {
                self.files = Some(files);
            }
        }

        if let Some(ipc) = profile.ipc {
            if let Some(s_ipc) = &mut self.ipc {
                s_ipc.merge(ipc);
            } else {
                self.ipc = Some(ipc);
            }
        }

        if let Some(hooks) = profile.hooks {
            if let Some(s_hooks) = &mut self.hooks {
                s_hooks.merge(hooks);
            } else {
                self.hooks = Some(hooks);
            }
        }

        if let Some(libraries) = profile.libraries {
            if let Some(s_lib) = &mut self.libraries {
                s_lib.merge(libraries);
            } else {
                self.libraries = Some(libraries);
            }
        }

        if let Some(ns) = profile.namespaces {
            if let Some(s_ns) = &mut self.namespaces {
                s_ns.merge(ns);
            } else {
                self.namespaces = Some(ns);
            }
        }
        if let Some(seccomp) = profile.seccomp {
            if let Some(s_seccomp) = &mut self.seccomp {
                s_seccomp.merge(seccomp);
            } else {
                self.seccomp = Some(seccomp);
            }
        }

        extend_sortvec(&mut self.binaries, profile.binaries);
        extend_sortvec(&mut self.devices, profile.devices);
        extend_sortvec(&mut self.features, profile.features);
        extend_sortvec(&mut self.conflicts, profile.conflicts);
        extend_sortvec(&mut self.ignored_exit_codes, profile.ignored_exit_codes);
        extend_sortvec(&mut self.aliases, profile.aliases);

        extend_option(&mut self.arguments, profile.arguments);
        extend_option(&mut self.sandbox_args, profile.sandbox_args);
        extend_option(&mut self.configuration, profile.configuration);
        extend_option(&mut self.environment, profile.environment);
        Ok(())
    }

    /// Get the path of the profile binary.
    #[must_use]
    pub fn app_path(&self) -> Cow<'_, str> {
        self.path.as_ref().map_or_else(
            || which(&self.name).map_or(Cow::Borrowed(self.name.as_str()), Cow::Borrowed),
            |path| Cow::Borrowed(path),
        )
    }

    /// Get the id name, using as the Flatpak ID.
    /// It's either the id name, or from `name()`
    #[must_use]
    pub fn desktop<'a, 'b>(&'b self) -> Cow<'a, str>
    where
        'b: 'a,
    {
        self.id.as_ref().map_or_else(
            || {
                let path = self.app_path();
                let bin_name = if path.contains('/') {
                    Cow::Owned(basename(path.as_ref()).to_owned())
                } else {
                    path
                };

                if bin_name.contains('.') {
                    bin_name
                } else {
                    Cow::Borrowed(self.name.as_str())
                }
            },
            |id| Cow::Borrowed(id),
        )
    }

    /// Format the id as the Flatpak ID.
    #[must_use]
    pub fn id(&self) -> String {
        let id = self.desktop();
        if id.contains('.') {
            id.to_string()
        } else {
            format!("antimony.{id}")
        }
    }

    /// Get the numerical hash of the profile.
    #[must_use]
    pub fn hash(&self, config: &Option<String>) -> u64 {
        let mut bytes = bitcode::encode(self);
        if let Some(config) = config {
            bytes.extend_from_slice(config.as_bytes());
        }
        FixedState::with_seed(0).hash_one(bytes)
    }

    /// Edit a profile.
    pub fn edit(profile: &str) -> Result<Option<String>, edit::Error> { edit::edit::<Self>(profile) }
}
