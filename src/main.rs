use std::{
    env, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use magento_intelligence::{Project, serve};

const USAGE: &str = "Usage: magento-intelligence serve --project DIRECTORY [--state-dir DIRECTORY]
       magento-intelligence import-legacy-settings --project DIRECTORY --legacy-workspace DIRECTORY [--state-dir DIRECTORY]
       magento-intelligence setup-preview --project DIRECTORY --check-module NAME [--state-dir DIRECTORY]";

#[derive(PartialEq, Eq)]
enum Command {
    Serve,
    ImportLegacySettings,
    SetupPreview,
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = match args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .as_deref()
    {
        Some("serve") => Command::Serve,
        Some("import-legacy-settings") => Command::ImportLegacySettings,
        Some("setup-preview") => Command::SetupPreview,
        Some("--help" | "-h") | None => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => bail!("{USAGE}"),
    };

    let (mut project, mut state_dir, mut legacy_workspace, mut module) = (None, None, None, None);
    while let Some(flag) = args.next() {
        let target = match flag.to_str() {
            Some("--project") if project.is_none() => &mut project,
            Some("--state-dir") if state_dir.is_none() => &mut state_dir,
            Some("--legacy-workspace")
                if command == Command::ImportLegacySettings && legacy_workspace.is_none() =>
            {
                &mut legacy_workspace
            }
            Some("--check-module") if command == Command::SetupPreview && module.is_none() => {
                &mut module
            }
            _ => bail!("{USAGE}"),
        };
        *target = Some(args.next().context(USAGE)?);
    }
    let project = PathBuf::from(project.context(USAGE)?);
    let state_dir = match state_dir.map(PathBuf::from).or_else(|| {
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
    let mut project = Project::open(&project, &state_dir)?;
    match command {
        Command::Serve => serve(
            project,
            io::BufReader::new(io::stdin()),
            io::stdout().lock(),
        ),
        Command::ImportLegacySettings => {
            let workspace = legacy_workspace.context(USAGE)?;
            let destination = project.import_legacy_settings(Path::new(&workspace))?;
            println!("Imported Magento settings into {}", destination.display());
            Ok(())
        }
        Command::SetupPreview => {
            let module = module
                .context(USAGE)?
                .into_string()
                .map_err(|_| anyhow!("The module name must be UTF-8"))?;
            let module = module.trim();
            let executable = env::current_exe().context("Cannot locate the Rust MCP executable")?;
            let configuration = project.preview_configuration(module, &executable)?;
            println!("{}", serde_json::to_string_pretty(&configuration)?);
            eprintln!("Verified {module} for magento-hce-preview.");
            Ok(())
        }
    }
}
