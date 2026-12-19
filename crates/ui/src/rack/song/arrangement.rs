use super::BAR_TICKS;
use super::{Plan, Style::*};
use project_model::{ChannelId, Note, STEP_TICKS};

impl Plan {
    pub(super) fn section(&self, bar: u32) -> &'static str {
        match bar {
            0..=3 => "intro",
            4..=11 => "verse",
            12..=15 => "build",
            16..=23 => "chorus",
            24..=27 => "bridge",
            28..=31 if self.bars == 32 => "reprise",
            32..=39 if self.bars == 64 => "verse",
            40..=43 if self.bars == 64 => "bridge",
            44..=47 if self.bars == 64 => "build",
            48..=61 if self.bars == 64 => "chorus",
            32..=39 if self.bars == 48 => "chorus",
            _ if bar >= self.bars - 2 => "outro",
            _ => "instrumental",
        }
    }
    pub(super) fn notes(
        &self,
        bar: u32,
        ids: [ChannelId; 8],
        singing: bool,
        motif: Option<&[Option<u8>; 16]>,
    ) -> [Vec<Note>; 6] {
        let mut parts: [Vec<Note>; 6] = Default::default();
        let style = self.style;
        let section = self.section(bar);
        let intro = section == "intro";
        let verse = section == "verse";
        let bridge = section == "bridge";
        let build = section == "build";
        let last = bar + 1 == self.bars;
        let quiet = bridge || intro || last;
        let drop = !(quiet || verse || build);
        let turn = bar % 4 == 3;
        let m = (bar % 4) as usize;
        let mut hit = |i: usize, step: u64, key: i32, velocity: u8, len: u64| {
            if (build || intro) && turn && step >= 14 || last && step >= 9 {
                return;
            }
            let late = if style == Lofi {
                (step % 2) * 52 + if i == 1 { 16 } else { 0 }
            } else {
                0
            };
            let start = step * STEP_TICKS + late;
            parts[[0, 0, 1, 1, 2, 3, 4, 5][i]].push(Note {
                channel: ids[i],
                key: key as u8,
                start,
                velocity,
                length: (len * STEP_TICKS).min(BAR_TICKS - start),
            });
        };
        let kicks: &[u64] = match style {
            CinematicPhonk if drop => &[0, 3, 6, 8, 11, 14],
            CinematicPhonk => &[0, 6, 8, 11],
            LiquidDnb if m % 2 == 1 => &[0, 7, 10],
            LiquidDnb => &[0, 10],
            Synthwave => &[0, 4, 8, 12],
            Lofi if m % 2 == 1 => &[0, 3, 7, 10],
            Lofi => &[0, 6, 9],
        };
        if !quiet {
            for &s in kicks {
                hit(0, s, 60, if s % 4 == 0 { 105 } else { 85 }, 1);
            }
            for s in [4, 12] {
                if !build || !turn {
                    hit(1, s, 60, if style == Lofi { 68 } else { 79 }, 1);
                }
            }
            if style == LiquidDnb {
                for s in [2, 5, 7, 9, 13, 15] {
                    hit(3, s, 60, if s == 7 { 69 } else { 40 }, 1);
                }
                for s in [3, 11] {
                    hit(1, s, 63, 29, 1);
                }
            } else if style == CinematicPhonk {
                for s in [3, 6, 10, 14] {
                    hit(3, s, 57, 62, 1);
                }
            } else if turn {
                for (s, k) in [(10, 67), (13, 60), (15, 55)] {
                    hit(3, s, k, 73, 1);
                }
            }
            if turn && build {
                for s in [0, 4, 6, 8, 10, 11, 12, 13] {
                    hit(1, s, 60, 43 + s as u8 * 4, 1);
                }
            } else if turn && drop {
                hit(1, 14, 62, 57, 1);
                hit(1, 15, 62, 45, 1);
            }
        } else if bridge || last {
            hit(0, 0, 60, 84, 1);
        }
        if !last && (!quiet || m > 1) {
            for s in 0..16 {
                if s % 2 == 0
                    || (!quiet
                        && (style == Lofi || (turn && s > 9) || (style == LiquidDnb && s % 4 == 1)))
                {
                    let v = match s % 4 {
                        2 => 78,
                        0 => 49,
                        _ => 34,
                    };
                    hit(
                        2,
                        s,
                        if s % 4 == 2 { 58 } else { 62 },
                        if quiet { v / 2 } else { v },
                        1,
                    );
                }
            }
        }
        let root = i32::from(self.root);
        // Chord roots and quality in natural minor. Breakdowns use the relative major.
        let (offset, minor) = if last {
            (0, true)
        } else if bridge {
            [(3, false), (-2, false), (-4, false), (-5, true)][m]
        } else {
            (match style {
                Lofi => [(0, true), (-5, true), (-4, false), (-2, false)],
                Synthwave => [(0, true), (-4, false), (3, false), (-2, false)],
                CinematicPhonk => [(0, true), (-4, false), (-5, true), (-2, false)],
                LiquidDnb => [(-4, false), (-2, false), (0, true), (3, false)],
            })[m]
        };
        let base = root + offset;
        let third = if minor { 3 } else { 4 };
        let chord = [
            base,
            base + third,
            base + 7,
            base + if style == Lofi {
                if minor || offset == -2 { 10 } else { 11 }
            } else {
                12
            },
        ];
        if !intro || bar == 3 {
            let bass: &[u64] = match style {
                _ if quiet => &[0, 8],
                CinematicPhonk => &[0, 6, 11],
                LiquidDnb => &[0, 5, 10, 14],
                Synthwave => &[0, 2, 4, 6, 8, 10, 12, 14],
                Lofi => &[0, 6, 10],
            };
            for &s in bass {
                let jump = if style == Synthwave && s % 8 == 6 {
                    12
                } else if s >= 10 && m == 1 {
                    7
                } else {
                    0
                };
                let level = if quiet {
                    59
                } else if style == Synthwave {
                    82
                } else {
                    92
                };
                hit(4, s, base + jump, level, 4);
            }
        }
        for (j, &k) in chord.iter().enumerate() {
            hit(
                7,
                0,
                k,
                if quiet {
                    86
                } else if drop {
                    80
                } else {
                    61
                },
                16,
            );
            let stabs: &[u64] = match style {
                _ if last => &[0],
                CinematicPhonk if drop => &[0, 6, 11],
                Lofi => {
                    if m.is_multiple_of(2) {
                        &[0, 7, 12]
                    } else {
                        &[2, 9]
                    }
                }
                LiquidDnb => &[0, 10],
                _ => &[0, 8],
            };
            for &s in stabs {
                let v = if style == CinematicPhonk && drop {
                    92
                } else if singing {
                    57
                } else if drop {
                    73
                } else {
                    61
                };
                hit(
                    5,
                    s,
                    if j == 3 && style != Lofi { k - 24 } else { k },
                    if j == 3 { v / 2 } else { v },
                    5,
                );
            }
        }
        if singing && drop && style == CinematicPhonk && !last {
            for s in [3, 6, 11, 14] {
                hit(
                    6,
                    s,
                    base + if s == 11 { 19 } else { 12 },
                    if s == 6 { 62 } else { 41 },
                    2,
                );
            }
        }
        // Call and response. Leave foreground space around the ends of vocal lines.
        let active = !singing || (turn && style != CinematicPhonk);
        if active {
            let order = if (bar / 4 + self.seed % 2).is_multiple_of(2) {
                [0, 1, 2, 3, 2, 1, 0, 2]
            } else {
                [2, 3, 1, 0, 1, 2, 3, 2]
            };
            for (j, &degree) in order.iter().enumerate() {
                let s = j as u64 * 2;
                if (singing && s < 12) || (style != Synthwave && ![0, 3, 5, 7].contains(&j)) {
                    continue;
                }
                let key = chord[degree] + if style == Lofi { 0 } else { 12 };
                if !singing
                    && !last
                    && (build || drop)
                    && let Some(seq) = motif
                {
                    // Snap the generated interval to the key. Keep the network's rests and syncopation.
                    for t in s..s + 2 {
                        if let Some(note) = seq[t as usize] {
                            let degree = (i32::from(note) - 60).rem_euclid(12);
                            let interval = [0, 2, 3, 5, 7, 8, 10, 12]
                                .into_iter()
                                .min_by_key(|n| (n - degree).abs())
                                .unwrap();
                            hit(
                                6,
                                t,
                                if t == 0 {
                                    base + 12
                                } else {
                                    root + 12 + interval
                                },
                                72,
                                2,
                            );
                        }
                    }
                } else {
                    hit(
                        6,
                        s,
                        if last { root + 12 } else { key },
                        if singing { 44 } else { 75 },
                        2,
                    );
                }
            }
        }
        parts
    }
}
