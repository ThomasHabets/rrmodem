//! Bell 202 and Bell 103 audio modulation, with their SDR signal paths.
#[cfg(any(feature = "soapysdr", test))]
use rustradio::Complex;
use rustradio::Float;
use rustradio::Result;
use rustradio::blockchain;
use rustradio::blocks::{
    FftFilterFloat, Hilbert, Map, MultiplyConst, PduToStream, QuadratureDemod, RationalResampler,
    Vco, add_const,
};
use rustradio::mtgraph::MTGraph;
use rustradio::pdu_to_stream::TAG_START;
use rustradio::stream::{NCReadStream, ReadStream};

use super::RX_RATE;
#[cfg(any(feature = "soapysdr", test))]
use super::tx::IF_RATE;
use super::tx::{collect, resample_symbols};
use super::{Backend, Builders, Port, Received, ax25, snr};
use crate::config::{Bell103Tones, Modem};

mod bell202;

const IQ_FM_DEVIATION: f64 = 5000.0;

/// Discriminate real AFSK audio at `RX_RATE`. Each output sample is the
/// filtered phase increment in radians per sample relative to `center_freq`.
fn prepare_rx(
    g: &mut MTGraph,
    prev: ReadStream<Float>,
    center_freq: Float,
    taps: &[Float],
) -> anyhow::Result<ReadStream<Float>> {
    let rate = RX_RATE as Float;
    let prev = blockchain![
        g,
        prev,
        Hilbert::new(prev, 65, &rustradio::window::WindowType::Hamming)?,
        QuadratureDemod::new(prev, 1.0)?,
        FftFilterFloat::new(prev, taps)?,
        add_const(prev, -center_freq * 2.0 * std::f32::consts::PI / rate)?,
    ];
    Ok(prev)
}

fn tones(settings: &Modem) -> Bell103Tones {
    settings.tones().unwrap_or(Bell103Tones {
        space: 1200.0,
        mark: 2200.0,
    })
}

/// Each `bits` item is an AX.25 packet in bytes, before FCS and HDLC framing.
/// Return continuous-phase AFSK audio at `rate` Hz with tagged burst starts.
fn bell_audio(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
    settings: &Modem,
) -> Result<ReadStream<Float>> {
    let tones = tones(settings);
    let bits = ax25::frame(g, bits);
    let prev = blockchain![g, prev, PduToStream::new(bits)?];
    let prev = resample_symbols(g, prev, settings.kind().baud(), rate)?;
    Ok(blockchain![
        g,
        prev,
        Map::keep_tags(prev, "bits_to_frequency", move |s| if s > 0 {
            tones.mark as Float
        } else {
            tones.space as Float
        })?,
        Vco::new(prev, 2.0 * std::f64::consts::PI / rate as f64)?,
        Map::keep_tags(prev, "ComplexToFloat", |s| s.re)?,
        MultiplyConst::new(prev, 0.5)?,
    ])
}

/// Convert each unframed AX.25 packet in `bits` to a vector of mono audio samples at `rate` Hz.
fn audio(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
    settings: &Modem,
) -> Result<NCReadStream<Vec<Float>>> {
    let samples = bell_audio(g, bits, rate, settings)?;
    Ok(collect(
        g,
        samples,
        TAG_START,
        &[(settings.kind().baud(), rate)],
    ))
}

/// Convert each AX.25 packet in `bits` to device-rate I/Q by FM-modulating Bell 202 audio.
#[cfg(any(feature = "soapysdr", test))]
fn iq(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
    settings: &Modem,
) -> Result<NCReadStream<Vec<Complex>>> {
    let ratios = [(settings.kind().baud(), IF_RATE), (IF_RATE, rate)];
    let prev = bell_audio(g, bits, IF_RATE, settings)?;
    let prev = blockchain![
        g,
        prev,
        RationalResampler::builder()
            .deci(IF_RATE)
            .interp(rate)
            .build(prev)?,
        Vco::new(
            prev,
            2.0 * std::f64::consts::PI * IQ_FM_DEVIATION / rate as f64
        )?,
    ];
    Ok(collect(g, prev, TAG_START, &ratios))
}

pub(super) static BELL202: Builders = Builders {
    audio: Backend {
        tx: audio,
        rx: receive_audio,
    },
    #[cfg(any(feature = "soapysdr", test))]
    iq: Backend {
        tx: iq,
        rx: receive_iq,
    },
};

pub(super) static BELL103: Builders = Builders {
    audio: Backend {
        tx: audio,
        rx: receive_audio,
    },
    #[cfg(any(feature = "soapysdr", test))]
    iq: Backend {
        tx: direct_fsk,
        rx: receive_direct_fsk,
    },
};

/// Convert AX.25 packet bytes directly to Bell 103 I/Q bursts at `rate` Hz, one per packet.
#[cfg(any(feature = "soapysdr", test))]
fn direct_fsk(
    g: &mut MTGraph,
    packets: NCReadStream<Vec<u8>>,
    rate: usize,
    settings: &Modem,
) -> Result<NCReadStream<Vec<Complex>>> {
    let tones = tones(settings);
    let mark = ((tones.mark - tones.space) / 2.0) as Float;
    let baud = settings.kind().baud();
    let packets = ax25::frame(g, packets);
    let prev = blockchain![g, prev, PduToStream::new(packets)?];
    let prev = resample_symbols(g, prev, baud, rate)?;
    let prev = blockchain![
        g,
        prev,
        Map::keep_tags(prev, "bits_to_rf_offset", move |bit| if bit > 0 {
            mark
        } else {
            -mark
        })?,
        Vco::new(prev, 2.0 * std::f64::consts::PI / rate as f64)?,
    ];
    Ok(collect(g, prev, TAG_START, &[(baud, rate)]))
}

/// Demodulate device-rate Bell 103 I/Q. The two tones are RF offsets about the tuned frequency.
#[cfg(any(feature = "soapysdr", test))]
fn receive_direct_fsk(
    g: &mut MTGraph,
    input: ReadStream<Complex>,
    rate: usize,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    let taps = rx_taps(450.)?;
    let delay = taps.len() / 2;
    let baud = ports[0].1.kind().baud();
    let prev = super::resample(g, input, rate)?;
    let prev = snr::iq(g, prev, baud, delay)?;
    let prev = blockchain![g, prev, QuadratureDemod::new(prev, 1.0)?];
    let prev = snr::audio(g, prev, RX_RATE, baud, delay, None)?;
    let prev = blockchain![g, prev, FftFilterFloat::new(prev, &taps)?];
    decode(g, prev, RX_RATE, ports)
}

/// Receive real mono audio containing Bell 103 or Bell 202 tones at a sample rate of `rate` Hz.
fn receive_audio(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    rate: usize,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    if matches!(ports[0].1, Modem::Bell202(_)) && rate >= bell202::MIN_RATE {
        let input = super::resample_to(g, input, rate, bell202::RATE)?;
        let input = snr::audio(
            g,
            input,
            bell202::RATE,
            ports[0].1.kind().baud(),
            bell202::LATENCY,
            Some(tones(&ports[0].1)),
        )?;
        let symbols = blockchain![g, input, bell202::Detector::new(input)?];
        return decode(g, symbols, bell202::RATE, ports);
    }
    // Bell 103 and lower-rate Bell 202 inputs use the frequency discriminator.
    // The coherent detector failed Bell 202 round trips at 8 and 16 kHz.
    let input = super::resample(g, input, rate)?;
    receive_baseband(
        g,
        input,
        ports,
        rx_taps(if ports[0].1.tones().is_some() {
            450.
        } else {
            1100.
        })?,
    )
}

/// FM-demodulate device-rate I/Q to recover Bell 202 audio before detecting its tones.
#[cfg(any(feature = "soapysdr", test))]
fn receive_iq(
    g: &mut MTGraph,
    input: ReadStream<Complex>,
    rate: usize,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    let taps = rx_taps(1100.)?;
    let prev = super::resample(g, input, rate)?;
    let prev = snr::iq(
        g,
        prev,
        ports[0].1.kind().baud(),
        HILBERT_DELAY + taps.len() / 2,
    )?;
    let prev = blockchain![g, prev, QuadratureDemod::new(prev, 1.0)?];
    receive_baseband(g, prev, ports, taps)
}

// RustRadio's 65-tap Hilbert indexes sample 32 in a 65-sample history.
const HILBERT_DELAY: usize = 33;

fn rx_taps(cutoff: Float) -> Result<Box<[Float]>> {
    rustradio::fir::low_pass(
        RX_RATE as Float,
        cutoff,
        100.,
        &rustradio::window::WindowType::Hamming,
    )
}

/// Take real AFSK audio at `RX_RATE` from a sound card or the SDR FM discriminator.
fn receive_baseband(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    ports: &[&Port],
    taps: Box<[Float]>,
) -> anyhow::Result<Received> {
    let settings = &ports[0].1;
    let tones = tones(settings);
    let center = ((tones.space + tones.mark) / 2.0) as Float;
    let input = snr::audio(
        g,
        input,
        RX_RATE,
        settings.kind().baud(),
        HILBERT_DELAY + taps.len() / 2,
        Some(tones),
    )?;
    let symbols = prepare_rx(g, input, center, &taps)?;
    decode(g, symbols, RX_RATE, ports)
}

/// `symbols` is an oversampled NRZI waveform at `rate` Hz. Positive samples
/// indicate the higher frequency. The discriminator gives signed frequency offsets,
/// while the coherent Bell 202 detector gives hard levels of −1 or +1.
/// AX.25 clock recovery and slicing still have to select one level per symbol.
fn decode(
    g: &mut MTGraph,
    mut symbols: ReadStream<Float>,
    rate: usize,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    let settings = &ports[0].1;
    let tones = tones(settings);
    if tones.mark < tones.space {
        symbols = blockchain![g, prev, MultiplyConst::new(symbols, -1.0)?];
    }
    ax25::receive(
        g,
        symbols,
        rate,
        settings.kind().baud(),
        ports,
        |port| match &port.1 {
            Modem::Bell202(timing) | Modem::Bell103(timing, _) => timing,
            _ => unreachable!("AFSK port group"),
        },
        |_, bits| Ok(bits),
    )
}
