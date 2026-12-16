//! Optimistic edits on one channel of the pattern visible to the user.
use crate::{EditorTab, Sampler, placement};
use anyhow::{Context, Result, ensure};
use project_model::{ChannelId, Note};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use studio_control::Notes;

fn read(s: &Sampler, channel: ChannelId) -> Result<Value> {
    let p = s.rack.pattern().context("Нет паттерна")?;
    let id = s.rack.pattern_id().0;
    let channels = s
        .rack
        .rows()
        .iter()
        .map(|r| json!({"channel":r.channel().0,"name":r.name(),"asset":r.asset().0}))
        .collect::<Vec<_>>();
    let data = serde_json::to_vec(&(
        std::process::id(),
        s.project_epoch,
        s.rack.bpm(),
        &channels,
        id,
        p,
        channel,
    ))?;
    let revision = format!("{:x}", Sha256::digest(data));
    let notes = p
        .notes
        .iter()
        .filter(|n| n.channel == channel)
        .collect::<Vec<_>>();
    Ok(
        json!({"pattern":id,"name":p.name,"channel":channel.0,"channels":channels,
        "revision":revision,"length":p.length,"ticks_per_beat":project_model::PPQ,
        "bpm":s.rack.bpm(),"note_count":notes.len(),
        "notes":notes.iter().take(256).map(|n|json!({"key":n.key,"start":n.start,"length":n.length,"velocity":n.velocity})).collect::<Vec<_>>() }),
    )
}

pub fn dispatch(s: &mut Sampler, req: Notes) -> Result<Value> {
    placement::ready(s)?;
    let channel = req
        .channel
        .map(ChannelId)
        .or_else(|| s.rack.selected_channel())
        .context("Выберите инструмент в Channel Rack")?;
    ensure!(
        s.rack.rows().iter().any(|r| r.channel() == channel),
        "Канал не найден"
    );
    let previous = read(s, channel)?;
    if req.notes.is_empty() {
        ensure!(
            req.revision.is_none() && !req.replace,
            "Пустой список для записи"
        );
        return Ok(previous);
    }
    ensure!(
        req.channel.is_some() && req.revision.as_deref() == previous["revision"].as_str(),
        "Обновите канал и ревизию через daw_notes"
    );
    ensure!(
        req.notes.len() <= 256 && previous["note_count"].as_u64().unwrap_or_default() <= 256,
        "Для этого канала доступно только чтение первых 256 нот"
    );
    let p = s.rack.pattern().context("Нет паттерна")?;
    let mut notes = if req.replace {
        Vec::new()
    } else {
        p.notes
            .iter()
            .filter(|n| n.channel == channel)
            .cloned()
            .collect()
    };
    ensure!(notes.len() + req.notes.len() <= 256, "До 256 нот на канал");
    for n in req.notes {
        ensure!(
            n.key <= 127
                && (1..=127).contains(&n.velocity)
                && n.length > 0
                && n.start
                    .checked_add(n.length)
                    .is_some_and(|end| end <= p.length),
            "Проверьте границы нот, высоту и velocity"
        );
        ensure!(
            !notes
                .iter()
                .any(|old| old.start == n.start && old.key == n.key),
            "Повторная атака той же ноты"
        );
        notes.push(Note {
            channel,
            start: n.start,
            length: n.length,
            key: n.key,
            velocity: n.velocity,
        });
    }
    notes.sort_by_key(|n| (n.start, n.key));
    let changed = s
        .rack
        .import_notes(channel, notes, &mut s.engine)
        .map_err(anyhow::Error::msg)?;
    s.rack.select_channel(channel);
    s.editor_tab = EditorTab::PianoRoll;
    let mut response = read(s, channel)?;
    response["changed"] = json!(changed);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_transaction_protects_later_edits_and_rejects_bad_batches() {
        let mut s = Sampler::default();
        s.rack
            .starter(crate::factory::kit(48000).unwrap(), &mut s.engine)
            .unwrap();
        let before = s.rack.pattern().unwrap().clone();
        let mut req = Notes {
            channel: Some(s.rack.rows()[0].channel().0),
            ..Default::default()
        };
        let r = dispatch(&mut s, req.clone()).unwrap();
        req.revision = r["revision"].as_str().map(str::to_owned);
        req.replace = true;
        req.notes = vec![
            "0,480,60,95".parse().unwrap(),
            "3800,240,64,100".parse().unwrap(),
        ];
        assert!(dispatch(&mut s, req.clone()).is_err());
        assert_eq!(s.rack.pattern(), Some(&before));
        req.notes[1].start = 960;
        let result = dispatch(&mut s, req.clone()).unwrap();
        assert_eq!(result["note_count"], 2);
        assert!(dispatch(&mut s, req.clone()).is_err());
        assert!(s.rack.undo(&mut s.engine).unwrap());
        assert_eq!(s.rack.pattern(), Some(&before));
        s.project_epoch += 1;
        assert!(dispatch(&mut s, req).is_err());
    }
}
