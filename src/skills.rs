//! Resolve normal-live effects and snap support conditions before scoring.
use crate::{
    live::{Conversion, Cumulative, Effect, Gate, Slot},
    master::{Condition, Master, SkillEffect},
    num::{f, judgement_delta, score_delta},
    power::{matches_targets, Member, Snap},
};
mod prepared;
pub(crate) use prepared::{prepare, ControlPrograms, Played, Prepared};

enum Value {
    Static(bool),
    Life,
}
fn condition(master: &Master, row: &Condition, member: &Member) -> Option<Value> {
    match row.kind {
        5000 => {
            let value = matches_targets(master, member, &row.targets);
            Some(Value::Static(if row.positive { value } else { !value }))
        }
        4010 | 5020 => {
            if row.positive {
                Some(Value::Static(true))
            } else {
                None
            }
        }
        2001 => Some(Value::Life),
        _ => None,
    }
}
fn group<'a>(
    master: &'a Master,
    id: i32,
    member: &Member,
) -> Option<(bool, Option<&'a Condition>)> {
    if id <= 0 {
        return Some((true, None));
    }
    let sets = master.condition_sets.get(&id)?;
    if sets.is_empty() {
        return None;
    }
    let mut any = false;
    let mut life = None;
    for set in sets {
        let mut all = true;
        for id in set {
            let row = master.conditions.get(id)?;
            match condition(master, row, member)? {
                Value::Life => life = Some(row),
                Value::Static(false) => all = false,
                Value::Static(true) => {}
            }
        }
        if all {
            any = true;
        }
    }
    Some((any, life))
}
fn judgements(master: &Master, ids: &[i32]) -> Vec<usize> {
    ids.iter()
        .filter_map(|id| master.targets.get(id))
        .map(|r| r.judgement)
        .filter(|j| (1..=6).contains(j))
        .map(|j| j as usize)
        .collect()
}
fn at_level(rows: Option<&Vec<SkillEffect>>, level: i32) -> impl Iterator<Item = &SkillEffect> {
    rows.into_iter().flatten().filter(move |r| r.level == level)
}

// The full updater needs a trigger hit to execute a one-shot support effect.
fn has_conversion_trigger(row: &SkillEffect) -> bool {
    row.trigger_type != crate::full::effects::ONE_SHOT || row.trigger_group != 0
}

pub(crate) fn perfect_conversions<'a>(master: &'a Master, snap: &'a Snap)
    -> impl Iterator<Item = &'a SkillEffect> {
    snap.card.support_skills.iter().zip(snap.skill_levels)
        .filter(|(&id, _)| id != 0)
        .flat_map(|(&id, level)| at_level(master.support_skills.get(&id), level))
        .filter(|row| {
            row.kind == 12006 && has_conversion_trigger(row) && (1..=6).contains(&row.value)
                && row.value != 5 && judgements(master, &row.targets).contains(&5)
        })
}

/// The compact scorer represents one conversion triggered by the wearer's LIVE skill.
pub(crate) fn only_live_conversion(master: &Master, snap: &Snap) -> bool {
    let mut rows = snap.card.support_skills.iter().zip(snap.skill_levels)
        .filter(|(&id, _)| id != 0)
        .flat_map(|(&id, level)| at_level(master.support_skills.get(&id), level));
    let Some(row) = rows.next() else { return true; };
    if rows.next().is_some() || row.kind != 12006 || !(1..=5).contains(&row.value)
        || row.trigger_type != 1 || row.condition_group != 0 || row.release_group != 0
        || row.reset_group != 0 || row.execute_limit != 0 || row.cumulative_id != 0 {
        return false;
    }
    master.condition_sets.get(&row.trigger_group).and_then(|sets| match sets.as_slice() {
        [set] => match set.as_slice() { [id] => master.conditions.get(id), _ => None },
        _ => None,
    }).is_some_and(|condition| condition.kind == 4010 && condition.positive && condition.targets.is_empty())
}

/// A conversion on any teammate can make a LIFE guard relevant to an all-PERFECT play.
pub(crate) fn can_damage_perfect<'a>(
    master: &Master,
    snap: &Snap,
    wearers: impl Iterator<Item = &'a Member> + Clone,
) -> bool {
    perfect_conversions(master, snap).any(|row| {
        master.live.damage[row.value as usize] != 0.0 && wearers.clone().any(|member| {
            [row.condition_group, row.trigger_group].into_iter().all(|group_id| {
                !matches!(group(master, group_id, member), Some((false, _)))
            })
        })
    })
}
fn release_judgements(master: &Master, id: i32) -> Option<Vec<usize>> {
    if id <= 0 { return Some(Vec::new()); }
    let sets = master.condition_sets.get(&id)?;
    if sets.len() != 1 || sets[0].len() != 1 { return None; }
    let row = master.conditions.get(&sets[0][0])?;
    if row.kind != 1020 || !row.positive { return None; }
    let targets = judgements(master, &row.targets);
    Some((1..=6).filter(|judgement| targets.iter().any(|target| judgement <= target)).collect())
}
fn starts_with_live(master: &Master, id: i32) -> bool {
    master.condition_sets.get(&id).into_iter().flatten().flatten()
        .filter_map(|id| master.conditions.get(id))
        .any(|row| matches!(row.kind, 4010 | 5020))
}
/// 2001 scores every `unit` matching judgements inside the activation, capped by
/// the cumulative counter and the effect maximum.
fn climbing(master: &Master, row: &SkillEffect) -> Option<Cumulative> {
    let counter = master.cumulative.get(&row.cumulative_id)?;
    if counter.kind != 1000 {
        return None;
    }
    let judgements = judgements(master, &counter.targets);
    let unit = counter.values.first().copied()? as i32;
    if judgements.is_empty() || unit <= 0 {
        return None;
    }
    Some(Cumulative {
        judgements,
        unit,
        value: row.value,
        maximum: row.max_value,
        cap: if counter.cap < 1 { i32::MAX } else { counter.cap },
        seconds: f(row.seconds),
    })
}
pub fn resolve(
    master: &Master,
    member: &Member,
    snap: Option<&Snap>,
    unsupported: &mut Vec<String>,
) -> Slot {
    resolve_impl(master, member, snap, unsupported, false)
}

pub(crate) fn resolve_for_damage_free_ap_validation(
    master: &Master,
    member: &Member,
    snap: Option<&Snap>,
    unsupported: &mut Vec<String>,
) -> Slot {
    resolve_impl(master, member, snap, unsupported, true)
}

fn resolve_impl(
    master: &Master,
    member: &Member,
    snap: Option<&Snap>,
    unsupported: &mut Vec<String>,
    ignore_life_guards: bool,
) -> Slot {
    let mut effects = Vec::new();
    for row in at_level(
        master.live_skills.get(&member.card.live_skill_id),
        member.growth.live_skill_level,
    ) {
        if row.kind != 2000 && row.kind != 2004 {
            unsupported.push(format!("live:{}:{}", member.card.live_skill_id, row.kind));
            continue;
        }
        let Some((holds, life)) = group(master, row.condition_group, member) else {
            unsupported.push(format!("live-condition:{}", row.condition_group));
            continue;
        };
        if !holds {
            continue;
        }
        let Some(release_judgements) = release_judgements(master, row.release_group) else {
            unsupported.push(format!("live-release:{}", row.release_group));
            continue;
        };
        effects.push(Effect {
            kind: row.kind,
            delta: if row.kind == 2000 {
                score_delta(row.value)
            } else {
                judgement_delta(row.value)
            },
            seconds: f(row.seconds),
            gate: life
                .map(|r| Gate {
                    kind: 1,
                    value: r.values.first().copied().unwrap_or(0.0),
                    positive: r.positive,
                })
                .unwrap_or(Gate {
                    kind: 0,
                    value: 0.0,
                    positive: true,
                }),
            judgements: if row.kind == 2004 {
                judgements(master, &row.targets)
            } else {
                Vec::new()
            },
            release_judgements,
        });
    }
    let mut extension_ms = f(0.0);
    let mut recovery = 0;
    let mut cumulative = Vec::new();
    let mut convert = None;
    if let Some(snap) = snap {
        for (slot, &id) in snap.card.support_skills.iter().enumerate() {
            if id == 0 {
                continue;
            }
            for row in at_level(master.support_skills.get(&id), snap.skill_levels[slot]) {
                if ignore_life_guards && row.kind == 3003 {
                    continue;
                }
                let enabled = group(master, row.condition_group, member);
                let trigger = group(master, row.trigger_group, member);
                let (Some((enabled, _)), Some((triggered, _))) = (enabled, trigger) else {
                    unsupported.push(format!("support-condition:{id}"));
                    continue;
                };
                if !enabled || !triggered {
                    continue;
                }
                match row.kind {
                    15000 => extension_ms = f(extension_ms + f(row.value as f64)),
                    3001 => recovery += row.value,
                    12006 => {
                        if !(1..=6).contains(&row.value) {
                            unsupported.push(format!("support-conversion:{id}:{}", row.value));
                            continue;
                        }
                        if !has_conversion_trigger(row) {
                            continue;
                        }
                        convert = Some(Conversion {
                            judgements: judgements(master, &row.targets),
                            limit: if row.limit_count != 0 {
                                Some(row.limit_count as f64)
                            } else {
                                None
                            },
                            judgement: row.value as usize,
                            seconds: Some(f(row.seconds)),
                            at_start: !starts_with_live(master, row.trigger_group),
                        })
                    }
                    3003 => {}
                    2001 => match climbing(master, row) {
                        Some(factor) => cumulative.push(factor),
                        None => unsupported.push(format!("support:{id}:{}", row.kind)),
                    },
                    kind => unsupported.push(format!("support:{id}:{kind}")),
                }
            }
        }
    }
    Slot {
        effects,
        cumulative,
        extension_ms,
        recovery,
        convert,
    }
}
