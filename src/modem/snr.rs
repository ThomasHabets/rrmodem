//! Packet-local measurements. RustRadio carries tags through symbol recovery
//! and retains only tags on the data bytes of accepted HDLC frames.
use std::collections::VecDeque;
use std::f64::consts::TAU;

use rustradio::blocks::Map;
use rustradio::graph::GraphBuildExt;
use rustradio::mtgraph::MTGraph;
use rustradio::stream::{ReadStream, Tag, TagValue};
use rustradio::{Float, Sample};

use crate::config::Bell103Tones;

const SIGNAL: &str = "rrmodem:audio_signal";
const NOISE: &str = "rrmodem:audio_noise";
const M2: &str = "rrmodem:iq_m2";
const M4: &str = "rrmodem:iq_m4";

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
    let mut window = Vec::with_capacity(length);
    let mut pending = VecDeque::new();
    let mut pos = 0u64;
    let (block, output) = Map::new(input, "PacketSnr", move |sample, mut tags| {
        window.push(sample);
        if window.len() == length {
            pending.push_back((pos + delay as u64, estimate(&window)));
            window.clear();
        }
        if pending.front().is_some_and(|&(at, _)| at == pos) {
            let (_, values) = pending.pop_front().unwrap();
            for (key, value) in keys.into_iter().zip(values) {
                // Preserve f64 precision when subtracting nearly equal moments.
                tags.push(Tag::new(0, key, TagValue::U64(value.to_bits())));
            }
        }
        pos += 1;
        (sample, tags)
    })?;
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
    sps: f64,
    basis: [Vec<(f64, f64)>; 2],
}

impl ToneFit {
    fn new(rate: usize, sps: f64, tones: Bell103Tones) -> Self {
        let basis = [tones.mark, tones.space].map(|hz| {
            (0..sps.ceil() as usize)
                .map(|i| (TAU * hz * i as f64 / rate as f64).sin_cos())
                .collect()
        });
        Self { sps, basis }
    }

    /// Search timing independently of the decoder. Seven complete symbols
    /// fit at every trial offset. Fit arbitrary phase and gain per symbol.
    fn energies(&self, x: &[Float]) -> [f64; 2] {
        let mut best = [0., f64::INFINITY];
        for phase in 0..8 {
            let edge = |i: usize| ((i as f64 + phase as f64 / 8.) * self.sps).round() as usize;
            let mut signal = 0.;
            let mut total = 0.;
            for i in 0..7 {
                let symbol = &x[edge(i)..edge(i + 1)];
                total += symbol.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
                signal += self
                    .basis
                    .iter()
                    .map(|b| projection(symbol, b))
                    .fold(0., f64::max);
            }
            let noise = (total - signal).max(0.);
            if noise < best[1] {
                best = [signal, noise];
            }
        }
        best
    }
}

/// Least-squares projection onto sine and cosine. A symbol need not span an
/// integer number of cycles, so the basis vectors need not be orthogonal.
fn projection(x: &[Float], basis: &[(f64, f64)]) -> f64 {
    let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0., 0., 0., 0., 0.);
    for (&v, &(s, c)) in x.iter().zip(basis) {
        ss += s * s;
        cc += c * c;
        sc += s * c;
        xs += f64::from(v) * s;
        xc += f64::from(v) * c;
    }
    (cc * xs * xs + ss * xc * xc - 2. * sc * xs * xc) / (ss * cc - sc * sc)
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
