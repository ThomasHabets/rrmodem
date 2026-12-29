//! G3RUH 9600-baud signal processing.
#[cfg(any(feature = "soapysdr", test))]
use rustradio::Complex;
use rustradio::Float;
use rustradio::blockchain;
use rustradio::blocks::{
    Descrambler, FftFilter, FftFilterFloat, Map, MultiplyConst, PduToStream, QuadratureDemod,
    RationalResampler, Scrambler, Vco,
};
use rustradio::mtgraph::MTGraph;
use rustradio::pdu_to_stream::TAG_START;
use rustradio::stream::{NCReadStream, ReadStream};

#[cfg(any(feature = "soapysdr", test))]
use super::tx::IF_RATE;
use super::tx::{FILTER_LENGTH, filter_input};
use super::tx::{collect, resample_symbols};
use anyhow::Result;
use rustradio::window::WindowType;

use super::{Backend, Builders, Port, Received, ax25, snr};
use crate::config::{Modem, ModemKind};

const TX_CUTOFF: Float = 8800.0;

/// Take AX.25 packet bytes without FCS, frame and scramble them, then
/// emit NRZI levels (0 or 1) at `rate` samples per second.
fn symbols(
    g: &mut MTGraph,
    packets: NCReadStream<Vec<u8>>,
    rate: usize,
) -> rustradio::Result<ReadStream<u8>> {
    let packets = ax25::frame(g, packets);
    let prev = blockchain![g, prev, PduToStream::new(packets)?, Scrambler::g3ruh(prev)?];
    resample_symbols(g, prev, ModemKind::G3ruh.baud(), rate)
}

/// Low-pass real discriminator audio at the device rate before symbol recovery.
fn filter_audio_rx(
    g: &mut MTGraph,
    prev: ReadStream<Float>,
    rate: usize,
) -> Result<ReadStream<Float>> {
    Ok(blockchain![
        g,
        prev,
        FftFilterFloat::new(
            prev,
            &rustradio::fir::low_pass(
                rate as Float,
                12500.0,
                100.0,
                &rustradio::window::WindowType::Hamming,
            )?
        )?
    ])
}

/// Limit the bandwidth of device-rate complex I/Q before resampling and FM demodulation.
#[cfg(any(feature = "soapysdr", test))]
fn filter_iq_rx(
    g: &mut MTGraph,
    prev: ReadStream<Complex>,
    rate: usize,
) -> Result<ReadStream<Complex>> {
    Ok(blockchain![
        g,
        prev,
        FftFilter::new(
            prev,
            rustradio::fir::low_pass_complex(
                rate as Float,
                12500.0,
                100.0,
                &rustradio::window::WindowType::Hamming,
            )?
        )?
    ])
}

/// Each `bits` vector holds one AX.25 packet in bytes. Return one filtered
/// two-level waveform per packet at the radio's audio sample rate.
fn audio(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
    _settings: &Modem,
) -> rustradio::Result<NCReadStream<Vec<Float>>> {
    let prev = symbols(g, bits, rate)?;
    let prev = blockchain![
        g,
        prev,
        Map::keep_tags(prev, "bits_to_baseband", |s| if s > 0 { 0.5 } else { -0.5 })?
    ];
    let ratios = [(ModemKind::G3ruh.baud(), rate)];
    let packets = collect(g, prev, TAG_START, &ratios);
    let taps = rustradio::fir::low_pass(rate as Float, TX_CUTOFF, 1000.0, &WindowType::Hamming)?;
    let prev = filter_input(g, packets, taps.len())?;
    let prev = blockchain![g, prev, FftFilterFloat::new(prev, &taps)?];
    Ok(collect(g, prev, FILTER_LENGTH, &[]))
}

/// FM-modulate each AX.25 packet in `bits` and return a filtered complex
/// I/Q burst per packet at the SDR sample rate.
#[cfg(any(feature = "soapysdr", test))]
fn iq(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
    _settings: &Modem,
) -> rustradio::Result<NCReadStream<Vec<Complex>>> {
    let ratios = [(ModemKind::G3ruh.baud(), IF_RATE), (IF_RATE, rate)];
    let prev = symbols(g, bits, IF_RATE)?;
    let prev = blockchain![
        g,
        prev,
        Map::keep_tags(prev, "bits_to_deviation", |s| if s > 0 {
            3000.0
        } else {
            -3000.0
        })?,
        Vco::new(prev, 2.0 * std::f64::consts::PI / IF_RATE as f64)?,
        MultiplyConst::new(prev, Complex::new(0.5, 0.0))?,
        RationalResampler::builder()
            .deci(IF_RATE)
            .interp(rate)
            .build(prev)?,
    ];
    let packets = collect(g, prev, TAG_START, &ratios);
    let taps =
        rustradio::fir::low_pass_complex(rate as Float, TX_CUTOFF, 1000.0, &WindowType::Hamming)?;
    let prev = filter_input(g, packets, taps.len())?;
    let prev = blockchain![g, prev, FftFilter::new(prev, taps)?];
    Ok(collect(g, prev, FILTER_LENGTH, &[]))
}

pub(super) static BUILDERS: Builders = Builders {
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

/// Receive real discriminator audio at `rate` Hz carrying the G3RUH baseband waveform.
fn receive_audio(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    rate: usize,
    ports: &[&Port],
) -> Result<Received> {
    let symbols = filter_audio_rx(g, input, rate)?;
    let symbols = snr::audio(g, symbols, rate, ModemKind::G3ruh.baud(), 0, None)?;
    receive_baseband(g, symbols, rate, ports)
}

/// Receive complex FM samples at the SDR rate and recover the G3RUH baseband waveform.
#[cfg(any(feature = "soapysdr", test))]
fn receive_iq(
    g: &mut MTGraph,
    input: ReadStream<Complex>,
    rate: usize,
    ports: &[&Port],
) -> Result<Received> {
    let input = filter_iq_rx(g, input, rate)?;
    let baud = ModemKind::G3ruh.baud();
    let prev = super::resample(g, input, rate)?;
    let prev = snr::iq(g, prev, baud, 0)?;
    let prev = blockchain![g, prev, QuadratureDemod::new(prev, 1.0)?];
    let prev = snr::audio(g, prev, super::RX_RATE, baud, 0, None)?;
    receive_baseband(g, prev, super::RX_RATE, ports)
}

/// Take signed samples of the scrambled, NRZI-encoded waveform at `rate` Hz.
/// Clock recovery, slicing and NRZI decoding precede descrambling.
fn receive_baseband(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    rate: usize,
    ports: &[&Port],
) -> Result<Received> {
    ax25::receive(
        g,
        input,
        rate,
        ModemKind::G3ruh.baud(),
        ports,
        |port| match &port.1 {
            Modem::G3ruh(timing) => timing,
            _ => unreachable!("G3RUH port group"),
        },
        |g, prev| Ok(blockchain![g, prev, Descrambler::g3ruh(prev)?]),
    )
}
