use crate::{
    fab::{
        bin::BINARY_ROOTS,
        get_libraries,
        lib::{mount_roots, write_sof},
    },
    setup::seccomp,
    shared::{
        atomic_write, create_parent, create_path,
        env::{CACHE_DIR, RUNTIME_DIR, RUNTIME_STR, SESSION_BUS},
        landlock::{LandlockPolicy, RW},
        profile::{
            ipc::{
                DBus,
                Portal::{self, Documents, FileChooser},
            },
            ns::Namespace,
        },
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
    path::{Path, PathBuf},
    str::FromStr,
};
use temp::Temp;
use user::as_effective;
use wayrs_client::Connection;
use wayrs_protocols::security_context_v1::WpSecurityContextManagerV1;

/// Get the Spawner used to run Proxy.
#[allow(clippy::too_many_lines)]
pub fn run(
    dbus: &DBus,
    instance: &Temp,
    info: Option<PathBuf>,
    id: &str,
) -> Result<(Spawner, Vec<String>)> {
    let runtime = RUNTIME_DIR.to_string_lossy();
    let cache = CACHE_DIR.join(".proxy");
    let sof = cache.join("sof");
    let app_dir = RUNTIME_DIR.join("app").join(id);
    let proxy = instance.full().join("proxy");
    let landlock = landlock::abi().is_ok();
    let reaper = utility("reaper");

    create_path(proxy.as_path())?;
    create_path(app_dir.as_path())?;

    if as_effective!({ create_path(sof.as_path()) })? {
        let mut libraries = get_libraries("/usr/bin/xdg-dbus-proxy")?;
        libraries.merge(get_libraries(&reaper)?);
        write_sof(&sof, &cache, &libraries)?;
    }

    let path = which("xdg-dbus-proxy")?;
    #[rustfmt::skip]
    let proxy = Spawner::which::<AntimonyWhich>("bwrap")?
    .name("proxy")
    .error(StreamMode::Log(log::Level::Warn))
    .mode(user::Mode::Real).args([
        "--new-session",
        "--as-pid-1",
        "--ro-bind", path, "/usr/bin/xdg-dbus-proxy",
        "--clearenv",
        "--disable-userns",
        "--assert-userns-disabled",
        "--unshare-all",
        "--unshare-user",
        "--die-with-parent",
        "--dir", &runtime,
        "--bind", &format!("{runtime}/bus"), &format!("{runtime}/bus"),
        "--bind", &proxy.to_string_lossy(), &format!("{runtime}/app/{id}"),
        "--ro-bind-try", "/etc/ld.so.conf", "/etc/ld.so.conf",
        "--ro-bind-try", "/etc/ld.so.cache",  "/etc/ld.so.cache",
        "--ro-bind-try", "/etc/ld.so.conf.d", "/etc/ld.so.conf.d",
        "--ro-bind", &reaper, "/usr/bin/reaper"
    ]);

    if let Some(info) = info {
        #[rustfmt::skip]
        proxy.args_i([
            "--ro-bind", &info.to_string_lossy(), "/.flatpak-info",
            "--symlink", "/.flatpak-info", &format!("{runtime}/flatpak-info"),
        ]);
    }

    mount_roots(&sof.to_string_lossy(), &proxy)?;
    let mut post = Vec::new();

    if landlock {
        let landlock_path = cache.join("ll.policy");
        if !landlock_path.exists() {
            let mut policy = LandlockPolicy::default();

            policy.update("/", Filesystem::ReadDir | Filesystem::ReadFile);

            for lib in ["/usr/lib", "/usr/lib64", "/lib", "/lib64"] {
                policy.update(
                    lib,
                    Filesystem::ReadDir | Filesystem::ReadFile | Filesystem::Execute,
                );
            }

            for bin in BINARY_ROOTS.iter() {
                policy.update(bin, Filesystem::ReadFile | Filesystem::Execute);
            }

            policy.update(
                runtime.as_ref(),
                Filesystem::ReadDir | Filesystem::ReadFile | Filesystem::Unix,
            );

            let policy_string = bitcode::serialize(&policy)?;
            if !Path::new(&landlock_path).exists() {
                as_effective!(atomic_write(&landlock_path, &policy_string))?;
            }
        }

        #[rustfmt::skip]
        post.extend([
            "--ro-bind", &landlock_path.to_string_lossy(), "/landlock.policy",
            "--setenv", "LANDLOCK_POLICY", "/landlock.policy",
            ].into_iter().map(String::from));
    }

    post.extend(
        [
            "--",
            "/usr/bin/reaper",
            "/usr/bin/xdg-dbus-proxy",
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

    if let Some(portals) = &dbus.portals {
        let desktop = "org.freedesktop.portal.Desktop";
        let path = "/org/freedesktop/portal/desktop";
        post.extend([
            format!("--call={desktop}=org.freedesktop.DBus.Properties.*@{path}/*"),
            format!("--call={desktop}=org.freedesktop.DBus.Introspectable.Introspect@{path}"),
        ]);

        for portal in portals {
            if portal == &Portal::Settings {
                post.push(format!(
                    "--broadcast={desktop}=org.freedesktop.portal.Settings.SettingChanged@{path}"
                ));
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

    if let Some(sees) = &dbus.sees {
        for portal in sees {
            post.extend([format!("--see={portal}"), permit_call(portal)]);
        }
    }
    if let Some(talks) = &dbus.talks {
        for portal in talks {
            post.extend([format!("--talk={portal}"), permit_call(portal)]);
        }
    }

    if let Some(owns) = &dbus.owns {
        for portal in owns {
            post.extend([format!("--own={portal}"), permit_call(portal)]);
        }
    }

    if let Some(calls) = &dbus.calls {
        for portal in calls {
            post.push(format!("--call={portal}"));
        }
    }

    Ok((proxy, post))
}

pub fn setup_wayland(handle: &Spawner, instance: &Temp, id: &str) -> Result<(PathBuf, String)> {
    let res = || -> Result<_> {
        let (r, w) = pipe2(OFlag::O_CLOEXEC)?;
        let path = instance.full().join("wayland");
        let fd = UnixListener::bind(&path)?.into();
        let mut conn: wayrs_client::Connection<()> = Connection::connect()?;
        conn.blocking_roundtrip()?;

        let manager = conn.bind_singleton::<WpSecurityContextManagerV1>(1)?;
        let context = manager.create_listener(&mut conn, fd, r);

        context.set_sandbox_engine(&mut conn, CString::from_str("antimony")?);
        context.set_app_id(&mut conn, CString::from_str(id)?);
        context.set_instance_id(&mut conn, CString::from_str(instance.name())?);
        context.commit(&mut conn);
        context.destroy(&mut conn);
        manager.destroy(&mut conn);

        conn.blocking_roundtrip()?;

        // Attach the FD to the sandbox by passing it across the fork (This reverts the CLOEXEC).
        handle.fd_arg_i("--sync-fd", w);

        info!("Using security-context wayland socket");
        Ok((path, "wayland-0".into()))
    };

    res().or_else(|e| {
        warn!("Could not create secure wayland socket: {e}. Passing WAYLAND_DISPLAY instead");
        let display = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        Ok((RUNTIME_DIR.join(&display), display))
    })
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
            policy.update(sock, Filesystem::MakeSock | Filesystem::Unix);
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
    let permissions = *RW | Filesystem::Unix;

    if ipc.wayland.unwrap_or(false) {
        let (path, display) = setup_wayland(&args.handle, args.instance, &args.id)?;
        #[rustfmt::skip]
        args.handle.args_i([
            "--ro-bind-try", &path.to_string_lossy(), &format!("{runtime}/{display}"),
            "--setenv", "WAYLAND_DISPLAY", &display,
        ]);
        if let Some(policy) = &mut args.policy {
            policy.update(runtime, permissions);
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
            policy.update("/var/run/dbus", permissions);
        }
    }

    let id = &args.id;
    let instance_dir = args.instance.full();
    let instance_dir_str = instance_dir.to_string_lossy();

    let proxy = ipc.dbus.is_some();
    let user_bus = ipc.user_bus.unwrap_or(false);

    let info = if (user_bus || proxy) && !ipc.no_flatpak.unwrap_or_default() {
        let info = instance_dir.join(".flatpak-info");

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
            && let Some(shared) = &namespaces.shared
            && (shared.contains(&Namespace::Net) || shared.contains(&Namespace::All))
        {
            info_contents.push("shared=network;".to_owned());
        }

        create_parent(info.as_path())?;
        let out = fs::File::create_new(&info)?;
        write!(&out, "{}", info_contents.join("\n"))?;

        #[rustfmt::skip]
        args.handle.args_i([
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
        Some(info)
    } else {
        None
    };

    // Either mount the bus directly
    if user_bus {
        args.handle.args_i([
            "--ro-bind",
            &format!("{}/bus", RUNTIME_STR.as_str()),
            &format!("{}/bus", RUNTIME_STR.as_str()),
        ]);

        if let Some(policy) = &mut args.policy {
            policy.update(RUNTIME_STR.as_str(), permissions);
        }

        // Or mediate via the proxy if the proxy is actually needed.
    }
    if let Some(dbus) = &ipc.dbus {
        let (proxy, post) = timer!("::proxy_run", run(dbus, args.instance, info, id,))?;

        if let Some(portals) = &dbus.portals
            && [FileChooser, Documents]
                .iter()
                .any(|portal| portals.contains(portal))
        {
            args.handle.args_i([
                "--bind",
                &format!("{runtime}/doc"),
                &format!("{runtime}/doc"),
            ]);
        }

        if !args.run.dry {
            if args.profile.seccomp.is_some() {
                let network = ipc.network.as_ref().map_or((None, None, None), |network| {
                    (
                        network.monitor,
                        network.allowed.clone(),
                        network.denied.clone(),
                    )
                });

                seccomp::install_filter(
                    "xdg-dbus-proxy",
                    &None,
                    args.instance,
                    &args.sys_dir,
                    &mut args.profile.seccomp,
                    &None,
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
                "bus",
            );

            args.handle.associate(proxy.args(post).spawn()?);
        }

        args.handle.args_i([
            "--ro-bind",
            &format!("{instance_dir_str}/proxy/bus"),
            &format!("{runtime}/bus"),
        ]);

        if let Some(policy) = &mut args.policy {
            policy.update(runtime, permissions);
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
