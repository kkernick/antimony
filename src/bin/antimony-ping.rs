//! Ping the document portal

use antimony::shared::{env::RUNTIME_DIR, mounted};
use anyhow::bail;
use clap::Parser;
use dbus::{
    Message,
    blocking::{BlockingSender, LocalConnection},
    strings::{BusName, Interface, Member},
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
};
use spawn::Spawner;
use std::{
    fs,
    io::ErrorKind,
    os::fd::{AsFd, FromRawFd},
    path::PathBuf,
    time::Duration,
};

#[derive(Parser)]
#[command(
    name = "ping",
    version,
    about = "Ping the document bus",
    infer_long_args = true
)]
pub struct Cli {
    /// The instance path
    #[arg(short, long)]
    instance: Option<String>,

    /// The mountinfo FD
    #[arg(short, long)]
    mountinfo: Option<i32>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let connection = LocalConnection::new_session()?;
    let msg = Message::new_method_call(
        BusName::from("org.freedesktop.portal.Documents\0"),
        dbus::Path::from("/org/freedesktop/portal/documents\0"),
        Interface::from("org.freedesktop.DBus.Peer\0"),
        Member::from("Ping\0"),
    )
    .map_err(anyhow::Error::msg)?;
    if connection
        .send_with_reply_and_block(msg, Duration::from_secs(5))
        .is_err()
    {
        // Try and use systemd
        if let Ok(systemd) = Spawner::new("systemctl") {
            if systemd
                .args(["--user", "start", "xdg-document-portal.service"])
                .spawn()?
                .wait()?
                != 0
            {
                bail!("Failed to start document service!")
            }
        } else {
            bail!("Failed to start document portal!");
        }
    }

    let path = format!("{}/doc", RUNTIME_DIR.display());
    let mountinfo = if let Some(fd) = cli.mountinfo {
        unsafe { fs::File::from_raw_fd(fd) }
    } else {
        fs::File::open("/proc/self/mountinfo")?
    };

    let mut pollfds = [PollFd::new(mountinfo.as_fd(), PollFlags::POLLPRI)];

    for i in 0..=1 {
        if mounted(&mountinfo, &path)? {
            if let Some(instance) = cli.instance {
                let doc = PathBuf::from(instance).join("documents");
                match fs::File::create_new(doc) {
                    Ok(_) => return Ok(()),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
            return Ok(());
        }

        // If we waited 100ms unsuccessfully, but systemd exists
        if i > 0
            && let Ok(systemd) = Spawner::new("systemctl")
        {
            systemd
                .args(["--user", "restart", "xdg-document-portal.service"])
                .spawn()?
                .wait()?;
        }

        // Wait 100ms
        match poll(&mut pollfds, 100u8) {
            Ok(_) | Err(Errno::EINTR) => continue,
            Err(errno) => {
                bail!("Failed to poll the mount table: {errno}");
            }
        }
    }
    bail!("Failed to mount document portal")
}
