//! Original example lines. A space separates sung units, not written words.
//! The caller can supply a replacement libretto without touching the model.
use super::{Style, Voice};
use anyhow::{Result, ensure};
use native_audio::{
    audio::singing::{Score, Unit},
    singer::pickup,
};

pub fn language(v: Voice) -> &'static str {
    match v {
        Voice::Ja => "ja",
        Voice::En => "en",
        Voice::Ru => "ru",
        Voice::El => "es",
    }
}
#[cfg(test)]
pub fn example(v: Voice) -> &'static str {
    match v {
        Voice::Ja => {
            "よ=y-o る=r-u の=n-o え=e き=k-i で=d-e
き=k-i み=m-i を=o ま=m-a つ=ts-u
あ=a め=m-e が=g-a や=y-a む=m-u ま=m-a で=d-e
こ=k-o こ=k-o に=n-i い=i て=t-e
は=h-a し=sh-i れ=r-e ひ=h-i か=k-a り=r-i
よ=y-o る=r-u を=o ぬ=n-u け=k-e て=t-e
ふ=f-u た=t-a り=r-i の=n-o あ=a し=sh-i お=o と=t-o
あ=a さ=s-a に=n-i な=n-a る=r-u"
        }
        Voice::En => {
            "Five=f-ay-v past=p-ae-s-t mid=m-ih-d night=n-ay-t ci=s-ih ty=t-iy blue=b-l-uw
Ev=eh-v ry=r-iy road=r-ow-d leads=l-iy-d-z back=b-ae-k to=t-uw you=y-uw
We=w-iy were=w-er sparks=s-p-aa-r-k-s on=aa-n o=ow pen=p-ax-n wires=w-ay-r-z
Burn=b-er-n ing=ih-ng holes=hh-ow-l-z in=ih-n bro=b-r-ow ken=k-ax-n skies=s-k-ay-z
Leave=l-iy-v a=ah light=l-ay-t on=aa-n for=f-ao-r me=m-iy
In=ih-n the=dh-ah last=l-ae-s-t train=t-r-ey-n home=hh-ow-m
Keep=k-iy-p a=ah seat=s-iy-t by=b-ay the=dh-ah win=w-ih-n dow=d-ow
Till=t-ih-l the=dh-ah day=d-ey light=l-ay-t comes=k-ah-m-z"
        }
        Voice::Ru => {
            "Ти=tj-i хо=h-A дыш=d-y-sh ит=i-t го=g-o род=r-A-t
На=n-a стек=s-tj-e-k ле=lj-e во=v-A да=d-a
Ча=ch-a сы=s-y о=A ста=s-t-a но=n-A ви=vj-i лись=lj-i-sj
Вэ=v-e том=t-A-m по=p-o ез=j-e-z де=dj-e
Не=nj-e га=g-A си=sj-i о=A гни=g-nj-i
Я=j-a е=j-e щё=shj-o впу=v-p-u ти=tj-i
По=p-A сле=s-lj-e дний=d-nj-i-j луч=l-u-ch за=z-a ок=o-k ном=n-o-m
Мы=m-y и=i дём=dj-o-m до=d-A мой=m-o-j"
        }
        Voice::El => {
            "Στου=s-t-u Νεί=n-i λου=l-u τη=t-i σι=s-i ω=o πή=p-i
Η=i ά=a μμος=m-o α=s-a να=n-a σαί=s-e νει=n-i
Χρυ=x-r-i σή=s-i φω=f-o τιά=t-y-a
Στον=s-t-o-n μαύ=m-a ρο=v-r-o ου=u ρα=r-a νό=n-o
Φα=f-a ρα=r-a ώ=o Φα=f-a ρα=r-a ώ=o
Στου=s-t-u Νεί=n-i λου=l-u το=t-o μαύ=m-a ρο=v-r-o νε=n-e ρό=r-o
Φα=f-a ρα=r-a ώ=o Φα=f-a ρα=r-a ώ=o
Α=a κό=k-o μα=m-a σε=s-e α=a κού=k-u ω=o"
        }
    }
}

/// Below the lead, sing the scale's third (or an octave for the chant).
/// Preserve every consonant and note boundary and ask the singer for a fresh take.
pub(super) fn harmony(lead: &Score, root: u8, style: Style) -> Score {
    let mut units = lead.units.clone();
    for u in &mut units {
        let step = (u.key + 24 - root) % 12;
        let interval = match style {
            Style::CinematicPhonk => 12,
            _ if matches!(step, 0 | 2 | 7) => 4,
            _ => 3,
        };
        u.key = if u.key >= 42 + interval {
            u.key - interval
        } else {
            u.key + 12 - interval
        };
    }
    Score::annotated(lead.bpm, units)
}

use super::{
    form::{Dice, Measure},
    words::Syllable,
};

/// Scale degrees may go below zero for pickup notes.
pub(super) fn interval(degree: i32) -> i32 {
    12 * degree.div_euclid(7) + [0, 2, 3, 5, 7, 8, 10][degree.rem_euclid(7) as usize]
}

pub(super) fn sing(
    words: &[Syllable],
    bars: &[Measure],
    root: u8,
    bpm: u16,
    voice: Voice,
    seed: u32,
    style: Style,
) -> Result<Score> {
    let mut rng = Dice(seed);
    let span = bars.len() as u64 * 16;
    let n = words.len();
    let mut lengths = vec![2u64; n];
    let mut start = if n > 13 { 1 } else { 2 };
    let mut available = span.saturating_sub(start + 2 + n as u64 * 2);
    // Leave room for breathing. Give stress, cadences and long vowels priority.
    let mut weights = vec![];
    for (i, w) in words.iter().enumerate() {
        let weight = if i + 1 == n {
            6
        } else if w.accent {
            5
        } else {
            1 + rng.draw(3)
        };
        weights.extend(std::iter::repeat_n(i, weight as usize));
    }
    while available > 0 {
        let i = weights[rng.draw(weights.len() as u32) as usize];
        lengths[i] += 1;
        available -= 1;
    }
    let mut units = Vec::new();
    let mut last = 2;
    for (i, w) in words.iter().enumerate() {
        let (key, on, end) = if let Some(spec) = w.manual {
            spec
        } else {
            ensure!(start < span, "Задайте время всех слогов длинной фразы");
            let m = &bars[start as usize / 16];
            let anchored = i == 0 || i + 1 == n || start % 4 == 0 || w.accent;
            let peak = (m.energy as i32 / 24) + if style == Style::CinematicPhonk { 2 } else { 1 };
            let rise = (std::f32::consts::PI * (i as f32 + 0.5) / n as f32).sin();
            let target = peak + (rise * 2.7).round() as i32 + i32::from(w.accent) - 1;
            let mut best = (i32::MIN, 0);
            for degree in -1i32..=9 {
                let chord = matches!((degree - m.degree).rem_euclid(7), 0 | 2 | 4);
                let travel = (degree - last).abs();
                let mut rank = rng.draw(21) as i32 - 5 * (degree - target).abs() - travel * 2;
                if anchored && chord {
                    rank += 24;
                }
                if travel > 4 {
                    rank -= 18;
                }
                if degree == last && i > 0 {
                    rank -= 9;
                }
                if i + 1 == n && (degree - m.degree).rem_euclid(7) == 0 {
                    rank += 10;
                }
                if rank > best.0 {
                    best = (rank, degree);
                }
            }
            last = best.1;
            let end = start + lengths[i];
            (u8::try_from(i32::from(root) + interval(last))?, start, end)
        };
        ensure!(
            end <= span && on < end,
            "Слог {} выходит за границы фразы",
            w.text
        );
        let (_, pickup_ms) = pickup(&w.phones, language(voice))?;
        units.push(Unit {
            start: on * 240,
            length: (end - on) * 240,
            key,
            text: w.text.clone(),
            phones: w.phones.clone(),
            pickup_ms,
        });
        start = end;
    }
    let score = Score::annotated(bpm.into(), units);
    score.validate(
        (44100. * span as f64 * 15. / bpm as f64).round() as usize,
        44100,
    )?;
    native_audio::singer::validate_timing(&score, language(voice))?;
    Ok(score)
}
