//! Bell 202 modem for AX.25. See the project README for configuration.
use std::io::{Read, Write};

use crate::config::{Audio, Bell202, Config, Device, Endpoint, Rigctld, Sdr};
use anyhow::Result;
use log::info;
use rustradio::block::{Block, BlockEOF, BlockName, BlockRet};
use rustradio::stream::{NCReadStream, NCWriteStream, Tag, TagValue};

pub(crate) use busy::validate_busy_threshold;
use rustradio::Float;
use rustradio::blockchain;
use rustradio::blocks::*;
use rustradio::graph::{GraphBuild, GraphBuildExt, GraphRunner, GraphStats};
use rustradio::mtgraph::MTGraph;
use rustradio::stream::ReadStream;

mod busy;

#[cfg(any(feature = "audio", test))]
mod rigctld;

type KissIo = (Box<dyn Write + Send>, Box<dyn Read + Send>);

mod kiss_hub;

const BAUD: usize = 1200;

// Get a reader and writer for a TTY-backed KISS session.
#[cfg(feature = "nix")]
fn get_kiss_tty(path: &str) -> Result<(std::fs::File, std::os::fd::OwnedFd)> {
    {
        use nix::pty::{OpenptyResult, openpty};
        use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};
        use std::ffi::CStr;
        use std::fs::File;
        use std::os::fd::AsRawFd;
        let path = std::path::Path::new(path);
        let OpenptyResult { master, slave } = openpty(None, None)?;
        // SAFETY: master is a valid PTY descriptor exclusively owned here.
        if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // KISS is binary. Disable line buffering, echo, and byte translation
        // before exposing the slave to clients.
        let mut settings = tcgetattr(&slave)?;
        cfmakeraw(&mut settings);
        tcsetattr(&slave, SetArg::TCSANOW, &settings)?;
        // SAFETY:
        // Input is from a successful openpty().
        let ptr = unsafe { libc::ptsname(master.as_raw_fd()) };
        if ptr.is_null() {
            return Err(anyhow::Error::msg(
                "ptsname() on newly created TTY returned NULL",
            ));
        }
        // SAFETY:
        // We have checked for null above.
        let slave_name = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        info!("Slave tty device: {slave_name}");
        if let Err(e) = std::os::unix::fs::symlink(&slave_name, path) {
            if e.kind() != std::io::ErrorKind::AlreadyExists
                || !path.symlink_metadata()?.is_symlink()
            {
                Err(rustradio::Error::file_io(e, path))?;
            }
            log::trace!(
                "Symlink {} already exists. Attempting to delete it",
                path.display()
            );
            std::fs::remove_file(path).map_err(|e| rustradio::Error::file_io(e, path))?;
            std::os::unix::fs::symlink(slave_name, path)
                .map_err(|e| rustradio::Error::file_io(e, path))?;
        }
        Ok((File::from(master), slave))
    }
}

// The modem operates on real AFSK audio; SDR transport adds/removes FM outside
// these shared paths.
fn transmit_audio(
    g: &mut MTGraph,
    input: ReadStream<u8>,
    audio_rate: u32,
    allowed_ports: u16,
) -> Result<ReadStream<Float>> {
    let prev = input;
    Ok(blockchain![
        g,
        prev,
        KissFrame::new(prev),
        KissDecode::new(prev),
        NCMap::new(prev, "configured_kiss_ports", move |packet, tags| {
            if tags.iter().any(|tag| {
                tag.key() == "KissDecode:port"
                    && matches!(tag.val(), TagValue::U64(port) if *port < 16 && allowed_ports & (1 << port) != 0)
            }) {
                vec![(packet, tags)]
            } else {
                Vec::new()
            }
        }),
        FcsAdder::new(prev),
        HdlcFramer::new(prev),
        PduToStream::new(prev)?,
        NrziEncode::new(prev)?,
        RationalResampler::builder()
            .deci(BAUD)
            .interp(audio_rate as usize)
            .build(prev)?,
        Map::keep_tags(prev, "bits_to_frequency", |s| if s > 0 {
            2200.0 as Float
        } else {
            1200.0
        })?,
        Vco::new(prev, 2.0 * std::f64::consts::PI / audio_rate as f64)?,
        Map::keep_tags(prev, "ComplexToFloat", |s| s.re)?,
        MultiplyConst::new(prev, 0.5)?,
    ])
}

fn receive_audio(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    audio_rate: u32,
    busy: Option<ReadStream<u8>>,
    ports: &[(u8, Bell202)],
) -> Result<ReadStream<u8>> {
    // Keep the Hilbert transform's window and symbol timing at a fixed rate.
    let rate = 50000.0;
    let center_freq = 1700.0;
    let prev = if audio_rate == rate as u32 {
        input
    } else {
        blockchain![
            g,
            prev,
            RationalResampler::builder()
                .deci(audio_rate as usize)
                .interp(rate as usize)
                .build(input)?,
        ]
    };
    let prev = blockchain![
        g,
        prev,
        Hilbert::new(prev, 65, &rustradio::window::WindowType::Hamming)?,
        QuadratureDemod::new(prev, 1.0)?,
        FftFilterFloat::new(
            prev,
            &rustradio::fir::low_pass(
                rate,
                1100.0,
                100.0,
                &rustradio::window::WindowType::Hamming,
            )?
        )?,
        add_const(prev, -center_freq * 2.0 * std::f32::consts::PI / rate)?,
    ];
    let mut shared = prev;
    let mut inputs = Vec::with_capacity(ports.len());
    for (port, settings) in &ports[..ports.len() - 1] {
        let (tee, branch, rest) = Tee::new(shared)?;
        g.add(tee);
        inputs.push((*port, decode_audio(g, branch, settings)?));
        shared = rest;
    }
    let (port, settings) = ports.last().expect("validated KISS ports");
    inputs.push((*port, decode_audio(g, shared, settings)?));
    let (output, packets) = rustradio::stream::new_nocopy_stream();
    g.add(ReceivePackets {
        inputs,
        output,
        next: 0,
    });
    let (encoder, prev) = KissEncode::new(packets);
    let encoder = match busy {
        Some(busy) => encoder.with_busy(busy),
        None => encoder,
    };
    g.add(encoder);
    Ok(blockchain![g, prev, PduToStream::new(prev)?])
}

fn decode_audio(
    g: &mut MTGraph,
    prev: ReadStream<Float>,
    settings: &Bell202,
) -> Result<NCReadStream<Vec<u8>>> {
    Ok(blockchain![
        g,
        prev,
        SymbolSync::new(
            prev,
            50000.0 / BAUD as Float,
            settings.symbol_max_deviation,
            Box::new(rustradio::symbol_sync::TedZeroCrossing::new()),
            Box::new(rustradio::iir_filter::IirFilter::new(
                settings.symbol_taps.as_slice()
            )?),
        )?,
        BinarySlicer::new(prev)?,
        NrziDecode::new(prev)?,
        HdlcDeframer::new(prev, 10, 1500),
    ])
}

struct ReceivePackets {
    inputs: Vec<(u8, NCReadStream<Vec<u8>>)>,
    output: NCWriteStream<Vec<u8>>,
    next: usize,
}

impl BlockName for ReceivePackets {
    fn block_name(&self) -> &str {
        "ReceivePackets"
    }
}

impl BlockEOF for ReceivePackets {
    fn eof(&mut self) -> bool {
        self.inputs.iter().all(|(_, input)| input.eof())
    }
}

impl Block for ReceivePackets {
    fn work(&mut self) -> rustradio::Result<BlockRet<'_>> {
        if self.output.remaining() == 0 {
            return Ok(BlockRet::WaitForStream(&self.output, 1));
        }
        for offset in 0..self.inputs.len() {
            let index = (self.next + offset) % self.inputs.len();
            let (port, input) = &self.inputs[index];
            if let Some((packet, mut tags)) = input.pop() {
                tags.insert(
                    0,
                    Tag::new(0, "KissEncode:port", TagValue::U64((*port).into())),
                );
                self.output.push(packet, tags);
                self.next = (index + 1) % self.inputs.len();
                return Ok(BlockRet::Again);
            }
        }
        if self.eof() {
            Ok(BlockRet::EOF)
        } else if self.inputs.len() == 1 {
            Ok(BlockRet::WaitForStream(&self.inputs[0].1, 1))
        } else {
            Ok(BlockRet::Pending)
        }
    }
}

#[cfg(feature = "audio")]
fn connect_audio(
    g: &mut MTGraph,
    opt: &Audio,
    rig_config: Option<&Rigctld>,
    tx: ReadStream<Float>,
    transmit: Option<busy::Transmit>,
) -> Result<ReadStream<Float>> {
    let mut sink = AudioSink::builder();
    let mut rig = rig_config
        .map(|rig| rigctld::Rigctld::connect(&rig.address))
        .transpose()?;
    if rig.is_some() || transmit.is_some() {
        let lead = std::time::Duration::from_millis(
            rig_config.and_then(|rig| rig.ptt_delay_ms).unwrap_or(100),
        );
        let tail = std::time::Duration::from_millis(
            rig_config.and_then(|rig| rig.ptt_tail_ms).unwrap_or(100),
        );
        sink = sink.transmit_control(move |on| {
            // Assert before key-on and its lead delay. Release only after
            // playback, the tail delay, and successful key-off have completed.
            if on && let Some(transmit) = &transmit {
                transmit.set(true);
            }
            if let Some(rig) = &mut rig {
                if !on {
                    std::thread::sleep(tail);
                }
                rig.set_ptt(on)
                    .map_err(|e| rustradio::Error::msg(format!("rigctld PTT: {e:#}")))?;
                if on {
                    std::thread::sleep(lead);
                }
            }
            if !on && let Some(transmit) = &transmit {
                transmit.set(false);
            }
            Ok(())
        });
    }
    if let Some(name) = &opt.output {
        sink = sink.device(name);
    }
    let cancel = g.cancel_token();
    // Stop reception only after playback drains and PTT has been released.
    g.add(
        sink.on_eof(move || cancel.cancel())
            .build(tx, u64::from(opt.sample_rate_hz.unwrap_or(48000)))?,
    );
    let mut source = AudioSource::builder();
    if let Some(name) = &opt.input {
        source = source.device(name);
    }
    let (source, rx) = source.build(u64::from(opt.sample_rate_hz.unwrap_or(48000)))?;
    g.add(source);
    Ok(rx)
}

#[cfg(not(feature = "audio"))]
fn connect_audio(
    _g: &mut MTGraph,
    _opt: &Audio,
    _rig_config: Option<&Rigctld>,
    _tx: ReadStream<Float>,
    _transmit: Option<busy::Transmit>,
) -> Result<ReadStream<Float>> {
    anyhow::bail!("audio mode requires building with --features audio")
}

#[cfg(feature = "soapysdr")]
fn connect_sdr(g: &mut MTGraph, opt: &Sdr, tx: ReadStream<Float>) -> Result<busy::Receive<Float>> {
    let dev = soapysdr::Device::new(opt.driver.as_str())?;
    let freq = opt.frequency_hz;
    let sample_rate = f64::from(opt.sample_rate_hz.unwrap_or(300000));
    let prev = tx;
    let prev = blockchain![
        g,
        prev,
        RationalResampler::builder()
            .deci(48000)
            .interp(sample_rate as usize)
            .build(prev)?,
        Vco::new(prev, 2.0 * std::f64::consts::PI * 5000.0 / sample_rate)?,
    ];
    let cancel = g.cancel_token();
    g.add(
        SoapySdrSink::builder(&dev, freq, sample_rate)
            .ogain(opt.output_gain.unwrap_or(0.0))?
            .on_eof(move || cancel.cancel())
            .build(prev)?,
    );
    let prev = blockchain![
        g,
        prev,
        SoapySdrSource::builder(&dev, freq, sample_rate).build()?,
        FftFilter::new(
            prev,
            rustradio::fir::low_pass_complex(
                sample_rate as Float,
                20_000.0,
                100.0,
                &rustradio::window::WindowType::Hamming,
            )?
        )?,
        RationalResampler::builder()
            .deci(sample_rate as usize)
            .interp(50000)
            .build(prev)?,
    ];
    let (prev, busy) = busy::tap(g, prev, 50_000.0, opt.busy_threshold_db, None, |sample| {
        f64::from(sample.re).powi(2) + f64::from(sample.im).powi(2)
    })?;
    let audio = blockchain![g, prev, QuadratureDemod::new(prev, 1.0)?];
    Ok((audio, busy))
}

#[cfg(not(feature = "soapysdr"))]
fn connect_sdr(
    _g: &mut MTGraph,
    _opt: &Sdr,
    _tx: ReadStream<Float>,
) -> Result<busy::Receive<Float>> {
    anyhow::bail!("SDR mode requires building with --features soapysdr")
}

pub(crate) fn run(config: &Config) -> Result<()> {
    stderrlog::new()
        .module(module_path!())
        .module("rustradio")
        .module("soapysdr")
        .quiet(false)
        .verbosity(config.verbose)
        .timestamp(stderrlog::Timestamp::Second)
        .init()?;
    #[cfg(feature = "soapysdr")]
    soapysdr::configure_logging();

    let stop = rustradio::graph::CancellationToken::new();
    let active = std::sync::Arc::new(std::sync::Mutex::new(
        None::<rustradio::graph::CancellationToken>,
    ));
    let signal_stop = stop.clone();
    let signal_active = active.clone();
    ctrlc::set_handler(move || {
        eprintln!("Received Ctrl+C!");
        signal_stop.cancel();
        if let Some(cancel) = signal_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cancel.cancel();
        }
    })?;
    let session = |io| {
        let mut graph = MTGraph::new();
        *active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(graph.cancel_token());
        if stop.is_canceled() {
            graph.cancel_token().cancel();
        }
        let result = run_session(config, io, &mut graph);
        *active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        result
    };
    let mut listeners = Vec::new();
    #[allow(unused_mut)]
    let mut ttys = Vec::new();
    #[cfg(feature = "nix")]
    let mut slaves = Vec::new();
    for endpoint in &config.endpoints {
        match endpoint {
            Endpoint::TcpListen(address) => {
                use anyhow::Context;
                listeners.push(
                    std::net::TcpListener::bind(address)
                        .with_context(|| format!("binding KISS listener {address}"))?,
                );
            }
            #[cfg(feature = "nix")]
            Endpoint::Tty(path) => {
                use anyhow::Context;
                let (master, slave) =
                    get_kiss_tty(path).with_context(|| format!("opening KISS TTY {path}"))?;
                ttys.push(master);
                slaves.push(slave);
            }
            #[cfg(not(feature = "nix"))]
            Endpoint::Tty(_) => anyhow::bail!("kiss.tty requires the nix build feature"),
        }
    }
    kiss_hub::serve(listeners, ttys, &stop, session, || {
        if let Some(cancel) = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cancel.cancel();
        }
    })
}

fn run_session(config: &Config, io: KissIo, g: &mut MTGraph) -> Result<()> {
    info!("Setting up device");
    let (kiss, rx) = io;
    let (source, input) = ReaderSource::new(rx)?;
    g.add(source);
    let allowed_ports = config
        .ports
        .iter()
        .fold(0, |mask, (port, _)| mask | (1 << port));
    let (rx_audio, busy, rx_rate) = match &config.device {
        Device::Audio(audio) => {
            let rate = audio.sample_rate_hz.unwrap_or(48000);
            let tx = transmit_audio(g, input, rate, allowed_ports)?;
            let transmit = (!audio.full_duplex).then(busy::Transmit::default);
            let input = connect_audio(g, audio, config.rigctld.as_ref(), tx, transmit.clone())?;
            let (rx, busy) = busy::tap(
                g,
                input,
                f64::from(rate),
                audio.busy_threshold_db,
                transmit,
                |sample| f64::from(sample).powi(2),
            )?;
            (rx, busy, rate)
        }
        Device::Sdr(sdr) => {
            let tx = transmit_audio(g, input, 48000, allowed_ports)?;
            let (rx, busy) = connect_sdr(g, sdr, tx)?;
            (rx, busy, 50000)
        }
    };
    let output = receive_audio(g, rx_audio, rx_rate, busy, &config.ports)?;
    g.add(WriterSink::new(output, kiss));
    g.run()?;
    println!("{}", g.generate_stats().expect("failed to generate stats"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet() -> Vec<u8> {
        let mut packet: Vec<_> = b"APRS  ".iter().map(|b| b << 1).collect();
        packet.push(0xe0);
        packet.extend(b"N0CALL".iter().map(|b| b << 1));
        packet.extend([0xe1, 0x03, 0xf0]);
        packet.extend(b"bell202 audio interoperability");
        packet
    }

    fn kiss(packet: &[u8]) -> Vec<u8> {
        kiss_on_port(packet, 0)
    }

    fn kiss_on_port(packet: &[u8], port: u8) -> Vec<u8> {
        let mut bytes = vec![0xc0];
        for b in std::iter::once(port << 4).chain(packet.iter().copied()) {
            match b {
                0xc0 => bytes.extend([0xdb, 0xdc]),
                0xdb => bytes.extend([0xdb, 0xdd]),
                _ => bytes.push(b),
            }
        }
        bytes.push(0xc0);
        bytes
    }

    fn modulate(bytes: Vec<u8>, rate: u32) -> Result<Vec<Float>> {
        modulate_ports(bytes, rate, 1)
    }

    fn modulate_ports(bytes: Vec<u8>, rate: u32, ports: u16) -> Result<Vec<Float>> {
        let mut g = MTGraph::new();
        let (source, input) = VectorSource::new(bytes)?;
        g.add(source);
        let audio = transmit_audio(&mut g, input, rate, ports)?;
        let sink = VectorSink::new(audio, 1_000_000);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        let mut audio = hook.data().samples().to_vec();
        // Flush the receiver's FIR and FFT windows after the final HDLC flag.
        audio.resize(audio.len() + rate as usize / 2, 0.0);
        Ok(audio)
    }

    fn demodulate(audio: Vec<Float>, rate: u32) -> Result<Vec<u8>> {
        demodulate_ports(audio, rate, &[(0, Bell202::default())], false)
    }

    fn demodulate_ports(
        audio: Vec<Float>,
        rate: u32,
        ports: &[(u8, Bell202)],
        busy: bool,
    ) -> Result<Vec<u8>> {
        let mut g = MTGraph::new();
        let busy = if busy {
            let (source, stream) = VectorSource::new(vec![1u8])?;
            g.add(source);
            Some(stream)
        } else {
            None
        };
        let (source, input) = VectorSource::new(audio)?;
        g.add(source);
        let bytes = receive_audio(&mut g, input, rate, busy, ports)?;
        let sink = VectorSink::new(bytes, 10000);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        let result = hook.data().samples().to_vec();
        Ok(result)
    }

    #[test]
    fn audio_modem_round_trip() -> Result<()> {
        let mut payload = packet();
        payload.extend([0xc0, 0xdb]);
        let bytes = kiss(&payload);
        for rate in [8000, 44100, 48000] {
            let audio = modulate(bytes.clone(), rate)?;
            assert_eq!(demodulate(audio, rate)?, bytes, "sample rate {rate}");
        }
        Ok(())
    }

    #[test]
    fn routes_logical_ports_and_preserves_device_busy() -> Result<()> {
        let mut payload = packet();
        payload.extend([0xc0, 0xdb]);
        let rates = 48000;
        let port_zero = kiss_on_port(&payload, 0);
        let port_twelve = kiss_on_port(&payload, 12);
        let outgoing = [kiss_on_port(&payload, 3), port_twelve.clone()].concat();
        let audio = modulate_ports(outgoing, rates, 1 | (1 << 12))?;
        assert_eq!(audio, modulate(port_zero.clone(), rates)?);

        let output = demodulate_ports(
            audio.clone(),
            rates,
            &[(0, Bell202::default()), (12, Bell202::default())],
            false,
        )?;
        assert!(
            output == [port_zero.clone(), port_twelve.clone()].concat()
                || output == [port_twelve.clone(), port_zero].concat()
        );

        let output = demodulate_ports(audio, rates, &[(12, Bell202::default())], true)?;
        let busy = vec![0xc0, 0x06, 0x8e, 1, 0xc0];
        assert!(
            output == [busy.clone(), port_twelve.clone()].concat()
                || output == [port_twelve, busy].concat()
        );
        Ok(())
    }

    #[test]
    fn receives_packets_separated_by_silence() -> Result<()> {
        let bytes = kiss(&packet());
        let mut audio = vec![0.0; 24000];
        let burst = modulate(bytes.clone(), 48000)?;
        audio.extend_from_slice(&burst);
        audio.extend_from_slice(&burst);
        let expected = [bytes.as_slice(), bytes.as_slice()].concat();
        assert_eq!(demodulate(audio, 48000)?, expected);
        Ok(())
    }

    #[test]
    #[ignore = "requires gen_packets and atest from Dire Wolf"]
    fn direwolf_interoperability() -> Result<()> {
        use std::process::Command;

        let dir = tempfile::tempdir()?;
        let wav = dir.path().join("tx.wav");
        let bytes = kiss(&packet());
        let audio = modulate(bytes.clone(), 48000)?;
        let pcm: Vec<_> = audio
            .iter()
            .flat_map(|v| ((v.clamp(-1.0, 1.0) * i16::MAX as Float) as i16).to_le_bytes())
            .collect();
        let len = pcm.len() as u32;
        let mut header = b"RIFF".to_vec();
        header.extend((36 + len).to_le_bytes());
        header.extend(b"WAVEfmt ");
        header.extend(16u32.to_le_bytes());
        header.extend(1u16.to_le_bytes()); // PCM
        header.extend(1u16.to_le_bytes()); // mono
        header.extend(48000u32.to_le_bytes());
        header.extend(96000u32.to_le_bytes()); // bytes per second
        header.extend(2u16.to_le_bytes()); // block alignment
        header.extend(16u16.to_le_bytes());
        header.extend(b"data");
        header.extend(len.to_le_bytes());
        header.extend(pcm);
        std::fs::write(&wav, header)?;
        let decoded = Command::new("atest")
            .args(["-B", "1200", "-L", "1", "-G", "1"])
            .arg(&wav)
            .output()?;
        assert!(
            decoded.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&decoded.stdout),
            String::from_utf8_lossy(&decoded.stderr)
        );
        assert!(
            String::from_utf8_lossy(&decoded.stdout).contains("bell202 audio interoperability")
        );

        let message = dir.path().join("packet.txt");
        std::fs::write(&message, "N0CALL>APRS:bell202 audio interoperability")?;
        let wav = dir.path().join("rx.wav");
        assert!(
            Command::new("gen_packets")
                .args(["-r", "48000", "-o"])
                .arg(&wav)
                .arg(&message)
                .status()?
                .success()
        );
        let wav = std::fs::read(wav)?;
        assert_eq!(&wav[..4], b"RIFF");
        let mut pos = 12;
        let mut audio = Vec::new();
        while pos + 8 <= wav.len() {
            let len = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into()?) as usize;
            let chunk = &wav[pos + 8..pos + 8 + len];
            match &wav[pos..pos + 4] {
                b"fmt " => {
                    assert_eq!(u16::from_le_bytes(chunk[..2].try_into()?), 1);
                    assert_eq!(u16::from_le_bytes(chunk[2..4].try_into()?), 1);
                    assert_eq!(u32::from_le_bytes(chunk[4..8].try_into()?), 48000);
                    assert_eq!(u16::from_le_bytes(chunk[14..16].try_into()?), 16);
                }
                b"data" => audio.extend(
                    chunk
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&s| i16::from_le_bytes(s) as Float / 32768.0),
                ),
                _ => {}
            }
            pos += 8 + len + len % 2;
        }
        audio.resize(audio.len() + 24000, 0.0);
        assert_eq!(demodulate(audio, 48000)?, bytes);
        Ok(())
    }
}
