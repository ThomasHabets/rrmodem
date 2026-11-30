mod config;
mod modem;

use clap::Parser;

/// Startup arguments for loading the modem configuration.
#[derive(Parser)]
#[command(version, about = "Software-defined KISS modem")]
struct Opt {
    /// Asciiproto configuration file.
    #[arg(short, long)]
    config: std::path::PathBuf,
}

fn main() -> anyhow::Result<()> {
    let path = Opt::parse().config;
    let config = config::load(&path)?;
    anyhow::Context::with_context(config.check_features(), || {
        format!("config {}", path.display())
    })?;
    modem::run(&config)
}
