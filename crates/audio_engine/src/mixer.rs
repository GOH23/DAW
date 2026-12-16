//! Control-thread compilation, then bounded stereo routing and smoothing in CPAL.
use crate::MAX_RACK_CHANNELS;
use crate::fx::{Patch, Processor};
use anyhow::{Result, ensure};
use project_model::{ChannelId, Project};

pub const INSERTS: usize = 4;
pub const BUSES: usize = INSERTS + 1;
pub const MIN_DB: f32 = -60.;
pub const MAX_DB: f32 = 6.;
const RAMP: usize = 128;
type Frame = [f32; 2];

/// Bus zero carries sources sent straight to Master. The master fader itself
/// is downstream of all five sums and the sampler's audition input.
#[derive(Clone, Copy, Debug)]
pub struct Mix {
    fx: [Patch; BUSES],
    ids: [ChannelId; MAX_RACK_CHANNELS],
    len: usize,
    routes: [u8; MAX_RACK_CHANNELS],
    gains: [Frame; BUSES],
    master: f32,
}

impl Default for Mix {
    fn default() -> Self {
        Self {
            fx: Default::default(),
            ids: [ChannelId(0); MAX_RACK_CHANNELS],
            len: 0,
            routes: [0; MAX_RACK_CHANNELS],
            gains: [[1.; 2]; BUSES],
            master: 1.,
        }
    }
}

fn linear(db: f32, muted: bool) -> Result<f32> {
    ensure!((MIN_DB..=MAX_DB).contains(&db), "Уровень от −60 до +6 дБ");
    Ok(if muted || db == MIN_DB {
        0.
    } else {
        10f32.powf(db / 20.)
    })
}

impl Mix {
    pub fn compile(project: &Project) -> Result<Self> {
        let mixer = &project.mixer;
        let mut mix = Self {
            master: linear(mixer.master_db, mixer.master_muted)?,
            len: project.channels.len(),
            ..Self::default()
        };
        ensure!(
            mix.len <= MAX_RACK_CHANNELS,
            "Слишком много каналов в микшере"
        );
        for (i, fx) in mixer.effects.iter().enumerate() {
            mix.fx[i] = Patch::compile(*fx, i)?;
        }
        let solo = mixer.inserts.values().any(|b| b.solo);
        if solo {
            mix.gains[0] = [0.; 2];
        }
        for (id, bus) in &mixer.inserts {
            ensure!(
                (1..=INSERTS as u64).contains(&id.0),
                "Insert от 1 до {INSERTS}"
            );
            ensure!((-1.0..=1.0).contains(&bus.pan), "Панорама от −1 до +1");
            let g = linear(bus.gain_db, bus.muted || (solo && !bus.solo))?;
            // Stereo balance preserves both sides at the centre.
            mix.gains[id.0 as usize] = [g * (1. - bus.pan.max(0.)), g * (1. + bus.pan.min(0.))];
        }
        for (i, (&id, ch)) in project.channels.iter().enumerate() {
            mix.ids[i] = id;
            if let Some(insert) = ch.insert {
                ensure!(
                    mixer.inserts.contains_key(&insert),
                    "Не найден Insert канала"
                );
                mix.routes[i] = insert.0 as u8;
            }
        }
        Ok(mix)
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Buses([Frame; BUSES]);

impl Buses {
    pub fn add(&mut self, bus: usize, [l, r]: Frame) {
        self.0[bus][0] += l;
        self.0[bus][1] += r;
    }
    pub fn scaled(self, scale: f32) -> Self {
        Self(self.0.map(|frame| frame.map(|v| v * scale)))
    }
    pub fn combine(&mut self, other: Self) {
        for (bus, frame) in other.0.into_iter().enumerate() {
            self.add(bus, frame);
        }
    }
}

#[derive(Default)]
pub(crate) struct MixerDsp {
    effects: [Processor; BUSES],
    target: Mix,
    gains: [Frame; BUSES],
    master: f32,
    sends: [[f32; BUSES]; MAX_RACK_CHANNELS],
    remaining: usize,
    pub peaks: [Frame; BUSES],
}

impl MixerDsp {
    pub fn reset_fx(&mut self) {
        for p in &mut self.effects {
            p.clear();
        }
    }
    pub fn new(rate: u32) -> Self {
        let mut dsp = Self {
            effects: std::array::from_fn(|_| Processor::new(rate)),
            ..Default::default()
        };
        dsp.set(Mix::default(), true);
        dsp
    }

    pub fn set(&mut self, mix: Mix, idle: bool) {
        // Preserve the current weight vector when a second edit interrupts a
        // ramp. Rack membership changes are published with the rack at rest.
        let old = self.sends;
        for i in 0..mix.len {
            let from = self.target.ids[..self.target.len]
                .iter()
                .position(|&id| id == mix.ids[i]);
            self.sends[i] = match from {
                Some(index) if !idle => old[index],
                _ => std::array::from_fn(|b| (b == mix.routes[i] as usize) as u8 as f32),
            };
        }
        self.target = mix;
        if idle {
            self.gains = mix.gains;
            self.master = mix.master;
            self.remaining = 0;
        } else {
            self.remaining = RAMP;
        }
    }

    pub fn route(&self, out: &mut Buses, channel: ChannelId, frame: Frame) {
        let Some(i) = self.target.ids[..self.target.len]
            .iter()
            .position(|&id| id == channel)
        else {
            out.add(0, frame);
            return;
        };
        if self.remaining == 0 {
            out.add(self.target.routes[i] as usize, frame);
        } else {
            for (bus, w) in self.sends[i].iter().enumerate() {
                if *w != 0. {
                    out.add(bus, frame.map(|v| v * w));
                }
            }
        }
    }

    fn advance(&mut self) {
        let step = 1. / self.remaining as f32;
        let ramp = |value: &mut f32, target: f32| *value += (target - *value) * step;
        ramp(&mut self.master, self.target.master);
        for (gains, targets) in self.gains.iter_mut().zip(self.target.gains) {
            for (g, t) in gains.iter_mut().zip(targets) {
                ramp(g, t);
            }
        }
        for (sends, route) in self.sends[..self.target.len]
            .iter_mut()
            .zip(self.target.routes)
        {
            for (b, w) in sends.iter_mut().enumerate() {
                ramp(w, (b == route as usize) as u8 as f32);
            }
        }
        self.remaining -= 1;
    }

    pub fn process(&mut self, sources: Buses, audition: Frame) -> Frame {
        let mut sum = audition;
        for (bus, src) in sources.0.iter().enumerate() {
            let fx = self.target.fx[bus];
            let src = if bus == 0 {
                *src
            } else {
                self.effects[bus].process(*src, fx, sources.0[fx.key])
            };
            for (i, v) in sum.iter_mut().enumerate() {
                let x = src[i] * self.gains[bus][i];
                *v += x;
                if bus > 0 {
                    self.peaks[bus][i] = self.peaks[bus][i].max(x.abs());
                }
            }
        }
        let fx = self.target.fx[0];
        sum = self.effects[0].process(sum.map(|x| x * self.master), fx, sources.0[fx.key]);
        if self.master == 0. {
            sum = [0.; 2];
        }
        for (i, v) in sum.iter_mut().enumerate() {
            self.peaks[0][i] = self.peaks[0][i].max(v.abs());
            *v = v.clamp(-1., 1.);
        }
        if self.remaining > 0 {
            self.advance();
        }
        sum
    }
}
