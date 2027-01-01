# Antimony
```
⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣰⣦ 
⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢀⣴⠟⠹⣧⡀
⠀⠀⠀⠀⠀⠀⠀⠀⣷⣦⣄⣠⣿⠃⢠⣄⠈⢻⣆⣠⣴⡞⡆
⠀⠀⠀⠀⠀⢀⣀⣀⣿⠀⠈⢻⣇⢀⣾⢟⡄⣸⡿⠋⠀⡇⣇⣀⣀ 
⠀⣤⣤⣤⣀⣱⢻⠚⠻⣧⣀⠀⢹⡿⠃⠈⢻⣟⠀⢀⣤⠧⠓⣹⣟⣀⣤⣤⣤⡀
⠀⠈⠻⣧⠉⠛⣽⠀⠀⠀⠙⣷⡿⠁⠀⠀⠀⢻⣶⠛⠁⠀⠀⡟⠟⠉⣵⡟⠁
⠀⠀⠀⠹⣧⡀⠏⡇⠀⠀⠀⣿⠁⠀⠀⠀⠀⠀⣿⡄⠀⠀⢠⢷⠀⣼⡟ 
⠀⠀⠀⠀⠙⣟⢼⡹⡄⠀⠀⣿⡄⠀⠀⠀⠀⢀⣿⡇⠀⢀⣞⣦⢾⠟
⠀⠠⢶⣿⣛⠛⢒⣭⢻⣶⣤⣹⣿⣤⣀⣀⣠⣾⣟⣠⣔⡛⢫⣐⠛⢛⣻⣶⠆
⠀⠀⠀⠉⣻⡽⠛⠉⠁⠀⠉⢙⣿⠖⠒⠛⠻⣿⡋⠉⠁⠈⠉⠙⢿⣿⠉
⠀⠀⠀⠸⠿⠷⠒⣦⣤⣴⣶⢿⣿⡀⠀⠀⠀⣽⡿⢷⣦⠤⢤⡖⠶⠿⠧
⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠛⢿⣦⣴⡾⠟⠁
⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠙⠟
```

***

Antimony is a [fast](./md/Speed.md), powerful (with [Profiles](./md/Profiles.md), [Features](./md/Features.md), [System Integration](./md/System.md), and [sandbox-restricted libraries](./md/SOF.md)), customizable (via [Configurations](./md/Configurations.md), [Defaults](./md/Defaults.md), and [Hooks](./md/Hooks.md)), and secure (via User Namespaces, [Landlock](./md/Landlock.md), [Lockdown](./md/Lockdown.md), and [SECCOMP](./md/SECCOMP.md)) sandboxing application. Its dynamic dependency resolution and extendable design makes it trivial to sandbox applications and seamlessly integrate in the shell and desktop environment.

> [!tip]
> See the [Quickstart](./md/Quickstart.md) Guide for how to use Antimony!

## Installation
Antimony is available for:
* Debian-Based Distributions (Ubuntu)
* Arch-Based Distributions
* Fedora-Based Distributions

Releases provides packages for each distribution type, which can be installed with your package manager of choice.

Antimony relies on the following runtime-dependencies:
* `bubblewrap`
* `xdg-dbus-proxy`
* `libseccomp`
* `libdbus`

### Compiling

> [!tip]
> If you’re using Arch, Antimony is available in the [AUR](https://aur.archlinux.org/packages/antimony-sandbox)

To compile Antimony, you will need:
* Rust and Cargo 1.100.0 or newer (supporting the 2024 Edition).
* `gcc`
* `libseccomp` (`libseccomp-dev` for Debian)
* `libdbus` (`libdbus-1-dev` for Debian)

To build, simply execute `cargo build --release` to generate the required binaries in `target/release`. If you want shell completions, execute `cargo build --release --workspace`, then run the `target/release/antimony_generator`. The completions files will be available in the `generated` folder.

### Packaging

If you want to install Antimony without the help of a package manager, just run the `cargo-deploy` script. Otherwise, you can use `fpm` to build a package for your distribution. Simply execute `fpm -t package_type` to output the package.

You’ll need the following dependencies to run the package script:
* `fpm` (Recommended through `gem install fpm`)
* `libarchive` (`libarchive-tools` for Debian)
* `rpm-build`/`rpm` (To create `rpm` packages)

If you want to install Antimony manually, there are some considerations you take into account:
1. Antimony expects to be run as SetUID underneath its own dedicated system account. You can create one using `useradd -r antimony`. This account should only have access to `/usr/share/antimony`, alongside ownership of the `antimony` binary. You can set the correct permissions on the binary via:
```bash
sudo chown antimony:antimony /usr/bin/antimony
sudo chmod ug+s /usr/bin/antimony
```

>[!note]
>Antimony does not *require* SetUID to function, all that is required is that the `AT_HOME` environment variable points to somewhere it has write access. SetUID provides a stronger boundary between users and the sandbox environment.

>[!note]
>If you intend to use the Lockdown functionality, you will additonally need to create a new `antimony-lockdown` user and create a dedicated directory for it in `$AT_HOME`

2.  Antimony uses several helpers than need certain capabilities, such as `antimony-writer` to write hardlinks, and `antimony-dumper` which traces children memory. Ensure these programs are installed with the correct capabilities.
3. You should create a folder for Antimony to store configurations and caches. It defaults to `/usr/share/antimony`.

## Services

Antimony comes packaged with a handful of `systemd` services that you may want to enable:
* `antimony-ping` is a user-level service that pings the Document Portal on your login. Without this, the first sandbox you launch that uses the `Documents` or `FileChooser` portals will need to ping and wait for its availability, slightly slowing down startup. This penalty is only paid for the *first* such sandbox, and only for its *first* invocation, but an easy way to remove the slow down is simply to unconditionally ping it as soon as you login. Enable it with `systemctl enable --user antimony-ping.service`
* `antimony-refresh-{daily,weekly}.timer` is a pair of system-level services that automatically refresh caches on either a daily or weekly basis. If your distribution doesn't support Antimony's package hooks (i.e Fedora/Gentoo), this is an easy way to keep your caches up to date without having to manually call `antimony refresh`. Enable it with `sudo systemctl enable antimony-refresh-daily.timer` or `weekly`, depending on preference.