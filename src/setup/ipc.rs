//! Antimony uses xdg-dbus-proxy to proxy the user bus. It does this by spawning an associated process
//! that hooks onto the sandbox's user bus socket, and mediating the calls that come in.

use crate::{
    fab::{
        bin::BINARY_ROOTS,
        get_libraries,
        lib::{mount_roots, write_sof},
    },
    setup::syscalls,
    shared::{
        Set, create_parent, create_path,
        env::{CACHE_DIR, RUNTIME_DIR, RUNTIME_STR, SESSION_BUS},
        landlock::{LandlockPolicy, RW, update_policy},
        profile::{Profile, ipc::Portal, ns::Namespace},
        utility,
        which::{AntimonyWhich, which},
    },
    timer,
};
use anyhow::Result;
use inotify::WatchMask;
use landlock::ruleset::{Filesystem, Network, Scope};
use log::{info, warn};
use nix::{fcntl::OFlag, unistd::pipe2};
use spawn::{Spawner, StreamMode};
use std::{
    env,
    ffi::CString,
    fs::{self, File},
    io::Write,
    os::{fd::AsRawFd, unix::net::UnixListener},
    path::Path,
    str::FromStr,
};
use temp::Temp;
use user::as_effective;
use wayrs_client::Connection;
use wayrs_protocols::security_context_v1::WpSecurityContextManagerV1;

/// Get the Spawner used to run Proxy.
#[allow(clippy::ref_option, clippy::too_many_lines)]
pub fn run(
    profile: &Profile,
    instance: &Temp,
    info: &Path,
    id: &str,
) -> Result<(Spawner, Vec<String>)> {
    let runtime = RUNTIME_DIR.to_string_lossy();
    let cache = CACHE_DIR.join(".proxy");
    let sof = cache.join("sof");
    let app_dir = RUNTIME_DIR.join("app").join(id);
    let proxy = instance.full().join("proxy");
    let harden = profile
        .ipc
        .as_ref()
        .is_some_and(|ipc| ipc.harden.unwrap_or_default());
    let landlock = harden && landlock::abi().is_ok() && Path::new(&utility("landlock")).exists();
    let utility = utility("landlock");

    create_path(proxy.as_path())?;
    create_path(app_dir.as_path())?;

    // Create an SOF for the proxy.
    // It's shared between every application and instance.
    // The attack surface for this is bordering on paranoid, as
    // we don't trust the proxy, or expect the sandbox to somehow
    // access the proxy's sandbox through the user bus. Still, we
    // have the means to do this, so might as well. The real
    // paranoia is below.
    if harden && as_effective!({ create_path(sof.as_path()) })? {
        let mut libraries = get_libraries("/usr/bin/xdg-dbus-proxy")?;
        if landlock {
            libraries.extend(get_libraries(&utility)?);
        }
        write_sof(&sof, &cache, &libraries)?;
    }

    let path = which("xdg-dbus-proxy")?;
    #[rustfmt::skip]
    let proxy = Spawner::which::<AntimonyWhich>("bwrap")?
    .name("proxy")
    .error(StreamMode::Log(log::Level::Warn))
    .mode(user::Mode::Real).args([
        "--new-session",
        "--ro-bind", path, "/usr/bin/xdg-dbus-proxy",
        "--clearenv",
        "--disable-userns",
        "--assert-userns-disabled",
        "--unshare-all",
        "--unshare-user",
        "--die-with-parent",
        "--dir", &runtime,
        "--bind", &format!("{runtime}/bus"), &format!("{runtime}/bus"),
        "--ro-bind", &info.to_string_lossy(), "/.flatpak-info",
        "--symlink", "/.flatpak-info", &format!("{runtime}/flatpak-info"),
        "--bind", &proxy.to_string_lossy(), &format!("{runtime}/app/{id}"),
        "--ro-bind-try", "/etc/ld.so.conf", "/etc/ld.so.conf",
        "--ro-bind-try", "/etc/ld.so.cache",  "/etc/ld.so.cache",
        "--ro-bind-try", "/etc/ld.so.conf.d", "/etc/ld.so.conf.d",
    ]);

    if harden {
        let sof_str = sof.to_string_lossy();
        mount_roots(&sof_str, &proxy)?;
    } else {
        mount_roots("", &proxy)?;
    }

    let mut post = Vec::new();

    if landlock {
        let landlock_path = cache.join("ll.policy");
        if !landlock_path.exists() {
            let mut policy = LandlockPolicy::default();
            update_policy(
                "/",
                &mut policy,
                [Filesystem::ReadDir, Filesystem::ReadFile],
            );

            for lib in ["/usr/lib", "/usr/lib64", "/lib", "/lib64"] {
                update_policy(
                    lib,
                    &mut policy,
                    [
                        Filesystem::ReadDir,
                        Filesystem::ReadFile,
                        Filesystem::Execute,
                    ],
                );
            }

            for bin in BINARY_ROOTS.iter() {
                update_policy(
                    bin,
                    &mut policy,
                    [Filesystem::ReadFile, Filesystem::Execute],
                );
            }

            update_policy(
                runtime.as_ref(),
                &mut policy,
                [Filesystem::ReadDir, Filesystem::ReadFile, Filesystem::Unix],
            );

            let policy_string = bitcode::serialize(&policy)?;
            if !Path::new(&landlock_path).exists() {
                as_effective!(fs::write(&landlock_path, policy_string))?;
            }
        }

        #[rustfmt::skip]
        post.extend([
            "--ro-bind", &landlock_path.to_string_lossy(), "/landlock.toml",
            "--setenv", "LANDLOCK_POLICY", "/landlock.toml",
            "--ro-bind", &utility, &utility,
            &utility, "/usr/bin/xdg-dbus-proxy"
            ].into_iter().map(String::from));
    } else {
        post.extend(
            ["--", "/usr/bin/xdg-dbus-proxy"]
                .into_iter()
                .map(String::from),
        );
    }

    post.extend(
        [
            SESSION_BUS.as_str(),
            &app_dir.join("bus").to_string_lossy(),
            "--filter",
        ]
        .into_iter()
        .map(String::from),
    );

    if log::log_enabled!(log::Level::Debug) {
        post.push("--log".to_owned());
        proxy.output_i(StreamMode::Log(log::Level::Debug));
    }

    if let Some(ipc) = &profile.ipc {
        if let Some(portals) = &ipc.portals {
            let desktop = "org.freedesktop.portal.Desktop";
            let path = "/org/freedesktop/portal/desktop";
            post.extend([
                format!("--call={desktop}=org.freedesktop.DBus.Properties.*@{path}/*"),
                format!("--call={desktop}=org.freedesktop.DBus.Introspectable.Introspect@{path}"),
            ]);

            for portal in portals {
                if portal == &Portal::Settings {
                    post.push(format!("--broadcast={desktop}=org.freedesktop.portal.Settings.SettingChanged@{path}"));
                }
                post.extend([
                    format!("--call={desktop}=org.freedesktop.portal.{portal}.*@{path}"),
                    format!("--talk=org.freedesktop.portal.{portal}"),
                ]);
            }
        }

        let permit_call = |portal: &str| -> String {
            let path = portal.replace('.', "/").to_ascii_lowercase();
            format!("--call={portal}=org.freedesktop.DBus.Properties.*@{path}")
        };

        if let Some(sees) = &ipc.sees {
            for portal in sees {
                post.extend([format!("--see={portal}"), permit_call(portal)]);
            }
        }
        if let Some(talks) = &ipc.talks {
            for portal in talks {
                post.extend([format!("--talk={portal}"), permit_call(portal)]);
            }
        }

        if let Some(owns) = &ipc.owns {
            for portal in owns {
                post.extend([format!("--own={portal}"), permit_call(portal)]);
            }
        }

        if let Some(calls) = &ipc.calls {
            for portal in calls {
                post.push(format!("--call={portal}"));
            }
        }
    }

    Ok((proxy, post))
}

#[allow(clippy::too_many_lines)]
pub fn setup(args: &mut super::Args) -> Result<()> {
    // Scope the lock
    let ipc = {
        if let Some(ipc) = &args.profile.ipc {
            ipc
        } else {
            if let Some(policy) = &mut args.policy {
                // Prohibit communication outside the sandbox
                let scopes = policy.scopes.get_or_insert_default();
                scopes.insert(Scope::NoSignals);
                scopes.insert(Scope::NoSockets);
            }
            return Ok(());
        }
    };

    if let Some(sockets) = &ipc.sockets
        && let Some(policy) = &mut args.policy
    {
        for sock in sockets {
            update_policy(sock, policy, [Filesystem::MakeSock, Filesystem::Unix]);
        }
    }

    if let Some(ports) = &ipc.network
        && let Some(policy) = &mut args.policy
    {
        if let Some(bind) = &ports.bind {
            let policy_ports = policy.ports.get_or_insert_default();
            for port in bind {
                policy_ports.insert(
                    *port,
                    [Network::BindTCP, Network::BindUDP].into_iter().collect(),
                );
            }
        }

        if let Some(connect) = &ports.connect {
            let policy_ports = policy.ports.get_or_insert_default();
            for port in connect {
                policy_ports.insert(
                    *port,
                    [Network::ConnectTCP, Network::SendUDP]
                        .into_iter()
                        .collect(),
                );
            }
        }
    }

    if ipc.disable.unwrap_or(false) {
        if let Some(policy) = &mut args.policy {
            // Prohibit communication outside the sandbox
            let scopes = policy.scopes.get_or_insert_default();
            scopes.insert(Scope::NoSignals);
            scopes.insert(Scope::NoSockets);
        }
        return Ok(());
    }

    let runtime = RUNTIME_STR.as_str();
    let mut permissions: Set<_> = RW.into_iter().collect();
    permissions.insert(Filesystem::Unix);

    if ipc.wayland.unwrap_or(false) {
        let (path, display) = {
            let res = || -> Result<_> {
                let (r, w) = pipe2(OFlag::O_CLOEXEC)?;
                let path = args.instance.full().join("wayland");
                let fd = UnixListener::bind(&path)?.into();
                let mut conn: wayrs_client::Connection<()> = Connection::connect()?;
                conn.blocking_roundtrip()?;

                let manager = conn.bind_singleton::<WpSecurityContextManagerV1>(1)?;
                let context = manager.create_listener(&mut conn, fd, r);

                context.set_sandbox_engine(&mut conn, CString::from_str("antimony")?);
                context.set_app_id(&mut conn, CString::from_str(&args.id)?);
                context.set_instance_id(&mut conn, CString::from_str(args.instance.name())?);
                context.commit(&mut conn);
                context.destroy(&mut conn);
                manager.destroy(&mut conn);

                conn.blocking_roundtrip()?;

                // Attach the FD to the sandbox by passing it across the fork (This reverts the CLOEXEC).
                args.handle.fd_arg_i("--sync-fd", w);

                info!("Using security-context wayland socket");
                Ok((path, "wayland-0".into()))
            };

            res().unwrap_or_else(|e| {
                warn!(
                    "Could not create secure wayland socket: {e}. Passing WAYLAND_DISPLAY instead"
                );
                let display = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
                (RUNTIME_DIR.join(&display), display)
            })
        };

        #[rustfmt::skip]
        args.handle.args_i([
            "--ro-bind-try", &path.to_string_lossy(), &format!("{runtime}/{display}"),
            "--setenv", "WAYLAND_DISPLAY", &display,
        ]);

        if let Some(policy) = &mut args.policy {
            update_policy(runtime, policy, permissions.clone());
        }
    }

    // Add the system bus.
    if ipc.system_bus.unwrap_or(false) {
        args.handle.args_i([
            "--ro-bind",
            "/var/run/dbus/system_bus_socket",
            "/var/run/dbus/system_bus_socket",
        ]);
        if let Some(policy) = &mut args.policy {
            update_policy("/var/run/dbus", policy, permissions.clone());
        }
    }

    let id = &args.id;
    let instance_dir = args.instance.full();
    let instance_dir_str = instance_dir.to_string_lossy();
    let info = instance_dir.join(".flatpak-info");

    let proxy = ipc.portals.is_some()
        || ipc.owns.is_some()
        || ipc.talks.is_some()
        || ipc.sees.is_some()
        || ipc.calls.is_some();
    let user_bus = ipc.user_bus.unwrap_or(false);

    if (user_bus || proxy) && !ipc.no_flatpak.unwrap_or_default() {
        // https://docs.flatpak.org/en/latest/flatpak-command-reference.html
        #[rustfmt::skip]
        let mut info_contents: Vec<String> = vec![
            "[Application]",
            &format!("name={id}"),
            "[Instance]",
            &format!("instance-id={}", args.instance.name()),
            "app-path=/usr",
            "[Context]",
            "sockets=session-bus;system-bus;",
        ].into_iter().map(ToOwned::to_owned).collect();

        if let Some(namespaces) = &args.profile.namespaces
            && (namespaces.contains(&Namespace::Net) || namespaces.contains(&Namespace::All))
        {
            info_contents.push("shared=network;".to_owned());
        }

        create_parent(info.as_path())?;
        let out = fs::File::create_new(&info)?;
        write!(&out, "{}", info_contents.join("\n"))?;

        #[rustfmt::skip]
        args.handle.args_i([
            "--bind", &format!("{runtime}/doc"), &format!("{runtime}/doc"),
            "--ro-bind", "/run/dbus", "/run/dbus",
            "--setenv", "DBUS_SESSION_BUS_ADDRESS", SESSION_BUS.as_str(),
            "--ro-bind", &format!("{instance_dir_str}/.flatpak-info"), "/.flatpak-info",
            "--symlink", "/.flatpak-info", &format!("{runtime}/flatpak-info"),
        ]);

        let flatpak_dir = RUNTIME_DIR.join(".flatpak").join(args.instance.name());
        create_path(flatpak_dir.as_path())?;
        let file = File::create(flatpak_dir.join("bwrapinfo.json"))?;

        args.handle
            .args_i(["--json-status-fd", &format!("{}", file.as_raw_fd())]);
        args.handle.fd_i(file);
    }

    // Either mount the bus directly
    if user_bus {
        args.handle.args_i([
            "--ro-bind",
            &format!("{}/bus", RUNTIME_STR.as_str()),
            &format!("{}/bus", RUNTIME_STR.as_str()),
        ]);

        if let Some(policy) = &mut args.policy {
            update_policy(RUNTIME_STR.as_str(), policy, permissions);
        }

    // Or mediate via the proxy if the proxy is actually needed.
    } else if proxy {
        let (proxy, post) = timer!("::proxy_run", run(&args.profile, args.instance, &info, id,))?;

        if !args.run.dry {
            if ipc.harden.unwrap_or_default()
                && let Some(policy) = args.profile.seccomp
            {
                let network = ipc.network.as_ref().map_or((None, None, None), |network| {
                    (
                        network.monitor,
                        network.allowed.clone(),
                        network.denied.clone(),
                    )
                });

                syscalls::install_filter(
                    "xdg-dbus-proxy",
                    args.instance,
                    Some(policy),
                    &Set::default(),
                    &proxy,
                    &args.handle,
                    false,
                    network,
                    &mut args.monitor,
                )?;
            }

            // Watch for the proxy to expose its bus to give to the sandbox.
            args.watches.insert(
                args.inotify
                    .watches()
                    .add(instance_dir.join("proxy"), WatchMask::CREATE)?,
            );

            args.handle.associate(proxy.args(post).spawn()?);
        }

        args.handle.args_i([
            "--ro-bind",
            &format!("{instance_dir_str}/proxy/bus"),
            &format!("{runtime}/bus"),
        ]);

        if let Some(policy) = &mut args.policy {
            update_policy(runtime, policy, permissions);
        }

    // If no user or system bus, block IPC
    } else if !ipc.system_bus.unwrap_or(false)
        && let Some(policy) = &mut args.policy
    {
        // Prohibit communication outside the sandbox
        let scopes = policy.scopes.get_or_insert_default();
        scopes.insert(Scope::NoSignals);
        scopes.insert(Scope::NoSockets);
    }

    Ok(())
}
