//! Run a profile.

use crate::{
    cli::{self, Command},
    fab::localize_home,
    setup::{self, setup},
    shared::{
        env::{RUNTIME_DIR, RUNTIME_STR, SESSION_BUS},
        profile::{
            files::FileMode,
            home::{HomeLockPolicy, HomePolicy},
            ipc::Portal::{self, Documents, FileChooser},
            ns::Namespace,
            seccomp::Policy,
        },
        store::{self, mem},
        utility,
    },
    timer,
};
use anyhow::{Result, anyhow, bail};
use clap::{Parser, ValueHint};
use heck::ToTitleCase;
use nix::{errno::Errno, sys::signal::Signal};
use spawn::{HandleError, Spawner, StreamMode};
use std::{borrow::Cow, env, fs, sync::atomic::Ordering, thread, time::Duration};
use user::{Mode, as_effective};

#[derive(clap::Args, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// The name of the profile, or a command to sandbox.
    ///
    /// If no profile with the desired name exists, it will be assumed
    /// as an arbitrary binary that will be looked up in PATH. It will
    /// then be run sandboxed, to which all aspects of the profile can be
    /// configured via the command line. You can also provide a path (relative
    /// or absolute)
    ///
    /// This allows you to run any application in Antimony, without needing
    /// to make a profile for it (Although it's strongly recommended to
    /// create a profile for integration and repeated use).
    #[arg(value_hint = ValueHint::CommandName)]
    pub name: String,

    /// An optional profile name to use, with name assumed to
    /// be a path.
    #[arg(long)]
    pub profile: Option<String>,

    /// Generate the profile, but do not run the executable.
    #[arg(long)]
    pub dry: bool,

    /// Refresh cache definitions. Analogous to `antimony refresh`
    #[arg(long)]
    pub refresh: bool,

    /// The path to the binary
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub path: Option<String>,

    /// The path to start in within the sandbox. Usually, this is not
    /// necessary unless your binary uses local paths that requires
    /// being within a specific directory.
    #[arg(long, value_hint = ValueHint::DirPath)]
    pub dir: Option<String>,

    /// Run in lockdown mode
    #[arg(long, env = "AT_LOCKDOWN", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub lockdown: Option<bool>,

    /// Run with landlock mode
    #[arg(long, env = "AT_LANDLOCK", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub landlock: Option<bool>,

    /// Use a configuration within the profile.
    #[arg(short, long)]
    pub config: Option<String>,

    /// Additional features.
    #[arg(long, visible_alias = "feature", value_delimiter = ' ', num_args = 1..)]
    pub features: Option<Vec<String>>,

    /// Conflicting features
    #[arg(long, visible_alias = "conflict", value_delimiter = ' ', num_args = 1..)]
    pub conflicts: Option<Vec<String>>,

    /// Additional inheritance.
    #[arg(long, visible_alias = "inherit", value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::CommandName)]
    pub inherits: Option<Vec<String>>,

    /// Override the home policy
    #[arg(long)]
    pub home_policy: Option<HomePolicy>,

    /// Override the home name
    #[arg(long)]
    pub home_name: Option<String>,

    /// Override the home mount
    #[arg(long, value_hint = ValueHint::DirPath)]
    pub home_path: Option<String>,

    /// Override the home lock
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub home_lock: Option<bool>,

    /// Override the home lock policy
    #[arg(long)]
    pub home_lock_policy: Option<HomeLockPolicy>,

    /// Override the seccomp policy
    #[arg(long, env = "AT_SECCOMP")]
    pub seccomp: Option<Policy>,

    /// SECCOMP allow rules
    #[arg(long, visible_alias = "seccomp-allow", value_delimiter = ' ', num_args = 1..)]
    pub seccomp_allowed: Option<Vec<String>>,

    /// SECCOMP deny rules
    #[arg(long, visible_alias = "seccomp-deny", value_delimiter = ' ', num_args = 1..)]
    pub seccomp_denied: Option<Vec<String>>,

    /// Disable the layer-2 SECCOMP filter
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub no_internal_filter: Option<bool>,

    /// Add portals
    #[arg(long, visible_alias = "portal", value_delimiter = ' ', num_args = 1..)]
    pub portals: Option<Vec<Portal>>,

    /// Add busses the sandbox can see.
    #[arg(long, visible_alias = "see", value_delimiter = ' ', num_args = 1..)]
    pub sees: Option<Vec<String>>,

    /// Add busses the sandbox can talk to.
    #[arg(long, visible_alias = "talk", value_delimiter = ' ', num_args = 1..)]
    pub talks: Option<Vec<String>>,

    /// Add busses the sandbox owns.
    #[arg(long, visible_alias = "own", value_delimiter = ' ', num_args = 1..)]
    pub owns: Option<Vec<String>>,

    /// Add busses the sandbox can call.
    #[arg(long, visible_alias = "call", value_delimiter = ' ', num_args = 1..)]
    pub calls: Option<Vec<String>>,

    /// Additional sockets the sandbox is allowed to connect to.
    #[arg(long, visible_alias = "socket", value_delimiter = ' ', num_args = 1..)]
    pub sockets: Option<Vec<String>>,

    /// Ports the sandbox should be allowed to bind to
    #[arg(long, visible_alias = "bind", value_delimiter = ' ', num_args = 1.., value_name = "PORT")]
    pub binds: Option<Vec<u16>>,

    /// Ports the sandbox should be allowed to connect to
    #[arg(long, visible_alias = "connect", value_delimiter = ' ', num_args = 1.., value_name = "PORT")]
    pub connects: Option<Vec<u16>>,

    /// Disable all IPC. This overrules all other IPC settings.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub disable_ipc: Option<bool>,

    /// Disable Flatpak compat; this is usually needed to make programs use Portals.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub no_flatpak: Option<bool>,

    /// Provide the system bus.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub system_bus: Option<bool>,

    /// Provide the user bus. xdg-dbus-proxy is not run.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub user_bus: Option<bool>,

    /// Provide a security-context-mediated wayland socket.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub wayland: Option<bool>,

    /// Harden the proxy sandbox.
    #[arg(long, env = "AT_HARDEN_IPC", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub harden_ipc: Option<bool>,

    /// Use SECCOMP to monitor the network
    #[arg(long)]
    pub network: Option<Policy>,

    #[arg(long, value_delimiter = ' ', num_args = 1..)]
    pub allowed_domains: Option<Vec<String>>,

    #[arg(long, value_delimiter = ' ', num_args = 1..)]
    pub denied_domains: Option<Vec<String>>,

    /// Override the file passthrough mode.
    #[arg(long)]
    pub file_passthrough: Option<FileMode>,

    /// Add read-only files
    #[arg(long, value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::AnyPath)]
    pub ro: Option<Vec<String>>,

    /// Add read-write files.
    #[arg(long, value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::AnyPath)]
    pub rw: Option<Vec<String>>,

    /// Add symlinks in SRC=DST syntax
    #[arg(long, visible_alias = "link", value_delimiter = ' ', num_args = 1.., value_name = "SRC=DST")]
    pub links: Option<Vec<String>>,

    /// Add symlinks in SRC=DST syntax
    #[arg(long, visible_alias = "overlay", value_delimiter = ' ', num_args = 1.., value_name = "SRC=DST")]
    pub overlays: Option<Vec<String>>,

    /// Add temporary directories.
    #[arg(long, value_delimiter = ' ', num_args = 1..)]
    pub temp: Option<Vec<String>>,

    /// Add binaries
    #[arg(long, visible_alias = "binary", value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::CommandName)]
    pub binaries: Option<Vec<String>>,

    /// Add libraries
    #[arg(long, visible_alias = "library", value_delimiter = ' ', num_args = 1..)]
    pub libraries: Option<Vec<String>>,

    /// Add library directories
    #[arg(long, visible_alias = "directory", value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::DirPath)]
    pub directories: Option<Vec<String>>,

    /// Add library roots
    #[arg(long, visible_alias = "root", value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::DirPath)]
    pub roots: Option<Vec<String>>,

    /// Disable the SOF and mount the system libraries directly.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub no_sof: Option<bool>,

    /// Scan profile home for libraries
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub scan_home: Option<bool>,

    /// Add devices
    #[arg(long, visible_alias = "device", value_delimiter = ' ', num_args = 1..)]
    pub devices: Option<Vec<String>>,

    /// Namespaces shared from the host
    #[arg(long, value_delimiter = ' ', num_args = 1..)]
    pub shared_ns: Option<Vec<Namespace>>,

    /// Namespaces the sandbox is permitted to create.
    #[arg(long, value_delimiter = ' ', num_args = 1..)]
    pub permitted_ns: Option<Vec<Namespace>>,

    /// Add environment variables in KEY=VALUE syntax
    #[arg(long, visible_alias = "env", value_delimiter = ' ', num_args = 1.., value_name = "KEY=VALUE")]
    pub envs: Option<Vec<String>>,

    /// Preserve the environment. Explicit --env will overwrite existing values
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub preserve_env: Option<bool>,

    /// Arguments to pass to bubblewrap/wrapper
    #[arg(long, visible_alias = "sandbox_arg", value_delimiter = ' ', num_args = 1..)]
    pub sandbox_args: Option<Vec<String>>,

    /// Exit codes that should not prompt a notification.
    #[arg(long, visible_alias = "ignored_exit_code", value_delimiter = ' ', num_args = 1..)]
    pub ignored_exit_codes: Option<Vec<i32>>,

    /// Arguments to pass to the profile application.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub passthrough: Option<Vec<String>>,
}
impl Args {
    /// Run with explicit deferred cache flush
    ///
    /// ## Errors
    ///
    /// If the profile could not be run
    fn run_deferred(mut self, refresh: bool) -> Result<()> {
        #[cfg(debug_assertions)]
        {
            let info = setup(Cow::Owned(self.name.clone()), &mut self, refresh)?;
            run(info, &mut self)?;
        }

        #[cfg(not(debug_assertions))]
        match setup(Cow::Owned(self.name.clone()), &mut self, refresh) {
            Ok(info) => {
                if let Err(e) = run(info, &mut self) {
                    let fail = format!("Failed to run {}: {e}", self.name);
                    log::error!("{fail}");
                    return Err(anyhow!(fail));
                }
            }
            Err(e) => {
                let fail = format!("Failed to run {}: {e}", self.name);
                log::error!("{fail}");
                return Err(anyhow!(fail));
            }
        }
        Ok(())
    }

    /// Run with explicit deferred cache flush
    ///
    /// ## Errors
    ///
    /// If the profile could not be run
    pub fn run(self) -> Result<()> {
        {
            let mut cache = store::CACHE.lock();
            if cache.is_none() {
                cache.replace(true);
            }
        }
        self.run_deferred(false)
    }

    /// Run under refresh (Disables flushing caches)
    ///
    /// ## Errors
    ///
    /// If the profile cannot be run
    pub fn refresh(self) -> Result<()> {
        self.run_deferred(true)
    }

    /// Create run arguments from subcommand passthrough.
    ///
    /// ## Examples
    ///
    /// ```rust
    /// use antimony::cli::run::Args;
    ///
    /// let args = Args::from_vec("bash", vec![String::from("--dry")]);
    /// assert_eq!(args.name, "bash");
    /// assert!(args.dry);
    /// ```
    pub fn from_vec(profile: &str, mut passthrough: Vec<String>) -> Self {
        let mut command: Vec<String> = vec!["antimony", "run", profile]
            .into_iter()
            .map(String::from)
            .collect();

        command.append(&mut passthrough);
        let cli = super::Cli::parse_from(command);
        match cli.command {
            Command::Run(args) => args,

            #[allow(clippy::unreachable, reason = "We construct the subcommand with run")]
            _ => unreachable!(),
        }
    }
}

/// Wait for a filesystem to be mounted.
#[must_use]
pub fn mounted(path: &str) -> bool {
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|file| file.contains(path))
}

/// Wait for the document portal to be mounted.
pub fn wait_for_doc() {
    let doc_path = format!("{}/doc", RUNTIME_DIR.display());
    while !mounted(&doc_path) {
        thread::sleep(Duration::from_millis(10));
    }
}

/// Run the profile.
///
/// ## Errors
/// If the profile cannot be run
#[allow(
    clippy::missing_panics_doc,
    reason = "This function never actually panics"
)]
#[allow(clippy::too_many_lines)]
#[allow(clippy::unwrap_used)]
pub fn run(mut info: setup::Info, args: &mut Args) -> Result<()> {
    // Add landlock
    if let Some(policy) = &info.policy {
        let landlock_path = info.sys_dir.join("ll.policy");
        if !landlock_path.exists() {
            let policy_string = bitcode::serialize(&policy)?;
            as_effective!(fs::write(&landlock_path, policy_string))?;
        }
        #[rustfmt::skip]
        info.handle.args_i([
            "--ro-bind", &landlock_path.to_string_lossy(), "/landlock.policy",
            "--setenv", "LANDLOCK_POLICY", "/landlock.policy",
        ]);
    }

    let reaper = utility("reaper");
    info.handle
        .args_i(["--ro-bind", &reaper, "/usr/bin/reaper", "/usr/bin/reaper"]);

    let add_regular = if let Some(sandbox_args) = &info.profile.sandbox_args {
        let mut add = true;
        if sandbox_args.iter().filter(|&e| *e == "#").count() > 1 {
            return Err(anyhow!("Conflicting features! Only one feature can use #"));
        }

        let slice = sandbox_args.iter().position(|e| e == "#").map_or_else(
            || &sandbox_args[..],
            |index| {
                if let Some(sandbox_len) = sandbox_args.len().checked_sub(1)
                    && let Some(index_len) = index.checked_add(1)
                    && index < sandbox_len
                {
                    &sandbox_args[index_len..]
                } else {
                    &sandbox_args[..]
                }
            },
        );

        for arg in slice {
            if arg == "!" {
                add = false;
                break;
            }
            info.handle.arg_i(arg);
        }
        add
    } else {
        true
    };

    if add_regular {
        let app_path = info.profile.app_path(&info.name);
        if let Some(home) = &info.profile.home
            && let path = home.path(&info.name)
            && path.exists()
        {
            info.handle.arg_i(localize_home(&app_path.replacen(
                path.to_string_lossy().as_ref(),
                "/home/antimony",
                1,
            )));
        } else {
            info.handle.arg_i(localize_home(&app_path));
        }
        info.handle.args_i(info.post);
    }

    // Run it
    if args.dry {
        Ok(())
    } else {
        if let Some(ipc) = &info.profile.ipc
            && let Some(portals) = &ipc.portals
            && [FileChooser, Documents]
                .iter()
                .any(|portal| portals.contains(portal))
            && !mounted(&format!("{}/doc", RUNTIME_STR.as_str()))
        {
            log::info!("Waiting for document portal");
            timer!("::wait_document", wait_for_doc());
        }

        if info.profile.lockdown.unwrap_or(false) {
            let fds: Vec<String> = info
                .handle
                .get_fds()
                .into_iter()
                .map(|raw| format!("{raw:?}"))
                .collect();
            info.handle.env_i("FDS", fds.join(","));

            // We run as Antimony, since Lockdown takes over.
            info.handle.mode_i(user::Mode::Effective);
            info.handle.new_privileges_i(true);
        }

        if let Some(hooks) = &mut info.profile.hooks {
            if let Some(pre) = &mut hooks.pre {
                log::info!("Processing pre-hooks");
                for hook in pre {
                    info.handle = hook
                        .process(
                            Some(info.handle),
                            &info.name,
                            &info.sys_dir.to_string_lossy(),
                            info.instance.name(),
                            &info.home,
                            false,
                        )?
                        .unwrap();
                }
            }

            // Attaching to the parent means info.handle becomes the parent
            if let Some(mut parent) = hooks.parent.take() {
                info.handle = parent
                    .process(
                        Some(info.handle),
                        &info.name,
                        &info.sys_dir.to_string_lossy(),
                        info.instance.name(),
                        &info.home,
                        true,
                    )?
                    .unwrap();
            }
        }

        // Ensure the proxy didn't die.
        if let Some(mut proxy) = info.handle.get_associate("proxy")
            && proxy.alive()?.is_none()
        {
            return Err(anyhow!("Proxy died!"));
        }

        timer!("::inotify", {
            if !info.watches.is_empty() {
                let mut buffer = [0; 1024];
                while !info.watches.is_empty() {
                    let events = info.inotify.read_events_blocking(&mut buffer)?;
                    for event in events {
                        if info.watches.contains(&event.wd) {
                            info.watches.remove(&event.wd);
                        }
                    }
                }
            }
        });

        let mut handle = timer!("::spawn", info.handle.spawn())?;
        mem::flush();
        let code = handle.wait_and();

        // Tell the monitor thread to shut down, if it was spawned.
        if let Some((thread, term)) = info.monitor.take() {
            term.store(true, Ordering::Relaxed);
            if thread.join().is_err() {
                bail!("Failed to join monitor thread!");
            }
        }

        let ret: Result<()> = match code {
            Ok(code) => {
                if code != 0
                    && !info
                        .profile
                        .ignored_exit_codes
                        .is_none_or(|codes| codes.contains(&code))
                {
                    // Alert the user.
                    if notify::can_notify() && !args.refresh {
                        let error_name = Errno::from_raw(code.checked_mul(-1).unwrap_or(code));
                        #[rustfmt::skip]
                        let action = Spawner::abs(utility("notify"))
                            .mode(user::Mode::Real)
                            .env("DBUS_SESSION_BUS_ADDRESS", SESSION_BUS.as_str())
                            .output(StreamMode::Pipe)
                            .args([
                                "--title", &format!("Sandbox Error: {}", info.name.to_title_case()),
                                "--body", &format!(
                                    "The sandbox terminated with <b>{}</b>. What would you like to do?",
                                    if error_name == Errno::UnknownErrno {
                                        format!("exit code: {code}")
                                    } else {
                                        format!("{error_name}")
                                    }
                                ),
                                "--timeout", "5000",
                                "--action", "Refresh",
                                "--action", "Retry",
                                "--action", "Abort",
                            ])
                            .spawn()?.output_all()?;

                        let action = action.trim();
                        if action == "Refresh" {
                            let handle = Spawner::abs("/usr/bin/antimony")
                                .mode(Mode::Original)
                                .new_privileges(true)
                                .preserve_env(true)
                                .args(["refresh", &info.name]);

                            if let args = env::args().collect::<Vec<_>>()
                                && args.len() > 3
                            {
                                handle.args_i(&args[3..]);
                            }

                            handle.spawn()?.wait()?;
                        } else if action == "Retry" {
                            user::set(Mode::Real)?;
                            return cli::run::Args {
                                name: info.name.clone(),
                                ..Default::default()
                            }
                            .run();
                        }
                    }
                    return Err(anyhow!("Sandbox terminated!"));
                }
                Ok(())
            }
            // If the child already died, that isn't an error on our end.
            Err(HandleError::Comm(_)) => {
                log::info!("Child terminated");
                Ok(())
            }
            // If our wait was interrupted, then we need to bail fast.
            // SIGKILL the child so we can get to any post hooks.
            Err(HandleError::Signal) => {
                log::info!("Signal received, closing sandbox");
                let _ = handle.signal(Signal::SIGTERM);
                Ok(())
            }
            Err(e) => Err(e.into()),
        };

        if let Some(mut hooks) = info.profile.hooks
            && let Some(post) = &mut hooks.post
        {
            log::info!("Executing post-hooks");
            for hook in post {
                hook.process(
                    None,
                    &info.name,
                    &info.sys_dir.to_string_lossy(),
                    info.instance.name(),
                    &info.home,
                    false,
                )?;
            }
        }

        ret
    }
}

/// Use the symlink name as the profile name.
///
/// ## Errors
/// If the current program is not antimony, or the arguments are invalid.
pub fn as_symlink() -> Result<()> {
    match env::args().next() {
        Some(name) => {
            let base = name
                .rfind('/')
                .map_or(name.as_str(), |i| &name[i.checked_add(1).unwrap_or(i)..]);
            if base == "antimony" {
                return Err(anyhow!(
                    "When running without a command, Antimony expects to be symlinked with the link \
                    name corresponding to the profile name, such as /usr/bin/antimony -> ~/.local/bin/bash \
                    to run the bash profile. You may want `antimony run` instead."
                ));
            }

            let mut args = Args::default();
            if env::args().len() > 1 {
                args.passthrough = Some(env::args().skip(1).collect());
            }
            args.name = String::from(base);
            args.run()?;
        }
        _ => return Err(anyhow!("Failed to parse arguments")),
    }
    Ok(())
}
