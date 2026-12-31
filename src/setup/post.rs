use {
    crate::shared::{
        env::{HOME, PWD},
        profile::files::FileMode,
    },
    anyhow::Result,
    std::{fs, path::Path},
};

pub fn setup(args: &mut super::Args) -> Result<Vec<String>> {
    let mut post_args: Vec<_> = args.profile.arguments.take().unwrap_or_default();
    if let Some(passthrough) = &args.run.passthrough {
        post_args.extend(passthrough.iter().cloned());
    }
    if !post_args.is_empty() {
        let operation = match args.profile.files.take() {
            Some(mut files) => files.passthrough.take().unwrap_or(FileMode::ReadOnly),
            None => FileMode::ReadOnly,
        };

        for arg in &mut post_args {
            let abs_arg = if PWD.join(&arg).exists() {
                PWD.join(&arg).to_string_lossy().into_owned()
            } else {
                arg.clone()
            };

            if Path::new(&abs_arg).exists() || abs_arg.starts_with("file://") {
                let file = arg.strip_prefix("file://").unwrap_or(&abs_arg);
                let dest = file.replacen(HOME.as_str(), "/home/antimony", 1);
                match operation {
                    FileMode::ReadOnly => args.handle.args_i(["--ro-bind", file, &dest]),
                    FileMode::ReadWrite => args.handle.args_i(["--bind", file, &dest]),
                    FileMode::Executable | FileMode::ExecWrite => {
                        let contents = fs::read_to_string(file)?;
                        super::files::add_file(
                            &args.handle,
                            file,
                            &contents,
                            operation,
                            &mut args.policy,
                            &args.sys_dir,
                        )?;
                    }
                }
                *arg = dest;
            }
        }
    }
    Ok(post_args)
}
