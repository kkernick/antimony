
# IPC

Interprocess Communication is an important facet of sandbox creation and control, as a secure sandbox must ensure that confined applications can only communicate to external processes in a controlled fashion. Particularly:

1. Sandboxed applications should not be allowed to communicate with unconfined processes on the system unless explicitly allowed. Otherwise, the sandbox could control/access disallowed resources by vicariously accessing it through an unconfined process.
2. Permission to access the broader network should be strictly regulated; permitting an application to fetch web resources greatly increases capabilities. This can be most clearly seen with the various forms of dropper malware where an otherwise banal program fetches a malicious program from the network, and executes it.

> [!warning] 
> Note that while Antimony is designed to contain potentially deviant behavior, do **not** run malware within it.

Antimony uses three principal technologies to confine a sandbox's IPC, all of which may require configuration and their own set of pros and cons:

1. Communication over DBus to other, potentially unconfined processes, is mediated via `xdg-dbus-proxy`.
2. Permission to bind and connect to ports *can* be restricted via the [Landlock](./Landlock.md) LSM.
3. Permission to connect to internet-facing devices *can* be restricted using `antimony-monitor`'s [SECCOMP](./SECCOMP.md) functionality, providing a layer 3 and 7 firewall applied at the syscall level.

Though two of the above methods have dedicated documents about their functionality, this document goes into greater specifics for IPC related hardening.

## DBus Filtering via `xdg-dbus-proxy`

One of Antimony's most powerful means of system integration is by permitting access to your system resources via [Portals](https://flatpak.github.io/xdg-desktop-portal/docs/). This requires two components:

1. A Desktop Environment that exposes various functions, such as a File Chooser or access to the Camera, through a standardized DBus Interface. Almost every popular DE supports this to various degrees.
2. A mediating proxy that only permits a certain subset of DBus communications to be allowed from the sandbox to host.

Antimony uses the same technology as Flatpak with the `xdg-dbus-proxy`, and it is automatically launched if you specify *any* DBus permissions in the `[ipc.dbus]` field (Or any other feature does), specifically the `portals`, `sees`, `talks`, `owns`, and `calls` field. Usually, you'll only need to configure the `portals` field with the various Portals your application needs. Portals are much preferred over mounting large swaths of the host filesystem for resources like `/dev` for your webcam, or `/home` for your files. Instead, you can use the `Camera` or `ScreenCast` portal to permit access to your webcam or screen, and `FileChooser` to permit access to a single file as-needed, rather than your entire home folder just in case you happen to need a certain file within it. 

Antimony spawns the proxy in its own isolated sandbox with access to the user bus on your host; Landlock is applied to this sandbox when the kernel supports it.

You also have access to a few dangerous fields, that you should enable only if you know your application needs it:

1. `ipc.disable` entirely disables IPC. If Landlock is enabled, this is enforced via the LSM. Most applications require *some* form of IPC, and many features will automatically pull some in. This switch will ensure that no IPC will be permitted, regardless of compatibility.
2. `ipc.system_bus` provides access to the raw system bus socket to the sandbox. This can be very dangerous, but some applications, like `virt-manager`, need to communicate over a privileged bus (`libvirt`). Typically, however, these busses require administrative authorization (via Polkit), which Antimony does not support.
3. `ipc.user_bus` provides access to the raw user bus socket; no proxy is run to mediate permission. This compromises half of the contract around Portals, but if your application specifically needs access to the entire user bus (Such as a DBus sniffer), this may be an acceptable concession.

Note that rather than using the nuclear option of providing the raw bus socket to the sandbox, you can run your sandbox with the `RUST_LOG=debug` environment variable with the proxy enabled. The proxy will then dump information about every communication, including what was denied, allowing you to fix any required accesses without providing the host socket.

## Socket and Port Enforcement via Landlock

Antimony utilizes the Landlock LSM to restrict access over file and network resources. For files, this acts as a supplementary security barrier; if an application were able to escape from the principal, namespace sandbox, Landlock would prohibit access to any resource on the host they weren't permitted in the first layer.

For networking, Landlock has two means of IPC restriction:

1. Landlock can specify which socket paths the sandbox is permitted to connect to, and where sockets can be created via `ipc.sockets`
2. Landlock can specify both ports the sandbox can bind to on the local system, and ports it can connect to on remote systems via `ipc.network.bind` and `ipc.network.connect`

>[!note]
> Antimony previously adopted a hard ABI requirement to enable Landlock. This was done to ensure that, if Landlock was enabled, it was fully securing the sandbox. However, many Distributions, particularly LTS ones, had kernels too old for some of the modern Landlock features (Like restricted UDP sockets). This was the behavior in versions 6.X.X
> 
> From 7.0.0 onward, Antimony adopts a best-effort strategy, where all available features are used, and unsupported features are silently ignored. This can present an unclear level of enforcement. To absolve this, you can use `antimony info --landlock` to provide a report on exactly how strong your kernel can enforce Landlock.

Landlock enforcement in Antimony adopts an open-by-default, whitelist if defined approach. This means that, if no restriction is defined for a particular aspect, all forms of that aspect is permitted. However, if one or more restrictions is asked for, *only* those aspects explicitly permitted will be allowed, and all others will be ignored.

For example, consider the `network` and `https` feature. `network` simply provides the Network Namespace. Because no ports are specified, the sandbox can communicate over any port it wants, and bind to whatever traditional kernel permissions allow for (This is an important distinction, as even without Landlock, the sandbox cannot bind to restricted ports like 22. Root access is prevented, and cannot be enabled. Capabilities are only allowed if explicitly defined).

The `https` feature is very simple:

```toml
name = "https"
description = "Give applications access to HTTPS"
requires = ["network"]

[ipc.network]
connect = [443]
```

By adding a *single* connect restriction, all other connections besides 443 is now disallowed. This also works well with the best-effort approach of Landlock enforcement; if your kernel cannot restrict port connection, the `connect` field is simply ignored and you are given regular `network`.

Similarly, you can specify *additional* paths for socket binding/creation (Though note sockets needed for DBus/features are usually already allowed). For example, `virt-manager`:

```toml
[ipc]
system_bus = true
sockets = ["/var/run/libvirt"]
dbus.owns = ["org.virt-manager.virt-manager"]

```

The paths in `sockets` must be *directories*, not *files*, as Landlock applies filesystem rules on the former.

## Hostname and IP Enforcement via SECCOMP

>[!warning]
>Antimony's networking restrictions are largely intended to be statically defined (i.e specified in your Profile). While you *can* dynamically construct a policy via the `Notifying` policy, Notifications are not a particularly effective way of asking for specific rules, thus many of the more powerful features of `ipc.network.allowed` and `denied`, such as wildcards (`192.168.*`, or `*.github.com`), CIDR (`192.168.0.0/24`),  and ports+ranges (`192.168.100.1:1-100`) are unavailable as choices (and, depending on your DE, you may be limited to even less than what Antimony provides).
>
>You should strongly consider building a static policy set in the profile, rather than generating one on the fly.


Finally, you can utilize `antimony-monitor` to provide a stringent Layer 3 Firewall that is assessed at the syscall level. It operates very similarly to the regular [SECCOMP](./SECCOMP.md) syscall monitoring:

```mermaid
stateDiagram-v2
Antimony --> Profile: Fetch profile permissions
Antimony --> DB: Fetch saved permissions
Antimony --> Monitor: Spawn with permitted/denied destinations
Antimony --> Sandbox: Spawn under SECCOMP Notifier
Sandbox --> Kernel: Request Network Syscall

Kernel --> Monitor: Request decision
Monitor --> Sandbox: Read Network Structs and Sockets
Monitor --> Notify: Request User Decision

Monitor --> Kernel: Decide
Kernel --> Sandbox: Reply
```

The specifics are slightly complicated and technical, but the key details are:

 A sandbox's ruleset for permitted domains is split across two distinct sources:
1. A set of definitions within the profile/features it uses. These can include:
	* IPv4 addresses, such as `192.168.1.1`. CIDR format is also formatted, such as `192.168.0.0/16`. IPv6 is also supported, such as `::1`. Wildcards can be used in place of CIDR, such as `192.168.*`
	* Domains, such as `cdn.kernel.org`. Wildcards can be used to match subdomains, such as `*.kernel.org`
2. A set of definitions stored in the per-user SECCOMP database alongside syscall data.

Like traditional syscall monitoring, you can specify the *Policy* to use for network monitoring via the `ipc.network.monitor` field. This can be set to:

1. `Disabled` or unset to disable networking (See below for exception)
2. `Permissive` will save newly encountered domains to the *Database*, such that they will be permitted on future connections
3. `Enforcing` will only allow connections to the domains specified in the unified ruleset. New domains will be denied with `-EPERM`.
4. `Notifying` will permit and deny domains specified in the combined ruleset, with unknown domains being resolved by the monitor spawning a Notification to ask the user for the desired action.

You can specify static rules in the `ipc.network.allowed` for permitted destinations, and `ipc.network.denied` for disallowed destinations. Note that if either `allowed` or `denied` is defined, but no policy has been defined via `monitor`, Antimony will default to `Enforcing`. 

The two different locations for the ruleset is intended to serve two different use cases. For non-graphical applications, or ones where the ruleset can be defined statically (Such as a service that should only connect to a certain website), you can simply define those rules in the profile, and they will automatically be enforced. The second use-case is for dynamic applications, typically GUIs like web-browsers, who can't have a static list of destinations to permit. You can use the Database approach similarly to how SECCOMP profiles are generated, specifically:

1. Running the profile under `Permissive` and using it regularly to build the profile, then switching to `Enforcing` once a sufficient corpus has been created.
2. Running the profile under `Notifying` and permitting domains as you encounter them. Permitting some for only the session, saving others, and denying more.

Even in this mode, you can always save domains to the profile to make them more portable, though the distinction between two locations encourages that rules generally applicable to the application should be saved in the profile (Like the application's update server), whereas rules specific for your usage should be saved in the database (Like your home page on your web browser).

It should also be noted that `Notifying` only works on systems with a graphical environment.

## Wayland/X.org

For graphical applications, there are two primary windowing systems:
* Wayland: Most modern applications use this method, and it is the preferred system. Wayland clients are isolated from each other, ensuring that a sandboxed application cannot feasibly use the Wayland socket as a means to gain unapproved privilege or sandbox escape.
* X.Org: Supported by practically *everything*, including Wayland-only environments via XWayland. However, X.Org does not offer client-isolation. Clients can readily access other clients, which can pose a considerable risk for sandbox security.

You should *almost always* use Wayland. X.Org poses a considerable sandbox risk and should not be used lightly. The `xorg` feature, therefore, should be used sparingly.

For Wayland, Antimony can further enhance sandbox isolation with the `security-context-v1` protocol. For supported Wayland Compositors (e.g KDE), this provides additional security controls (Dependent on the compositor). For compositors that don't implement the protocol (e.g GNOME), the direct wayland socket is provided instead. This functionality is automatically enabled should the environment support it, and adding the `wayland` feature is all that is required.

>[!note] 
> The existence of the `security-context` protocol does not mean Wayland is necessarily insecure for sandboxing. Some Compositors opt-out of implementation *specifically because* Wayland is already secure, and does not need sandbox-awareness. `security-context` was specifically designed for Compositors that expose some functionality that could be sandbox-sensitive.

>[!warning]
>The `ipc.wayland` flag *only* adds the socket and environment variable needed for applications to find it. It does not provide wayland libraries or other environment variables that a program may need. Use the `wayland` feature to toggle this flag and add the necessary resources.
