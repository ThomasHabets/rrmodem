//! Bell 202 AFSK signal processing.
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
use super::{Backend, Builders, Port, Received, ax25};
use crate::config::{Modem, ModemKind};

const IQ_FM_DEVIATION: f64 = 5000.0;

/// Recover the two AFSK tones and center the discriminator output around zero
/// for the symbol slicer.
fn prepare_rx(g: &mut MTGraph, prev: ReadStream<Float>) -> anyhow::Result<ReadStream<Float>> {
    let rate = RX_RATE as Float;
    let center_freq = 1700.0;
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
    Ok(prev)
}

/// Generate the same 1200/2200 Hz AFSK waveform for direct audio and SDR FM.
fn bell_audio(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
) -> Result<ReadStream<Float>> {
    let bits = ax25::frame(g, bits);
    let prev = blockchain![g, prev, PduToStream::new(bits)?];
    let prev = resample_symbols(g, prev, ModemKind::Bell202.baud(), rate)?;
    Ok(blockchain![
        g,
        prev,
        Map::keep_tags(prev, "bits_to_frequency", |s| if s > 0 {
            2200.0
        } else {
            1200.0
        })?,
        Vco::new(prev, 2.0 * std::f64::consts::PI / rate as f64)?,
        Map::keep_tags(prev, "ComplexToFloat", |s| s.re)?,
        MultiplyConst::new(prev, 0.5)?,
    ])
}

fn audio(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
) -> Result<NCReadStream<Vec<Float>>> {
    let samples = bell_audio(g, bits, rate)?;
    Ok(collect(
        g,
        samples,
        TAG_START,
        &[(ModemKind::Bell202.baud(), rate)],
    ))
}

#[cfg(any(feature = "soapysdr", test))]
fn iq(
    g: &mut MTGraph,
    bits: NCReadStream<Vec<u8>>,
    rate: usize,
) -> Result<NCReadStream<Vec<Complex>>> {
    let ratios = [(ModemKind::Bell202.baud(), IF_RATE), (IF_RATE, rate)];
    let prev = bell_audio(g, bits, IF_RATE)?;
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

fn receive_audio(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    rate: usize,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    let input = super::resample(g, input, rate)?;
    receive_baseband(g, input, ports)
}

#[cfg(any(feature = "soapysdr", test))]
fn receive_iq(
    g: &mut MTGraph,
    input: ReadStream<Complex>,
    rate: usize,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    let prev = super::resample(g, input, rate)?;
    let prev = blockchain![g, prev, QuadratureDemod::new(prev, 1.0)?];
    receive_baseband(g, prev, ports)
}

fn receive_baseband(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    ports: &[&Port],
) -> anyhow::Result<Received> {
    let symbols = prepare_rx(g, input)?;
    ax25::receive(
        g,
        symbols,
        RX_RATE,
        ModemKind::Bell202.baud(),
        ports,
        |port| match &port.1 {
            Modem::Bell202(timing) => timing,
            _ => unreachable!("Bell 202 port group"),
        },
        |_, bits| Ok(bits),
    )
}
