//! AX.25 framing and symbol recovery shared by the AX.25 modulations.
//!
//! Technically this is perhaps more shared stuff between bell202, g3ruh, and
//! bell103, as used with amateur packet radio.
use rustradio::Float;
use rustradio::blockchain;
use rustradio::blocks::{
    BinarySlicer, FcsAdder, HdlcDeframer, HdlcFramer, NrziDecode, SymbolSync, Tee,
};
use rustradio::graph::GraphBuildExt;
use rustradio::mtgraph::MTGraph;
use rustradio::stream::{NCReadStream, ReadStream};

use super::{Port, Received};
use crate::config::SymbolTiming;

/// Take one AX.25 packet per byte vector, without KISS framing or FCS.
/// Add the FCS and return a vector of HDLC bits per packet, one bit per
/// byte, including flags and stuffed zeros, before NRZI encoding.
pub(super) fn frame(g: &mut MTGraph, prev: NCReadStream<Vec<u8>>) -> NCReadStream<Vec<u8>> {
    let prev = blockchain![g, prev, FcsAdder::new(prev), HdlcFramer::new(prev)];
    prev
}

/// The signed NRZI waveform arrives at `rate` samples per second. Clock
/// recovery selects one sample per symbol at `baud` symbols per second.
/// After slicing and NRZI decoding, `decode` receives one hard bit per byte
/// and must return HDLC bits (G3RUH needs descrambling here).
/// Each port gets FCS-checked AX.25 packets with flags, stuffing and FCS removed.
pub(super) fn receive(
    g: &mut MTGraph,
    mut symbols: ReadStream<Float>,
    rate: usize,
    baud: usize,
    ports: &[&Port],
    timing: impl Fn(&Port) -> &SymbolTiming,
    decode: impl Fn(&mut MTGraph, ReadStream<u8>) -> rustradio::Result<ReadStream<u8>>,
) -> anyhow::Result<Received> {
    let (last, others) = ports.split_last().expect("nonempty modem group");
    let mut out = Vec::with_capacity(ports.len());
    let build = |g: &mut MTGraph, prev: ReadStream<Float>, port: &Port| -> rustradio::Result<_> {
        let prev = prev.with_name(format!(
            "rx/{}/port-{}/symbol-samples",
            port.1.kind().name(),
            port.0
        ));
        let settings = timing(port);
        let prev = blockchain![
            g,
            prev,
            SymbolSync::new(
                prev,
                rate as Float / baud as Float,
                settings.symbol_max_deviation,
                Box::new(rustradio::symbol_sync::TedZeroCrossing::new()),
                Box::new(rustradio::iir_filter::IirFilter::new(
                    settings.symbol_taps.as_slice()
                )?)
            )?,
            BinarySlicer::new(prev)?,
            NrziDecode::new(prev)?,
        ];
        let prev = decode(g, prev)?;
        let packets = blockchain![g, prev, HdlcDeframer::new(prev, 10, 1500)];
        Ok((port.0, packets))
    };
    for port in others {
        let (tee, branch, rest) = Tee::new(symbols)?;
        g.add(tee);
        out.push(build(g, branch, port)?);
        symbols = rest.with_name(format!(
            "rx/{}/symbols/after-port-{}",
            port.1.kind().name(),
            port.0
        ));
    }
    out.push(build(g, symbols, last)?);
    Ok(out)
}
