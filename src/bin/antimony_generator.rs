//! Generate shell completions and man pages for Antimony.

use {
    antimony::{cli, shared::create_path},
    clap::CommandFactory,
    clap_complete::{generate, shells},
    spawn::{S, StreamMode::Pipe},
    std::{fs, path::Path},
};

fn main() -> anyhow::Result<()> {
    let mut cli = cli::Cli::command();

    let root = S::n("git")?.ags(["rev-parse", "--show-toplevel"]).o(Pipe).sot()?;

    let path = Path::new(&root).join("generated");
    create_path(path.as_path())?;

    let mut out = fs::File::create(path.join("antimony.bash"))?;
    generate(shells::Bash, &mut cli, "antimony", &mut out);

    let mut out = fs::File::create(path.join("antimony.fish"))?;
    generate(shells::Fish, &mut cli, "antimony", &mut out);

    let mut out = fs::File::create(path.join("_antimony"))?;
    generate(shells::Zsh, &mut cli, "antimony", &mut out);

    Ok(())
}
