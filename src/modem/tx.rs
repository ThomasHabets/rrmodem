use rustradio::block::{Block, BlockEOF, BlockName, BlockRet};
use rustradio::blockchain;
use rustradio::blocks::{KissDecode, KissFrame, NCMap, NrziEncode, PduToStream, RationalResampler};
use rustradio::graph::GraphBuildExt;
use rustradio::mtgraph::MTGraph;
use rustradio::stream::{
    NCReadStream, NCWriteStream, ReadStream, StreamWait, Tag, TagValue, new_nocopy_stream,
};
use rustradio::{Result, Sample};

use super::packet_capture::{Capture, Direction};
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

#[cfg(any(feature = "soapysdr", test))]
pub(super) use rustradio::pdu_to_stream::TAG_START as BURST_LENGTH;

/// Route KISS payloads to persistent modulators and stream complete
/// device-rate audio or I/Q bursts from whichever branch is ready.
pub(super) fn transmit<T: Sample>(
    g: &mut MTGraph,
    input: NCReadStream<Vec<u8>>,
    ports: &[Port],
    rate: usize,
    backend: impl Fn(ModemKind) -> &'static Backend<T>,
    capture: Option<&Capture>,
) -> Result<ReadStream<T>> {
    let mut outputs = Vec::new();
    let mut inputs = Vec::new();
    let mut routes = [None; 16];
    for (kind, group) in port_groups(ports) {
        for (port, _) in &group {
            routes[usize::from(*port)] = Some(outputs.len());
        }
        let (packets, reader) = new_nocopy_stream();
        let (port, settings) = group[0];
        let name = format!("tx/{}/port-{port}", kind.name());
        let reader = reader.with_name(format!("{name}/packets"));
        let bursts = (backend(kind).tx)(g, reader, rate, settings)?;
        inputs.push(bursts.with_name(format!("{name}/waveform-bursts")));
        outputs.push(packets);
    }
    g.add(DispatchPackets {
        routes,
        input,
        outputs,
        pending: None,
        capture: capture.cloned(),
    });
    let (output, bursts) = new_nocopy_stream();
    let bursts = bursts.with_name("tx/merged-waveform-bursts");
    g.add(MergeBursts {
        inputs,
        output,
        next: 0,
    });
    let samples = blockchain![g, bursts, PduToStream::new(bursts)?];
    Ok(samples.with_name("tx/device-samples"))
}

/// Route KISS payloads by port and hold one packet when its branch is full.
struct DispatchPackets {
    routes: [Option<usize>; 16],
    input: NCReadStream<Vec<u8>>,
    outputs: Vec<NCWriteStream<Vec<u8>>>,
    pending: Option<(usize, Vec<u8>)>,
    capture: Option<Capture>,
}

impl BlockName for DispatchPackets {
    fn block_name(&self) -> &'static str {
        "DispatchModemPackets"
    }

    fn input_stream_ids(&self) -> Vec<usize> {
        vec![self.input.id()]
    }

    fn output_stream_ids(&self) -> Vec<usize> {
        self.outputs.iter().map(NCWriteStream::id).collect()
    }
}

impl BlockEOF for DispatchPackets {
    fn eof(&mut self) -> bool {
        self.pending.is_none() && self.input.eof()
    }
}

impl Block for DispatchPackets {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        let (port, packet) = match self.pending.take() {
            Some(pending) => pending,
            None => {
                let Some((packet, tags)) = self.input.pop() else {
                    return Ok(BlockRet::WaitForStream(&self.input, 1));
                };
                let Some(port) = port(&tags) else {
                    return Ok(BlockRet::Again);
                };
                (port, packet)
            }
        };
        let Some(index) = self.routes[port] else {
            return Ok(BlockRet::Again);
        };
        let output = &self.outputs[index];
        if output.closed() {
            return Err(rustradio::Error::msg(
                "modulator closed before accepting a packet",
            ));
        }
        if output.remaining() == 0 {
            self.pending = Some((port, packet));
            return Ok(BlockRet::WaitForStream(output, 1));
        }
        if let Some(capture) = &self.capture {
            capture.record(Direction::Tx, port, &packet);
        }
        output.push(packet, []);
        Ok(BlockRet::Again)
    }
}

/// Forward complete waveform vectors, polling ready branches round-robin.
struct MergeBursts<T: Sample> {
    inputs: Vec<NCReadStream<Vec<T>>>,
    output: NCWriteStream<Vec<T>>,
    next: usize,
}

impl<T: Sample> BlockName for MergeBursts<T> {
    fn block_name(&self) -> &'static str {
        "MergeModemBursts"
    }

    fn input_stream_ids(&self) -> Vec<usize> {
        self.inputs.iter().map(NCReadStream::id).collect()
    }

    fn output_stream_ids(&self) -> Vec<usize> {
        vec![self.output.id()]
    }
}

impl<T: Sample> BlockEOF for MergeBursts<T> {
    fn eof(&mut self) -> bool {
        self.inputs.iter().all(NCReadStream::eof)
    }
}

impl<T: Sample> Block for MergeBursts<T> {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        if self.output.remaining() == 0 {
            return Ok(BlockRet::WaitForStream(&self.output, 1));
        }
        for offset in 0..self.inputs.len() {
            let index = (self.next + offset) % self.inputs.len();
            if let Some((samples, _)) = self.inputs[index].pop() {
                self.output.push(samples, []);
                self.next = (index + 1) % self.inputs.len();
                return Ok(BlockRet::Again);
            }
        }
        if self.eof() {
            Ok(BlockRet::EOF)
        } else if let [input] = self.inputs.as_slice() {
            Ok(BlockRet::WaitForStream(input, 1))
        } else {
            // Waiting on one branch would hide ready bursts on the others.
            Ok(BlockRet::Pending)
        }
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

    fn port_tag(port: u64) -> [Tag; 1] {
        [Tag::new(0, "KissDecode:port", TagValue::U64(port))]
    }

    #[test]
    fn dispatcher_respects_backpressure_and_drains_pending_packet() -> Result<()> {
        let (incoming, input) = new_nocopy_stream();
        let (branch, packets) = new_nocopy_stream();
        while branch.remaining() != 0 {
            branch.push(vec![1], []);
        }
        incoming.push(vec![2], port_tag(0));
        incoming.push(vec![3], port_tag(1));
        drop(incoming);

        let mut routes = [None; 16];
        routes[0] = Some(0);
        let mut dispatcher = DispatchPackets {
            routes,
            input,
            outputs: vec![branch],
            pending: None,
            capture: None,
        };
        assert!(matches!(dispatcher.work()?, BlockRet::WaitForStream(_, 1)));
        assert!(!dispatcher.eof());
        assert_eq!(packets.pop().unwrap().0, [1]);
        assert!(matches!(dispatcher.work()?, BlockRet::Again));
        assert!(matches!(dispatcher.work()?, BlockRet::Again));
        assert!(dispatcher.eof());
        drop(dispatcher);

        let mut last = Vec::new();
        while let Some((packet, _)) = packets.pop() {
            last = packet;
        }
        assert_eq!(last, [2]);
        assert!(packets.eof());
        Ok(())
    }

    #[test]
    fn ready_burst_passes_waiting_branch_and_keeps_its_samples_together() -> Result<()> {
        let (slow, slow_input) = new_nocopy_stream();
        let (fast, fast_input) = new_nocopy_stream();
        let (output, waveforms) = new_nocopy_stream();
        let mut merger = MergeBursts {
            inputs: vec![slow_input, fast_input],
            output,
            next: 0,
        };
        let (mut flatten, samples) = PduToStream::new(waveforms)?;
        let capacity = samples.capacity();

        assert!(matches!(merger.work()?, BlockRet::Pending));
        fast.push(vec![2u8; capacity + 1], []);
        drop(fast);
        assert!(matches!(merger.work()?, BlockRet::Again));
        flatten.work()?;
        let first = samples.read_buf()?;
        assert_eq!(first.len(), capacity);
        assert!(first.iter().all(|&sample| sample == 2));
        let starts: Vec<_> = first
            .tags()
            .filter(|tag| tag.key() == BURST_LENGTH)
            .collect();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].pos(), 0);
        assert_eq!(starts[0].val(), &TagValue::U64((capacity + 1) as u64));
        first.consume_discard_tags(capacity);
        assert!(!merger.eof());

        slow.push(vec![1, 1], []);
        drop(slow);
        assert!(matches!(merger.work()?, BlockRet::Again));
        assert!(merger.eof());
        drop(merger);
        assert!(!flatten.eof());
        flatten.work()?;
        let tail = samples.read_buf()?;
        assert_eq!(tail.slice(), &[2, 1, 1]);
        let starts: Vec<_> = tail
            .tags()
            .filter(|tag| tag.key() == BURST_LENGTH)
            .collect();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].pos(), 1);
        assert_eq!(starts[0].val(), &TagValue::U64(2));
        tail.consume_discard_tags(3);
        assert!(flatten.eof());
        Ok(())
    }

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
