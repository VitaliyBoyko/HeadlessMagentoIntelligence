use std::{env, io, path::PathBuf};

use anyhow::{Context, Result, bail};
use magento_intelligence::{Project, serve};

const USAGE: &str = "Usage: magento-intelligence serve --project DIRECTORY [--state-dir DIRECTORY]
       magento-intelligence import-legacy-settings --project DIRECTORY --legacy-workspace DIRECTORY [--state-dir DIRECTORY]";

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let import = match args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .as_deref()
    {
        Some("serve") => false,
        Some("import-legacy-settings") => true,
        Some("--help" | "-h") | None => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => bail!("{USAGE}"),
    };

    let (mut project, mut state_dir, mut legacy_workspace) = (None, None, None);
    while let Some(flag) = args.next() {
        let target = match flag.to_str() {
            Some("--project") if project.is_none() => &mut project,
            Some("--state-dir") if state_dir.is_none() => &mut state_dir,
            Some("--legacy-workspace") if import && legacy_workspace.is_none() => {
                &mut legacy_workspace
            }
            _ => bail!("{USAGE}"),
        };
        *target = Some(PathBuf::from(args.next().context(USAGE)?));
    }
    let project = project.context(USAGE)?;
    let state_dir = match state_dir.or_else(|| {
        env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .map(|path| path.join("magento-intelligence"))
    }) {
        Some(path) => path,
        None => {
            PathBuf::from(env::var_os("HOME").context("Set HOME, XDG_STATE_HOME or --state-dir.")?)
                .join(".local/state/magento-intelligence")
        }
    };
    let project = Project::open(&project, &state_dir)?;
    if import {
        let destination = project.import_legacy_settings(&legacy_workspace.context(USAGE)?)?;
        println!("Imported Magento settings into {}", destination.display());
        return Ok(());
    }
    serve(
        project,
        io::BufReader::new(io::stdin()),
        io::stdout().lock(),
    )
}
