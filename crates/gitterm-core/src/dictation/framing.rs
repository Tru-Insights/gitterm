use std::collections::VecDeque;

use super::SAMPLE_RATE;

/// Streaming form of the v6 linear resampler. Keep absolute indices so chunk
/// boundaries cannot change rounding or interpolation.
pub struct IncrementalResampler {
    ratio: f64,
    received: usize,
    emitted: usize,
    first: usize,
    tail: VecDeque<f32>,
}

impl IncrementalResampler {
    pub fn new(input_sample_rate: std::num::NonZeroU32) -> Self {
        Self {
            ratio: f64::from(input_sample_rate.get()) / f64::from(SAMPLE_RATE),
            received: 0,
            emitted: 0,
            first: 0,
            tail: VecDeque::new(),
        }
    }

    pub fn push(&mut self, samples: &[f32], mut emit: impl FnMut(f32)) {
        if self.ratio == 1.0 {
            samples.iter().copied().for_each(emit);
            return;
        }
        for &sample in samples {
            let needed = (self.emitted as f64 * self.ratio) as usize;
            if self.received >= needed {
                if self.tail.is_empty() {
                    self.first = self.received;
                }
                self.tail.push_back(sample);
            }
            self.received += 1;
            self.emit_ready(false, &mut emit);
        }
    }

    pub fn finish(mut self, mut emit: impl FnMut(f32)) {
        self.emit_ready(true, &mut emit);
    }

    fn emit_ready(&mut self, end: bool, emit: &mut impl FnMut(f32)) {
        let output_len = (self.received as f64 / self.ratio) as usize;
        while self.emitted < output_len {
            let src = self.emitted as f64 * self.ratio;
            let idx = src as usize;
            if idx + 1 >= self.received && !end {
                break;
            }
            let left = self.tail[idx - self.first];
            let right = self.tail.get(idx + 1 - self.first).copied().unwrap_or(left);
            emit(left + (right - left) * (src - idx as f64) as f32);
            self.emitted += 1;
        }

        let next = (self.emitted as f64 * self.ratio) as usize;
        let discard = (next - self.first).min(self.tail.len());
        self.tail.drain(..discard);
        self.first += discard;
    }
}

const FRAME_BYTES: usize = (SAMPLE_RATE as usize / 10) * size_of::<f32>();

#[derive(Default)]
pub struct F32Framer {
    bytes: Vec<u8>,
}

impl F32Framer {
    pub fn push(&mut self, sample: f32) -> Option<Vec<u8>> {
        if self.bytes.is_empty() {
            self.bytes.reserve_exact(FRAME_BYTES);
        }
        self.bytes.extend_from_slice(&sample.to_le_bytes());
        (self.bytes.len() == FRAME_BYTES).then(|| std::mem::take(&mut self.bytes))
    }

    pub fn finish(self) -> Option<Vec<u8>> {
        (!self.bytes.is_empty()).then_some(self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation::resample;

    #[test]
    fn chunked_resampler_matches_whole_buffer() {
        let mut seed = 337_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        let samples: Vec<_> = (0..15_781)
            .map(|_| (next() as i32) as f32 / i32::MAX as f32)
            .collect();
        for rate in [8_000, 16_000, 22_050, 24_000, 44_100, 48_000, 192_000] {
            for len in [0, 1, 2, 3, 4, samples.len()] {
                let input = &samples[..len];
                let mut incremental = IncrementalResampler::new(rate.try_into().unwrap());
                let mut actual = Vec::new();
                let mut remaining = input;
                while !remaining.is_empty() {
                    let (chunk, rest) =
                        remaining.split_at((1 + next() as usize % 1024).min(remaining.len()));
                    incremental.push(chunk, |sample| actual.push(sample.to_bits()));
                    remaining = rest;
                }
                incremental.finish(|sample| actual.push(sample.to_bits()));
                let expected: Vec<_> = resample(input.to_vec(), rate)
                    .into_iter()
                    .map(f32::to_bits)
                    .collect();
                assert_eq!(actual, expected, "{rate} Hz, {len} samples");
            }
        }
    }

    #[test]
    fn f32_framer_emits_100ms_frames_and_flushes_tail() {
        let mut framer = F32Framer::default();
        for _ in 0..1599 {
            assert!(framer.push(0.5).is_none());
        }
        let frame = framer.push(-0.0).unwrap();
        assert_eq!(frame.len(), 6400);
        assert_eq!(frame[..4], 0.5_f32.to_le_bytes());
        assert_eq!(frame[6396..], (-0.0_f32).to_le_bytes());
        assert!(framer.push(-0.25).is_none());
        assert_eq!(framer.finish().unwrap(), (-0.25_f32).to_le_bytes());
        assert!(F32Framer::default().finish().is_none());
    }
}
