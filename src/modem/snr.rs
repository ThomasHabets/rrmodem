//! Packet-local measurements. RustRadio carries tags through symbol recovery
//! and retains only tags on the data bytes of accepted HDLC frames.
use std::collections::VecDeque;
use std::f64::consts::TAU;

use rustradio::block::{Block, BlockRet};
use rustradio::graph::GraphBuildExt;
use rustradio::mtgraph::MTGraph;
use rustradio::stream::{self, ReadStream, Tag, TagValue, WriteStream};
use rustradio::{Float, Sample, rustradio_macros};

use crate::config::Bell103Tones;

const SIGNAL: &str = "rrmodem:audio_signal";
const NOISE: &str = "rrmodem:audio_noise";
const M2: &str = "rrmodem:iq_m2";
const M4: &str = "rrmodem:iq_m4";

#[derive(rustradio_macros::Block)]
#[rustradio(bound = "T: Sample", bound = "F: Fn(&[T]) -> [f64; 2] + Send")]
struct PacketSnr<T, F> {
    #[rustradio(in)]
    src: ReadStream<T>,
    #[rustradio(out, sample_rate = "self.src.sample_rate()")]
    dst: WriteStream<T>,
    length: usize,
    delay: usize,
    keys: [&'static str; 2],
    estimate: F,
    partial: Vec<T>,
    pending: VecDeque<(u64, [f64; 2])>,
    pos: u64,
}

impl<T: Sample, F: Fn(&[T]) -> [f64; 2] + Send> Block for PacketSnr<T, F> {
    fn work(&mut self) -> rustradio::Result<BlockRet<'_>> {
        let input = self.src.read_buf()?;
        if input.is_empty() {
            return Ok(BlockRet::WaitForStream(&self.src, 1));
        }
        let mut output = self.dst.write_buf()?;
        if output.is_empty() {
            return Ok(BlockRet::WaitForStream(&self.dst, 1));
        }
        let n = input.len().min(output.len());
        let mut samples = &input.slice()[..n];
        output.slice()[..n].copy_from_slice(samples);
        let end = self.pos + n as u64;
        // Only copy windows split across scheduler calls.
        while !samples.is_empty() {
            let take = (self.length - self.partial.len()).min(samples.len());
            let (part, rest) = samples.split_at(take);
            samples = rest;
            let window = if take == self.length {
                part
            } else {
                self.partial.extend_from_slice(part);
                if self.partial.len() < self.length {
                    break;
                }
                &self.partial
            };
            let last = end - samples.len() as u64 - 1;
            self.pending
                .push_back((last + self.delay as u64, (self.estimate)(window)));
            self.partial.clear();
        }
        let mut tags = input.consume(n);
        let inherited = !tags.is_empty();
        while let Some((at, values)) = self.pending.pop_front_if(|(at, _)| *at < end) {
            for (key, value) in self.keys.into_iter().zip(values) {
                // Preserve f64 precision when subtracting nearly equal moments.
                tags.push(Tag::new(
                    (at - self.pos) as usize,
                    key,
                    TagValue::U64(value.to_bits()),
                ));
            }
        }
        if inherited {
            tags.sort_by_key(Tag::pos);
        }
        self.pos = end;
        output.produce(n, tags);
        Ok(BlockRet::Again)
    }
}

/// Pass samples through unchanged. Tag the last sample of each eight-symbol
/// window, shifted by the downstream detector's latency. The window clock
/// need not be synchronized to either the symbol clock or graph buffers.
fn measure<T: Sample>(
    g: &mut MTGraph,
    input: ReadStream<T>,
    length: usize,
    delay: usize,
    keys: [&'static str; 2],
    estimate: impl Fn(&[T]) -> [f64; 2] + Send + 'static,
) -> rustradio::Result<ReadStream<T>> {
    let (dst, output) = stream::new_stream()?;
    let block = PacketSnr {
        src: input,
        dst,
        length,
        delay,
        keys,
        estimate,
        partial: Vec::with_capacity(length),
        pending: VecDeque::new(),
        pos: 0,
    }
    .with_output_metadata();
    g.add(block);
    Ok(output)
}

/// Measure channel I/Q immediately before the FM discriminator.
#[cfg(any(feature = "soapysdr", test))]
pub(super) fn iq(
    g: &mut MTGraph,
    input: ReadStream<rustradio::Complex>,
    baud: usize,
    delay: usize,
) -> rustradio::Result<ReadStream<rustradio::Complex>> {
    measure(
        g,
        input,
        8 * super::RX_RATE / baud,
        delay,
        [M2, M4],
        iq_moments,
    )
}

#[cfg(any(feature = "soapysdr", test))]
fn iq_moments(samples: &[rustradio::Complex]) -> [f64; 2] {
    let mut moments = [0.; 2];
    for x in samples {
        let power = f64::from(x.re).powi(2) + f64::from(x.im).powi(2);
        moments[0] += power;
        moments[1] += power * power;
    }
    moments.map(|sum| sum / samples.len() as f64)
}

/// Measure real audio before tone detection, or the two-level discriminator
/// waveform for G3RUH and direct FSK.
pub(super) fn audio(
    g: &mut MTGraph,
    input: ReadStream<Float>,
    rate: usize,
    baud: usize,
    delay: usize,
    tones: Option<Bell103Tones>,
) -> rustradio::Result<ReadStream<Float>> {
    let sps = rate as f64 / baud as f64;
    let fit = tones.map(|tones| ToneFit::new(rate, sps, tones));
    measure(
        g,
        input,
        (8. * sps).ceil() as usize,
        delay,
        [SIGNAL, NOISE],
        move |x| match &fit {
            Some(fit) => fit.energies(x),
            None => levels(x),
        },
    )
}

/// Fit the two signed levels independently. Within-level variance includes
/// transitions, interference and any distortion of the baseband waveform.
fn levels(x: &[Float]) -> [f64; 2] {
    let mut sums = [0.; 2];
    let mut counts = [0usize; 2];
    let mut total = 0.;
    for &sample in x {
        let i = usize::from(sample > 0.);
        sums[i] += f64::from(sample);
        counts[i] += 1;
        total += f64::from(sample).powi(2);
    }
    let signal = sums
        .into_iter()
        .zip(counts)
        .map(|(s, n)| s * s / n.max(1) as f64)
        .sum::<f64>();
    [signal, (total - signal).max(0.)]
}

struct ToneFit {
    edges: [usize; 65],
    basis: Vec<[f64; 4]>,
    projections: [[Projection; 2]; 56],
}

// Coefficients of the quadratic form for the fitted energy. A symbol
// need not span whole cycles, so sine and cosine can be correlated.
#[derive(Clone, Copy)]
struct Projection {
    sin: f64,
    cross: f64,
    cos: f64,
}

impl Projection {
    fn new(basis: &[[f64; 4]], tone: usize) -> Self {
        let (mut ss, mut cc, mut sc) = (0., 0., 0.);
        for row in basis {
            let (s, c) = (row[2 * tone], row[2 * tone + 1]);
            ss += s * s;
            cc += c * c;
            sc += s * c;
        }
        let det = ss * cc - sc * sc;
        Self {
            sin: cc / det,
            cross: -2. * sc / det,
            cos: ss / det,
        }
    }

    fn energy(self, s: f64, c: f64) -> f64 {
        self.sin * s * s + self.cross * s * c + self.cos * c * c
    }
}

impl ToneFit {
    fn new(rate: usize, sps: f64, tones: Bell103Tones) -> Self {
        // Eight candidate symbol phases, each separated by 1/8 symbol.
        let edges = std::array::from_fn(|i| (i as f64 * sps / 8.).round() as usize);
        let basis: Vec<_> = (0..edges[64])
            .map(|i| {
                let phase = TAU * i as f64 / rate as f64;
                let (ms, mc) = (phase * tones.mark).sin_cos();
                let (ss, sc) = (phase * tones.space).sin_cos();
                [ms, mc, ss, sc]
            })
            .collect();
        let projections = std::array::from_fn(|i| {
            let symbol = &basis[edges[i]..edges[i + 8]];
            std::array::from_fn(|tone| Projection::new(symbol, tone))
        });
        Self {
            edges,
            basis,
            projections,
        }
    }

    /// Accumulate both tone correlations once. Each trial symbol spans
    /// eight intervals, so subtract the running sums at its two edges.
    /// Fitting both quadratures makes the choice of phase origin arbitrary.
    fn energies(&self, x: &[Float]) -> [f64; 2] {
        let mut sums = [[0.; 5]; 65];
        for (i, edges) in self.edges.windows(2).enumerate() {
            let mut sum = sums[i];
            let range = edges[0]..edges[1];
            for (&sample, basis) in x[range.clone()].iter().zip(&self.basis[range]) {
                let v = f64::from(sample);
                for j in 0..4 {
                    sum[j] += v * basis[j];
                }
                sum[4] += v * v;
            }
            sums[i + 1] = sum;
        }
        let mut best = [0., f64::INFINITY];
        for phase in 0..8 {
            let mut signal = 0.;
            for i in (phase..56).step_by(8) {
                let [mark, space] = self.projections[i];
                let diff = |j: usize| sums[i + 8][j] - sums[i][j];
                signal += mark
                    .energy(diff(0), diff(1))
                    .max(space.energy(diff(2), diff(3)));
            }
            let total = sums[phase + 56][4] - sums[phase][4];
            let noise = (total - signal).max(0.);
            if noise < best[1] {
                best = [signal, noise];
            }
        }
        best
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Snr {
    pub iq: Option<f64>,
    pub audio: Option<f64>,
}

impl std::fmt::Display for Snr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (domain, estimate) in [("iq", self.iq), ("audio", self.audio)] {
            if let Some(db) = estimate {
                write!(f, " {domain}_snr_db={db:.1}")?;
            }
        }
        Ok(())
    }
}

fn db(signal: f64, noise: f64) -> Option<f64> {
    if !(signal > 0. && noise > 0.) {
        return None;
    }
    let value = 10. * (signal / noise).log10();
    value.is_finite().then_some(value)
}

impl Snr {
    /// Combine linear measurements from a single FCS-checked packet.
    pub(super) fn take(tags: &mut Vec<Tag>) -> Self {
        let (mut signal, mut noise, mut m2, mut m4, mut n) = (0., 0., 0., 0., 0.);
        tags.retain(|tag| {
            let TagValue::U64(bits) = tag.val() else {
                return true;
            };
            // A window ending in the first byte can include the opening flag.
            let value = f64::from_bits(*bits);
            match tag.key() {
                SIGNAL if tag.pos() > 0 => signal += value,
                NOISE if tag.pos() > 0 => noise += value,
                M2 if tag.pos() > 0 => {
                    m2 += value;
                    n += 1.;
                }
                M4 if tag.pos() > 0 => m4 += value,
                SIGNAL | NOISE | M2 | M4 => (),
                _ => return true,
            }
            false
        });
        // For constant-envelope FM plus circular Gaussian noise,
        // 2 E[|x|²]² - E[|x|⁴] is the squared signal power.
        let power = (2. * m2 * m2 - n * m4).sqrt();
        Self {
            iq: db(power, m2 - power),
            audio: db(signal, noise),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iq_with_gaussian_noise() {
        let mut state = 123u32;
        let mut uniform = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (f64::from(state) + 1.) / (f64::from(u32::MAX) + 1.)
        };
        for db in [5., 20.] {
            let mut tags = Vec::new();
            for pos in 1..101 {
                let mut samples = Vec::new();
                for _ in 0..333 {
                    // Box-Muller pair scaled to the desired total complex noise power.
                    let radius = (-uniform().ln() * 10_f64.powf(-db / 10.)).sqrt();
                    let (s, c) = (TAU * uniform()).sin_cos();
                    samples.push(rustradio::Complex::new(
                        (1. + radius * c) as Float,
                        (radius * s) as Float,
                    ));
                }
                for (key, value) in [M2, M4].into_iter().zip(iq_moments(&samples)) {
                    tags.push(Tag::new(pos, key, TagValue::U64(value.to_bits())));
                }
            }
            let estimate = Snr::take(&mut tags).iq.unwrap();
            assert!((estimate - db).abs() < 0.3, "{estimate}");
            assert!(tags.is_empty());
        }
    }

    #[test]
    fn undefined_estimates_and_unrelated_tags() {
        assert_eq!(levels(&[0.; 40]), [0., 0.]);
        let other = Tag::new(0, "packet_pos", TagValue::U64(42));
        let mut tags = vec![other.clone()];
        for (key, value) in [(M2, 0.), (M4, 0.), (SIGNAL, f64::NAN), (NOISE, 1.)] {
            tags.push(Tag::new(1, key, TagValue::U64(value.to_bits())));
        }
        let snr = Snr::take(&mut tags);
        assert!(snr.iq.is_none() && snr.audio.is_none());
        assert_eq!(tags, [other]);
    }
}
