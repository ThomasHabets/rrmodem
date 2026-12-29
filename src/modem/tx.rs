use rustradio::block::{Block, BlockEOF, BlockName, BlockRet};
use rustradio::blockchain;
use rustradio::blocks::{KissDecode, KissFrame, NCMap, NrziEncode, PduToStream, RationalResampler};
use rustradio::graph::GraphBuildExt;
use rustradio::mtgraph::MTGraph;
use rustradio::stream::{
    NCReadStream, NCWriteStream, ReadStream, Tag, TagValue, WriteStream, new_nocopy_stream,
    new_stream,
};
use rustradio::{Result, Sample};

use super::{Backend, Port, port_groups};
use crate::config::ModemKind;

#[cfg(any(feature = "soapysdr", test))]
pub(super) const IF_RATE: usize = 48000;

/// Decode escaped KISS wire bytes into data payloads, one vector per
/// packet. The port comes from the command byte and travels as a tag.
pub(super) fn packets(g: &mut MTGraph, prev: ReadStream<u8>) -> NCReadStream<Vec<u8>> {
    let prev = blockchain![g, prev, KissFrame::new(prev), KissDecode::new(prev)];
    prev
}

fn port(tags: &[rustradio::stream::Tag]) -> Option<usize> {
    use rustradio::stream::TagValue;
    tags.iter().find_map(|tag| match tag.val() {
        TagValue::U64(port) if tag.key() == "KissDecode:port" && *port < 16 => Some(*port as usize),
        _ => None,
    })
}

pub(super) const BURST_LENGTH: &str = "tx_burst_length";

/// Route port-tagged KISS payloads to the modulators in arrival order.
/// Emit device-rate audio or I/Q with a `BURST_LENGTH` sample count on
/// the first sample of each burst.
pub(super) fn serialize<T: Sample>(
    g: &mut MTGraph,
    input: NCReadStream<Vec<u8>>,
    ports: &[Port],
    rate: usize,
    backend: impl Fn(ModemKind) -> &'static Backend<T>,
) -> Result<ReadStream<T>> {
    let mut branches = Vec::new();
    let mut routes = [None; 16];
    for (kind, group) in port_groups(ports) {
        for (port, _) in &group {
            routes[usize::from(*port)] = Some(branches.len());
        }
        let (packets, reader) = new_nocopy_stream();
        let samples = (backend(kind).tx)(g, reader, rate, &group[0].1)?;
        branches.push(Branch { packets, samples });
    }
    let (output, reader) = new_stream()?;
    g.add(Serialize {
        routes,
        branches,
        input,
        output,
        active: None,
        pending: Vec::new(),
        offset: 0,
    });
    Ok(reader)
}

/// The mux’s input and output handles for one persistent transmit branch.
struct Branch<T: Sample> {
    packets: NCWriteStream<Vec<u8>>,
    samples: NCReadStream<Vec<T>>,
}

/// Dispatch one packet at a time so a faster branch cannot overtake a slower
/// one. Keep the active waveform across partial output writes.
struct Serialize<T: Sample> {
    routes: [Option<usize>; 16],
    branches: Vec<Branch<T>>,
    input: NCReadStream<Vec<u8>>,
    output: WriteStream<T>,
    active: Option<usize>,
    pending: Vec<T>,
    offset: usize,
}

impl<T: Sample> BlockName for Serialize<T> {
    fn block_name(&self) -> &'static str {
        "SerializeModemBursts"
    }

    fn input_stream_ids(&self) -> Vec<usize> {
        std::iter::once(self.input.id())
            .chain(self.branches.iter().map(|branch| branch.samples.id()))
            .collect()
    }

    fn output_stream_ids(&self) -> Vec<usize> {
        std::iter::once(self.output.id())
            .chain(self.branches.iter().map(|branch| branch.packets.id()))
            .collect()
    }
}

impl<T: Sample> BlockEOF for Serialize<T> {
    fn eof(&mut self) -> bool {
        self.active.is_none() && self.offset == self.pending.len() && self.input.eof()
    }
}

impl<T: Sample> Block for Serialize<T> {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        let mut output = self.output.write_buf()?;
        if output.is_empty() {
            return Ok(BlockRet::WaitForStream(&self.output, 1));
        }
        if self.offset == self.pending.len() {
            if let Some(index) = self.active {
                let branch = &self.branches[index];
                let Some((samples, _)) = branch.samples.pop() else {
                    if branch.samples.eof() {
                        return Err(rustradio::Error::msg(
                            "modulator closed before producing a burst",
                        ));
                    }
                    return Ok(BlockRet::WaitForStream(&branch.samples, 1));
                };
                self.pending = samples;
                self.offset = 0;
                self.active = None;
            } else {
                let Some((packet, tags)) = self.input.pop() else {
                    return Ok(BlockRet::WaitForStream(&self.input, 1));
                };
                let Some(index) = port(&tags).and_then(|port| self.routes[port]) else {
                    return Ok(BlockRet::Again);
                };
                self.branches[index].packets.push(packet, []);
                self.active = Some(index);
                return Ok(BlockRet::Again);
            }
        }
        let count = output.len().min(self.pending.len() - self.offset);
        output.slice()[..count].copy_from_slice(&self.pending[self.offset..self.offset + count]);
        let tags = if self.offset == 0 {
            vec![Tag::new(
                0,
                BURST_LENGTH,
                TagValue::U64(self.pending.len() as u64),
            )]
        } else {
            Vec::new()
        };
        output.produce(count, &tags);
        self.offset += count;
        Ok(BlockRet::Again)
    }
}

/// Convert a tagged stream to exact-length waveform PDUs. Each resampler
/// advances across packets, so count the difference between cumulative ends.
struct Rate {
    input: usize,
    output: usize,
    phase: usize,
}

impl Rate {
    fn count(&mut self, len: usize) -> usize {
        let end = self.phase + len * self.output;
        let count = end.div_ceil(self.input) - self.phase.div_ceil(self.input);
        self.phase = end % self.input;
        count
    }
}

/// Assemble samples across read windows until a tagged waveform is complete.
struct Collect<T: Sample> {
    input: ReadStream<T>,
    output: NCWriteStream<Vec<T>>,
    marker: &'static str,
    rates: Vec<Rate>,
    remaining: usize,
    samples: Vec<T>,
}

impl<T: Sample> BlockName for Collect<T> {
    fn block_name(&self) -> &'static str {
        "CollectModemBurst"
    }

    fn input_stream_ids(&self) -> Vec<usize> {
        vec![self.input.id()]
    }

    fn output_stream_ids(&self) -> Vec<usize> {
        vec![self.output.id()]
    }
}

impl<T: Sample> BlockEOF for Collect<T> {
    fn eof(&mut self) -> bool {
        self.input.eof() && self.remaining == 0
    }
}

impl<T: Sample> Block for Collect<T> {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        if self.output.remaining() == 0 {
            return Ok(BlockRet::WaitForStream(&self.output, 1));
        }
        let window = self.input.read_buf()?;
        if window.is_empty() {
            if self.remaining != 0 && self.input.eof() {
                return Err(rustradio::Error::msg(
                    "modulator produced a truncated burst",
                ));
            }
            return Ok(BlockRet::WaitForStream(&self.input, 1));
        }
        let mut start = 0;
        if self.remaining == 0 {
            let Some((pos, len)) = window.tags().find_map(|tag| match tag.val() {
                TagValue::U64(len) if tag.key() == self.marker => Some((tag.pos(), *len as usize)),
                _ => None,
            }) else {
                let len = window.len();
                window.consume_discard_tags(len);
                return Ok(BlockRet::Again);
            };
            start = pos;
            self.remaining = self.rates.iter_mut().fold(len, |len, rate| rate.count(len));
        }
        let count = self.remaining.min(window.len() - start);
        self.samples
            .extend_from_slice(&window.slice()[start..start + count]);
        window.consume_discard_tags(start + count);
        self.remaining -= count;
        if self.remaining == 0 {
            self.output.push(std::mem::take(&mut self.samples), []);
        }
        Ok(BlockRet::Again)
    }
}

/// Split audio or I/Q samples into one vector per burst. The `marker` tag
/// gives the length before the rate conversions in `ratios`. Skip padding.
pub(super) fn collect<T: Sample>(
    g: &mut MTGraph,
    input: ReadStream<T>,
    marker: &'static str,
    ratios: &[(usize, usize)],
) -> NCReadStream<Vec<T>> {
    let (output, reader) = new_nocopy_stream();
    g.add(Collect {
        input,
        output,
        marker,
        rates: ratios
            .iter()
            .map(|&(input, output)| Rate {
                input,
                output,
                phase: 0,
            })
            .collect(),
        remaining: 0,
        samples: Vec::new(),
    });
    reader
}

/// Take one bit per byte at `baud` (HDLC bits, scrambled for G3RUH).
/// NRZI-encode and repeat the 0/1 levels at `rate` samples per second.
pub(super) fn resample_symbols(
    g: &mut MTGraph,
    prev: ReadStream<u8>,
    baud: usize,
    rate: usize,
) -> Result<ReadStream<u8>> {
    Ok(blockchain![
        g,
        prev,
        NrziEncode::new(prev)?,
        RationalResampler::builder()
            .deci(baud)
            .interp(rate)
            .build(prev)?,
    ])
}

pub(super) const FILTER_LENGTH: &str = "tx_filter_length";

/// Flatten one audio or I/Q vector per burst into a sample stream for the FIR.
/// Pad each waveform to flush the FIR tail and fill the final FFT batch.
/// Tag the waveform plus its tail so the collector can discard batch padding.
pub(super) fn filter_input<T: Sample>(
    g: &mut MTGraph,
    packets: NCReadStream<Vec<T>>,
    taps: usize,
) -> Result<ReadStream<T>> {
    // RustRadio's overlap-add filter emits complete batches of this size.
    let batch = taps
        .checked_next_power_of_two()
        .and_then(|n| n.checked_mul(2))
        .and_then(|n| n.checked_sub(taps))
        .filter(|n| *n > 0)
        .ok_or_else(|| rustradio::Error::msg("invalid transmit filter size"))?;
    Ok(blockchain![
        g,
        prev,
        NCMap::new(
            packets,
            "pad_transmit_filter",
            move |mut samples: Vec<T>, _| {
                let complete = samples.len() + taps - 1;
                samples.resize(complete.div_ceil(batch) * batch, T::default());
                vec![(
                    samples,
                    vec![Tag::new(0, FILTER_LENGTH, TagValue::U64(complete as u64))],
                )]
            }
        ),
        PduToStream::new(prev)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_lengths_carry_fractional_resampler_phase() {
        let mut rate = Rate {
            input: 9600,
            output: 44100,
            phase: 0,
        };
        // Rounding each burst independently would add one sample to the second.
        assert_eq!(rate.count(401), 1843);
        assert_eq!(rate.count(401), 1842);
        assert_eq!(rate.count(401), 1842);
    }
}
