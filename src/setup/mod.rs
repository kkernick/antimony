#![allow(clippy::missing_docs_in_private_items, clippy::missing_errors_doc)]

mod env;
mod fab;
mod files;
mod home;
mod ipc;
mod post;
mod seccomp;

use crate::{
    fab::{POOL, lib::ROOTS},
    shared::{
        Map, create_path,
        env::{CACHE_DIR, RUNTIME_DIR, RUNTIME_STR, SESSION_BUS},
        find::{DirType, recursive_crawl},
        landlock::{LandlockPolicy, RW},
        mounted,
        profile::{
            Profile,
            ipc::Portal::{Documents, FileChooser},
        },
        remove_directory,
        store::mem,
        utility,
    },
    timer,
};
use anyhow::{Result, anyhow};
use heck::ToTitleCase;
use inotify::{Inotify, WatchDescriptor, WatchMask};
use landlock::ruleset::{Filesystem, Flag};
use log::{info, warn};
use rayon::prelude::*;
use spawn::{Spawner, StreamMode};
use std::{
    borrow::Cow,
    fs,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    thread::JoinHandle,
};
use temp::Temp;
use user::{Mode, as_effective};

/// The information passed to the various setup functions.
struct Args<'a> {
    pub profile: Profile,
    pub config: Option<String>,
    pub id: String,
    pub name: Cow<'a, str>,
    pub handle: Spawner,
    pub inotify: Inotify,
    pub watches: Map<WatchDescriptor, &'static str>,
    pub sys_dir: PathBuf,
    pub instance: &'a Temp,

    /// If the boolean is false, we are *creating* the package. If true, we are *using* the package.
    pub run: &'a mut super::cli::run::Args,

    /// The policy can be None for two reasons:
    ///
    /// 1. Landlock isn't supported
    /// 2. We are using a cached version.
    pub policy: Option<LandlockPolicy>,

    /// A thread spawned to handle monitor requests.
    pub monitor: Option<(JoinHandle<()>, Arc<AtomicBool>)>,
}

/// The information passed back to `run`.
pub struct Info {
    pub name: String,
    pub handle: Spawner,
    pub post: Vec<String>,
    pub profile: Profile,
    pub instance: Temp,
    pub home: Option<String>,
    pub sys_dir: PathBuf,
    pub policy: Option<LandlockPolicy>,
    pub monitor: Option<(JoinHandle<()>, Arc<AtomicBool>)>,
    pub watches: Map<WatchDescriptor, &'static str>,
    pub inotify: Inotify,
}

/// The main function within antimony. It takes a name, and spits out a sandbox ready to run.
#[allow(clippy::too_many_lines)]
pub fn setup<'a>(
    name: Cow<'a, str>,
    args: &'a mut super::cli::run::Args,
    flush_defer: bool,
) -> Result<Info> {
    let config = args.config.take();
    let (mut profile, hash) = timer!(
        "::load",
        Profile::new(&name, args.profile.take(), &config, Some(args), false)?
    );

    let prefix = name
        .char_indices()
        .nth(8)
        .map_or(&name[..], |(i, _)| &name[..i]);
    let name_hash = format!("{prefix}-{hash}");
    let mut sys_dir = CACHE_DIR.join("run").join(&name_hash);
    let mut instances = RUNTIME_DIR.join("antimony").join(&name_hash);
    if let Some(libraries) = &mut profile.libraries
        && let Some(roots) = libraries.roots.take()
    {
        for root in roots {
            if Path::new(&root).exists() {
                let _ = ROOTS.insert(PathBuf::from(root));
            }
        }
    }

    // Refreshing logic tries to avoid deleting an SOF from underneath a running instance.
    // If another instance is running this profile, we defer to a refresh folder, which new
    // instances will be redirected to, and which will replace the original once all instances
    // have been closed. If you run into the situation where you have two instances, each running
    // on a different SOF, and try and refresh *again*, Antimony will throw an error.
    let busy = |path: &Path| -> bool {
        match path.read_dir() {
            Ok(mut iter) => iter.next().is_some(),
            Err(e) => {
                warn!("Error reading instance directory {}: {e}", path.display());
                false
            }
        }
    };

    let refresh_dir = RUNTIME_DIR.join("antimony").join(format!("{name_hash}r"));
    let refresh_sof = CACHE_DIR.join("run").join(format!("{name_hash}r"));

    if refresh_sof.exists() {
        if !busy(&instances) && !busy(&refresh_dir) {
            remove_directory(refresh_dir.as_path())?;
            as_effective!(Result<()>, {
                remove_directory(sys_dir.as_path())?;
                fs::rename(&refresh_sof, &sys_dir)?;
                Ok(())
            })?;

            let mut crawled =
                POOL.install(|| recursive_crawl(&sys_dir.to_string_lossy(), Some(2)))?;
            if let Some(files) = crawled.remove(&DirType::File) {
                as_effective!(
                    files
                        .into_par_iter()
                        .filter(|path| path.ends_with("cmd.cache"))
                        .try_for_each(fs::remove_file)
                )?;
            }
        } else {
            #[allow(clippy::assigning_clones)]
            {
                sys_dir = refresh_sof.clone();
                instances = refresh_dir.clone();
            }
        }
    }

    // If we're told to refresh an existing cache
    if args.refresh && sys_dir.exists() {
        // If it's not busy, just remove the directory outright.
        if !busy(&instances) {
            info!(
                "No running instances in {}. Safe to refresh.",
                instances.display()
            );
            as_effective!(fs::remove_dir_all(&sys_dir))?;
        } else if sys_dir == refresh_sof {
            if notify::can_notify() {
                #[rustfmt::skip]
                let action = Spawner::abs(utility("notify"))
                    .mode(user::Mode::Real)
                    .env("DBUS_SESSION_BUS_ADDRESS", SESSION_BUS.as_str())
                    .output(StreamMode::Pipe)
                    .args([
                        "--title", &format!("Already Refreshed: {}", name.to_title_case()),
                        "--body", "An existing deferred refresh has already been run on this profile, \
                                   and both the original instance and deferred instance still have an active instance running. \
                                   What would you like to do?",
                        "--action", "Override",
                        "--action", "Abort",
                    ])
                    .spawn()?
                    .output_all()?;

                let action = action.trim();
                if action == "Override" {
                    as_effective!(fs::remove_dir_all(&sys_dir))?;
                    sys_dir = refresh_sof;
                    instances = refresh_dir;
                } else {
                    return Err(anyhow!("Already refreshed! Please close active instances!"));
                }
            } else {
                return Err(anyhow!("Already refreshed! Please close active instances!"));
            }
        } else {
            info!("Instance is busy. Refreshing in a new location");
            sys_dir = refresh_sof;
            instances = refresh_dir;
        }
    }

    // The instance is a unique, random string used in $XDG_RUNTIME_HOME for user facing configuration.
    let instance = temp::Builder::new()
        .within(instances)
        .owner(user::Mode::Real)
        .create::<temp::Directory>()?;

    as_effective!({ create_path(sys_dir.as_path()) })?;
    let runtime = RUNTIME_STR.as_str();

    // Start the command.
    #[rustfmt::skip]
    let handle = Spawner::abs(
        if profile.lockdown.unwrap_or(false) {
            utility("lockdown")

        } else {
            "/usr/bin/bwrap".to_owned()
        }
    )
    .name(&args.name)
    .mode(user::Mode::Real)
    .args([
        "--new-session", "--die-with-parent", "--as-pid-1",
        "--proc", "/proc",
        "--dev", "/dev",
        "--tmpfs", "/tmp",
        "--dir", runtime,
        "--chmod", "0700", runtime,
        "--ro-bind-try", "/etc/ld.so.conf", "/etc/ld.so.conf",
        "--ro-bind-try", "/etc/ld.so.cache",  "/etc/ld.so.cache",
        "--ro-bind-try", "/etc/ld.so.conf.d", "/etc/ld.so.conf.d",
    ]);

    if profile.preserve_env.unwrap_or(false) {
        handle.preserve_env_i(true);
    } else {
        #[rustfmt::skip]
        handle.args_i([
            "--clearenv",
            "--dir", "/home/antimony",
            "--setenv", "USER", "antimony",
            "--setenv", "HOME", "/home/antimony",
            "--setenv", "PATH", "/usr/bin",
            "--setenv", "DESKTOP_FILE_ID", &profile.id(&name),
            "--setenv", "XDG_RUNTIME_DIR", RUNTIME_STR.as_str(),
        ]);
    }

    let landlock_enabled = profile.landlock.unwrap_or(true);
    let (policy, cached) = if landlock::abi().is_ok() && landlock_enabled {
        let out = sys_dir.join("ll.policy");
        if out.exists() {
            (None, true)
        } else {
            let mut policy = LandlockPolicy::default();
            policy.flags.get_or_insert_default().insert(Flag::TSync);

            // This rule is necessary, but not as permissive as it seems, since most sandboxes are in a
            // separate PID namespace.
            policy.update("/proc", *RW);

            // We need to be able to traverse paths.
            policy.update("/", Filesystem::ReadDir);

            policy.update(
                "/dev",
                Filesystem::ReadDir
                    | Filesystem::ReadFile
                    | Filesystem::Ioctl
                    | Filesystem::WriteFile,
            );
            policy.update("/tmp", *RW);
            (Some(policy), false)
        }

    // If landlock is not supported
    } else {
        if landlock_enabled {
            return Err(anyhow!("Landlock not supported!"));
        }
        if profile.landlock.is_none() {
            warn!("Landlock is not supported on this system.");
        }
        (None, false)
    };

    if let Some(dir) = &profile.dir {
        handle.args_i(["--chdir", dir]);
    }

    let inotify = Inotify::init()?;
    let mut watches = Map::default();
    let id = profile.id(&name);

    if !args.dry
        && let Some(ipc) = &profile.ipc
        && let Some(dbus) = &ipc.dbus
        && let Some(portals) = &dbus.portals
        && [FileChooser, Documents]
            .iter()
            .any(|portal| portals.contains(portal))
        && let mountinfo = fs::File::open("/proc/self/mountinfo")?
        && !mounted(&mountinfo, &format!("{}/doc", RUNTIME_DIR.display()))?
    {
        watches.insert(
            inotify.watches().add(instance.full(), WatchMask::CREATE)?,
            "documents",
        );

        handle.associate(
            Spawner::abs(utility("ping"))
                .name("ping")
                .args(["--instance", &instance.full().to_string_lossy()])
                .fd_arg("--mountinfo", OwnedFd::from(mountinfo))
                .mode(Mode::Real)
                .preserve_env(true)
                .spawn()?,
        );
    }

    let mut a = Args {
        profile,
        config,
        id,
        name: name.clone(),
        handle,
        inotify,
        watches,
        sys_dir: sys_dir.clone(),
        instance: &instance,
        run: args,
        policy,
        monitor: None,
    };

    let home = timer!("::home", home::setup(&mut a))?;
    timer!("::env", env::setup(&mut a))?;
    timer!("::fab", fab::setup(&mut a))?;
    timer!("::proxy", ipc::setup(&mut a))?;
    timer!("::file", files::setup(&mut a))?;

    // The packet-reader thread holds its own copy of the flag, so we only need to
    // keep the Arc around to flip it once the sandbox has exited.
    timer!("::syscalls", seccomp::setup(&mut a))?;

    // If we're dry-running, and are running under a single profile, flush as
    // soon as possible--as then we don't waste time waiting for the writing
    // to finish. We can't rely on the user interacting with the application
    // to conceal the flush, so we have to do it early.
    if !flush_defer && a.run.dry {
        timer!("::flush", mem::flush());
    }

    let post = timer!("::post", post::setup(&mut a))?;

    Ok(Info {
        name: name.into_owned(),
        handle: a.handle,
        post,
        monitor: a.monitor,
        profile: a.profile,
        watches: a.watches,
        inotify: a.inotify,
        policy: if cached {
            Some(LandlockPolicy::default())
        } else {
            a.policy
        },
        instance,
        home,
        sys_dir,
    })
}
