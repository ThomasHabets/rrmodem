//! Shared modem graph, device, and KISS session management.
use std::io::{Read, Write};

use anyhow::{Context, Result};
use log::info;
use rustradio::Float;
use rustradio::block::{Block, BlockEOF, BlockMetadata, BlockRet};
use rustradio::blockchain;
#[cfg(feature = "audio")]
use rustradio::blocks::{AudioSink, AudioSource};
#[cfg(feature = "soapysdr")]
use rustradio::blocks::{FftFilter, SoapySdrSink, SoapySdrSource};
use rustradio::blocks::{
    KissEncode, PduToStream, RationalResampler, ReaderSource, Tee, WriterSink,
};
use rustradio::graph::{GraphBuild, GraphBuildExt, GraphRunner, GraphStats};
use rustradio::mtgraph::MTGraph;
use rustradio::stream::ReadStream;
use rustradio::stream::{NCReadStream, NCWriteStream, Tag, TagValue};

#[cfg(any(feature = "soapysdr", test))]
use crate::DEFAULT_IQ_SAMPLE_RATE;
use crate::config::{Audio, Config, Device, Endpoint, Modem, ModemKind, Rigctld};
pub(crate) use busy::validate_busy_threshold;

mod afsk;
mod ax25;
mod busy;
mod capture;
mod g3ruh;
#[cfg(feature = "unstable")]
mod grpc;
mod packet_capture;
mod snr;
mod tx;

#[cfg(feature = "soapysdr")]
mod keyed_sdr;
#[cfg(any(feature = "audio", feature = "soapysdr", test))]
mod rigctld;

/// The graph’s byte-stream interface to the KISS hub, with writer first.
type KissIo = (Box<dyn Write + Send>, Box<dyn Read + Send>);

mod kiss_hub;

const RX_RATE: usize = 50000;
#[cfg(feature = "audio")]
const DEFAULT_PTT_LEAD: std::time::Duration = std::time::Duration::from_millis(100);
#[cfg(feature = "audio")]
const DEFAULT_PTT_TAIL: std::time::Duration = std::time::Duration::from_millis(100);
const DEFAULT_AUDIO_RATE: u32 = 48000;

// Get a master and slave for a TTY-backed KISS session.
#[cfg(feature = "nix")]
fn get_kiss_tty(
    path: impl AsRef<std::path::Path>,
) -> Result<(std::fs::File, std::os::fd::OwnedFd)> {
    use nix::pty::{OpenptyResult, openpty};
    use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};
    use std::ffi::CStr;
    use std::fs::File;
    use std::os::fd::AsRawFd;

    let path = path.as_ref();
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

    let slave_name = {
        // SAFETY:
        // We have checked for null above.
        let cstr = unsafe { CStr::from_ptr(ptr) };
        match cstr.to_str() {
            Ok(s) => s.to_owned(),
            Err(err) => {
                log::warn!("Invalid UTF-8 in C string, reverting to lossy: {err}");
                cstr.to_string_lossy().into_owned()
            }
        }
    };

    info!("Slave tty device: {slave_name}");
    if let Err(e) = std::os::unix::fs::symlink(&slave_name, path) {
        if e.kind() != std::io::ErrorKind::AlreadyExists || !path.symlink_metadata()?.is_symlink() {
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

/// Convert device-rate audio or complex I/Q samples to `RX_RATE` before demodulation.
fn resample<T: rustradio::Sample>(
    g: &mut MTGraph,
    prev: ReadStream<T>,
    rate: usize,
) -> Result<ReadStream<T>> {
    resample_to(g, prev, rate, RX_RATE)
}

/// Change the sample rate from `rate` to `target` Hz, preserving the waveform type.
fn resample_to<T: rustradio::Sample>(
    g: &mut MTGraph,
    prev: ReadStream<T>,
    rate: usize,
    target: usize,
) -> Result<ReadStream<T>> {
    if rate == target {
        return Ok(prev);
    }
    Ok(blockchain![
        g,
        prev,
        RationalResampler::builder()
            .deci(rate)
            .interp(target)
            .build(prev)?
    ])
}

/// A logical KISS port number and its validated modem settings.
type Port = (u8, Modem);
/// One stream per logical port. Each vector holds one decoded packet before KISS encoding.
type Received = Vec<(u8, NCReadStream<Vec<u8>>)>;
/// Map each KISS data payload (no command byte) to one vector of device-rate samples.
type TxBuilder<T> = fn(
    &mut MTGraph,
    NCReadStream<Vec<u8>>,
    usize, // rate
    &Modem,
) -> rustradio::Result<NCReadStream<Vec<T>>>;
/// Share continuous device-rate audio or I/Q samples across ports with the same modulation.
type RxBuilder<T> =
    fn(&mut MTGraph, ReadStream<T>, usize /* rate */, &[&Port]) -> Result<Received>;

/// Graph builders for one device sample type.
struct Backend<T> {
    tx: TxBuilder<T>,
    rx: RxBuilder<T>,
}

/// A modulation’s entry points for the audio and SDR graph builders.
struct Builders {
    audio: Backend<Float>,
    #[cfg(any(feature = "soapysdr", test))]
    iq: Backend<rustradio::Complex>,
}

impl ModemKind {
    fn name(self) -> &'static str {
        match self {
            Self::Bell202 => "bell202",
            Self::Bell103 => "bell103",
            Self::G3ruh => "g3ruh",
            #[cfg(test)]
            Self::Test => "test",
        }
    }

    fn builders(self) -> &'static Builders {
        match self {
            Self::Bell202 => &afsk::BELL202,
            Self::Bell103 => &afsk::BELL103,
            Self::G3ruh => &g3ruh::BUILDERS,
            #[cfg(test)]
            Self::Test => &tests::TEST_BUILDERS,
        }
    }
}

fn audio_backend(kind: ModemKind) -> &'static Backend<Float> {
    &kind.builders().audio
}

#[cfg(any(feature = "soapysdr", test))]
fn iq_backend(kind: ModemKind) -> &'static Backend<rustradio::Complex> {
    &kind.builders().iq
}

fn port_groups(ports: &[Port]) -> Vec<(ModemKind, Vec<&Port>)> {
    let mut groups: Vec<(ModemKind, Vec<&Port>)> = Vec::new();
    for port in ports {
        let kind = port.1.kind();
        if let Some((_, group)) = groups
            .iter_mut()
            .find(|(existing, group)| *existing == kind && group[0].1.tones() == port.1.tones())
        {
            group.push(port);
        } else {
            groups.push((kind, vec![port]));
        }
    }
    groups
}

/// Demodulate mono audio or complex I/Q sampled at `rate` Hz. The optional
/// busy stream carries one idle (0) or busy (1) value per device sample.
/// Return escaped KISS wire bytes for decoded packets and busy changes.
fn receive<T: rustradio::Sample>(
    g: &mut MTGraph,
    input: ReadStream<T>,
    rate: usize,
    busy: Option<ReadStream<u8>>,
    ports: &[Port],
    backend: impl Fn(ModemKind) -> &'static Backend<T>,
    capture: Option<&packet_capture::Capture>,
) -> Result<ReadStream<u8>> {
    let groups = port_groups(ports);
    let (last, others) = groups.split_last().expect("validated KISS ports");
    let mut input = input;
    let mut inputs = Vec::with_capacity(ports.len());
    // The first KISS port distinguishes groups with different Bell 103 tones.
    let name = |kind: ModemKind, group: &[&Port]| {
        format!("rx/{}/port-{}/device-samples", kind.name(), group[0].0)
    };
    for (index, (kind, group)) in others.iter().enumerate() {
        let (tee, branch, rest) = Tee::new(input)?;
        g.add(tee);
        let branch = branch.with_name(name(*kind, group));
        inputs.extend((backend(*kind).rx)(g, branch, rate, group)?);
        input = rest.with_name(format!("rx/fanout/{}", index + 1));
    }
    let input = input.with_name(name(last.0, &last.1));
    inputs.extend((backend(last.0).rx)(g, input, rate, &last.1)?);
    let (output, packets) = rustradio::stream::new_nocopy_stream();
    g.add(ReceivePackets {
        inputs,
        output,
        next: 0,
        capture: capture.cloned(),
    });
    let (encoder, prev) = KissEncode::new(packets);
    let encoder = match busy {
        Some(busy) => encoder.with_busy(busy),
        None => encoder,
    };
    g.add(encoder);
    Ok(blockchain![g, prev, PduToStream::new(prev)?])
}

/// Merge ready packets round-robin and label them with their logical KISS ports.
struct ReceivePackets {
    inputs: Vec<(u8, NCReadStream<Vec<u8>>)>,
    output: NCWriteStream<Vec<u8>>,
    next: usize,
    capture: Option<packet_capture::Capture>,
}

impl BlockMetadata for ReceivePackets {
    fn block_name(&self) -> &'static str {
        "ReceivePackets"
    }

    fn input_stream_ids(&self) -> Vec<usize> {
        self.inputs.iter().map(|(_, stream)| stream.id()).collect()
    }

    fn output_stream_ids(&self) -> Vec<usize> {
        vec![self.output.id()]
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
                let snr = snr::Snr::take(&mut tags);
                log::debug!("Packet RX kiss_port={port}{snr}");
                if let Some(capture) = &self.capture {
                    capture.record(
                        packet_capture::Direction::Rx(snr),
                        usize::from(*port),
                        &packet,
                    );
                }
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
            // The API doesn't support waiting for "any of these".
            Ok(BlockRet::Pending)
        }
    }
}

/// Play mono TX samples tagged with each burst's length in samples.
/// Return raw mono input at the same device rate and optional busy states.
#[cfg(feature = "audio")]
fn connect_audio(
    g: &mut MTGraph,
    opt: &Audio,
    capture: Option<&capture::Capture>,
    rig_config: Option<&Rigctld>,
    tx: ReadStream<Float>,
    transmit: Option<busy::Transmit>,
) -> Result<busy::Receive<Float>> {
    let rate = opt.sample_rate_hz.unwrap_or(DEFAULT_AUDIO_RATE);
    let mut sink = AudioSink::builder();
    let mut rig = rig_config
        .map(|rig| rigctld::Rigctld::connect(&rig.address))
        .transpose()?;
    if rig.is_some() || transmit.is_some() {
        let callback_transmit = transmit.clone();
        let lead = rig_config
            .and_then(|rig| rig.ptt_delay_ms)
            .map_or(DEFAULT_PTT_LEAD, std::time::Duration::from_millis);
        let tail = rig_config
            .and_then(|rig| rig.ptt_tail_ms)
            .map_or(DEFAULT_PTT_TAIL, std::time::Duration::from_millis);
        sink = sink.transmit_control(move |on| {
            // Assert before key-on and its lead delay. Release only after
            // playback, the tail delay, and successful key-off have completed.
            if on && let Some(transmit) = &callback_transmit {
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
            if !on && let Some(transmit) = &callback_transmit {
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
            .build(tx, u64::from(rate))?,
    );
    let mut source = AudioSource::builder();
    if let Some(name) = &opt.input {
        source = source.device(name);
    }
    let (source, rx) = source.build(u64::from(rate))?;
    g.add(source);
    let rx = match capture {
        Some(capture) => capture.tap(g, rx, rate)?,
        None => rx,
    };
    busy::tap(
        g,
        rx,
        f64::from(rate),
        opt.busy_threshold_db,
        transmit,
        |sample| f64::from(sample).powi(2),
    )
}

#[cfg(not(feature = "audio"))]
fn connect_audio(
    _g: &mut MTGraph,
    _opt: &Audio,
    _capture: Option<&capture::Capture>,
    _rig_config: Option<&Rigctld>,
    _tx: ReadStream<Float>,
    _transmit: Option<busy::Transmit>,
) -> Result<busy::Receive<Float>> {
    anyhow::bail!("audio mode requires building with --features audio")
}

/// Transmit complex I/Q samples tagged with each burst's length in samples.
/// Return received I/Q at the same device rate and optional busy states.
#[cfg(feature = "soapysdr")]
fn connect_sdr(
    g: &mut MTGraph,
    opt: &crate::config::Sdr,
    tx: ReadStream<rustradio::Complex>,
    rig_config: Option<&Rigctld>,
    transmit: Option<busy::Transmit>,
) -> Result<busy::Receive<rustradio::Complex>> {
    let dev = soapysdr::Device::new(opt.driver.as_str())?;
    let freq = opt.frequency_hz;
    let sample_rate = f64::from(opt.sample_rate_hz.unwrap_or(DEFAULT_IQ_SAMPLE_RATE));
    let cancel = g.cancel_token();
    if let Some(rig) = rig_config {
        g.add(keyed_sdr::Sink::new(
            &dev,
            opt,
            tx,
            rig,
            transmit.clone(),
            cancel,
        )?);
    } else {
        let tx = busy::track_transmit(g, tx, transmit.clone())?;
        g.add(
            SoapySdrSink::builder(&dev, freq, sample_rate)
                .ogain(opt.output_gain.unwrap_or(0.0))?
                .on_eof(move || cancel.cancel())
                .build(tx)?,
        );
    }
    let mut source = SoapySdrSource::builder(&dev, freq, sample_rate);
    if let Some(gain) = opt.input_gain {
        source = source.igain(gain)?;
    }
    let prev = blockchain![
        g,
        prev,
        source.build()?,
        FftFilter::new(
            prev,
            rustradio::fir::low_pass_complex(
                sample_rate as Float,
                20_000.0,
                100.0,
                &rustradio::window::WindowType::Hamming,
            )?
        )?,
    ];
    busy::tap(
        g,
        prev,
        sample_rate,
        opt.busy_threshold_db,
        transmit,
        |sample| f64::from(sample.re).powi(2) + f64::from(sample.im).powi(2),
    )
}

pub(crate) fn run(
    config: &Config,
    capture_audio_path: Option<&std::path::Path>,
    capture_path: Option<&std::path::Path>,
) -> Result<()> {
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

    #[cfg(not(feature = "unstable"))]
    if let Some(address) = &config.grpc_listen {
        log::error!(
            "Ignoring grpc_listen {address}: rrmodem was built without --features unstable"
        );
    }

    let stop = rustradio::graph::CancellationToken::new();
    let active = std::sync::Arc::new(std::sync::Mutex::new(
        None::<rustradio::graph::CancellationToken>,
    ));

    {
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
    }

    #[cfg(feature = "unstable")]
    let observer = config
        .grpc_listen
        .as_deref()
        .map(grpc::Listener::start)
        .transpose()?;

    let capture_audio = capture_audio_path
        .map(capture::Capture::create)
        .transpose()?;
    let capture = capture_path
        .map(|path| packet_capture::Capture::create(path, &config.ports))
        .transpose()?;
    let session = |io| {
        let mut graph = MTGraph::new();
        *active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(graph.cancel_token());
        if stop.is_canceled() {
            graph.cancel_token().cancel();
        }
        let result = run_session(
            config,
            capture_audio.as_ref(),
            capture.as_ref(),
            io,
            &mut graph,
            #[cfg(feature = "unstable")]
            observer.as_ref(),
        );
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
                listeners.push(
                    std::net::TcpListener::bind(address)
                        .with_context(|| format!("binding KISS listener {address}"))?,
                );
            }
            #[cfg(feature = "nix")]
            Endpoint::Tty(path) => {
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

/// Read escaped KISS frames from clients for transmission and write received
/// frames and busy reports back to them. The TX sink cancels the graph after draining.
fn run_session(
    config: &Config,
    capture_audio: Option<&capture::Capture>,
    capture: Option<&packet_capture::Capture>,
    io: KissIo,
    g: &mut MTGraph,
    #[cfg(feature = "unstable")] observer: Option<&grpc::Listener>,
) -> Result<()> {
    info!("Setting up device");
    let (kiss, rx) = io;
    let (source, input) = ReaderSource::new(rx)?;
    g.add(source);
    let packets = tx::packets(g, input);
    let output = match &config.device {
        Device::Audio(audio) => {
            let rate = audio.sample_rate_hz.unwrap_or(DEFAULT_AUDIO_RATE) as usize;
            let tx = tx::transmit(g, packets, &config.ports, rate, audio_backend, capture)?;
            let transmit = (!audio.full_duplex).then(busy::Transmit::default);
            let (rx, busy) = connect_audio(
                g,
                audio,
                capture_audio,
                config.rigctld.as_ref(),
                tx,
                transmit,
            )?;
            receive(g, rx, rate, busy, &config.ports, audio_backend, capture)?
        }
        Device::Sdr(sdr) => {
            #[cfg(feature = "soapysdr")]
            {
                let rate = sdr.sample_rate_hz.unwrap_or(DEFAULT_IQ_SAMPLE_RATE) as usize;
                let tx = tx::transmit(g, packets, &config.ports, rate, iq_backend, capture)?;
                let transmit = Some(busy::Transmit::default());
                let (rx, busy) = connect_sdr(g, sdr, tx, config.rigctld.as_ref(), transmit)?;
                receive(g, rx, rate, busy, &config.ports, iq_backend, capture)?
            }
            #[cfg(not(feature = "soapysdr"))]
            {
                let _ = sdr;
                anyhow::bail!("SDR mode requires building with --features soapysdr");
            }
        }
    };
    g.add(WriterSink::new(output, kiss));
    #[cfg(feature = "unstable")]
    if let Some(observer) = observer {
        observer.register_graph(g)?;
    }
    g.run()?;
    println!("{}", g.generate_stats().expect("failed to generate stats"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustradio::blocks::{NCMap, VectorSink, VectorSource};

    pub(super) static TEST_BUILDERS: Builders = Builders {
        audio: Backend {
            tx: |g, prev, _, _| {
                Ok(blockchain![
                    g,
                    prev,
                    NCMap::new(prev, "test_encode", |bytes: Vec<u8>, tags| {
                        vec![(bytes.into_iter().map(Float::from).collect(), tags)]
                    })
                ])
            },
            rx: |g, input, _, ports| {
                let prev = tx::collect(g, input, rustradio::pdu_to_stream::TAG_START, &[]);
                let packets = blockchain![
                    g,
                    prev,
                    NCMap::new(prev, "test_decode", |samples: Vec<Float>, tags| {
                        vec![(
                            samples.into_iter().map(|sample| sample as u8).collect(),
                            tags,
                        )]
                    })
                ];
                Ok(vec![(ports[0].0, packets)])
            },
        },
        iq: Backend {
            tx: |_, _, _, _| unreachable!("test codec uses audio"),
            rx: |_, _, _, _| unreachable!("test codec uses audio"),
        },
    };

    #[test]
    fn routes_raw_packets_for_a_modem_with_its_own_framing() -> Result<()> {
        let ports = [(0, Modem::default()), (2, Modem::Test)];
        let rate = 48000;
        let raw = [0xc0, 0xdb, 7];
        let wire = kiss_on_port(&raw, 2);
        let bell = kiss_on_port(&packet(), 0);
        let bell_samples = modulate_with(bell.clone(), rate, &ports, audio_backend)?;
        let mixed = modulate_with([wire.clone(), bell].concat(), rate, &ports, audio_backend)?;
        let (bell, silence) = bell_samples.split_at(bell_samples.len() - rate as usize / 2);
        let raw_samples = raw.map(Float::from);
        assert!(
            mixed == [raw_samples.as_slice(), bell, silence].concat()
                || mixed == [bell, raw_samples.as_slice(), silence].concat()
        );

        let mut g = MTGraph::new();
        let (writer, packets) = rustradio::stream::new_nocopy_stream();
        writer.push(raw.map(Float::from).to_vec(), []);
        drop(writer);
        let input = blockchain![g, prev, PduToStream::new(packets)?];
        let output = receive(
            &mut g,
            input,
            rate as usize,
            None,
            &ports[1..],
            audio_backend,
            None,
        )?;
        let sink = VectorSink::new(output, 100);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        assert_eq!(hook.data().samples(), wire);
        Ok(())
    }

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
        let ports: Vec<_> = (0..16)
            .filter(|port| ports & (1 << port) != 0)
            .map(|port| (port, Modem::default()))
            .collect();
        modulate_with(bytes, rate, &ports, audio_backend)
    }

    fn modulate_with<T: rustradio::Sample>(
        bytes: Vec<u8>,
        rate: u32,
        ports: &[(u8, Modem)],
        build: impl Fn(ModemKind) -> &'static Backend<T>,
    ) -> Result<Vec<T>> {
        let mut g = MTGraph::new();
        let (source, input) = VectorSource::new(bytes)?;
        g.add(source);
        let packets = tx::packets(&mut g, input);
        let samples = tx::transmit(&mut g, packets, ports, rate as usize, build, None)?;
        let sink = VectorSink::new(samples, 1_000_000);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        let mut samples = hook.data().samples().to_vec();
        // Flush the receiver's FIR and FFT windows after the final HDLC flag.
        samples.resize(samples.len() + rate as usize / 2, T::default());
        Ok(samples)
    }

    fn demodulate(audio: Vec<Float>, rate: u32) -> Result<Vec<u8>> {
        demodulate_ports(audio, rate, &[(0, Modem::default())], false)
    }

    fn demodulate_ports(
        audio: Vec<Float>,
        rate: u32,
        ports: &[(u8, Modem)],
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
        let bytes = receive(
            &mut g,
            input,
            rate as usize,
            busy,
            ports,
            audio_backend,
            None,
        )?;
        let sink = VectorSink::new(bytes, 10000);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        let result = hook.data().samples().to_vec();
        Ok(result)
    }

    fn captured_rx<T: rustradio::Sample>(
        samples: Vec<T>,
        rate: u32,
        ports: &[Port],
        backend: impl Fn(ModemKind) -> &'static Backend<T>,
    ) -> Result<(Vec<u8>, Vec<String>)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rx.pcapng");
        let capture = packet_capture::Capture::create(&path, ports)?;
        let mut g = MTGraph::new();
        let input = blockchain![g, prev, VectorSource::new(samples)?];
        let bytes = receive(
            &mut g,
            input,
            rate as usize,
            None,
            ports,
            backend,
            Some(&capture),
        )?;
        let sink = VectorSink::new(bytes, 10000);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        let comments = packet_capture::tests::comments(&std::fs::read(path)?)
            .into_iter()
            .map(str::to_owned)
            .collect();
        Ok((hook.data().samples().to_vec(), comments))
    }

    fn snr_value(comment: &str, key: &str) -> f64 {
        let value = comment
            .split_whitespace()
            .find_map(|field| field.strip_prefix(key))
            .unwrap_or_else(|| panic!("missing {key} in {comment}"));
        assert_eq!(value.split_once('.').unwrap().1.len(), 1);
        let db = value.parse::<f64>().unwrap();
        assert!(db.is_finite());
        db
    }

    #[test]
    fn capture_snr_domains() -> Result<()> {
        let wire = kiss(&packet());
        let mut seed = 1u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            0.001 * seed as i32 as Float / i32::MAX as Float
        };
        for modem in [Modem::default(), bell103(1070., 1270.), Modem::g3ruh()] {
            let ports = [(0, modem)];
            let mut iq = modulate_with(wire.clone(), DEFAULT_IQ_SAMPLE_RATE, &ports, iq_backend)?;
            for x in &mut iq {
                *x += rustradio::Complex::new(noise(), noise());
            }
            let (bytes, comments) = captured_rx(iq, DEFAULT_IQ_SAMPLE_RATE, &ports, iq_backend)?;
            assert_eq!(bytes, wire);
            assert_eq!(comments.len(), 1);
            snr_value(&comments[0], "iq_snr_db=");
            snr_value(&comments[0], "audio_snr_db=");
            let mut audio = modulate_with(wire.clone(), 48000, &ports, audio_backend)?;
            for x in &mut audio {
                *x += noise();
            }
            let (bytes, comments) = captured_rx(audio, 48000, &ports, audio_backend)?;
            assert_eq!(bytes, wire);
            assert_eq!(comments.len(), 1);
            snr_value(&comments[0], "audio_snr_db=");
            assert!(!comments[0].contains("iq_snr_db="));
        }
        Ok(())
    }

    #[test]
    fn capture_snr_tracks_each_burst() -> Result<()> {
        let wire = kiss(&packet());
        let mut audio = Vec::new();
        let mut seed = 4321u32;
        for db in [25., 10.] {
            let mut burst = modulate(wire.clone(), 48000)?;
            // A 0.5 peak sinusoid has power 1/8. Uniform [-1,1] noise has power 1/3.
            let gain = (3. / 8.0_f32).sqrt() * 10_f32.powf(-db / 20.);
            for x in &mut burst {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *x += gain * seed as i32 as Float / i32::MAX as Float;
            }
            audio.extend(burst);
        }
        let (bytes, comments) = captured_rx(audio, 48000, &[(0, Modem::default())], audio_backend)?;
        assert_eq!(bytes, wire.repeat(2));
        assert_eq!(comments.len(), 2);
        for (comment, expected) in comments.iter().zip([25., 10.]) {
            let db = snr_value(comment, "audio_snr_db=");
            assert!((db - expected).abs() < 2., "{comment}");
        }
        Ok(())
    }

    fn mixed_ports() -> [(u8, Modem); 2] {
        [(0, Modem::default()), (1, Modem::g3ruh())]
    }

    #[cfg(feature = "unstable")]
    fn stream_name_matches(actual: &str, expected: &str) -> bool {
        // RustRadio appends a numeric suffix when another live graph uses the name.
        actual == expected
            || actual
                .strip_prefix(expected)
                .and_then(|suffix| suffix.strip_prefix('-'))
                .is_some_and(|suffix| suffix.split('-').all(|part| part.parse::<usize>().is_ok()))
    }

    #[test]
    #[cfg(feature = "unstable")]
    fn receive_topology_names_modem_and_port_streams() -> Result<()> {
        let ports = [
            (0, Modem::default()),
            (1, Modem::g3ruh()),
            (2, Modem::default()),
            (3, bell103(1070.0, 1270.0)),
            (4, bell103(1270.0, 1070.0)),
        ];
        let mut graph = MTGraph::new();
        let input = blockchain![graph, prev, VectorSource::new(vec![0.0f32])?];
        let _output = receive(&mut graph, input, 48000, None, &ports, audio_backend, None)?;
        let topology = graph.topology().expect("MTGraph topology");
        for name in [
            "rx/bell202/port-0/device-samples",
            "rx/g3ruh/port-1/device-samples",
            "rx/bell103/port-3/device-samples",
            "rx/bell103/port-4/device-samples",
            "rx/bell202/port-0/symbol-samples",
            "rx/bell202/port-2/symbol-samples",
            "rx/fanout/1",
            "rx/fanout/2",
        ] {
            assert!(
                topology
                    .connections
                    .iter()
                    .any(|edge| stream_name_matches(&edge.stream_name, name)),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    #[cfg(feature = "unstable")]
    fn transmit_topology_names_modulator_connections() -> Result<()> {
        let ports = mixed_ports();
        let mut graph = MTGraph::new();
        let input = blockchain![graph, prev, VectorSource::new(kiss(&packet()))?];
        let packets = tx::packets(&mut graph, input);
        let samples = tx::transmit(&mut graph, packets, &ports, 48000, audio_backend, None)?;
        graph.add(VectorSink::new(samples, 100));
        let topology = graph.topology().expect("MTGraph topology");
        for (modem, port) in [("bell202", 0), ("g3ruh", 1)] {
            let packets = format!("tx/{modem}/port-{port}/packets");
            let bursts = format!("tx/{modem}/port-{port}/waveform-bursts");
            assert!(
                topology.connections.iter().any(|edge| {
                    stream_name_matches(&edge.stream_name, &packets)
                        && topology.blocks[edge.source] == "DispatchModemPackets"
                }),
                "{packets}"
            );
            assert!(
                topology.connections.iter().any(|edge| {
                    stream_name_matches(&edge.stream_name, &bursts)
                        && topology.blocks[edge.target] == "MergeModemBursts"
                }),
                "{bursts}"
            );
        }
        assert!(
            topology
                .connections
                .iter()
                .any(|edge| stream_name_matches(&edge.stream_name, "tx/device-samples"))
        );
        Ok(())
    }

    #[test]
    fn mixed_audio_bursts_decode_on_their_ports() -> Result<()> {
        let ports = [
            (0, Modem::default()),
            (1, Modem::g3ruh()),
            (2, bell103(1070.0, 1270.0)),
        ];
        let rate = 48000;
        let frames = [0, 1, 2].map(|port| kiss_on_port(&packet(), port));
        let both = modulate_with(frames.concat(), rate, &ports, audio_backend)?;
        let bytes = demodulate_ports(both, rate, &ports, false)?;
        let mut decoded: Vec<_> = bytes
            .split(|&byte| byte == 0xc0)
            .filter(|frame| !frame.is_empty())
            .collect();
        decoded.sort_unstable();
        assert_eq!(
            decoded,
            frames.each_ref().map(|frame| &frame[1..frame.len() - 1])
        );
        Ok(())
    }

    fn bell103(space: f64, mark: f64) -> Modem {
        Modem::Bell103(
            crate::config::SymbolTiming::default(),
            crate::config::Bell103Tones { space, mark },
        )
    }

    #[test]
    fn bell103_audio_round_trip() -> Result<()> {
        let expected = kiss_on_port(&packet(), 2);
        for (rate, space, mark) in [(8000, 1070.0, 1270.0), (48000, 1450.0, 1150.0)] {
            let ports = [(2, bell103(space, mark))];
            let samples = modulate_with(expected.clone(), rate, &ports, audio_backend)?;
            assert_eq!(demodulate_ports(samples, rate, &ports, false)?, expected);
        }
        Ok(())
    }

    #[test]
    fn bell103_direct_fsk_round_trip() -> Result<()> {
        let rate = DEFAULT_IQ_SAMPLE_RATE;
        let expected = kiss_on_port(&packet(), 2);
        for (space, mark) in [(1070.0_f64, 1270.0_f64), (1450.0, 1150.0)] {
            let ports = [(2, bell103(space, mark))];
            let samples = modulate_with(expected.clone(), rate, &ports, iq_backend)?;
            let offset = (mark - space).abs() / 2.0;
            let mut seen = [false; 2];
            for pair in samples[..samples.len() - rate as usize / 2]
                .windows(2)
                .skip(1)
            {
                let hz = f64::from((pair[1] * pair[0].conj()).arg()) * f64::from(rate)
                    / std::f64::consts::TAU;
                assert!((hz.abs() - offset).abs() < 1.0, "{hz}");
                seen[usize::from(hz > 0.0)] = true;
            }
            assert_eq!(seen, [true, true]);
            let mut g = MTGraph::new();
            let input = blockchain![g, prev, VectorSource::new(samples)?];
            let bytes = receive(&mut g, input, rate as usize, None, &ports, iq_backend, None)?;
            let sink = VectorSink::new(bytes, 10000);
            let hook = sink.hook();
            g.add(sink);
            g.run()?;
            assert_eq!(hook.data().samples(), expected);
        }
        Ok(())
    }

    #[test]
    fn bell103_groups_by_ordered_tones() {
        let ports = [
            (1, bell103(1070.0, 1270.0)),
            (2, bell103(1270.0, 1070.0)),
            (3, bell103(1070.0, 1270.0)),
        ];
        let groups = port_groups(&ports);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[0].1.iter().map(|port| port.0).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(groups[1].1[0].0, 2);
    }

    #[test]
    fn g3ruh_iq_round_trip() -> Result<()> {
        let ports = mixed_ports();
        let rate = DEFAULT_IQ_SAMPLE_RATE;
        let expected = kiss_on_port(&packet(), 1);
        let samples = modulate_with(expected.clone(), rate, &ports, iq_backend)?;
        let mut g = MTGraph::new();
        let input = blockchain![g, prev, VectorSource::new(samples)?];
        let bytes = receive(&mut g, input, rate as usize, None, &ports, iq_backend, None)?;
        let sink = VectorSink::new(bytes, 10000);
        let hook = sink.hook();
        g.add(sink);
        g.run()?;
        assert_eq!(hook.data().samples(), expected);
        Ok(())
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
    #[ignore = "requires the bell202-fixtures-v1 recordings (see README)"]
    fn bell202_recordings() -> Result<()> {
        let dir = std::path::Path::new("target/gb7cip");
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        for (name, samples, expected) in [("received1", 2_588_340, 2), ("received2", 2_185_147, 4)]
        {
            let file = format!("{name}.au");
            let au = std::fs::read(&file).with_context(|| format!("reading {file}"))?;
            // RustRadio writes a 28-byte AU header and big-endian mono PCM16.
            assert_eq!(au.len(), 28 + 2 * samples, "{file} sample count");
            assert_eq!(&au[..4], b".snd", "{file} AU magic");
            assert_eq!(&au[4..8], &28u32.to_be_bytes(), "{file} data offset");
            assert_eq!(&au[12..16], &3u32.to_be_bytes(), "{file} encoding");
            assert_eq!(&au[16..20], &48000u32.to_be_bytes(), "{file} sample rate");
            assert_eq!(&au[20..24], &1u32.to_be_bytes(), "{file} channels");
            let (pcm, _) = au[28..].as_chunks::<2>();
            let audio = pcm
                .iter()
                .map(|&s| Float::from(i16::from_be_bytes(s)) / Float::from(i16::MAX))
                .collect();
            let (wire, comments) =
                captured_rx(audio, 48000, &[(0, Modem::default())], audio_backend)?;
            assert_eq!(comments.len(), expected);
            for comment in comments {
                println!("{name} {comment}");
                snr_value(&comment, "audio_snr_db=");
            }
            // Decode the KISS wire bytes back into unescaped AX.25 packets.
            let mut g = MTGraph::new();
            let input = blockchain![g, prev, VectorSource::new(wire)?];
            let packets = tx::packets(&mut g, input);
            g.run()?;

            let mut frames = 0;
            while let Some((packet, _)) = packets.pop() {
                frames += 1;
                let path = dir.join(format!("{name}-{frames:04}.bin"));
                std::fs::write(&path, &packet)
                    .with_context(|| format!("writing {}", path.display()))?;
                println!("{} ({} bytes)", path.display(), packet.len());
            }
            println!("{file} decoded {frames} packets from {samples} samples");
            assert_eq!(frames, expected, "{file} decoded packet count");
        }
        Ok(())
    }

    #[test]
    fn bell202_with_deemphasis_and_noise() -> Result<()> {
        let bytes = kiss(&packet());
        let mut audio = modulate(bytes.clone(), 48000)?;
        // Add repeatable broadband noise before the receiver's one-pole
        // de-emphasis filter, which attenuates the upper tone more.
        let mut seed = 12345u32;
        let mut filtered = 0.0;
        for x in &mut audio {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = seed as i32 as Float / i32::MAX as Float;
            filtered += 0.05 * (*x + 0.5 * noise - filtered);
            *x = filtered;
        }
        assert_eq!(demodulate(audio, 48000)?, bytes);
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
            &[(0, Modem::default()), (12, Modem::default())],
            false,
        )?;
        assert!(
            output == [port_zero.clone(), port_twelve.clone()].concat()
                || output == [port_twelve.clone(), port_zero].concat()
        );

        let output = demodulate_ports(audio, rates, &[(12, Modem::default())], true)?;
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
