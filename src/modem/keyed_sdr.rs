//! Transmit complete tagged I/Q bursts while an external radio is keyed.
use std::time::{Duration, Instant};

use rustradio::block::{Block, BlockEOF, BlockMetadata, BlockRet};
use rustradio::graph::CancellationToken;
use rustradio::stream::{ReadStream, TagValue};
use rustradio::{Complex, Error, Result};
use soapysdr::{Device, Direction, ErrorCode, TxStream};

use super::{busy::Transmit, rigctld::Rigctld, tx::BURST_LENGTH};
use crate::DEFAULT_IQ_SAMPLE_RATE;
use crate::config::{Rigctld as RigConfig, Sdr};

const IO_TIMEOUT_US: i64 = 10_000;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
// SoapySDR stream status flags from Constants.h.
const END_BURST: i32 = 1 << 1;
const END_ABRUPT: i32 = 1 << 3;

/// Tracks the remaining samples and progress deadline while sending, then
/// the deadline for the driver’s burst-completion report.
#[derive(Clone, Copy)]
enum State {
    Idle,
    Sending(usize, Instant),
    Draining(Instant),
}

/// Radio operations needed by the burst state machine, also used by the test double.
trait BurstIo: Send {
    fn set_ptt(&mut self, enabled: bool) -> Result<()>;
    fn write(&mut self, samples: &[Complex], end: bool) -> Result<usize>;
    fn completed(&mut self) -> Result<bool>;
}
/// Owns the live `SoapySDR` stream and the rigctld connection that keys it.
pub(super) struct Radio {
    stream: TxStream<Complex>,
    rig: Rigctld,
}
/// Consumes the mux’s tagged I/Q bursts and holds PTT through each burst and tail.
pub(super) struct Sink<I = Radio> {
    input: ReadStream<Complex>,
    io: I,
    lead: Duration,
    tail: Duration,
    transmit: Option<Transmit>,
    state: State,
    cancel: CancellationToken,
}

impl Sink<Radio> {
    /// Take complex I/Q at the configured SDR rate. Each burst starts
    /// with a `BURST_LENGTH` tag giving its total number of samples.
    pub(super) fn new(
        device: &Device,
        config: &Sdr,
        input: ReadStream<Complex>,
        rig: &RigConfig,
        transmit: Option<Transmit>,
        cancel: CancellationToken,
    ) -> anyhow::Result<Self> {
        let direction = Direction::Tx;
        device.set_frequency(direction, 0, config.frequency_hz, ())?;
        device.set_sample_rate(
            direction,
            0,
            f64::from(config.sample_rate_hz.unwrap_or(DEFAULT_IQ_SAMPLE_RATE)),
        )?;
        let gain = device.gain_range(direction, 0)?;
        device.set_gain(
            direction,
            0,
            gain.minimum + config.output_gain.unwrap_or(0.0) * (gain.maximum - gain.minimum),
        )?;
        let rig_connection = Rigctld::connect(&rig.address)?;
        let mut stream = device.tx_stream(&[0])?;
        stream.activate(None)?;
        Ok(Self {
            input,
            io: Radio {
                stream,
                rig: rig_connection,
            },
            cancel,
            lead: Duration::from_millis(rig.ptt_delay_ms.unwrap_or(100)),
            tail: Duration::from_millis(rig.ptt_tail_ms.unwrap_or(100)),
            transmit,
            state: State::Idle,
        })
    }
}

impl BurstIo for Radio {
    fn set_ptt(&mut self, enabled: bool) -> Result<()> {
        self.rig
            .set_ptt(enabled)
            .map_err(|error| Error::msg(format!("rigctld PTT: {error:#}")))
    }
    fn write(&mut self, samples: &[Complex], end: bool) -> Result<usize> {
        match self.stream.write(&[samples], None, end, IO_TIMEOUT_US) {
            Err(error) if error.code == ErrorCode::Timeout => Ok(0),
            result => Ok(result?),
        }
    }
    fn completed(&mut self) -> Result<bool> {
        let (mut channels, mut flags, mut time) = (0, 0, 0);
        match self
            .stream
            .read_status(&mut channels, &mut flags, &mut time, IO_TIMEOUT_US)
        {
            Ok(_) if flags & END_ABRUPT != 0 => {
                Err(Error::msg("SoapySDR ended the TX burst abruptly"))
            }
            Ok(_) => Ok(flags & END_BURST != 0),
            Err(error) if error.code == ErrorCode::Timeout => Ok(false),
            Err(error) => Err(Error::msg(format!(
                "waiting for SoapySDR TX burst completion: {error}"
            ))),
        }
    }
}

impl<I> BlockMetadata for Sink<I> {
    fn block_name(&self) -> &'static str {
        "RigctldSoapySdrSink"
    }

    fn input_stream_ids(&self) -> Vec<usize> {
        vec![self.input.id()]
    }

    fn output_stream_ids(&self) -> Vec<usize> {
        Vec::new()
    }
}

impl<I> BlockEOF for Sink<I> {
    fn eof(&mut self) -> bool {
        let done = matches!(self.state, State::Idle) && self.input.eof();
        if done {
            self.cancel.cancel();
        }
        done
    }
}

impl<I: BurstIo> Block for Sink<I> {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        if let State::Draining(deadline) = self.state {
            if self.io.completed()? {
                std::thread::sleep(self.tail);
                self.io.set_ptt(false)?;
                if let Some(transmit) = &self.transmit {
                    transmit.set(false);
                }
                self.state = State::Idle;
                return Ok(BlockRet::Again);
            }
            if Instant::now() >= deadline {
                return Err(Error::msg(
                    "timed out waiting for SoapySDR TX burst completion",
                ));
            }
            return Ok(BlockRet::Pending);
        }
        if matches!(self.state, State::Idle) {
            let window = self.input.read_buf()?;
            if window.is_empty() {
                return Ok(BlockRet::WaitForStream(&self.input, 1));
            }
            let remaining = window
                .tags()
                .find_map(|tag| match tag.val() {
                    TagValue::U64(len) if tag.pos() == 0 && tag.key() == BURST_LENGTH => {
                        usize::try_from(*len).ok().filter(|len| *len > 0)
                    }
                    _ => None,
                })
                .ok_or_else(|| Error::msg("missing SDR TX burst length"))?;
            drop(window);
            if let Some(transmit) = &self.transmit {
                transmit.set(true);
            }
            if let Err(error) = self.io.set_ptt(true) {
                if let Some(transmit) = &self.transmit {
                    transmit.set(false);
                }
                return Err(error);
            }
            std::thread::sleep(self.lead);
            self.state = State::Sending(remaining, Instant::now() + DRAIN_TIMEOUT);
        }
        let State::Sending(remaining, deadline) = self.state else {
            unreachable!()
        };
        let window = self.input.read_buf()?;
        if window.is_empty() {
            if self.input.eof() {
                return Err(Error::msg("SDR TX burst ended before its tagged length"));
            }
            return Ok(BlockRet::WaitForStream(&self.input, 1));
        }
        // Reserve the final sample so a partial write cannot flag an early end.
        let end = remaining == 1;
        let count = window.len().min(if end { 1 } else { remaining - 1 });
        if self.cancel.is_canceled() {
            return Ok(BlockRet::EOF);
        }
        let written = self.io.write(&window.slice()[..count], end)?;
        if written == 0 {
            if Instant::now() >= deadline {
                return Err(Error::msg("timed out submitting SoapySDR TX samples"));
            }
            return Ok(BlockRet::Pending);
        }
        window.consume_discard_tags(written);
        self.state = if written == remaining {
            State::Draining(Instant::now() + DRAIN_TIMEOUT)
        } else {
            State::Sending(remaining - written, Instant::now() + DRAIN_TIMEOUT)
        };
        Ok(BlockRet::Again)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustradio::stream::{Tag, new_stream};

    #[derive(Default)]
    struct Fake {
        events: Vec<&'static str>,
        polls: usize,
    }

    impl BurstIo for Fake {
        fn set_ptt(&mut self, enabled: bool) -> Result<()> {
            self.events.push(if enabled { "on" } else { "off" });
            Ok(())
        }

        fn write(&mut self, samples: &[Complex], end: bool) -> Result<usize> {
            assert!(!samples.is_empty());
            assert!(!end || samples.len() == 1);
            self.events.push(if end { "end" } else { "data" });
            // Accept at most one sample per call to exercise partial writes.
            Ok(1)
        }

        fn completed(&mut self) -> Result<bool> {
            self.polls += 1;
            self.events.push("status");
            Ok(self.polls.is_multiple_of(2))
        }
    }

    #[test]
    fn keys_each_burst_and_waits_for_completion_before_releasing() -> Result<()> {
        let (writer, input) = new_stream()?;
        let mut window = writer.write_buf()?;
        window.slice()[..5].fill(Complex::new(1.0, 0.0));
        window.produce(
            5,
            &[
                Tag::new(0, BURST_LENGTH, TagValue::U64(3)),
                Tag::new(3, BURST_LENGTH, TagValue::U64(2)),
            ],
        );
        drop(writer);
        let cancel = CancellationToken::new();
        let mut sink = Sink {
            input,
            io: Fake::default(),
            lead: Duration::ZERO,
            tail: Duration::ZERO,
            transmit: None,
            state: State::Idle,
            cancel: cancel.clone(),
        };
        for _ in 0..9 {
            assert!(!sink.eof());
            sink.work()?;
        }
        assert!(sink.eof());
        assert!(cancel.is_canceled());
        assert_eq!(
            sink.io.events,
            [
                "on", "data", "data", "end", "status", "status", "off", "on", "data", "end",
                "status", "status", "off",
            ]
        );
        Ok(())
    }
}
