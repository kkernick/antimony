//! This file compiles into an interface to the Notification Portal.
//! Effectively, it's notify-send, but in Rust.
//!
//! Why? Two-fold:
//!  1. We already have the notify framework, so removing a dependency is nice.
//!  2. Due to Antimony being a setuid application, we aren't allowed to communicate
//!     with the user bus; we *have* to spawn a new real process.

use clap::Parser;
use notify::Error;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "notify",
    version,
    about = "Notify user-space via the Notification Portal",
    infer_long_args = true
)]
pub struct Cli {
    /// The title of the notification
    #[arg(long, value_name = "TITLE")]
    title: String,

    /// The message body
    #[arg(long, value_name = "BODY")]
    body: String,

    /// A timeout, in milliseconds
    #[arg(long, value_name = "MILLISECONDS")]
    timeout: Option<u64>,

    /// The urgency of the notification
    #[arg(long, value_name = "URGENCY")]
    urgency: Option<notify::Urgency>,

    /// A set of actions to prompt the user with,
    /// in the format Key=Value. If no actions,
    /// this program returns nothing. If
    /// actions are defined, returns the Key
    /// of the selected action.
    #[arg(long, value_name = "KEY=VALUE")]
    action: Vec<String>,
}

fn main() -> Result<(), Error> {
    let cli = Cli::parse();
    let timeout = cli.timeout.map(Duration::from_millis);
    if cli.action.is_empty() {
        notify::notify(cli.title, cli.body, timeout, cli.urgency);
    } else {
        let r: Vec<(String, String)> = cli
            .action
            .iter()
            .map(|pair| {
                if let Some((key, value)) = pair.split_once('=') {
                    (key, value)
                } else {
                    (pair.as_str(), pair.as_str())
                }
            })
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();

        let action = notify::action(cli.title, cli.body, timeout, cli.urgency, r, None)?;
        println!("{action}");
    }
    Ok(())
}
