//! For internal use only. Benchmark Antimony, with support for checking out
//! earlier versions.
//!
//! Note that early versions did not support non system installations very well,
//! and thus may fail when running in this benchmark, as it is only run
//! in user-mode. You can manually checkout the repo at that particular point,
//! and run the benchmarker at that iteration--it should work.
//!
//! You can also use the `--seccomp` mode, which uses a SECCOMP notifier filter to
//! to fix incompatibility in older versions (Note all benchmarks will fail, and
//! hyperfine will use `--ignore-failure`. This failure, however, occurs right on
//! sandbox init--so it isn't a premature exit per-say)

use {
    antimony::shared::{
        self, create_parent,
        env::HOME_PATH,
        seccomp::{get_num, receive_fd},
    },
    anyhow::{Result, anyhow, bail},
    clap::{Args, Parser, Subcommand, ValueEnum, ValueHint},
    nix::{
        errno::Errno,
        poll::{PollFd, PollFlags, PollTimeout, poll},
        sys::socket::{self, ControlMessage, MsgFlags},
        unistd::chdir,
    },
    seccomp::{action::Action, filter::Filter, notify::Pair, syscall::Syscall},
    signal_hook::{consts, flag},
    spawn::{
        S, Spawner,
        StreamMode::{Log, Pipe},
    },
    std::{
        borrow::Cow,
        env::{self, current_exe},
        fs,
        io::{ErrorKind, IoSlice},
        iter,
        os::{
            fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd},
            unix::{
                fs::symlink,
                net::{UnixListener, UnixStream},
            },
        },
        path::PathBuf,
        sync::{Arc, atomic::AtomicBool},
        thread::{self, sleep},
        time::Duration,
    },
};

#[derive(Parser)]
#[command(
    name = "bench",
    version,
    about = "A Utility for Benchmarking Antimony, using Hyperfine",
    infer_long_args = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the benchmarker
    Run(RunArgs),

    /// Setup the namespace needed to benchmark
    Setup(SetupArgs),

    /// Run the bencher as a SECCOMP Companion.
    Monitor(MonitorArgs),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum Benchmark {
    /// Run the profile with no cache
    Cold,

    /// Run the profile with a cache.
    Hot,

    /// This benchmark performs a refresh of all system integrated profiles (So the ones specified on the command line
    /// are not used). This is used to evaluate the shared cache of profiles, namely:
    ///     1.  Binary and library caches are shared. If one QT6 application scans /usr/lib/qt6, subsequent ones can use
    ///         those definitions for free. Similarly, parsed binaries are cached and shared.
    ///     2.  Non-SetUID installations created a shared folder for SOF/Bin. Once a single profile pulls in a resource
    ///         through a copy, subsequent requests are as fast as setuid, since they both just use hard-links.
    Refresh,
}

#[derive(Args)]
pub struct SetupArgs {
    /// The profiles to benchmark. Defaults to integrated profiles.
    #[arg(value_name = "PROFILES", value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::CommandName)]
    pub profiles: Vec<String>,

    /// Checkout a specific state of the git tree, such as tags/1.0.0, or a commit ID.
    #[arg(long, value_name = "REV")]
    pub checkout: Option<String>,

    /// A recipe to build antimony with, and benchmark that artifact.
    #[arg(long, value_name = "RECIPE")]
    pub recipe: String,

    /// Additional commands to pass to `antimony_builder`
    #[arg(long, value_name = "ARGS", value_delimiter = ' ', num_args = 1..)]
    pub builder_args: Option<Vec<String>>,

    /// Drop into a debug shell to fix benchmark sandbox issues
    #[arg(short, long)]
    pub debug: Option<bool>,

    /// Use a SECCOMP filter to fake linkat calls for older
    #[arg(short, long)]
    pub seccomp: Option<bool>,

    /// Arguments to pass to the profile application.
    #[arg(last = true, allow_hyphen_values = true)]
    pub passthrough: Option<Vec<String>>,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// The profiles to benchmark. Defaults to integrated profiles.
    #[arg(value_name = "PROFILES", value_delimiter = ' ', num_args = 1.., value_hint = ValueHint::CommandName)]
    pub profiles: Vec<String>,

    /// The maximum amount of times hyperfine should run the profile.
    #[arg(long, value_name = "RUNS")]
    pub runs: Option<u64>,

    /// Ensure at least this many runs are performed.
    #[arg(long, value_name = "RUNS")]
    pub min: Option<u64>,

    #[arg(long, default_value_t = false)]
    pub output: bool,

    /// What benchmarks to run. By default, all
    #[arg(long, value_name = "BENCHMARK", value_delimiter = ' ', num_args = 1..)]
    pub bench: Option<Vec<Benchmark>>,

    /// Additional commands to pass to antimony
    #[arg(long, value_name = "ARGS", value_delimiter = ' ', num_args = 1..)]
    pub antimony_args: Option<Vec<String>>,

    /// Additional commands to pass to hyperfine
    #[arg(long, value_name = "ARGS", value_delimiter = ' ', num_args = 1..)]
    pub hyperfine_args: Option<Vec<String>>,

    /// Manually delete the `CACHE_DIR`  instead of using `antimony refresh`
    #[arg(long, default_value_t = false)]
    pub manual_refresh: bool,

    /// If we ran under SECCOMP
    #[arg(long, default_value_t = false)]
    pub seccomp: bool,
}

#[derive(Args)]
pub struct MonitorArgs {
    #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub instance: String,
}

/// The Benchmark Notifier
///
/// Earlier versions of Antimony do not have a fallback mechanism should hardlinking to the SOF fail.
/// To fix this, `antimony_bench` install a SECCOMP Notify Filter that captures the `linkat` syscall
/// and performs a manual copy instead.
///
/// This is how newer implementations function, and ensure that even the first version can be properly
/// benchmarked.
pub struct Notifier {
    /// The path to the socket.
    path: PathBuf,

    /// The name of the profile to pass to the monitor
    name: String,

    /// The stream to the monitor, established in `prepare()`
    stream: Option<UnixStream>,
}
impl Notifier {
    /// Construct a new Notifier from the path the monitor should listen,
    /// and the name of the process.
    #[must_use]
    pub const fn new(path: PathBuf, name: String) -> Self {
        Self {
            path,
            name,
            stream: None,
        }
    }
}

#[allow(clippy::absolute_paths)]
impl seccomp::notify::Notifier for Notifier {
    fn exempt(&self) -> Vec<(Action, Syscall)> { vec![] }

    /// Setup the `UnixStream`. We wait for the Monitor to setup the socket.
    fn prepare(&mut self) -> Result<(), String> {
        let res = {
            while !self.path.exists() {
                sleep(Duration::from_millis(10));
            }
            match UnixStream::connect(&self.path) {
                Ok(stream) => {
                    self.stream = Some(stream);
                    Ok(())
                }
                Err(e) => Err(format!("Failed to connect to stream: {e}")),
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) => Err(format!("Failed to switch user: {e}")),
        }
    }

    /// Send the FD to the Monitor.
    fn handle(&mut self, fd: OwnedFd) {
        let stream = self.stream.take().expect("Failed to get stream");
        let raw_fd = stream.as_raw_fd();
        let name_bytes = self.name.as_bytes();
        let io = [IoSlice::new(name_bytes)];
        let fds = [fd.into_raw_fd()];
        let msgs = [ControlMessage::ScmRights(&fds)];
        socket::sendmsg::<()>(raw_fd, &io, &msgs, MsgFlags::empty(), None).expect("Failed to send the FD");
    }
}

/// Setup the environment needed to benchmark legacy versions.
fn setup(cli: SetupArgs) -> Result<()> {
    let root = S::n("git")?.ags(["rev-parse", "--show-toplevel"]).o(Pipe).sot()?;
    chdir(root.as_str())?;

    let term = Arc::new(AtomicBool::new(false));
    flag::register(consts::SIGINT, Arc::clone(&term))?;

    if let Some(checkout) = &cli.checkout {
        S::n("git")?.ags(["stash", "-u"]).sw()?;
        S::n("git")?.ags(["checkout", checkout]).sw()?;
        S::n("git")?.ags(["reset", "--hard"]).sw()?;
    }

    let target_dir = env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| format!("{root}/target"));

    || -> Result<()> {
        #[rustfmt::skip]
        #[allow(clippy::unwrap_used)]
        let handle = Spawner::new("bwrap")?.args([
            "--new-session", "--die-with-parent",
            "--bind", "/", "/",
            "--proc", "/proc",
            "--dev", "/dev",
            "--dev", "/dev/dri",
            "--tmpfs", "/tmp",
            "--tmpfs", "/home",

            "--bind", "/sys", "/sys",
            "--bind", "/run", "/run",

            // Compat symlinks. Older versions expected profiles/features to be in AT_HOME directly.
            "--overlay-src", "/usr/share/antimony/config",
            "--tmp-overlay", "/usr/share/antimony",

            "--ro-bind", &format!("{root}/config"), "/usr/share/antimony/config",

            "--overlay-src", "/usr/bin",
            "--overlay-src", &env::current_exe()?.parent().unwrap().to_string_lossy(),
            "--tmp-overlay", "/usr/bin",
        ])
        .preserve_env(true)
        .new_privileges(true)
        .env("NOTIFY", "none");

        let _monitor = if cli.seccomp.unwrap_or_default() {
            let notify_socket = temp::Builder::new().create::<temp::Directory>()?;
            let mut filter = Filter::new(Action::Allow)?;
            filter.add_rule(Action::Notify, Syscall::from_name("linkat")?)?;

            filter.set_notifier(Notifier::new(
                notify_socket.full().join("monitor"),
                String::from("antimony_bench"),
            ));
            handle.seccomp_i(filter);
            Some(
                S::a(current_exe()?.to_string_lossy())
                    .ags(["monitor", &notify_socket.full().to_string_lossy()])
                    .o(Log(log::Level::Info))
                    .s()?,
            )
        } else {
            None
        };

        println!("Building recipe");
        let path = S::a(format!("{target_dir}/debug/antimony_build"))
            .ags(["--recipe", &cli.recipe])
            .ags(cli.builder_args.unwrap_or_default())
            .pre(true)
            .o(Pipe)
            .np(true)
            .sot()?;
        let antimony: String = path.clone() + "/antimony";

        #[rustfmt::skip]
            handle.args_i([
                "--ro-bind", &antimony, "/usr/sbin/antimony",
                "--ro-bind", &path, "/usr/share/antimony/utilities",
            ]);

        if cli.debug.unwrap_or_default() {
            handle.arg_i("/usr/bin/bash");
        } else {
            handle.args_i(["/usr/sbin/antimony_bench", "run"]);
            if cli.seccomp.unwrap_or_default() {
                handle.args_i(["--seccomp"]);
            }
            handle.args_i(cli.profiles);
            handle.args_i(cli.passthrough.unwrap_or_default());
        }
        handle.spawn()?.wait()?;
        Ok(())
    }()?;

    if cli.checkout.is_some() {
        // Undo the checkout
        S::n("git")?.ags(["checkout", "main"]).sw()?;
        S::n("git")?.ags(["reset", "--hard"]).sw()?;
        S::n("git")?.ags(["stash", "pop"]).sw()?;
    }
    Ok(())
}

/// Run the benchmarker.
#[allow(clippy::too_many_lines)]
fn run(cli: RunArgs) -> Result<()> {
    let profiles = &cli.profiles;
    let benchmarks = cli
        .bench
        .clone()
        .unwrap_or_else(|| vec![Benchmark::Cold, Benchmark::Hot]);
    let mut args: Vec<Cow<'static, str>> = vec!["--shell=none", "--metrics", "time_wall_clock:ms,memory_peak_resident"]
        .into_iter()
        .map(Cow::Borrowed)
        .collect();

    if cli.output {
        args.push(Cow::Borrowed("--show-output"));
    }
    if cli.seccomp {
        args.push(Cow::Borrowed("--ignore-failure"));
    }
    if let Some(h_args) = cli.hyperfine_args {
        args.extend(h_args.into_iter().map(Cow::Owned));
    }
    if let Some(runs) = cli.runs {
        args.extend([Cow::Borrowed("-M"), Cow::Owned(runs.to_string())]);
    }
    if let Some(min) = cli.min {
        args.extend([Cow::Borrowed("-m"), Cow::Owned(min.to_string())]);
    }

    if benchmarks.contains(&Benchmark::Refresh) {
        let local = HOME_PATH.join(".local").join("bin");
        fs::create_dir_all(&local)?;
        for profile in profiles {
            let p = local.join(profile);
            symlink("/usr/bin/antimony", p)?;
        }
    }

    let post: Vec<_> = if cli.seccomp {
        iter::once("--disable-ipc").collect()
    } else {
        [
            "--binaries",
            "true",
            "--sandbox-args='# true !'",
            "--conflicts",
            "daemon",
        ]
        .into_iter()
        .collect()
    };

    if benchmarks.contains(&Benchmark::Cold) {
        for profile in profiles {
            let mut command: Vec<String> = ["antimony", if cli.manual_refresh { "run" } else { "refresh" }, profile]
                .into_iter()
                .map(String::from)
                .collect();

            if let Some(add) = &cli.antimony_args {
                command.extend(add.clone());
            }
            command.extend(post.iter().map(ToString::to_string));

            #[rustfmt::skip]
            let handle = Spawner::new("hyperfine")?
                .args([
                    "--command-name", &format!("Cold {profile}"),
                    "--warmup", "1",
                ]);

            if cli.manual_refresh {
                handle.args_i(["--prepare", "rm -fr /usr/share/antimony/cache"]);
            }

            handle
                .args(args.clone())
                .arg(command.join(" "))
                .preserve_env(true)
                .new_privileges(true)
                .spawn()?
                .wait()?;
            thread::sleep(Duration::from_millis(100));
        }
    }

    if benchmarks.contains(&Benchmark::Hot) {
        for profile in profiles {
            let mut command: Vec<String> = ["antimony", "run", profile].into_iter().map(String::from).collect();

            if let Some(add) = &cli.antimony_args {
                command.extend(add.clone());
            }
            command.extend(post.iter().map(ToString::to_string));

            S::n("hyperfine")?
                .ags(["--command-name", &format!("Hot {profile}"), "--warmup", "1"])
                .ags(args.clone())
                .ag(command.join(" "))
                .pre(true)
                .np(true)
                .sw()?;
        }
        thread::sleep(Duration::from_millis(100));
    }

    if benchmarks.contains(&Benchmark::Refresh) {
        S::n("hyperfine")?
            .ags(["--command-name", "System Refresh", "--warmup", "1"])
            .ags(args)
            .ag("antimony refresh")
            .pre(true)
            .np(true)
            .sw()?;
    }
    Ok(())
}

/// Run the benchmarker under a SECCOMP filter to ignore linkat
///
/// Older versions of antimony bail of linkat fails, which it will unless we're running as the system user.
#[allow(
    clippy::unwrap_used,
    reason = "If your kernel doesn't have linkat you cannot use Antimony"
)]
fn monitor(cli: MonitorArgs) -> Result<()> {
    let monitor_path = PathBuf::from(cli.instance).join("monitor");
    create_parent(monitor_path.as_path())?;
    let listener = UnixListener::bind(&monitor_path)?;
    let linkat = get_num("linkat").unwrap();

    loop {
        let connection = match receive_fd(&listener) {
            Ok(connection) => connection,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => bail!("Failed to receive fd: {e}"),
        };
        if let Some((fd, name)) = connection {
            println!("New connection established with {name}!");

            let mut poll_fd = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
            loop {
                let res = match poll(&mut poll_fd, PollTimeout::from(100u8)) {
                    Ok(_) => {
                        if let Some(revents) = poll_fd[0].revents()
                            && (revents.contains(PollFlags::POLLHUP) || revents.contains(PollFlags::POLLERR))
                        {
                            Err(anyhow!("Peer closed"))
                        } else {
                            Ok(Some(()))
                        }
                    }
                    Err(Errno::EINTR | Errno::EAGAIN) => Ok(None),
                    Err(e) => Err(anyhow!("Poll failed: {e}. Aborting!")),
                };

                match res {
                    Ok(option) =>
                        if option.is_none() {
                            continue;
                        },
                    Err(e) => {
                        println!("{e}");
                        break;
                    }
                }

                // New pair for each loop, since we don't want to mediate access.
                let pair = Pair::new()?;

                match pair.recv(fd.as_raw_fd()) {
                    Ok(true) => {
                        let raw = fd.as_raw_fd();

                        // Spawn a handler.
                        rayon::spawn(move || {
                            // Reply to the thread. Our handler just gets the name of the executable,
                            // resolves the syscall name, and permits the request.
                            let result = pair.reply(raw, |req, resp| {
                                // Get the binary name
                                let pid = req.pid;
                                let exe_path = match fs::read_link(format!("/proc/{pid}/exe")) {
                                    Ok(path) => Some(path),
                                    Err(e) => {
                                        println!("Invalid exe at PID {pid}: {e}");
                                        None
                                    }
                                };

                                let call = req.data.nr;

                                resp.val = 0;
                                resp.error = 0;
                                resp.flags = 1;

                                if let Some(exe) = exe_path
                                    && (exe.ends_with("bwrap") || exe.ends_with("hyperfine"))
                                    && call == linkat
                                {
                                    return;
                                }
                                if call == linkat {
                                    resp.flags = 0;
                                }
                            });

                            if let Err(e) = result {
                                println!("Failed to reply: {e}");
                            }
                        });
                    }
                    Ok(false) => continue,
                    Err(e) => {
                        println!("Fatal error: {e}");
                        break;
                    }
                }
            }
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    notify::init()?;
    notify::set_notifier(Box::new(shared::logger))?;
    match cli.command {
        Command::Run(args) => run(args),
        Command::Setup(args) => setup(args),
        Command::Monitor(args) => monitor(args),
    }
}
