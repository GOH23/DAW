//! Compose a groove, harmony voicing and answers to the vocal for each measure.
use super::{BAR_TICKS, Plan, Style::*, form::Dice, lyrics::interval};
use project_model::{ChannelId, Note, STEP_TICKS};

impl Plan {
    pub(super) fn notes(
        &self,
        bar: u32,
        ids: [ChannelId; 8],
        motif: Option<&[Option<u8>]>,
    ) -> [Vec<Note>; 6] {
        let mut parts: [Vec<Note>; 6] = Default::default();
        let m = &self.form.measures[bar as usize];
        let last = bar + 1 == self.bars;
        let fill = m.remaining == 1 && !last;
        let mut variation = Dice(self.backing_seed.wrapping_add(bar.wrapping_mul(67)));
        let mut groove =
            Dice((m.groove ^ self.backing_seed ^ self.seed).wrapping_add((m.local % 2) * 37));
        let style = self.style;
        let energy = m.energy as u32;
        let swing = match style {
            Lofi => 39 + groove.draw(26),
            CinematicPhonk => groove.draw(23),
            LiquidDnb => groove.draw(17),
            Synthwave => 0,
        };
        let mut hit = |i: usize, step: u32, key: i32, velocity: i32, length: u64| {
            let lane = [0, 0, 1, 1, 2, 3, 4, 5][i];
            if m.layers & (1 << lane) == 0 || (last && step >= 10 && i != 5 && i != 7) {
                return;
            }
            let late = swing * (step % 2) + if i == 1 && style == Lofi { 17 } else { 0 };
            let start = step as u64 * STEP_TICKS + late as u64;
            parts[lane].push(Note {
                channel: ids[i],
                key: key.clamp(0, 127) as u8,
                start,
                length: (length * STEP_TICKS).min(BAR_TICKS - start),
                velocity: velocity.clamp(1, 124) as u8,
            });
        };
        let vocal = |s: u32| m.vowels & (1 << s) != 0;
        let snare = |s: u32| {
            if style == CinematicPhonk && m.groove % 3 == 1 {
                s == 8
            } else {
                s % 8 == 4
            }
        };
        let mut kicks = 0u16;
        // Score candidate onsets by pulse, anticipation, style and sung stress.
        // Keep a groove's main accents stable and vary the quiet subdivisions.
        for s in 0u32..16 {
            let beat = s % 4 == 0;
            let threshold = match style {
                CinematicPhonk if beat => {
                    if energy > 62 {
                        101
                    } else {
                        63
                    }
                }
                Synthwave if beat => 95,
                LiquidDnb if s == 10 => 104,
                LiquidDnb if s % 4 == 3 => 14,
                Lofi if s == 8 || s % 4 == 2 => 34,
                _ if snare(s) => 0,
                _ if s % 4 == 3 || s % 4 == 2 => {
                    if style == CinematicPhonk {
                        24
                    } else {
                        10
                    }
                }
                _ => 4,
            };
            let fixed = groove.draw(100) < threshold;
            let change = variation.draw(100) < (if vocal(s) { 17 } else { 4 }) && !snare(s);
            let space = s == 0 || kicks & (1 << (s - 1)) == 0;
            if space && (s == 0 || fixed || change) && !(fill && s >= 13) {
                kicks |= 1 << s;
                hit(
                    0,
                    s,
                    60,
                    (if beat { 80 } else { 59 }) + energy as i32 / 4,
                    2,
                );
            }
            if snare(s) && energy > 18 {
                hit(1, s, 60, 44 + energy as i32 / 3, 2);
            } else if fill && s >= 10 && s % 2 == 0 {
                hit(1, s, 60 + (s as i32 - 10) / 2, 34 + (s as i32 - 10) * 6, 1);
            }
            let density = match style {
                LiquidDnb => 35,
                Lofi => 16,
                _ => 6,
            } + energy / 3;
            if (s % 4 == 2 || beat && energy > 35 || variation.draw(100) < density)
                && !(fill && s == 15)
            {
                let vel = if s % 4 == 2 {
                    51
                } else if beat {
                    36
                } else {
                    23
                };
                hit(
                    2,
                    s,
                    57 + groove.draw(6) as i32,
                    vel + energy as i32 / 7 + variation.draw(12) as i32,
                    1,
                );
            }
            if !beat
                && groove.draw(100)
                    < if style == LiquidDnb {
                        44
                    } else {
                        13 + energy / 7
                    }
            {
                hit(
                    3,
                    s,
                    56 + groove.draw(11) as i32,
                    25 + variation.draw(35) as i32,
                    1,
                );
            }
        }
        let root = i32::from(self.root);
        let base = if m.degree > 3 { m.degree - 7 } else { m.degree };
        let chord = |n: i32| root + interval(base + n);
        let mut bass_at = None;
        for s in 0u32..16 {
            let pulse = style == Synthwave && s.is_multiple_of(2);
            let sync = kicks & (1 << s) != 0 && (energy > 60 || s.is_multiple_of(2));
            if (pulse || sync || s == 8 || s == 0)
                && bass_at.is_none_or(|t| s - t >= if pulse { 2 } else { 3 })
            {
                let mut k = chord(0);
                if s >= 10 && fill && !last {
                    let next = self.form.measures[bar as usize + 1].degree;
                    k = root + interval(if next > 3 { next - 7 } else { next });
                } else if s > 4 && groove.draw(100) < 26 {
                    k += if style == Synthwave { 12 } else { 7 };
                }
                hit(4, s, k, 54 + energy as i32 / 3, 4);
                bass_at = Some(s);
            }
        }
        let triad = [chord(0), chord(2), chord(4)];
        let inversion = (m.groove % 3) as usize;
        let mut stabs = vec![0];
        for s in 3..15 {
            let accent = kicks & (1 << s) != 0;
            if s - stabs.last().copied().unwrap() >= 4
                && (s == 8 || accent && energy > 60 || variation.draw(100) < energy / 8)
            {
                stabs.push(s);
            }
        }
        let fanfare = style == CinematicPhonk && energy >= 69;
        if fanfare {
            stabs.clear();
            for s in 0..16 {
                let accent = kicks & (1 << s) != 0;
                let sync = if s % 2 == 0 {
                    groove.draw(100) < energy - 28
                } else {
                    groove.draw(100) < 19
                };
                if (accent || sync || s == 0) && !(fill && s >= 13) {
                    stabs.push(s);
                }
            }
        }
        for (i, &k) in triad.iter().enumerate() {
            let voiced = if i < inversion { k + 12 } else { k };
            hit(7, 0, voiced, 56 + energy as i32 / 4, 16);
            for &s in &stabs {
                let level = if fanfare {
                    if s % 4 == 0 { 71 } else { 58 }
                } else if m.singing {
                    44
                } else {
                    57
                };
                hit(
                    5,
                    s,
                    voiced,
                    level + energy as i32 / 4 - variation.draw(11) as i32,
                    5,
                );
            }
        }
        if style == Lofi {
            hit(5, 0, chord(6), 49, 6);
        }
        // Give the singer the foreground. In gaps, answer with the RNN's running
        // melody or an original broken chord. Strong beats resolve on chord tones.
        let mut last_lead = None;
        for s in 0u32..16 {
            let near = (s.saturating_sub(2)..=(s + 1).min(15)).any(vocal);
            if m.singing && (near || (m.layers != 16 && s < 9 && energy < 80)) {
                continue;
            }
            if last_lead.is_some_and(|t| s - t < 2) {
                continue;
            }
            let choice = if let Some(notes) = motif {
                notes[bar as usize * 16 + s as usize].map(|key| {
                    let target = (i32::from(key) - 60).rem_euclid(12);
                    (0..=7)
                        .min_by_key(|&d| (interval(d) - target).abs())
                        .unwrap()
                })
            } else if s == 0 || groove.draw(100) < 20 + energy / 3 {
                Some((m.degree + 2 * groove.draw(4) as i32).rem_euclid(7))
            } else {
                None
            };
            if let Some(degree) = choice {
                let tone = if s % 4 == 0 {
                    [0, 2, 4]
                        .map(|d| (m.degree + d) % 7)
                        .into_iter()
                        .min_by_key(|v| (v - degree).abs())
                        .unwrap()
                } else {
                    degree
                };
                hit(
                    6,
                    s,
                    root + 12 + interval(tone),
                    if m.singing {
                        40
                    } else {
                        65 + energy as i32 / 8
                    },
                    2,
                );
                last_lead = Some(s);
            }
        }
        // Keep deliberately sparse sections playable even on a rest in the RNN.
        if parts.iter().all(Vec::is_empty) {
            let i = m.layers.trailing_zeros() as usize;
            parts[i].push(Note {
                channel: ids[[0, 2, 4, 5, 6, 7][i]],
                key: root as u8,
                start: 0,
                velocity: 48,
                length: STEP_TICKS,
            });
        }
        parts
    }
}
