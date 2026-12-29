//! Capture dispatched TX and decoded RX AX.25 packets before KISS framing.
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use super::Port;

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Rx(super::snr::Snr),
    Tx,
}

impl Direction {
    fn metadata(self) -> (&'static str, u32) {
        match self {
            Self::Rx(_) => ("rx", 1),
            Self::Tx => ("tx", 2),
        }
    }
}

#[derive(Clone)]
pub(super) struct Capture(Arc<Inner>);

struct Inner {
    path: PathBuf,
    ports: [String; 16],
    writer: Mutex<Option<Box<dyn Write + Send>>>,
}

impl Capture {
    pub(super) fn create(path: &Path, ports: &[Port]) -> Result<Self> {
        let file = File::create_new(path)
            .with_context(|| format!("creating packet capture {}", path.display()))?;
        Self::new(path, ports, file)
            .with_context(|| format!("writing packet capture headers {}", path.display()))
    }

    fn new(
        path: &Path,
        ports: &[Port],
        mut writer: impl Write + Send + 'static,
    ) -> io::Result<Self> {
        // Section header, pcapng 1.0 with unspecified section length.
        write_block(&mut writer, 0x0a0d0d0a, |block| {
            u32_bytes(block, 0x1a2b3c4d);
            block.extend(1u16.to_le_bytes());
            block.extend(0u16.to_le_bytes());
            block.extend((-1i64).to_le_bytes());
        })?;
        // LINKTYPE_AX25, unlimited snapshot length and default microsecond timestamps.
        write_block(&mut writer, 1, |block| {
            block.extend(3u16.to_le_bytes());
            block.extend(0u16.to_le_bytes());
            u32_bytes(block, 0);
        })?;

        let mut comments = [const { String::new() }; 16];
        for (port, modem) in ports {
            let kind = modem.kind().name();
            let mut comment = format!("kiss_port={port} modem={kind}");
            if let Some(tones) = modem.tones() {
                use std::fmt::Write as _;
                write!(comment, " mark_hz={} space_hz={}", tones.mark, tones.space)
                    .expect("formatting into a String");
            }
            comments[usize::from(*port)] = comment;
        }
        Ok(Self(Arc::new(Inner {
            path: path.to_owned(),
            ports: comments,
            writer: Mutex::new(Some(Box::new(writer))),
        })))
    }

    pub(super) fn record(&self, direction: Direction, port: usize, packet: &[u8]) {
        let mut writer = self
            .0
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(file) = writer.as_mut() else {
            return;
        };
        let (label, flags) = direction.metadata();
        let mut comment = format!("direction={label} {}", self.0.ports[port]);
        if let Direction::Rx(snr) = direction {
            use std::fmt::Write as _;
            write!(comment, "{snr}").expect("formatting into a String");
        }
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let micros = u64::try_from(timestamp.as_micros()).unwrap_or(u64::MAX);
        // KISS and HDLC limit packets to much less than the u32 pcapng field size.
        let len = packet.len() as u32;
        if let Err(error) = write_block(file, 6, |block| {
            u32_bytes(block, 0); // Interface ID.
            u32_bytes(block, (micros >> 32) as u32);
            u32_bytes(block, micros as u32);
            u32_bytes(block, len);
            u32_bytes(block, len);
            padded(block, packet);
            option(block, 1, comment.as_bytes());
            option(block, 2, &flags.to_le_bytes());
            option(block, 0, &[]);
        }) {
            *writer = None;
            log::error!(
                "Disabling packet capture {}: {error}",
                self.0.path.display()
            );
        }
    }
}

fn u32_bytes(block: &mut Vec<u8>, value: u32) {
    block.extend(value.to_le_bytes());
}

fn padded(block: &mut Vec<u8>, bytes: &[u8]) {
    block.extend_from_slice(bytes);
    block.resize(block.len().next_multiple_of(4), 0);
}

fn option(block: &mut Vec<u8>, code: u16, value: &[u8]) {
    block.extend(code.to_le_bytes());
    block.extend((value.len() as u16).to_le_bytes());
    padded(block, value);
}

fn write_block(
    writer: &mut impl Write,
    kind: u32,
    body: impl FnOnce(&mut Vec<u8>),
) -> io::Result<()> {
    let mut block = Vec::new();
    u32_bytes(&mut block, kind);
    u32_bytes(&mut block, 0);
    body(&mut block);
    let len = (block.len() + 4) as u32;
    block[4..8].copy_from_slice(&len.to_le_bytes());
    u32_bytes(&mut block, len);
    writer.write_all(&block)
}

#[cfg(test)]
pub(super) mod tests {
    use rustradio::Float;
    use rustradio::blocks::{VectorSink, VectorSource};
    use rustradio::graph::{GraphBuildExt, GraphRunner};
    use rustradio::mtgraph::MTGraph;

    use super::*;
    use crate::config::{Bell103Tones, Modem, SymbolTiming};
    use crate::modem::{audio_backend, receive, tx};

    // A 15-byte AX.25 UA. The odd length also exercises packet padding.
    const PACKET: [u8; 15] = [
        0x9a, 0x60, 0xa8, 0x90, 0x86, 0x40, 0x6c, 0x8e, 0x84, 0x6e, 0x86, 0x92, 0xa0, 0xef, 0x73,
    ];

    fn transmit(capture: &Capture, ports: &[Port]) -> Result<Vec<Float>> {
        let wire = [&[0xc0, 0x20], PACKET.as_slice(), &[0xc0]].concat();
        let mut graph = MTGraph::new();
        let (source, wire) = VectorSource::new(wire)?;
        graph.add(source);
        let packets = tx::packets(&mut graph, wire);
        let samples = tx::transmit(
            &mut graph,
            packets,
            ports,
            48000,
            audio_backend,
            Some(capture),
        )?;
        let sink = VectorSink::new(samples, 48000);
        let hook = sink.hook();
        graph.add(sink);
        graph.run()?;
        let samples = hook.data().samples().to_vec();
        assert!(!samples.is_empty());
        Ok(samples)
    }

    fn u32_at(bytes: &[u8], pos: usize) -> u32 {
        u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap())
    }

    fn blocks(mut bytes: &[u8]) -> Vec<(u32, &[u8])> {
        let mut blocks = Vec::new();
        while !bytes.is_empty() {
            let len = u32_at(bytes, 4) as usize;
            assert!(len >= 12 && len.is_multiple_of(4));
            assert_eq!(u32_at(bytes, len - 4) as usize, len);
            blocks.push((u32_at(bytes, 0), &bytes[8..len - 4]));
            bytes = &bytes[len..];
        }
        blocks
    }

    pub(in crate::modem) fn comments(bytes: &[u8]) -> Vec<&str> {
        blocks(bytes)
            .into_iter()
            .filter(|(kind, _)| *kind == 6)
            .map(|(_, body)| {
                let offset = 20 + (u32_at(body, 12) as usize).next_multiple_of(4);
                assert_eq!(&body[offset..offset + 2], &1u16.to_le_bytes());
                let len =
                    u16::from_le_bytes(body[offset + 2..offset + 4].try_into().unwrap()) as usize;
                std::str::from_utf8(&body[offset + 4..offset + 4 + len]).unwrap()
            })
            .collect()
    }

    fn check_packet(body: &[u8], direction: u32) -> &str {
        assert_eq!(u32_at(body, 0), 0);
        let micros = (u64::from(u32_at(body, 4)) << 32) | u64::from(u32_at(body, 8));
        assert!(micros > 0);
        assert_eq!(u32_at(body, 12) as usize, PACKET.len());
        assert_eq!(u32_at(body, 16) as usize, PACKET.len());
        assert_eq!(body[20..35], PACKET);
        assert_eq!(body[35], 0);
        assert_eq!(&body[36..38], &1u16.to_le_bytes());
        let len = u16::from_le_bytes(body[38..40].try_into().unwrap()) as usize;
        let end = 40 + len;
        let padded_end = end.next_multiple_of(4);
        assert!(body[end..padded_end].iter().all(|byte| *byte == 0));
        assert_eq!(&body[padded_end..padded_end + 4], &[2, 0, 4, 0]);
        assert_eq!(u32_at(body, padded_end + 4), direction);
        assert_eq!(&body[padded_end + 8..], &[0; 4]);
        std::str::from_utf8(&body[40..end]).unwrap()
    }

    #[test]
    fn packet_capture_records_tx_and_rx_across_graphs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("packets.pcapng");
        let ports = [
            (0, Modem::default()),
            (2, Modem::default()),
            (
                3,
                Modem::Bell103(
                    SymbolTiming::default(),
                    Bell103Tones {
                        mark: 1270.0,
                        space: 1070.0,
                    },
                ),
            ),
            (
                4,
                Modem::Bell103(
                    SymbolTiming::default(),
                    Bell103Tones {
                        mark: 1070.0,
                        space: 1270.0,
                    },
                ),
            ),
        ];
        let capture = Capture::create(&path, &ports)?;
        assert!(Capture::create(&path, &ports).is_err());
        let mut samples = transmit(&capture, &ports)?;
        // Give both ports a measurable residual. An ideal tone can fit
        // exactly, leaving zero noise power and an undefined SNR.
        for sample in samples.iter_mut().step_by(2) {
            *sample += 0.001;
        }
        samples.resize(samples.len() + 24000, 0.0);
        let mut graph = MTGraph::new();
        let (source, samples) = VectorSource::new(samples)?;
        graph.add(source);
        let bytes = receive(
            &mut graph,
            samples,
            48000,
            None,
            &ports[..2],
            audio_backend,
            Some(&capture),
        )?;
        let sink = VectorSink::new(bytes, 128);
        let hook = sink.hook();
        graph.add(sink);
        graph.run()?;
        assert_eq!(hook.data().samples().len(), 2 * (PACKET.len() + 3));

        capture.record(Direction::Tx, 3, &PACKET);
        capture.record(Direction::Tx, 4, &PACKET);
        drop(capture);
        let bytes = std::fs::read(path)?;
        let blocks = blocks(&bytes);
        assert_eq!(
            blocks.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [0x0a0d0d0a, 1, 6, 6, 6, 6, 6]
        );
        assert_eq!(u32_at(blocks[0].1, 0), 0x1a2b3c4d);
        assert_eq!(u32_at(blocks[1].1, 0), 3);
        assert_eq!(
            check_packet(blocks[2].1, 2),
            "direction=tx kiss_port=2 modem=bell202"
        );
        let mut rx = [check_packet(blocks[3].1, 1), check_packet(blocks[4].1, 1)];
        rx.sort_unstable();
        let values = rx.map(|comment| comment.split_once(" audio_snr_db=").unwrap());
        assert_eq!(
            values.map(|(prefix, _)| prefix),
            [
                "direction=rx kiss_port=0 modem=bell202",
                "direction=rx kiss_port=2 modem=bell202"
            ]
        );
        assert_eq!(values[0].1, values[1].1);
        assert!(values[0].1.parse::<f64>()?.is_finite());
        assert_eq!(
            check_packet(blocks[5].1, 2),
            "direction=tx kiss_port=3 modem=bell103 mark_hz=1270 space_hz=1070"
        );
        assert_eq!(
            check_packet(blocks[6].1, 2),
            "direction=tx kiss_port=4 modem=bell103 mark_hz=1070 space_hz=1270"
        );
        Ok(())
    }

    #[test]
    fn packet_capture_write_failure_leaves_transmit_running() -> Result<()> {
        struct FailAfterHeaders(usize);
        impl Write for FailAfterHeaders {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("injected write failure"));
                }
                self.0 -= 1;
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let ports = [(2, Modem::default())];
        let capture = Capture::new(Path::new("test.pcapng"), &ports, FailAfterHeaders(2))?;
        let first = transmit(&capture, &ports)?;
        assert!(capture.0.writer.lock().unwrap().is_none());
        assert_eq!(transmit(&capture, &ports)?, first);
        Ok(())
    }
}
