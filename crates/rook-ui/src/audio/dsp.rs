//! Real-time audio DSP chain for clip effects.
//!
//! Built per clip from its `EffectInstance` list and applied to PCM chunks
//! as they're fed into the ring buffer (`AudioBridge::feed_audio_at`). All
//! processors are stateful (filter memories, envelopes, delay lines), so a
//! chain must persist across chunks; the bridge caches one per asset and
//! rebuilds it when the effect parameters change (state reset on rebuild
//! is acceptable — it coincides with a user edit).
//!
//! Param keys match the inspector UI:
//! - Eq: `low_gain` / `mid_gain` / `high_gain` (dB)
//! - Compressor: `threshold` (dB), `ratio`, `makeup_gain` (dB)
//! - Limiter: `ceiling` (dB), `release_ms`
//! - NoiseGate: `threshold` (dB)
//! - Reverb: `wet_mix` (0–1), `decay` (s)
//! - Delay: `delay_ms`, `feedback` (0–0.95)
//! - PitchShift: `semitones` (-12–12)

use rook_core::effect::{EffectInstance, EffectKind};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

const MAX_CHANNELS: usize = 8;

fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn lin_to_db(lin: f32) -> f32 {
    20.0 * lin.max(1e-10).log10()
}

fn param_f32(fx: &EffectInstance, key: &str, default: f32) -> f32 {
    fx.params
        .get(key)
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .unwrap_or(default)
}

/// One stage of the chain. Buffers are interleaved f32 at the device rate.
trait AudioProcessor: Send {
    fn process(&mut self, buf: &mut [f32], channels: usize);
}

// ── Biquad (RBJ cookbook) ───────────────────────────────────────────────

#[derive(Clone, Copy, Default)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl BiquadCoeffs {
    fn low_shelf(sample_rate: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / sample_rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / 2.0 * std::f32::consts::SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let a0 = (a + 1.0) + (a - 1.0) * cos + two_sqrt_a_alpha;
        Self {
            b0: (a * ((a + 1.0) - (a - 1.0) * cos + two_sqrt_a_alpha)) / a0,
            b1: (2.0 * a * ((a - 1.0) - (a + 1.0) * cos)) / a0,
            b2: (a * ((a + 1.0) - (a - 1.0) * cos - two_sqrt_a_alpha)) / a0,
            a1: (-2.0 * ((a - 1.0) + (a + 1.0) * cos)) / a0,
            a2: ((a + 1.0) + (a - 1.0) * cos - two_sqrt_a_alpha) / a0,
        }
    }

    fn high_shelf(sample_rate: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / sample_rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / 2.0 * std::f32::consts::SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let a0 = (a + 1.0) - (a - 1.0) * cos + two_sqrt_a_alpha;
        Self {
            b0: (a * ((a + 1.0) + (a - 1.0) * cos + two_sqrt_a_alpha)) / a0,
            b1: (-2.0 * a * ((a - 1.0) + (a + 1.0) * cos)) / a0,
            b2: (a * ((a + 1.0) + (a - 1.0) * cos - two_sqrt_a_alpha)) / a0,
            a1: (2.0 * ((a - 1.0) - (a + 1.0) * cos)) / a0,
            a2: ((a + 1.0) - (a - 1.0) * cos - two_sqrt_a_alpha) / a0,
        }
    }

    fn peaking(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / sample_rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }
}

/// Direct form II transposed biquad, one state per channel.
#[derive(Clone)]
struct Biquad {
    c: BiquadCoeffs,
    z1: [f32; MAX_CHANNELS],
    z2: [f32; MAX_CHANNELS],
}

impl Biquad {
    fn new(c: BiquadCoeffs) -> Self {
        Self {
            c,
            z1: [0.0; MAX_CHANNELS],
            z2: [0.0; MAX_CHANNELS],
        }
    }

    #[inline]
    fn tick(&mut self, x: f32, ch: usize) -> f32 {
        let y = self.c.b0 * x + self.z1[ch];
        self.z1[ch] = self.c.b1 * x - self.c.a1 * y + self.z2[ch];
        self.z2[ch] = self.c.b2 * x - self.c.a2 * y;
        y
    }
}

// ── EQ (3-band: low shelf 200 Hz, peak 1 kHz, high shelf 4 kHz) ────────

struct Eq3Band {
    low: Biquad,
    mid: Biquad,
    high: Biquad,
}

impl Eq3Band {
    fn new(sample_rate: f32, low_db: f32, mid_db: f32, high_db: f32) -> Self {
        Self {
            low: Biquad::new(BiquadCoeffs::low_shelf(sample_rate, 200.0, low_db)),
            mid: Biquad::new(BiquadCoeffs::peaking(sample_rate, 1000.0, 0.7, mid_db)),
            high: Biquad::new(BiquadCoeffs::high_shelf(sample_rate, 4000.0, high_db)),
        }
    }
}

impl AudioProcessor for Eq3Band {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        let channels = channels.min(MAX_CHANNELS);
        for frame in buf.chunks_exact_mut(channels) {
            for (ch, s) in frame.iter_mut().enumerate() {
                let mut x = *s;
                x = self.low.tick(x, ch);
                x = self.mid.tick(x, ch);
                x = self.high.tick(x, ch);
                *s = x;
            }
        }
    }
}

// ── Envelope follower (channel-linked, peak) ───────────────────────────

struct Envelope {
    value: f32,
    attack: f32,
    release: f32,
}

impl Envelope {
    fn new(sample_rate: f32, attack_ms: f32, release_ms: f32) -> Self {
        let coeff = |ms: f32| (-1.0 / (sample_rate * ms.max(0.01) / 1000.0)).exp();
        Self {
            value: 0.0,
            attack: coeff(attack_ms),
            release: coeff(release_ms),
        }
    }

    #[inline]
    fn tick(&mut self, peak: f32) -> f32 {
        let coeff = if peak > self.value { self.attack } else { self.release };
        self.value = peak + coeff * (self.value - peak);
        self.value
    }
}

// ── Compressor / Limiter / Gate (shared gain-computer shape) ───────────

struct Compressor {
    env: Envelope,
    threshold_db: f32,
    ratio: f32,
    makeup: f32,
}

impl AudioProcessor for Compressor {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        for frame in buf.chunks_exact_mut(channels) {
            let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            let env_db = lin_to_db(self.env.tick(peak));
            let over = env_db - self.threshold_db;
            let gain_db = if over > 0.0 {
                over * (1.0 / self.ratio - 1.0)
            } else {
                0.0
            };
            let gain = db_to_lin(gain_db) * self.makeup;
            for s in frame.iter_mut() {
                *s *= gain;
            }
        }
    }
}

struct Limiter {
    env: Envelope,
    ceiling_db: f32,
}

impl AudioProcessor for Limiter {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        for frame in buf.chunks_exact_mut(channels) {
            let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            let env_db = lin_to_db(self.env.tick(peak));
            let gain = if env_db > self.ceiling_db {
                db_to_lin(self.ceiling_db - env_db)
            } else {
                1.0
            };
            for s in frame.iter_mut() {
                *s *= gain;
            }
        }
    }
}

struct NoiseGate {
    env: Envelope,
    threshold_db: f32,
    /// Smoothed open/closed gain to avoid clicks.
    gain: f32,
    gain_coeff: f32,
}

impl AudioProcessor for NoiseGate {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        for frame in buf.chunks_exact_mut(channels) {
            let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            let env_db = lin_to_db(self.env.tick(peak));
            let target = if env_db > self.threshold_db { 1.0 } else { 0.0 };
            self.gain = target + self.gain_coeff * (self.gain - target);
            for s in frame.iter_mut() {
                *s *= self.gain;
            }
        }
    }
}

// ── Delay ───────────────────────────────────────────────────────────────

struct Delay {
    lines: Vec<Vec<f32>>,
    pos: usize,
    feedback: f32,
    wet: f32,
}

impl Delay {
    fn new(sample_rate: f32, delay_ms: f32, feedback: f32, channels: usize) -> Self {
        let len = ((sample_rate * delay_ms / 1000.0) as usize).max(1);
        Self {
            lines: vec![vec![0.0; len]; channels.min(MAX_CHANNELS)],
            pos: 0,
            feedback: feedback.clamp(0.0, 0.95),
            wet: 0.5,
        }
    }
}

impl AudioProcessor for Delay {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        let line_channels = self.lines.len();
        for frame in buf.chunks_exact_mut(channels) {
            for (ch, s) in frame.iter_mut().enumerate().take(line_channels) {
                let line = &mut self.lines[ch];
                let delayed = line[self.pos];
                line[self.pos] = *s + delayed * self.feedback;
                *s += delayed * self.wet;
            }
            self.pos = (self.pos + 1) % self.lines[0].len();
        }
    }
}

// ── Reverb (Schroeder: 4 parallel combs + 2 series allpasses) ──────────

struct CombFilter {
    buf: Vec<f32>,
    pos: usize,
    feedback: f32,
}

impl CombFilter {
    #[inline]
    fn tick(&mut self, x: f32) -> f32 {
        let y = self.buf[self.pos];
        self.buf[self.pos] = x + y * self.feedback;
        self.pos = (self.pos + 1) % self.buf.len();
        y
    }
}

struct AllpassFilter {
    buf: Vec<f32>,
    pos: usize,
    gain: f32,
}

impl AllpassFilter {
    #[inline]
    fn tick(&mut self, x: f32) -> f32 {
        let delayed = self.buf[self.pos];
        let y = -x + delayed;
        self.buf[self.pos] = x + delayed * self.gain;
        self.pos = (self.pos + 1) % self.buf.len();
        y
    }
}

struct Reverb {
    /// Per channel: comb bank + allpass chain.
    channels: Vec<(Vec<CombFilter>, Vec<AllpassFilter>)>,
    wet: f32,
}

impl Reverb {
    fn new(sample_rate: f32, wet: f32, decay_s: f32, channels: usize) -> Self {
        // Classic Schroeder comb delays (s), slightly detuned per channel.
        const COMB_DELAYS_S: [f32; 4] = [0.0297, 0.0371, 0.0411, 0.0437];
        const ALLPASS_DELAYS_S: [f32; 2] = [0.005, 0.0017];
        let channels = (0..channels.min(MAX_CHANNELS))
            .map(|ch| {
                let detune = 1.0 + ch as f32 * 0.011;
                let combs = COMB_DELAYS_S
                    .iter()
                    .map(|&d| {
                        let delay_s = d * detune;
                        let len = ((sample_rate * delay_s) as usize).max(1);
                        // RT60 relation: g = 10^(-3 * delay / decay)
                        let feedback = 10f32.powf(-3.0 * delay_s / decay_s.max(0.1));
                        CombFilter {
                            buf: vec![0.0; len],
                            pos: 0,
                            feedback,
                        }
                    })
                    .collect();
                let allpasses = ALLPASS_DELAYS_S
                    .iter()
                    .map(|&d| AllpassFilter {
                        buf: vec![0.0; ((sample_rate * d * detune) as usize).max(1)],
                        pos: 0,
                        gain: 0.7,
                    })
                    .collect();
                (combs, allpasses)
            })
            .collect();
        Self {
            channels,
            wet: wet.clamp(0.0, 1.0),
        }
    }
}

impl AudioProcessor for Reverb {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        let line_channels = self.channels.len();
        for frame in buf.chunks_exact_mut(channels) {
            for (ch, s) in frame.iter_mut().enumerate().take(line_channels) {
                let (combs, allpasses) = &mut self.channels[ch];
                let mut wet: f32 = combs.iter_mut().map(|c| c.tick(*s)).sum::<f32>() / 4.0;
                for ap in allpasses.iter_mut() {
                    wet = ap.tick(wet);
                }
                *s = *s * (1.0 - self.wet) + wet * self.wet;
            }
        }
    }
}

// ── Pitch shift (dual-tap delay-line "doppler" shifter) ────────────────

struct PitchShift {
    ring: Vec<Vec<f32>>,
    write: usize,
    /// Fractional read offset behind the write head, 0..window.
    tap: f32,
    /// Read-head speed relative to write head (1 - 2^(semitones/12)).
    rate: f32,
    window: usize,
}

impl PitchShift {
    fn new(sample_rate: f32, semitones: f32, channels: usize) -> Self {
        let window = (sample_rate * 0.085) as usize; // ~85 ms
        Self {
            ring: vec![vec![0.0; window]; channels.min(MAX_CHANNELS)],
            write: 0,
            tap: 0.0,
            rate: 1.0 - 2f32.powf(semitones / 12.0),
            window,
        }
    }

    #[inline]
    fn read(&self, ch: usize, offset: f32) -> f32 {
        let pos = (self.write as f32 - offset).rem_euclid(self.window as f32);
        let i0 = pos as usize % self.window;
        let i1 = (i0 + 1) % self.window;
        let frac = pos - pos.floor();
        let line = &self.ring[ch];
        line[i0] * (1.0 - frac) + line[i1] * frac
    }
}

impl AudioProcessor for PitchShift {
    fn process(&mut self, buf: &mut [f32], channels: usize) {
        let line_channels = self.ring.len();
        let half = self.window as f32 / 2.0;
        for frame in buf.chunks_exact_mut(channels) {
            for (ch, s) in frame.iter_mut().enumerate().take(line_channels) {
                self.ring[ch][self.write] = *s;
            }
            // Two taps half a window apart, triangular crossfade keyed on
            // each tap's distance from the (discontinuous) wrap point.
            let tap_a = self.tap;
            let tap_b = (self.tap + half).rem_euclid(self.window as f32);
            let fade_a = 1.0 - (tap_a - half).abs() / half;
            let fade_b = 1.0 - (tap_b - half).abs() / half;
            let norm = (fade_a + fade_b).max(1e-6);
            for (ch, s) in frame.iter_mut().enumerate().take(line_channels) {
                *s = (self.read(ch, tap_a) * fade_a + self.read(ch, tap_b) * fade_b) / norm;
            }
            self.write = (self.write + 1) % self.window;
            self.tap = (self.tap + self.rate).rem_euclid(self.window as f32);
        }
    }
}

// ── Chain ───────────────────────────────────────────────────────────────

/// Ordered DSP chain built from a clip's enabled audio effects.
pub struct AudioFxChain {
    processors: Vec<Box<dyn AudioProcessor>>,
    fingerprint: u64,
}

/// Stable fingerprint of the audio-relevant effects, used to detect when a
/// cached chain must be rebuilt.
pub fn fx_fingerprint(effects: &[EffectInstance]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for fx in effects.iter().filter(|f| f.enabled && is_audio_effect(&f.kind)) {
        format!("{:?}{}", fx.kind, fx.params).hash(&mut hasher);
    }
    hasher.finish()
}

pub fn is_audio_effect(kind: &EffectKind) -> bool {
    matches!(
        kind,
        EffectKind::Eq
            | EffectKind::Compressor
            | EffectKind::Limiter
            | EffectKind::NoiseGate
            | EffectKind::Reverb
            | EffectKind::Delay
            | EffectKind::PitchShift
    )
}

impl AudioFxChain {
    /// Build the chain for one clip. Effects apply in list order.
    pub fn build(effects: &[EffectInstance], sample_rate: f32, channels: usize) -> Self {
        let mut processors: Vec<Box<dyn AudioProcessor>> = Vec::new();
        for fx in effects.iter().filter(|f| f.enabled) {
            match fx.kind {
                EffectKind::Eq => processors.push(Box::new(Eq3Band::new(
                    sample_rate,
                    param_f32(fx, "low_gain", 0.0),
                    param_f32(fx, "mid_gain", 0.0),
                    param_f32(fx, "high_gain", 0.0),
                ))),
                EffectKind::Compressor => processors.push(Box::new(Compressor {
                    env: Envelope::new(sample_rate, 10.0, 100.0),
                    threshold_db: param_f32(fx, "threshold", -24.0),
                    ratio: param_f32(fx, "ratio", 4.0).max(1.0),
                    makeup: db_to_lin(param_f32(fx, "makeup_gain", 0.0)),
                })),
                EffectKind::Limiter => processors.push(Box::new(Limiter {
                    env: Envelope::new(sample_rate, 1.0, param_f32(fx, "release_ms", 50.0)),
                    ceiling_db: param_f32(fx, "ceiling", -1.0),
                })),
                EffectKind::NoiseGate => processors.push(Box::new(NoiseGate {
                    env: Envelope::new(sample_rate, 1.0, 50.0),
                    threshold_db: param_f32(fx, "threshold", -50.0),
                    gain: 1.0,
                    gain_coeff: (-1.0 / (sample_rate * 0.008)).exp(),
                })),
                EffectKind::Reverb => processors.push(Box::new(Reverb::new(
                    sample_rate,
                    param_f32(fx, "wet_mix", 0.3),
                    param_f32(fx, "decay", 1.5),
                    channels,
                ))),
                EffectKind::Delay => processors.push(Box::new(Delay::new(
                    sample_rate,
                    param_f32(fx, "delay_ms", 250.0),
                    param_f32(fx, "feedback", 0.3),
                    channels,
                ))),
                EffectKind::PitchShift => {
                    let semis = param_f32(fx, "semitones", 0.0);
                    if semis.abs() > 0.01 {
                        processors.push(Box::new(PitchShift::new(sample_rate, semis, channels)));
                    }
                }
                _ => {}
            }
        }
        Self {
            processors,
            fingerprint: fx_fingerprint(effects),
        }
    }

    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    pub fn is_empty(&self) -> bool {
        self.processors.is_empty()
    }

    /// Process one interleaved chunk in place.
    pub fn process(&mut self, buf: &mut [f32], channels: usize) {
        let channels = channels.max(1);
        for p in &mut self.processors {
            p.process(buf, channels);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rook_core::effect::EffectInstance;

    const SR: f32 = 48000.0;

    fn sine(freq: f32, secs: f32, amp: f32) -> Vec<f32> {
        (0..(SR * secs) as usize)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq * i as f32 / SR).sin())
            .collect()
    }

    fn rms(buf: &[f32]) -> f32 {
        (buf.iter().map(|s| s * s).sum::<f32>() / buf.len() as f32).sqrt()
    }

    fn fx(kind: EffectKind, params: &[(&str, f64)]) -> EffectInstance {
        let mut f = EffectInstance::new(kind);
        for (k, v) in params {
            f.set_param(k, serde_json::json!(v));
        }
        f
    }

    #[test]
    fn eq_low_shelf_boosts_bass_not_treble() {
        let effects = [fx(EffectKind::Eq, &[("low_gain", 12.0)])];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut bass = sine(80.0, 0.5, 0.3);
        chain.process(&mut bass, 1);

        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut treble = sine(8000.0, 0.5, 0.3);
        chain.process(&mut treble, 1);

        let bass_gain = rms(&bass[2000..]) / rms(&sine(80.0, 0.5, 0.3)[2000..]);
        let treble_gain = rms(&treble[2000..]) / rms(&sine(8000.0, 0.5, 0.3)[2000..]);
        assert!(bass_gain > 3.0, "bass boosted ~4x (+12dB), got {bass_gain}");
        assert!(treble_gain < 1.2, "treble ~unchanged, got {treble_gain}");
    }

    #[test]
    fn compressor_reduces_loud_signal() {
        let effects = [fx(
            EffectKind::Compressor,
            &[("threshold", -30.0), ("ratio", 10.0), ("makeup_gain", 0.0)],
        )];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let dry = sine(440.0, 0.5, 0.8);
        let mut wet = dry.clone();
        chain.process(&mut wet, 1);
        // Steady state after attack: heavy reduction expected.
        let tail = (SR * 0.2) as usize;
        assert!(
            rms(&wet[tail..]) < rms(&dry[tail..]) * 0.5,
            "compressed: {} vs {}",
            rms(&wet[tail..]),
            rms(&dry[tail..])
        );
    }

    #[test]
    fn limiter_caps_peaks_at_ceiling() {
        let effects = [fx(EffectKind::Limiter, &[("ceiling", -6.0), ("release_ms", 50.0)])];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut buf = sine(440.0, 0.5, 1.0);
        chain.process(&mut buf, 1);
        let ceiling_lin = db_to_lin(-6.0);
        let peak = buf[(SR * 0.2) as usize..]
            .iter()
            .fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak <= ceiling_lin * 1.1, "peak {peak} ≤ ceiling {ceiling_lin}");
    }

    #[test]
    fn noise_gate_silences_quiet_passes_loud() {
        let effects = [fx(EffectKind::NoiseGate, &[("threshold", -30.0)])];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut quiet = sine(440.0, 0.3, 0.005); // -46 dB
        chain.process(&mut quiet, 1);
        assert!(rms(&quiet[(SR * 0.1) as usize..]) < 0.001, "quiet gated out");

        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut loud = sine(440.0, 0.3, 0.5);
        chain.process(&mut loud, 1);
        assert!(rms(&loud[(SR * 0.1) as usize..]) > 0.2, "loud passes");
    }

    #[test]
    fn delay_produces_echo_at_offset() {
        let effects = [fx(EffectKind::Delay, &[("delay_ms", 100.0), ("feedback", 0.0)])];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut buf = vec![0f32; (SR * 0.3) as usize];
        buf[0] = 1.0;
        chain.process(&mut buf, 1);
        let echo_at = (SR * 0.1) as usize;
        assert!(buf[echo_at].abs() > 0.3, "echo at 100ms: {}", buf[echo_at]);
        assert!(buf[echo_at / 2].abs() < 0.01, "silence between");
    }

    #[test]
    fn reverb_adds_tail_after_impulse() {
        let effects = [fx(EffectKind::Reverb, &[("wet_mix", 0.5), ("decay", 2.0)])];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut buf = vec![0f32; (SR * 0.5) as usize];
        buf[0] = 1.0;
        chain.process(&mut buf, 1);
        let tail = &buf[(SR * 0.1) as usize..(SR * 0.4) as usize];
        assert!(rms(tail) > 0.001, "reverb tail present: {}", rms(tail));
    }

    #[test]
    fn pitch_shift_changes_dominant_frequency() {
        let effects = [fx(EffectKind::PitchShift, &[("semitones", 12.0)])];
        let mut chain = AudioFxChain::build(&effects, SR, 1);
        let mut buf = sine(440.0, 1.0, 0.5);
        chain.process(&mut buf, 1);
        // Estimate frequency by zero crossings after the window fills.
        let tail = &buf[(SR * 0.5) as usize..];
        let crossings = tail.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        let freq = crossings as f32 / (tail.len() as f32 / SR);
        assert!(
            (freq - 880.0).abs() < 90.0,
            "+12 semitones ≈ 880 Hz, measured {freq}"
        );
    }

    #[test]
    fn fingerprint_tracks_param_changes_and_ignores_video_fx() {
        let mut effects = vec![fx(EffectKind::Eq, &[("low_gain", 0.0)])];
        let fp1 = fx_fingerprint(&effects);
        effects[0].set_param("low_gain", serde_json::json!(6.0));
        let fp2 = fx_fingerprint(&effects);
        assert_ne!(fp1, fp2, "param change rebuilds");

        effects.push(fx(EffectKind::Brightness, &[("amount", 1.0)]));
        assert_eq!(fp2, fx_fingerprint(&effects), "video fx irrelevant");
    }

    #[test]
    fn empty_chain_passes_audio_unchanged() {
        let mut chain = AudioFxChain::build(&[], SR, 2);
        assert!(chain.is_empty());
        let dry = sine(440.0, 0.1, 0.5);
        let mut wet = dry.clone();
        chain.process(&mut wet, 2);
        assert_eq!(dry, wet);
    }
}
