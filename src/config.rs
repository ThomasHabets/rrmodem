use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use prost_reflect::{DescriptorPool, DynamicMessage};

use crate::DEFAULT_IQ_SAMPLE_RATE;

mod proto {
    include!(concat!(env!("OUT_DIR"), "/rrmodem.rs"));
}

#[cfg(feature = "soapysdr")]
pub(crate) use proto::Sdr;
pub(crate) use proto::device::Backend as Device;
pub(crate) use proto::kiss::Endpoint;
pub(crate) use proto::{Audio, Rigctld};

/// Validated settings used to start the KISS endpoints and build each device session.
pub(crate) struct Config {
    pub device: Device,
    pub endpoints: Vec<Endpoint>,
    pub rigctld: Option<Rigctld>,
    pub ports: Vec<(u8, Modem)>,
    pub verbose: usize,
    pub grpc_listen: Option<String>,
}

/// Per-port modem settings, selected by the config’s modem variant.
pub(crate) enum Modem {
    Bell202(SymbolTiming),
    Bell103(SymbolTiming, Bell103Tones),
    G3ruh(SymbolTiming),
    #[cfg(test)]
    Test,
}

/// Ordered space and mark frequencies for a Bell 103 port.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Bell103Tones {
    pub space: f64,
    pub mark: f64,
}

/// Clock recovery settings used independently by each AX.25 receive port.
pub(crate) struct SymbolTiming {
    pub symbol_max_deviation: f32,
    pub symbol_taps: Vec<f32>,
}

impl Default for SymbolTiming {
    fn default() -> Self {
        Self {
            symbol_max_deviation: 0.5,
            symbol_taps: vec![0.5, 0.5],
        }
    }
}

impl Default for Modem {
    fn default() -> Self {
        Self::Bell202(SymbolTiming::default())
    }
}

impl Modem {
    pub fn g3ruh() -> Self {
        Self::G3ruh(SymbolTiming {
            symbol_max_deviation: 0.1,
            symbol_taps: vec![1.0],
        })
    }

    pub fn tones(&self) -> Option<Bell103Tones> {
        match self {
            Self::Bell103(_, tones) => Some(*tones),
            _ => None,
        }
    }

    pub fn kind(&self) -> ModemKind {
        match self {
            Self::Bell202(_) => ModemKind::Bell202,
            Self::Bell103(..) => ModemKind::Bell103,
            Self::G3ruh(_) => ModemKind::G3ruh,
            #[cfg(test)]
            Self::Test => ModemKind::Test,
        }
    }

    fn timing_mut(&mut self) -> &mut SymbolTiming {
        match self {
            Self::Bell202(timing) | Self::Bell103(timing, _) | Self::G3ruh(timing) => timing,
            #[cfg(test)]
            Self::Test => unreachable!("test modem has no wire config"),
        }
    }
}

/// Identifies the DSP builders and groups ports that can share modem processing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModemKind {
    Bell202,
    Bell103,
    G3ruh,
    #[cfg(test)]
    Test,
}

impl ModemKind {
    pub fn baud(self) -> usize {
        match self {
            Self::Bell202 => 1200,
            Self::Bell103 => 300,
            Self::G3ruh => 9600,
            #[cfg(test)]
            Self::Test => unreachable!("test modem has no symbol clock"),
        }
    }
}

pub(crate) fn load(path: &Path) -> Result<Config> {
    let config =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&config).with_context(|| format!("config {}", path.display()))
}

fn parse(text: &str) -> Result<Config> {
    let pool = DescriptorPool::decode(
        include_bytes!(concat!(env!("OUT_DIR"), "/descriptor.bin")).as_slice(),
    )?;
    let descriptor = pool
        .get_message_by_name("rrmodem.Config")
        .context("missing config descriptor")?;
    let raw: proto::Config = DynamicMessage::parse_text_format(descriptor, text)?.transcode_to()?;
    let device = raw
        .device
        .and_then(|device| device.backend)
        .context("device must specify audio or sdr")?;
    match &device {
        Device::Audio(audio) => {
            if let Some(threshold) = audio.busy_threshold_db {
                crate::modem::validate_busy_threshold(threshold)
                    .context("device.audio.busy_threshold_db")?;
            }
            ensure!(
                audio.sample_rate_hz.unwrap_or(48000) >= 8000,
                "device.audio.sample_rate_hz must be at least 8000"
            );
        }
        Device::Sdr(sdr) => {
            if let Some(threshold) = sdr.busy_threshold_db {
                crate::modem::validate_busy_threshold(threshold)
                    .context("device.sdr.busy_threshold_db")?;
            }
            ensure!(
                !sdr.driver.trim().is_empty(),
                "device.sdr.driver is required"
            );
            ensure!(
                sdr.frequency_hz.is_finite() && sdr.frequency_hz > 0.0,
                "device.sdr.frequency_hz must be positive and finite"
            );
            ensure!(
                sdr.sample_rate_hz.unwrap_or(DEFAULT_IQ_SAMPLE_RATE) > 40_000,
                "device.sdr.sample_rate_hz must exceed 40000"
            );
            ensure!(
                (0.0..=1.0).contains(&sdr.output_gain.unwrap_or(0.0)),
                "device.sdr.output_gain must be in 0..=1"
            );
            ensure!(
                sdr.input_gain
                    .is_none_or(|gain| (0.0..=1.0).contains(&gain)),
                "device.sdr.input_gain must be in 0..=1"
            );
        }
    }
    if let Some(rig) = &raw.rigctld {
        ensure!(
            !rig.address.trim().is_empty(),
            "rigctld.address is required"
        );
    }
    ensure!(
        !raw.kiss.is_empty(),
        "at least one kiss endpoint is required"
    );
    let mut endpoints = Vec::with_capacity(raw.kiss.len());
    for (index, kiss) in raw.kiss.into_iter().enumerate() {
        let endpoint = kiss
            .endpoint
            .with_context(|| format!("kiss[{index}] must specify tcp_listen or tty"))?;
        let address = match &endpoint {
            Endpoint::TcpListen(address) | Endpoint::Tty(address) => address,
        };
        ensure!(
            !address.trim().is_empty(),
            "kiss[{index}] endpoint cannot be empty"
        );
        ensure!(
            !endpoints.contains(&endpoint),
            "duplicate kiss endpoint at kiss[{index}]"
        );
        endpoints.push(endpoint);
    }
    ensure!(
        !raw.kiss_ports.is_empty(),
        "at least one kiss_ports entry is required"
    );
    let mut ports = Vec::new();
    for (index, entry) in raw.kiss_ports.into_iter().enumerate() {
        let port = entry
            .port
            .with_context(|| format!("kiss_ports[{index}].port is required"))?;
        ensure!(port <= 15, "KISS port {port} is outside 0..=15");
        let port = port as u8;
        ensure!(
            !ports.iter().any(|(number, _)| *number == port),
            "duplicate KISS port {port}"
        );
        use proto::kiss_port::Modem as WireModem;
        let (mut modem, deviation, taps) = match entry
            .modem
            .with_context(|| format!("KISS port {port} requires modem settings"))?
        {
            WireModem::Bell202(settings) => (
                Modem::default(),
                settings.symbol_max_deviation,
                settings.symbol_taps,
            ),
            WireModem::Bell103(settings) => {
                let tones = Bell103Tones {
                    space: settings.space_hz.unwrap_or(1070.0),
                    mark: settings.mark_hz.unwrap_or(1270.0),
                };
                ensure!(
                    tones.space.is_finite()
                        && tones.mark.is_finite()
                        && tones.space > 0.0
                        && tones.mark > 0.0
                        && tones.space != tones.mark,
                    "KISS port {port}: Bell 103 tones must be finite, positive, and distinct"
                );
                match &device {
                    Device::Audio(audio) => ensure!(
                        tones.space.max(tones.mark)
                            < f64::from(audio.sample_rate_hz.unwrap_or(48000)) / 2.0,
                        "KISS port {port}: Bell 103 tones must be below audio Nyquist"
                    ),
                    Device::Sdr(sdr) => ensure!(
                        (tones.mark - tones.space).abs() / 2.0 + 450.0
                            < (f64::from(sdr.sample_rate_hz.unwrap_or(DEFAULT_IQ_SAMPLE_RATE))
                                / 2.0)
                                .min(20_000.0),
                        "KISS port {port}: Bell 103 tone spacing exceeds the SDR receive bandwidth"
                    ),
                }
                let timing = SymbolTiming::default();
                (
                    Modem::Bell103(timing, tones),
                    settings.symbol_max_deviation,
                    settings.symbol_taps,
                )
            }
            WireModem::G3ruh(settings) => (
                Modem::g3ruh(),
                settings.symbol_max_deviation,
                settings.symbol_taps,
            ),
        };
        if let Some(deviation) = deviation {
            ensure!(
                (0.0..=50000.0 / modem.kind().baud() as f32 - 1.0).contains(&deviation),
                "KISS port {port}: invalid symbol_max_deviation"
            );
            modem.timing_mut().symbol_max_deviation = deviation;
        }
        if !taps.is_empty() {
            ensure!(
                taps.iter().all(|tap| tap.is_finite()),
                "KISS port {port}: symbol_taps must be finite"
            );
            modem.timing_mut().symbol_taps = taps;
        }
        ports.push((port, modem));
    }
    if let Device::Audio(audio) = &device {
        ensure!(
            audio.sample_rate_hz.unwrap_or(48000) >= 32000
                || !ports
                    .iter()
                    .any(|(_, modem)| modem.kind() == ModemKind::G3ruh),
            "G3RUH requires device.audio.sample_rate_hz of at least 32000"
        );
    }
    let verbose = rustradio::parse_verbosity(raw.verbosity.as_deref().unwrap_or("info"))
        .map_err(|error| anyhow!("verbosity: {error}"))?;
    Ok(Config {
        device,
        endpoints,
        rigctld: raw.rigctld,
        ports,
        verbose,
        grpc_listen: raw.grpc_listen,
    })
}

impl Config {
    pub(crate) fn check_features(&self) -> Result<()> {
        ensure!(
            !matches!(self.device, Device::Audio(_)) || cfg!(feature = "audio"),
            "device.audio requires the audio build feature"
        );
        ensure!(
            !matches!(self.device, Device::Sdr(_)) || cfg!(feature = "soapysdr"),
            "device.sdr requires the soapysdr build feature"
        );
        ensure!(
            !self
                .endpoints
                .iter()
                .any(|endpoint| matches!(endpoint, Endpoint::Tty(_)))
                || cfg!(feature = "nix"),
            "kiss.tty requires the nix build feature"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_optional_grpc_listener() -> Result<()> {
        let config = include_str!("../example-configs/audio.conf");
        assert_eq!(parse(config)?.grpc_listen, None);
        let config = parse(&format!("{config}\ngrpc_listen: \"127.0.0.1:50051\""))?;
        assert_eq!(config.grpc_listen.as_deref(), Some("127.0.0.1:50051"));
        Ok(())
    }

    #[test]
    fn examples_and_feature_checks() -> Result<()> {
        let audio = parse(include_str!("../example-configs/audio.conf"))?;
        assert!(matches!(audio.device, Device::Audio(_)));
        assert!(matches!(audio.endpoints[0], Endpoint::TcpListen(_)));
        assert_eq!(audio.ports[0].0, 0);
        let Modem::Bell202(timing) = &audio.ports[0].1 else {
            panic!("expected Bell 202")
        };
        assert_eq!(timing.symbol_taps, [0.5, 0.5]);
        assert_eq!(audio.check_features().is_ok(), cfg!(feature = "audio"));
        let sdr = parse(include_str!("../example-configs/sdr.conf"))?;
        assert!(matches!(sdr.device, Device::Sdr(_)));
        assert!(matches!(sdr.endpoints[0], Endpoint::Tty(_)));
        assert_eq!(
            sdr.check_features().is_ok(),
            cfg!(all(feature = "soapysdr", feature = "nix"))
        );
        Ok(())
    }

    #[test]
    fn busy_threshold_is_device_specific() -> Result<()> {
        let kiss = r#"kiss { tcp_listen: "127.0.0.1:7878" } kiss_ports { port: 0 bell202 {} }"#;
        for (device, expected, field) in [
            (
                "audio { busy_threshold_db: -30 }",
                -30.0,
                "device.audio.busy_threshold_db",
            ),
            (
                r#"sdr { driver: "uhd" frequency_hz: 144800000 busy_threshold_db: -45 }"#,
                -45.0,
                "device.sdr.busy_threshold_db",
            ),
        ] {
            let config = parse(&format!("device {{ {device} }} {kiss}"))?;
            let threshold = match config.device {
                Device::Audio(audio) => audio.busy_threshold_db,
                Device::Sdr(sdr) => sdr.busy_threshold_db,
            };
            assert_eq!(threshold, Some(expected));

            let invalid = device.replace(&expected.to_string(), "nan");
            assert!(
                parse(&format!("device {{ {invalid} }} {kiss}"))
                    .is_err_and(|error| error.to_string().contains(field))
            );
        }
        Ok(())
    }

    #[test]
    fn repeated_endpoints_and_top_level_rigctld() -> Result<()> {
        let config = parse(
            r#"
            device { audio {} }
            rigctld { address: "127.0.0.1:4532" }
            kiss { tcp_listen: "127.0.0.1:7878" }
            kiss { tty: "./test-kiss" }
            kiss_ports { port: 0 bell202 {} }
        "#,
        )?;
        assert_eq!(config.endpoints.len(), 2);
        assert_eq!(config.rigctld.unwrap().address, "127.0.0.1:4532");
        Ok(())
    }

    #[cfg(feature = "soapysdr")]
    #[test]
    fn sdr_uses_top_level_rigctld() -> Result<()> {
        let kiss = r#"kiss { tcp_listen: "127.0.0.1:7878" } kiss_ports { port: 0 bell202 {} }"#;
        let sdr = r#"driver: "uhd" frequency_hz: 144800000"#;
        let rig = r#"rigctld { address: "127.0.0.1:4532" }"#;
        let config = parse(&format!("device {{ sdr {{ {sdr} }} }} {rig} {kiss}"))?;
        config.check_features()?;
        assert_eq!(config.rigctld.unwrap().address, "127.0.0.1:4532");
        assert!(parse(&format!("device {{ sdr {{ {sdr} {rig} }} }} {kiss}")).is_err());
        Ok(())
    }

    #[test]
    fn validates_bell103_tones() -> Result<()> {
        let config = |settings| {
            parse(&format!(
                "device {{ audio {{ sample_rate_hz: 8000 }} }} kiss {{ tcp_listen: \"127.0.0.1:7878\" }} kiss_ports {{ port: 2 bell103 {{ {settings} }} }}"
            ))
        };
        for (settings, space, mark) in [
            ("", 1070.0, 1270.0),
            ("space_hz: 1100", 1100.0, 1270.0),
            ("space_hz: 1450 mark_hz: 1150", 1450.0, 1150.0),
        ] {
            let tones = config(settings)?.ports[0].1.tones().unwrap();
            assert_eq!((tones.space, tones.mark), (space, mark));
        }
        for settings in [
            "mark_hz: 1070",
            "mark_hz: inf",
            "space_hz: -1",
            "mark_hz: 4000",
        ] {
            assert!(config(settings).is_err());
        }
        Ok(())
    }

    #[test]
    fn validates_mixed_modems_and_g3ruh_audio_rate() -> Result<()> {
        let text = include_str!("../example-configs/mixed.conf");
        let config = parse(text)?;
        assert_eq!(config.ports.len(), 3);
        assert!(config.ports[0].1.kind() == ModemKind::Bell202);
        let Modem::G3ruh(g3ruh) = &config.ports[1].1 else {
            panic!("expected G3RUH")
        };
        assert_eq!(g3ruh.symbol_max_deviation, 0.1);
        assert_eq!(g3ruh.symbol_taps, [1.0]);
        assert!(parse(&text.replace("48000", "24000")).is_err());
        assert!(parse(&text.replace("g3ruh {}", "g3ruh { symbol_max_deviation: 5 }")).is_err());
        Ok(())
    }

    #[test]
    fn rejects_invalid_config() {
        let prefix = "device { audio {} } kiss { tcp_listen: \"127.0.0.1:7878\" }";
        for (suffix, expected) in [
            ("", "at least one"),
            ("kiss_ports { bell202 {} }", ".port"),
            ("kiss_ports { port: 0 }", "requires modem"),
            ("kiss_ports { port: 16 bell202 {} }", "outside"),
            (
                "kiss_ports { port: 0 bell202 {} } kiss_ports { port: 0 bell202 {} }",
                "duplicate",
            ),
            (
                "kiss_ports { port: 12 bell202 {} } busy_threshold_db: nan",
                "busy_threshold_db",
            ),
        ] {
            let result = parse(&format!("{prefix} {suffix}"));
            assert!(
                result.is_err_and(|error| error.to_string().contains(expected)),
                "{suffix}"
            );
        }
        assert!(parse("device { audio { sample_rate_hz: 0 } }").is_err());
        assert!(parse("device { sdr { driver: \"uhd\" } }").is_err());
        assert!(parse("device { audio {} sdr {} }").is_err());
    }
}
