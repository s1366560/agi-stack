//! Integer-tick area-averaging sample-rate converter derived from DeskDive's
//! `src/audio/rate.rs` (`MIT OR Apache-2.0`).

/// Area-averaging mono sample-rate converter keeping fractional ratios exact
/// across hardware audio callback boundaries.
#[derive(Clone, Debug)]
pub(crate) struct RateConverter {
    input_hz: u32,
    output_hz: u32,
    remaining: u32,
    sum: f64,
}

impl RateConverter {
    pub(crate) fn new(input_hz: u32, output_hz: u32) -> Self {
        let input_hz = input_hz.max(1);
        let output_hz = output_hz.max(1);
        Self {
            input_hz,
            output_hz,
            remaining: input_hz,
            sum: 0.0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.remaining = self.input_hz;
        self.sum = 0.0;
    }

    pub(crate) fn push(&mut self, value: f32, mut emit: impl FnMut(f32)) {
        let mut ticks = self.output_hz;
        while ticks > 0 {
            let step = self.remaining.min(ticks);
            self.sum += f64::from(value) * f64::from(step);
            self.remaining -= step;
            ticks -= step;
            if self.remaining == 0 {
                emit((self.sum / f64::from(self.input_hz)) as f32);
                self.sum = 0.0;
                self.remaining = self.input_hz;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_pcm_cadence_survives_packet_boundaries() {
        for (input, output) in [
            (48_000, 16_000),
            (48_000, 24_000),
            (16_000, 24_000),
            (24_000, 48_000),
            (16_000, 22_050),
            (22_050, 24_000),
        ] {
            let mut converter = RateConverter::new(input, output);
            let mut samples = Vec::new();
            for packet in vec![0.25f32; input as usize].chunks(317) {
                for &sample in packet {
                    converter.push(sample, |out| samples.push(out));
                }
            }
            assert_eq!(samples.len(), output as usize);
            assert!(
                samples.iter().all(|s| (*s - 0.25).abs() < 1e-5),
                "DC level drifted for {input} -> {output}"
            );
        }
    }

    #[test]
    fn reset_clears_accumulated_state() {
        let mut converter = RateConverter::new(48_000, 16_000);
        let mut emitted = Vec::new();
        converter.push(1.0, |s| emitted.push(s));
        assert!(emitted.is_empty());
        converter.reset();
        for _ in 0..3 {
            converter.push(0.0, |s| emitted.push(s));
        }
        assert_eq!(emitted, vec![0.0]);
    }
}
