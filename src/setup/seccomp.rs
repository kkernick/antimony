//! Note the bulk of SECCOMP logic is in shared. This just attaches the Filter to a process.

use {
    crate::{
        shared::{
            env::{DATA_HOME, SESSION_BUS},
            profile::seccomp::{Policy, Seccomp},
            seccomp,
            sortvec::SortVec,
            utility,
        },
        timer,
    },
    anyhow::Result,
    nix::unistd::pipe,
    spawn::Spawner,
    std::{
        path::Path,
        sync::{Arc, atomic::AtomicBool},
        thread::{self, JoinHandle},
    },
    temp::Temp,
};

/// Install a filter onto a handle.
#[allow(clippy::too_many_arguments, clippy::ref_option)]
pub fn install_filter(
    name: &str,
    profile: &str,
    config: &Option<String>,
    instance: &Temp,
    sys_dir: &Path,
    seccomp: &mut Option<Seccomp>,
    binaries: &Option<SortVec<String>>,
    main: &Spawner,
    monitor_parent: &Spawner,
    lockdown: bool,
    proxy: bool,
    network: (Option<Policy>, Option<SortVec<String>>, Option<SortVec<String>>),
    monitor: &mut Option<(JoinHandle<()>, Arc<AtomicBool>)>,
) -> Result<()> {
    let policy = seccomp
        .as_ref()
        .map_or(Policy::Disabled, |s| s.policy.unwrap_or_default());

    // Get our syscalls for this process.
    if let Some((filter, fd, audit)) = timer!(
        "::seccomp:new",
        seccomp::new(
            name, config, main, instance, sys_dir, seccomp, binaries, lockdown, proxy, network.0,
        )
    )? {
        // Attach it if not running lockdown. SECCOMP requires no_new_privs, but
        // lockdown needs privs for setuid. Because lockdown also changes user,
        // we must run under enforcing, so while we loose the bwrap+ filter,
        // bwrap still applies a filter to the box (+reaper)
        if !lockdown {
            main.seccomp_i(filter);
        }

        if let Some(fd) = fd {
            main.fd_arg_i("--seccomp", fd);
        }

        // If nobody has started a monitor yet, and we need one, attach it to the monitor_parent.
        if monitor_parent.get_associate("monitor").is_none()
            && (matches!(policy, Policy::Notifying | Policy::Permissive) || network.0.is_some())
        {
            if lockdown {
                return Err(anyhow::anyhow!(
                    "SECCOMP monitoring is disallowed in Lockdown. To use a SECCOMP policy, you must monitor without Lockdown, then use Enforcing."
                ));
            }

            // Give the monitor the write end of a pipe so it can send packets over.
            let (r, w) = pipe()?;

            let handle = Spawner::abs(utility("monitor"))
                .name("monitor")
                .args(["--instance", &instance.full().to_string_lossy(), "--profile", profile])
                .fd_arg("--fd", w)
                .env_or("XDG_DATA_HOME", DATA_HOME.to_string_lossy())?
                .env("DBUS_SESSION_BUS_ADDRESS", SESSION_BUS.as_str())
                .output(spawn::StreamMode::Log(log::Level::Info))
                .new_privileges(true)
                .mode(user::Mode::Real);

            handle.args_i(["--mode", &format!("{policy}").to_lowercase()]);
            if let Some(config) = config {
                handle.args_i(["--config", config.as_str()]);
            }
            if audit {
                handle.arg_i("--audit");
            }

            if let Some(policy) = network.0 {
                handle.args_i(["--network", &policy.to_string().to_lowercase()]);
                let policy_name = config
                    .as_ref()
                    .map_or_else(|| name.to_owned(), |config| format!("{name}-{config}"));
                let policy = seccomp::SeccompPolicy::load(&policy_name);
                let mut allowed = policy.allow_urls;
                allowed.merge(network.1.unwrap_or_default());
                for host in allowed {
                    handle.args_i(["--allow-url", &host]);
                }

                let mut denied = policy.deny_urls;
                denied.merge(network.2.unwrap_or_default());
                for host in denied {
                    handle.args_i(["--deny-url", &host]);
                }
            }
            if log::log_enabled!(log::Level::Info) {
                handle.pass_env_i("RUST_LOG")?;
            }
            monitor_parent.associate(handle.spawn()?);

            let term = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&term);
            let thread = thread::spawn(move || {
                seccomp::packet_reader(r, flag);
            });

            *monitor = Some((thread, term));
        }
    }
    Ok(())
}

/// Install the filter, if we need it. Returns the packet-reader's termination
/// flag, or None if no reader was spawned.
pub fn setup(args: &mut super::Args) -> Result<()> {
    let lockdown = args.profile.lockdown.unwrap_or(false);

    let network = if let Some(ipc) = &mut args.profile.ipc
        && let Some(network) = &mut ipc.network
    {
        // If we have explicit rules for filter, but no mode, enforce them.
        if (network.allowed.is_some() || network.denied.is_some()) && network.monitor.is_none() {
            network.monitor = Some(Policy::Enforcing);
        }
        (network.monitor, network.allowed.take(), network.denied.take())
    } else {
        (None, None, None)
    };

    if !args.run.dry {
        install_filter(
            &args.profile.name,
            &args.profile.name,
            &args.config,
            args.instance,
            &args.sys_dir,
            &mut args.profile.seccomp,
            &args.profile.binaries,
            &args.handle,
            &args.handle,
            lockdown,
            false,
            network,
            &mut args.monitor,
        )?;
    }

    Ok(())
}
