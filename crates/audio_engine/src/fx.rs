//! Preallocated stereo processing. The control thread validates the parameters
//! before publishing a Mix. All delay-line resets run in constant time.
use anyhow::{Result, ensure};
use project_model::Effects;
type Frame = [f32; 2];

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Patch {
    low: f32,
    high: f32,
    compress: f32,
    delay: f32,
    room: f32,
    limit: bool,
    pub key: usize,
}
impl Patch {
    pub fn compile(fx: Effects, bus: usize) -> Result<Self> {
        ensure!(
            [fx.bass_db, fx.treble_db]
                .iter()
                .all(|v| (-12.0..=12.).contains(v)),
            "Тембр от −12 до +12 дБ"
        );
        ensure!(
            [fx.compressor, fx.delay, fx.room]
                .iter()
                .all(|v| (0.0..=1.).contains(v)),
            "Уровень эффекта от 0 до 1"
        );
        ensure!(
            fx.sidechain <= 4 && (fx.sidechain == 0 || fx.sidechain as usize != bus),
            "Для сайдчейна выберите другую шину"
        );
        Ok(if fx.bypass {
            Self::default()
        } else {
            Self {
                low: 10f32.powf(fx.bass_db / 20.) - 1.,
                high: 10f32.powf(fx.treble_db / 20.) - 1.,
                compress: fx.compressor,
                delay: fx.delay,
                room: fx.room,
                limit: fx.limiter,
                key: fx.sidechain as usize,
            }
        })
    }
}
#[derive(Default)]
struct Line {
    data: Vec<Frame>,
    pos: usize,
    valid: usize,
}
impl Line {
    fn new(n: usize) -> Self {
        Self {
            data: vec![[0.; 2]; n.max(1)],
            ..Default::default()
        }
    }
    fn step(&mut self, frame: Frame, feedback: f32) -> Frame {
        let old = if self.valid == self.data.len() {
            self.data[self.pos]
        } else {
            self.valid += 1;
            [0.; 2]
        };
        self.data[self.pos] = [frame[0] + feedback * old[1], frame[1] + feedback * old[0]];
        self.pos = (self.pos + 1) % self.data.len();
        old
    }
}
#[derive(Default)]
pub(crate) struct Processor {
    low: Frame,
    hi: Frame,
    env: f32,
    gain: f32,
    attack: f32,
    release: f32,
    bass: f32,
    treble: f32,
    echo: Line,
    space: [Line; 4],
}
impl Processor {
    pub fn new(rate: u32) -> Self {
        let sr = rate as f32;
        let pole = |hz: f32| 1. - (-std::f32::consts::TAU * hz / sr).exp();
        Self {
            gain: 1.,
            bass: pole(200.),
            treble: pole(4000.),
            attack: 1. - (-1. / (sr * 0.004)).exp(),
            release: 1. - (-1. / (sr * 0.12)).exp(),
            echo: Line::new(rate as usize / 4),
            space: [0.0297, 0.0371, 0.0411, 0.0437].map(|s| Line::new((sr * s) as usize)),
            ..Default::default()
        }
    }
    pub fn clear(&mut self) {
        self.low = [0.; 2];
        self.hi = [0.; 2];
        self.env = 0.;
        self.gain = 1.;
        self.echo.valid = 0;
        for l in &mut self.space {
            l.valid = 0;
        }
    }
    pub fn process(&mut self, mut x: Frame, p: Patch, side: Frame) -> Frame {
        if p.low != 0. || p.high != 0. {
            for (i, v) in x.iter_mut().enumerate() {
                self.low[i] += self.bass * (*v - self.low[i]);
                self.hi[i] += self.treble * (*v - self.hi[i]);
                *v += p.low * self.low[i] + p.high * (*v - self.hi[i]);
            }
        } else {
            self.low = [0.; 2];
            self.hi = [0.; 2];
        }
        let peak = |y: Frame| y[0].abs().max(y[1].abs());
        if p.compress > 0. {
            let level = peak(if p.key == 0 { x } else { side });
            let speed = if level > self.env {
                self.attack
            } else {
                self.release
            };
            self.env += speed * (level - self.env);
            let gain = 1. / (1. + (self.env - 0.18).max(0.) * 4. * p.compress);
            x = x.map(|v| v * gain);
        } else {
            self.env = 0.;
        }
        if p.delay > 0. {
            let d = self.echo.step(x, 0.34);
            x = std::array::from_fn(|i| x[i] + p.delay * d[i]);
        } else {
            self.echo.valid = 0;
        }
        if p.room > 0. {
            let mut wet = [0.; 2];
            for (line, feedback) in self.space.iter_mut().zip([0.72, 0.68, 0.65, 0.63]) {
                let y = line.step(x, feedback);
                for i in 0..2 {
                    wet[i] += 0.18 * y[i];
                }
            }
            x = std::array::from_fn(|i| x[i] + p.room * wet[i]);
        } else {
            for l in &mut self.space {
                l.valid = 0;
            }
        }
        if p.limit {
            let target = 0.89 / peak(x).max(0.89);
            self.gain = (self.gain + self.release * (1. - self.gain)).min(target);
            x = x.map(|v| v * self.gain);
        } else {
            self.gain = 1.;
        }
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delay_reset_stereo_limiter_and_external_key() {
        let mut p = Processor::new(48000);
        let mut patch = Patch {
            delay: 0.5,
            ..Default::default()
        };
        let mut tick = |x| p.process([x, x], patch, [0.; 2])[0];
        assert_eq!(tick(1.), 1.);
        for _ in 1..12000 {
            assert_eq!(tick(0.), 0.);
        }
        assert_eq!(tick(0.), 0.5);
        p.clear();
        for _ in 0..12001 {
            assert_eq!(p.process([0.; 2], patch, [0.; 2]), [0.; 2]);
        }
        patch = Patch {
            limit: true,
            ..Default::default()
        };
        let y = p.process([2., -1.], patch, [0.; 2]);
        assert_eq!(y, [0.89, -0.445]);
        patch = Patch {
            compress: 1.,
            key: 1,
            ..Default::default()
        };
        for _ in 0..2048 {
            p.process([0.1; 2], patch, [1.; 2]);
        }
        assert!(p.process([0.1; 2], patch, [1.; 2])[0] < 0.04);
        let counts = allocation_counter::measure(|| {
            for _ in 0..4096 {
                p.process(
                    [0.4; 2],
                    Patch {
                        delay: 0.5,
                        room: 0.6,
                        ..patch
                    },
                    [1.; 2],
                );
            }
        });
        assert_eq!(counts.count_total, 0);
    }
}
