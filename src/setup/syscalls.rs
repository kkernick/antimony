//! Note the bulk of SECCOMP logic is in shared. This just attaches the Filter to a process.

use std::thread;

use crate::shared::{
    Set,
    env::{DATA_HOME, SESSION_BUS},
    profile::seccomp::SeccompPolicy,
    syscalls, utility,
};
use anyhow::Result;
use caps::Capability;
use nix::unistd::pipe;
use spawn::Spawner;
use temp::Temp;

/// Install a filter onto a handle.
#[allow(clippy::too_many_arguments)]
pub fn install_filter(
    name: &str,
    instance: &Temp,
    policy: Option<SeccompPolicy>,
    binaries: &Set<String>,
    main: &Spawner,
    monitor_parent: &Spawner,
    lockdown: bool,
    network: (
        Option<SeccompPolicy>,
        Option<Vec<String>>,
        Option<Vec<String>>,
    ),
) -> Result<()> {
    // Get our syscalls for this process.
    if let Some((filter, fd, audit)) =
        syscalls::new(name, instance, policy, binaries, lockdown, network.0)?
    {
        // Attach it.
        main.seccomp_i(filter);

        // Bwrap is confined under a broad policy that includes both it and the sandbox, to
        // which it then further confines the sandbox under a policy that only includes the sandbox.
        if let Some(fd) = fd {
            main.fd_arg_i("--seccomp", fd);
        }

        // If nobody has started a monitor yet, and we need one, attach it to the monitor_parent.
        if monitor_parent.get_associate("monitor").is_none()
            && matches!(
                policy,
                Some(SeccompPolicy::Permissive | SeccompPolicy::Notifying)
            )
            || network.0.is_some()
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
                .args([
                    "--instance",
                    &instance.full().to_string_lossy(),
                    "--profile",
                    name,
                ])
                .fd_arg("--fd", w)
                .env_or("XDG_DATA_HOME", DATA_HOME.to_string_lossy())?
                .env("DBUS_SESSION_BUS_ADDRESS", SESSION_BUS.as_str())
                .output(spawn::StreamMode::Log(log::Level::Info))
                .new_privileges(true)
                .cap(Capability::CAP_AUDIT_READ)
                .cap(Capability::CAP_SYS_PTRACE)
                .mode(user::Mode::Real);

            if let Some(mode) = policy {
                handle.args_i(["--mode", &format!("{mode}").to_lowercase()]);
                if audit {
                    handle.arg_i("--audit");
                }
            }
            if let Some(policy) = network.0 {
                handle.args_i(["--network", &policy.to_string().to_lowercase()]);

                let mut allowed = syscalls::with_conn(|conn| syscalls::get_urls(conn, name));
                allowed.extend(network.1.unwrap_or_default());
                for host in allowed {
                    handle.args_i(["--allow-url", &host]);
                }

                let mut denied = syscalls::with_conn(|conn| syscalls::denied_urls(conn, name));
                denied.extend(network.2.unwrap_or_default());
                for host in denied {
                    handle.args_i(["--deny-url", &host]);
                }
            }
            if log::log_enabled!(log::Level::Info) {
                handle.pass_env_i("RUST_LOG")?;
            }
            monitor_parent.associate(handle.spawn()?);

            thread::spawn(move || {
                syscalls::packet_reader(r);
            });
        }
    }
    Ok(())
}

// Install the filter, if we need it.
pub fn setup(args: &mut super::Args) -> Result<()> {
    // SECCOMP uses the elf binaries populated by the binary fabricator.
    let seccomp = args.profile.seccomp;
    let lockdown = args.profile.lockdown.unwrap_or(false);
    let network = if let Some(ipc) = &mut args.profile.ipc
        && let Some(network) = &mut ipc.network
    {
        // If we have explicit rules for filter, but no mode, enforce them.
        if (network.allowed.is_some() || network.denied.is_some()) && network.monitor.is_none() {
            network.monitor = Some(SeccompPolicy::Enforcing);
        }
        (
            network.monitor,
            network.allowed.take(),
            network.denied.take(),
        )
    } else {
        (None, None, None)
    };

    if (seccomp.is_some() || network.0.is_some())
        && !args.run.dry
        && let Some(binaries) = &args.profile.binaries
    {
        install_filter(
            &args.name,
            args.instance,
            seccomp,
            binaries,
            &args.handle,
            &args.handle,
            lockdown,
            network,
        )?;
    }
    Ok(())
}
