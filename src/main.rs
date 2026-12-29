mod config;
mod modem;

use clap::Parser;

const DEFAULT_IQ_SAMPLE_RATE: u32 = 300_000;

/// Startup arguments for loading the modem configuration.
#[derive(Parser)]
#[command(version, about = "Software-defined KISS modem")]
struct Opt {
    /// Asciiproto configuration file.
    #[arg(short, long, required_unless_present = "list_audio")]
    config: Option<std::path::PathBuf>,

    /// List device IDs for the audio input and output settings.
    #[arg(long, conflicts_with = "config")]
    list_audio: bool,

    /// Record received and outgoing AX.25 packets in a new pcapng file.
    #[arg(long, value_name = "FILE", conflicts_with = "list_audio")]
    capture: Option<std::path::PathBuf>,

    /// Record raw received audio as a mono PCM16 AU file.
    #[arg(long, value_name = "FILE", conflicts_with = "list_audio")]
    capture_audio: Option<std::path::PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let opt = Opt::parse();
    if opt.list_audio {
        return list_audio();
    }
    let path = opt.config.expect("clap requires a config file");
    let config = config::load(&path)?;
    anyhow::ensure!(
        opt.capture_audio.is_none() || matches!(config.device, config::Device::Audio(_)),
        "--capture-audio requires an audio device"
    );
    anyhow::ensure!(
        opt.capture.is_none() || opt.capture != opt.capture_audio,
        "--capture and --capture-audio require separate destinations"
    );
    anyhow::Context::with_context(config.check_features(), || {
        format!("config {}", path.display())
    })?;
    modem::run(
        &config,
        opt.capture_audio.as_deref(),
        opt.capture.as_deref(),
    )
}

#[cfg(feature = "audio")]
fn list_audio() -> anyhow::Result<()> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let mut lines = Vec::new();
    for host_id in cpal::available_hosts() {
        let host = match cpal::host_from_id(host_id) {
            Ok(host) => host,
            Err(error) => {
                eprintln!("Could not open audio backend {host_id}: {error}");
                continue;
            }
        };
        let devices = match host.devices() {
            Ok(devices) => devices,
            Err(error) => {
                eprintln!("Could not list audio devices on {host_id}: {error}");
                continue;
            }
        };
        for device in devices {
            let id = match device.id() {
                Ok(id) => id,
                Err(error) => {
                    eprintln!("Could not get audio device ID on {host_id}: {error}");
                    continue;
                }
            };
            // PipeWire exposes the mixer application's monitoring streams as inputs.
            if id.host().name().eq_ignore_ascii_case("pipewire")
                && id.id() == "PulseAudio Volume Control"
            {
                continue;
            }
            for (direction, supported) in [
                ("input", device.supports_input()),
                ("output", device.supports_output()),
            ] {
                if supported {
                    lines.push(format!("{direction}: {id}"));
                }
            }
        }
    }
    if lines.is_empty() {
        println!("No audio devices found.");
    }
    lines.sort_unstable();
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

#[cfg(not(feature = "audio"))]
fn list_audio() -> anyhow::Result<()> {
    anyhow::bail!("--list-audio requires building with --features audio")
}
