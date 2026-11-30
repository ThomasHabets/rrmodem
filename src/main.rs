mod bell202;
mod config;

use clap::Parser;

#[derive(Parser)]
#[command(version, about = "Software-defined KISS modem")]
struct Cli {
    /// Asciiproto configuration file.
    #[arg(short, long)]
    config: std::path::PathBuf,
}

fn main() -> anyhow::Result<()> {
    let path = Cli::parse().config;
    let config = config::load(&path)?;
    anyhow::Context::with_context(config.check_features(), || {
        format!("config {}", path.display())
    })?;
    bell202::run(&config)
}
