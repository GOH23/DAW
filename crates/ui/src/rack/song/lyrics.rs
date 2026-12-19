//! Original example lines. A space separates sung units, not written words.
//! The caller can supply a replacement libretto without touching the model.
use super::{Style, Voice};
use anyhow::{Context, Result, ensure};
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

fn timing(n: usize) -> &'static [u64] {
    match n {
        4 => &[2, 6, 16, 20],
        5 => &[2, 6, 12, 16, 22],
        6 => &[2, 5, 8, 14, 18, 22],
        7 => &[2, 5, 8, 12, 16, 19, 22],
        8 => &[2, 4, 7, 10, 14, 16, 19, 23],
        9 => &[2, 4, 6, 8, 11, 14, 16, 19, 22],
        _ => &[2, 4, 6, 8, 10, 13, 16, 18, 20, 23],
    }
}

// Degrees of natural minor. Each phrase crosses one harmonic boundary.
const CURVES: [[usize; 10]; 8] = [
    [2, 3, 4, 3, 2, 1, 2, 4, 3, 2],
    [1, 2, 4, 5, 4, 3, 1, 2, 3, 1],
    [2, 4, 5, 4, 3, 5, 4, 3, 2, 4],
    [3, 4, 5, 6, 7, 6, 4, 5, 6, 7],
    [7, 6, 4, 5, 4, 2, 3, 5, 4, 2],
    [2, 4, 4, 5, 4, 3, 2, 1, 3, 1],
    [4, 5, 7, 8, 7, 6, 5, 7, 6, 4],
    [5, 4, 3, 2, 1, 2, 1, 0, 1, 0],
];

pub fn scores(style: Style, voice: Voice, text: &str, bpm: u16, root: u8) -> Result<Vec<Score>> {
    ensure!(text.len() <= 8192, "Слишком длинная партитура");
    let lines: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    ensure!(
        lines.len() == 8,
        "Нужно 8 строк · 4 для куплета и 4 для припева"
    );
    let mut scores = Vec::new();
    for (i, line) in lines.into_iter().enumerate() {
        let words: Vec<_> = line.split_whitespace().collect();
        let n = words.len();
        ensure!(
            (4..=10).contains(&n),
            "Строка {} · нужно 4–10 слогов",
            i + 1
        );
        let chant = style == Style::CinematicPhonk && matches!(i, 4 | 6) && n == 6;
        let steps = if chant {
            &[2, 4, 6, 18, 20, 22]
        } else {
            timing(n)
        };
        let mut units = Vec::new();
        for (j, word) in words.iter().enumerate() {
            let (word, manual) = word
                .split_once('@')
                .map_or((*word, None), |(w, n)| (w, Some(n)));
            let (label, phones) = word
                .split_once('=')
                .context("Запись слога · текст=фонемы")?;
            ensure!(
                !label.is_empty() && label.len() <= 48 && phones.len() <= 32,
                "Проверьте слог в строке {}",
                i + 1
            );
            let (_, pickup_ms) = pickup(phones, language(voice))?;
            let degree = if chant {
                [2, 4, 4, 3, 5, if i == 4 { 3 } else { 7 }][j]
            } else if j == n - 1 {
                CURVES[i][9]
            } else {
                CURVES[i][j]
            };
            let key = root + [0, 2, 3, 5, 7, 8, 10, 12, 14][degree];
            let end = if chant && j == 2 {
                10
            } else {
                steps
                    .get(j + 1)
                    .copied()
                    .unwrap_or(if i == 3 || i == 7 { 28 } else { 30 })
            };
            let (key, start, end) = if let Some(spec) = manual {
                let values: Vec<_> = spec.split(',').collect();
                ensure!(
                    values.len() == 3,
                    "Укажите @MIDI,начало,конец в строке {}",
                    i + 1
                );
                (
                    values[0].parse::<u8>()?,
                    values[1].parse::<u64>()?,
                    values[2].parse::<u64>()?,
                )
            } else {
                (key, steps[j], end)
            };
            ensure!(
                (42..=84).contains(&key) && start >= 1 && start < end && end <= 32,
                "Проверьте ноту {label} в строке {}",
                i + 1
            );
            units.push(Unit {
                start: start * 240,
                length: (end - start) * 240,
                key,
                text: label.into(),
                phones: phones.into(),
                pickup_ms,
            });
        }
        let score = Score::annotated(bpm.into(), units);
        score.validate((44100. * 480. / bpm as f64).round() as usize, 44100)?;
        scores.push(score);
    }
    Ok(scores)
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
