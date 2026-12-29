//! Coherent sequence detection for continuous-phase Bell 202.
//!
//! Run a Viterbi detector at each candidate symbol boundary. A short
//! history lets later samples resolve ambiguous tones without waiting for
//! the end of a packet. Emit the winning waveform at the input rate so
//! each port can still run its configured symbol synchronizer.
use std::f32::consts::TAU;

use rustradio::stream::{self, ReadStream, WriteStream};
use rustradio::{Complex, Float, Result, rustradio_macros};

pub(super) const RATE: usize = 48_000;
const SPS: usize = RATE / 1200;
const OFFSETS: usize = 8;
const PHASES: usize = 12;
pub(super) const MIN_RATE: usize = 2200 * PHASES;
// Discount older scores so the best timing can change as the clocks drift.
// The effective history is about 25 symbols. Decide after 16 symbols.
const DECAY: Float = 0.96;
const DELAY: usize = 16;
// advance() scores the preceding symbol and decisions begin in the next buffer.
pub(super) const LATENCY: usize = (DELAY + 2) * SPS;

#[derive(Clone, Copy, Default)]
struct Path {
    score: Float,
    bits: u32,
}

#[derive(rustradio_macros::Block)]
#[rustradio(sync)]
pub(super) struct Detector {
    #[rustradio(in)]
    src: ReadStream<Float>,
    #[rustradio(out)]
    dst: WriteStream<Float>,

    last: Float,
    samples: [Float; 2 * SPS],
    pos: usize,
    tones: [[Complex; SPS]; 2],
    phases: [Complex; PHASES],
    paths: [[Path; PHASES]; OFFSETS],
    bits: u32,
    boundary: usize,
}

impl Detector {
    /// Take mono Bell 202 audio at `RATE` and emit delayed tone decisions
    /// at the same rate (−1 for 1200 Hz, +1 for 2200 Hz).
    pub(super) fn new(src: ReadStream<Float>) -> Result<(Self, ReadStream<Float>)> {
        let (dst, out) = stream::new_stream()?;
        let block = Self {
            src,
            dst,
            last: 0.,
            samples: [0.; 2 * SPS],
            pos: 0,
            tones: [1200., 2200.].map(|freq| {
                std::array::from_fn(|i| {
                    Complex::from_polar(1., -TAU * freq * i as Float / RATE as Float)
                })
            }),
            phases: std::array::from_fn(|i| {
                Complex::from_polar(1., TAU * i as Float / PHASES as Float)
            }),
            paths: [[Path::default(); PHASES]; OFFSETS],
            bits: 0,
            boundary: 0,
        }
        .with_output_metadata();
        Ok((block, out))
    }

    /// Consume one audio sample and emit one sample of the delayed NRZI waveform.
    fn process_sync(&mut self, x: Float) -> Float {
        // First difference counters FM receiver de-emphasis.
        self.samples[SPS + self.pos] = x - self.last;
        self.last = x;
        // Before the selected boundary we are still in the preceding bit.
        let bit = (self.bits >> usize::from(self.pos < self.boundary)) & 1;
        self.pos += 1;
        if self.pos == SPS {
            self.advance();
            self.samples.copy_within(SPS.., 0);
            self.pos = 0;
        }
        if bit == 0 { -1. } else { 1. }
    }

    fn advance(&mut self) {
        let mut best = Float::NEG_INFINITY;
        for (offset, paths) in self.paths.iter_mut().enumerate() {
            let start = offset * SPS / OFFSETS;
            let samples = &self.samples[start..start + SPS];
            let [low, high] = self.tones.each_ref().map(|tone| {
                samples
                    .iter()
                    .zip(tone)
                    .map(|(&x, &t)| t * x)
                    .sum::<Complex>()
            });
            // At 1200 baud, 1200 Hz makes one full turn and 2200 Hz
            // falls one sixth of a turn short of two. Keep the best
            // incoming path for each possible ending phase.
            let prev = *paths;
            for (i, path) in paths.iter_mut().enumerate() {
                let j = (i + PHASES - PHASES / 6) % PHASES;
                let low_score = prev[i].score * DECAY + (low * self.phases[i]).re;
                let high_score = prev[j].score * DECAY + (high * self.phases[j]).re;
                *path = if low_score > high_score {
                    Path {
                        score: low_score,
                        bits: prev[i].bits << 1,
                    }
                } else {
                    Path {
                        score: high_score,
                        bits: prev[j].bits << 1 | 1,
                    }
                };
                if path.score > best {
                    best = path.score;
                    self.bits = path.bits >> DELAY;
                    self.boundary = start;
                }
            }
        }
    }
}
