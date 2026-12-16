//! Strict, single-voice ABC subset for the editable score -> Piano Roll boundary.
#![forbid(unsafe_code)]

use project_model::{ChannelId, Note, PPQ, Pattern, Tick};
use std::{iter::Peekable, str::Chars};

type Input<'a> = Peekable<Chars<'a>>;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    NoteOff(u8),
    NoteOn { key: u8, velocity: u8 },
}

#[derive(Debug, PartialEq, Eq)]
pub struct MidiEvent {
    pub tick: Tick,
    pub channel: ChannelId,
    pub message: Message,
}

/// Emit from the edited pattern, so Piano Roll changes are included.
pub fn midi_events(pattern: &Pattern) -> Result<Vec<MidiEvent>> {
    let mut events = Vec::with_capacity(pattern.notes.len() * 2);
    for note in &pattern.notes {
        let end = note.start.checked_add(note.length).ok_or("note overflow")?;
        if end > pattern.length
            || note.length == 0
            || note.key > 127
            || !(1..128).contains(&note.velocity)
        {
            return Err("invalid note");
        }
        let channel = note.channel;
        events.push(MidiEvent {
            tick: note.start,
            channel,
            message: Message::NoteOn {
                key: note.key,
                velocity: note.velocity,
            },
        });
        events.push(MidiEvent {
            tick: end,
            channel,
            message: Message::NoteOff(note.key),
        });
    }
    events.sort_by_key(|event| (event.tick, matches!(event.message, Message::NoteOn { .. })));
    Ok(events)
}

/// Requires K:C or K:Am. Unsupported constructs are errors, never skipped notes.
pub fn abc_to_pattern(abc: &str, channel: ChannelId) -> Result<Pattern> {
    let mut pattern = Pattern::default();
    let mut unit = PPQ / 2;
    let mut body = false;
    let mut accidentals = [0i8; 128];
    for line in abc.lines() {
        let line = line.split('%').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if !body {
            let (field, value) = line.split_once(':').ok_or("missing key signature")?;
            match (field, value.trim()) {
                ("X", _) | ("M", "4/4") => {}
                ("T", title) => pattern.name = title.into(),
                ("L", value) => {
                    let denominator = value
                        .strip_prefix("1/")
                        .and_then(|s| s.parse::<Tick>().ok())
                        .filter(|&n| n.is_power_of_two() && (4 * PPQ).is_multiple_of(n))
                        .ok_or("unsupported L: unit")?;
                    unit = 4 * PPQ / denominator;
                }
                ("K", "C" | "Am") => body = true,
                _ => return Err("unsupported ABC header"),
            }
            continue;
        }
        let mut input = line.chars().peekable();
        while let Some(&symbol) = input.peek() {
            let mut keys = Vec::new();
            match symbol {
                c if c.is_whitespace() => {
                    input.next();
                    continue;
                }
                '|' => {
                    input.next();
                    accidentals.fill(0);
                    continue;
                }
                '"' => {
                    input.next();
                    let text: String = input.by_ref().take_while(|&c| c != '"').collect();
                    if text.is_empty() || input.peek().is_none() {
                        return Err("chord symbol must precede a note");
                    }
                    pattern.chords.push((pattern.length, text));
                    continue;
                }
                'z' => {
                    input.next();
                }
                '[' => {
                    input.next();
                    while input.next_if_eq(&']').is_none() {
                        let key = pitch(&mut input, &mut accidentals)?;
                        if keys.contains(&key) {
                            return Err("duplicate chord pitch");
                        }
                        keys.push(key);
                    }
                    if keys.is_empty() {
                        return Err("empty chord");
                    }
                }
                _ => keys.push(pitch(&mut input, &mut accidentals)?),
            }
            let length = duration(&mut input, unit)?;
            let start = pattern.length;
            pattern.length = start.checked_add(length).ok_or("pattern too long")?;
            for key in keys {
                pattern.notes.push(Note {
                    channel,
                    start,
                    length,
                    key,
                    velocity: 96,
                });
            }
        }
    }
    if pattern.length == 0 {
        return Err("empty score");
    }
    Ok(pattern)
}

fn pitch(input: &mut Input<'_>, accidentals: &mut [i8; 128]) -> Result<u8> {
    let change = match input.next_if(|c| matches!(c, '^' | '_' | '=')) {
        Some('^') => Some(1),
        Some('_') => Some(-1),
        Some(_) => Some(0),
        None => None,
    };
    let letter = input.next().ok_or("expected note")?;
    let mut key: i16 = match letter.to_ascii_uppercase() {
        'C' => 60,
        'D' => 62,
        'E' => 64,
        'F' => 65,
        'G' => 67,
        'A' => 69,
        'B' => 71,
        _ => return Err("unsupported ABC token"),
    };
    if letter.is_ascii_lowercase() {
        key += 12;
    }
    while let Some(mark) = input.next_if(|&c| c == ',' || c == '\'') {
        key += if mark == ',' { -12 } else { 12 };
        if !(0..128).contains(&key) {
            return Err("octave out of range");
        }
    }
    let accidental = &mut accidentals[key as usize];
    if let Some(value) = change {
        *accidental = value;
    }
    let key = key + i16::from(*accidental);
    if !(0..128).contains(&key) {
        return Err("pitch out of range");
    }
    Ok(key as u8)
}

fn number(input: &mut Input<'_>, default: Tick) -> Result<Tick> {
    let mut value = None;
    while let Some(digit) = input.next_if(char::is_ascii_digit) {
        let n: Tick = value.unwrap_or(0);
        value = Some(
            n.checked_mul(10)
                .and_then(|n| n.checked_add(digit as u64 - '0' as u64))
                .ok_or("length overflow")?,
        );
    }
    match value {
        Some(0) => Err("zero length"),
        _ => Ok(value.unwrap_or(default)),
    }
}

fn duration(input: &mut Input<'_>, unit: Tick) -> Result<Tick> {
    let ticks = unit
        .checked_mul(number(input, 1)?)
        .ok_or("duration overflow")?;
    let divisor = if input.next_if_eq(&'/').is_some() {
        number(input, 2)?
    } else {
        1
    };
    if !ticks.is_multiple_of(divisor) {
        return Err("duration falls between ticks");
    }
    Ok(ticks / divisor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_to_notes_to_ordered_midi() {
        let pattern = abc_to_pattern(
            "X:1\nM:4/4\nL:1/8\nK:C\n\"C\"[CEG]2 z2 c/2 c3/2 G2 |",
            ChannelId(5),
        )
        .unwrap();
        assert_eq!(pattern.length, PPQ * 4);
        assert_eq!(pattern.chords, [(0, "C".to_string())]);
        let events = midi_events(&pattern).unwrap();
        assert_eq!(events.len(), 12);
        assert!(events[..3].iter().all(|e| e.tick == 0));
        assert_eq!(events[6].tick, 1920);
        assert_eq!(events[7].tick, 2160);
        assert_eq!(events[7].message, Message::NoteOff(72));
        assert_eq!(
            events[8].message,
            Message::NoteOn {
                key: 72,
                velocity: 96
            }
        );
    }

    #[test]
    fn accidental_is_scoped_to_pitch_octave_and_bar() {
        let p = abc_to_pattern("K:Am\n^F F f | F _B, =B,", ChannelId(1)).unwrap();
        assert_eq!(
            p.notes.iter().map(|n| n.key).collect::<Vec<_>>(),
            [66, 66, 77, 65, 58, 59]
        );
    }

    #[test]
    fn rejects_unsupported_ambiguous_or_malformed_scores() {
        for abc in [
            "K:G\nF",
            "K:C\nC/0",
            "K:C\n[CE",
            "K:C\nC-D",
            "K:C\nC/7",
            "K:C\n(3DEF",
            "K:C\nC99999999999999999999999999",
        ] {
            assert!(abc_to_pattern(abc, ChannelId(1)).is_err(), "{abc}");
        }
    }
}
