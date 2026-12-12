//! Section-first ranking keeps a base-score floor and complete physical formations.
use super::*;
use crate::gekiso::sections::{Observation, OpponentSamples, ReplayOptions};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;

#[derive(Default)]
pub(crate) struct Reuse {
    actor_ids: HashMap<Performer, usize>,
    programs_by_id: Vec<Performer>,
    actors: HashMap<(usize, i32), Option<usize>>,
    metric_ranks: HashMap<[usize; 5], [f64; 2]>,
    ceilings: HashMap<Vec<usize>, [f64; 2]>,
    scores: HashMap<(Vec<usize>, Vec<i32>), Exact>,
    replay: Option<SectionReplay>,
}

struct SectionReplay {
    team: (Vec<usize>, Vec<i32>),
    details: Vec<Value>,
    summaries: Vec<Summary>,
    samples: Vec<crate::gekiso::sections::Observation>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary {
    pub metrics: [f64; 3],
    pub minimum: [f64; 3],
    pub maximum: [f64; 3],
    pub lower_decile: [f64; 3],
    pub range_scores: [f64; 3],
    pub base_mean: f64,
    pub bonus_mean: f64,
    pub total_mean: f64,
    pub wins: Option<[f64; 3]>,
    pub all_win: Option<f64>,
    pub samples: usize,
    pub sampled: bool,
    pub window: Option<crate::just_window::Window>,
}
impl Summary {
    fn record_metrics(&mut self, range: usize, mut values: Vec<f64>) {
        values.sort_unstable_by(f64::total_cmp);
        self.metrics[range] = values.iter().sum::<f64>() / values.len() as f64;
        self.minimum[range] = values[0];
        self.maximum[range] = values[values.len() - 1];
        self.lower_decile[range] = values[(values.len() - 1) / 10];
    }

    pub(crate) fn deterministic_reference(
        master: &Master,
        chart: &Chart,
        deck: &[Performer],
        power: i32,
        detail: &Value,
    ) -> Result<Option<(Self, live::Scores)>, String> {
        let scores = &detail["scores"];
        let Some((base_and_bonus, range_scores, orders)) = detail["baseAndBonus"].as_array()
            .zip(scores["rangeScores"].as_array())
            .zip(scores["scores"].as_array())
            .map(|((parts, ranges), orders)| (parts, ranges, orders))
            .filter(|(parts, ranges, orders)| parts.len() == 2 && ranges.len() == 3 && orders.len() == 120)
        else {
            return Ok(None);
        };
        let generation = crate::cancellation_generation();
        let metrics = gekiso::sections::metric_samples(master, chart, deck, &[0])?;
        if generation != crate::cancellation_generation() {
            return Err("cancelled".into());
        }
        let values: Vec<_> = orders.iter().map(|row| row.as_f64().unwrap()).collect();
        let scores = live::summarize(power, values);
        let mut summary = Self {
            base_mean: base_and_bonus[0].as_f64().unwrap(),
            bonus_mean: base_and_bonus[1].as_f64().unwrap(),
            range_scores: std::array::from_fn(|range| range_scores[range].as_f64().unwrap()),
            total_mean: scores.mean,
            samples: metrics.len(),
            ..Self::default()
        };
        for range in 0..3 {
            summary.record_metrics(range, metrics.iter().map(|row| f64::from(row[range])).collect());
        }
        Ok(Some((summary, scores)))
    }

    pub(crate) fn sampled_reference(
        master: &Master,
        chart: &Chart,
        deck: &[Performer],
        seeds: &[i32],
        power: i32,
    ) -> Result<Option<(Self, live::Scores)>, String> {
        if !(8..=32).contains(&seeds.len())
            || chart.setup.missions.as_slice() != [2, 2, 2]
            || chart.range_percent.len() != 3
            || !gekiso::replay_random(master, chart, deck)
            || gekiso::replay_condition(master, chart, deck, 7012)
            || !crate::rewards::deterministic_ranges(master, chart)
                .is_some_and(|ranges| ranges.windows(2).all(|pair| pair[0].1 < pair[1].0))
        {
            return Ok(None);
        }
        let generation = crate::cancellation_generation();
        let Some((scores, counts)) =
            gekiso::scored_distribution(master, chart, deck, seeds, power, true)?
        else {
            return Ok(None);
        };
        if counts.values().sum::<usize>() != seeds.len() * 120 {
            return Ok(None);
        }
        let metrics = gekiso::sections::metric_samples(master, chart, deck, seeds)?;
        if generation != crate::cancellation_generation() {
            return Err("cancelled".into());
        }
        let mut summary = Self {
            samples: metrics.len(),
            sampled: true,
            ..Self::default()
        };
        let n = summary.samples as f64;
        for range in 0..3 {
            summary.record_metrics(range, metrics.iter().map(|row| f64::from(row[range])).collect());
        }
        // Undo the native, integer-rounded rank awards before averaging.
        for ([total, a, b, c], count) in counts {
            let mut base = total;
            for (range, raw) in [a, b, c].into_iter().enumerate() {
                let award = crate::num::i32(
                    (i64::from(raw) * i64::from(chart.range_percent[range])) as f64 / 100.0,
                );
                base = base.wrapping_sub(award);
                summary.bonus_mean += f64::from(award) * count as f64;
                summary.range_scores[range] += f64::from(raw) * count as f64;
            }
            summary.base_mean += f64::from(base) * count as f64;
            summary.total_mean += f64::from(total) * count as f64;
        }
        summary.base_mean /= n;
        summary.bonus_mean /= n;
        summary.total_mean /= n;
        summary.range_scores.iter_mut().for_each(|score| *score /= n);
        Ok(Some((summary, scores.scores)))
    }

    pub fn of(rows: &[Observation], opponents: bool, random: bool) -> Self {
        let n = rows.len() as f64;
        let mut result = Self {
            samples: rows.len(),
            sampled: opponents || random,
            ..Self::default()
        };
        for range in 0..3 {
            result.record_metrics(range, rows.iter()
                .map(|row| f64::from(row.sections[range].metric)).collect());
            result.range_scores[range] = rows
                .iter()
                .map(|row| row.sections[range].score as f64)
                .sum::<f64>()
                / n;
        }
        result.base_mean = rows.iter().map(|row| row.base_score).sum::<f64>() / n;
        result.bonus_mean = rows.iter().map(|row| row.bonus).sum::<f64>() / n;
        result.total_mean = rows.iter().map(|row| row.total_score).sum::<f64>() / n;
        result.window = rows
            .iter()
            .filter_map(|row| row.window)
            .reduce(|mut a, b| {a.merge(b);a});
        if opponents {
            result.wins = Some(std::array::from_fn(|range| {
                rows.iter().filter(|row| row.ranks[range] == 1).count() as f64 / n
            }));
            result.all_win = Some(
                rows.iter()
                    .filter(|row| row.ranks.iter().all(|&rank| rank == 1))
                    .count() as f64
                    / n,
            );
        }
        result
    }
}

pub(crate) struct Plan {
    pub reuse: RefCell<Option<Reuse>>,
    pub incumbents: RefCell<Vec<Hit>>,
    pub full_master: Master,
    pub rank_percentages: Vec<Vec<i32>>,
    pub references: Vec<Summary>,
    pub opponents: Vec<Option<OpponentSamples>>,
    pub seeds: Vec<i32>,
    pub max_base_loss: f64,
    pub reference_base_mean: f64,
    pub base_bounds: bool,
    pub reference_hit: Option<Hit>,
    pub score_ceiling: Option<f64>,
    pub minimum_window: Option<crate::just_window::Policy>,
    pub window_traces: Vec<Option<crate::just_window::Trace>>,
}
impl Plan {
    pub(super) fn floor(&self) -> f64 {
        self.reference_base_mean * (1.0 - self.max_base_loss)
    }
    pub(super) fn pruning_floor(&self) -> f64 {
        if self.base_bounds { (self.floor() - 1e-8).next_down() } else { f64::NEG_INFINITY }
    }
    pub fn rank(&self, summaries: &[Summary], details: &[Value]) -> Exact {
        if self.minimum_window.is_some_and(|minimum| {
            summaries
                .iter()
                .filter_map(|row| row.window)
                .any(|window| !minimum.allows(&window))
        }) {
            return Exact {
                key: f64::NEG_INFINITY,
                detail: Value::Null,
            };
        }
        let count = summaries.len() as f64;
        let base = summaries.iter().map(|row| row.base_mean).sum::<f64>() / count;
        if base + 1e-8 < self.floor() {
            return Exact {
                key: f64::NEG_INFINITY,
                detail: Value::Null,
            };
        }
        let total = summaries.iter().map(|row| row.total_mean).sum::<f64>() / count;
        let ranges: [f64; 3] = std::array::from_fn(|range| {
            summaries
                .iter()
                .zip(&self.references)
                .map(|(row, baseline)| {
                    row.wins.map_or(
                        (row.metrics[range] + 1.0) / (baseline.metrics[range] + 1.0),
                        |wins| wins[range],
                    )
                })
                .sum::<f64>()
                / count
        });
        let weakest = ranges.into_iter().fold(f64::INFINITY, f64::min);
        let sum = ranges.iter().sum::<f64>();
        let versus = self.opponents.iter().any(Option::is_some);
        let key = if versus { sum } else { weakest };
        let secondary = if versus { weakest } else { sum };
        let performance = json!({"versus":versus,"sampled":summaries.iter().any(|row|row.sampled),"ranges":ranges,"baseMean":base,"referenceBaseMean":self.reference_base_mean,
            "bonusMean":summaries.iter().map(|r|r.bonus_mean).sum::<f64>()/count,"totalMean":total,"maxBaseLoss":self.max_base_loss,
            "baseline":self.references,"songs":summaries,"allWin":if versus {Some(summaries.iter().map(|r|r.all_win.unwrap_or(0.0)).sum::<f64>()/count)}else{None}});
        let mut exact = Exact {
            key,
            detail: json!({"songs":details,"sectionPerformance":performance,"sectionTie":[secondary,total],"scores":{"mean":total}}),
        };
        if let Some(window) = summaries
            .iter()
            .filter_map(|row| row.window)
            .reduce(|mut a, b| {a.merge(b);a})
        {
            exact.detail["justWindow"] = json!(window);
        }
        exact
    }
}
pub(super) fn tie(a: &Value, b: &Value) -> std::cmp::Ordering {
    a["sectionTie"][0]
        .as_f64()
        .unwrap_or(0.0)
        .total_cmp(&b["sectionTie"][0].as_f64().unwrap_or(0.0))
        .then_with(|| {
            a["sectionTie"][1]
                .as_f64()
                .unwrap_or(0.0)
                .total_cmp(&b["sectionTie"][1].as_f64().unwrap_or(0.0))
        })
}

/// A count ceiling for JUST-only charts whose only count effects add a
/// nonnegative amount per JUST. Each registered effect can contribute once
/// to a note, even if it activates repeatedly during the chart.
struct JustCountCeiling {
    member_bonus: Vec<i32>,
    notes: Vec<[i32; 3]>,
    raw: Vec<[i32; 3]>,
    members_convert: Vec<bool>,
    snaps_convert: Vec<bool>,
}

impl JustCountCeiling {
    fn new(env: &Environment<'_>, charts: &[Chart]) -> Option<Self> {
        let master = env.master;
        if !charts.iter().all(|chart| chart.setup.missions.as_slice() == [3; 3]
            && chart.setup.fevers.len() == 3
            && chart.setup.fevers.iter().all(|&(start, end)| 0 <= start && start < end && end < i32::MAX)
            && chart.setup.fevers.windows(2).all(|pair| pair[0].1 + 1 < pair[1].0)
            && chart.play.frames.windows(2).all(|frames| {
                chart.setup.fevers.windows(2).all(|ranges| {
                    i64::from(frames[1].time_ms) - i64::from(frames[0].time_ms)
                        < i64::from(ranges[1].0) - i64::from(ranges[0].1)
                })
            }))
        {
            return None;
        }

        let life = master.live.life_base as i32;
        let mut healthy = (1..=i32::MAX / 4).contains(&life);
        let damage_free = |grade: i32| grade == 0 || grade == 7
            || master.live.damage.get(grade as usize).is_some_and(|&damage| (damage as i32) <= 0);
        let one = |group, kind| master.condition_sets.get(&group).is_some_and(|sets| {
            matches!(sets.as_slice(), [set] if matches!(set.as_slice(), [id] if
                master.conditions.get(id).is_some_and(|c| c.kind == kind && c.positive)))
        });
        let mut convertible = [false; 8];
        let mut inspect = |effect: &crate::master::SkillEffect, gekiso| match effect.kind {
            2000..=2005 | 3003 | 3004 | 4004 | 15000 => Some(()),
            3001 => {
                healthy &= i64::from(effect.value) + 2 * i64::from(life) <= i64::from(i32::MAX);
                Some(())
            }
            12006 | 13005 => {
                let to = if effect.kind == 13005 { 6 } else { effect.value };
                healthy &= damage_free(to);
                if to == 6 {
                    for id in &effect.targets {
                        let grade = master.targets.get(id)?.judgement;
                        *convertible.get_mut(grade as usize)? = true;
                    }
                }
                Some(())
            }
            13000 if gekiso && effect.value >= 0 && effect.cumulative_id == 0
                && (effect.trigger_type == 1 && one(effect.trigger_group, 7010)
                    && effect.execute_limit == 1 && one(effect.reset_group, 7013)
                    && one(effect.release_group, 7013)
                    || effect.trigger_type == 2 && one(effect.trigger_group, 7020)
                    && effect.seconds == 0.0 && effect.release_group == 0
                    && effect.reset_group == 0 && effect.execute_limit == 0) => Some(()),
            _ => None,
        };

        let converts = |row: &crate::master::SkillEffect| row.kind == 13005 || row.kind == 12006 && row.value == 6;
        let mut members_convert = vec![false; env.members.len()];
        let mut snaps_convert = vec![false; env.snaps.len()];
        let mut effects = Vec::with_capacity(env.members.len());
        for (member, can_convert) in env.members.iter().zip(&mut members_convert) {
            if let Some(rows) = master.live_skills.get(&member.card.live_skill_id) {
                for row in rows.iter().filter(|row| row.level == member.growth.live_skill_level) {
                    *can_convert |= converts(row);
                    inspect(row, false)?;
                }
            }
            let mut buffs = Vec::new();
            if let Some(skill) = master.gekiso_skills.get(&member.card.gekiso_skill_id)
                .filter(|skill| matches!(skill.mission_type, 3 | 4))
            {
                for row in skill.effects.iter().filter(|row| row.level == member.growth.gekiso_skill_level) {
                    *can_convert |= converts(row);
                    inspect(row, true)?;
                    if row.kind == 13000 { buffs.push(row); }
                }
            }
            effects.push(buffs);
        }
        for (snap, can_convert) in env.snaps.iter().zip(&mut snaps_convert) {
            for (id, level) in snap.card.support_skills.into_iter().zip(snap.skill_levels) {
                for row in master.support_skills.get(&id).into_iter().flatten().filter(|row| row.level == level) {
                    *can_convert |= converts(row);
                    inspect(row, false)?;
                }
            }
            for (id, level) in snap.card.gekiso_support_skills.into_iter().zip(snap.gekiso_skill_levels) {
                if let Some(skill) = master.gekiso_support_skills.get(&id)
                    .filter(|skill| matches!(skill.mission_type, 3 | 4))
                {
                    for row in skill.effects.iter().filter(|row| row.level == level) {
                        *can_convert |= converts(row);
                        inspect(row, false)?;
                    }
                }
            }
        }

        let mut counts = Vec::with_capacity(charts.len());
        let mut raw_counts = Vec::with_capacity(charts.len());
        for chart in charts {
            let mut counts_by_range = [0_i32; 3];
            let mut raw = [0_i32; 3];
            for judged in chart.play.frames.iter().flat_map(|frame| &frame.judged) {
                let note = chart.full.notes.get(usize::try_from(judged.note_id.checked_sub(1)?).ok()?)?;
                if note.id != judged.note_id { return None; }
                healthy &= damage_free(judged.judgement);
                let can_convert = *convertible.get(judged.judgement as usize)?
                    && (!master.live.timing_types.contains(&note.judgement_type)
                        || master.live.just_types.contains(&note.judgement_type));
                if judged.judgement == 6 || can_convert {
                    for ((&(start, end), count), plain) in chart.setup.fevers.iter().zip(&mut counts_by_range).zip(&mut raw) {
                        if start <= note.time_ms && note.time_ms <= end {
                            *count = count.checked_add(1)?;
                            if judged.judgement == 6 { *plain += 1; }
                        }
                    }
                }
            }
            counts.push(counts_by_range);
            raw_counts.push(raw);
        }

        let condition_at = |id: &i32, life| {
            let condition = master.conditions.get(id)?;
            let &value = condition.values.first()?;
            let passed = match condition.kind {
                2000 => value < life,
                2001 => value <= life,
                2002 => life < value,
                2003 => life <= value,
                _ => return None,
            };
            Some(passed == condition.positive)
        };
        // The only LIFE changes allowed above are safe recoveries. Each
        // threshold predicate is monotone between the starting and cap values.
        let constant = |id| {
            let low = condition_at(id, f64::from(life))?;
            let high = condition_at(id, 2.0 * f64::from(life))?;
            (healthy && low == high).then_some(low)
        };
        let active = |group| {
            if group == 0 { return Some(true); }
            let sets = master.condition_sets.get(&group)?;
            if sets.is_empty() || sets.iter().any(Vec::is_empty) { return None; }
            let mut unknown = false;
            for set in sets {
                if set.iter().all(|id| constant(id) == Some(true)) { return Some(true); }
                unknown |= !set.iter().any(|id| constant(id) == Some(false));
            }
            if unknown { None } else { Some(false) }
        };
        let life_gate = |row: &crate::master::SkillEffect| {
            if row.trigger_type != 1 || !one(row.trigger_group, 7010) { return None; }
            let [set] = master.condition_sets.get(&row.condition_group)?.as_slice() else { return None; };
            let [id] = set.as_slice() else { return None; };
            let condition = master.conditions.get(id)?;
            if !(2000..=2003).contains(&condition.kind) { return None; }
            Some((condition.kind, condition.values.first()?.to_bits(), condition.positive))
        };
        let member_bonus = effects.into_iter().map(|rows| {
            // Both branches sample LIFE at the same range opening. At most
            // one can activate, including on charts where a MISS costs LIFE.
            if let [first, second] = rows.as_slice() {
                if let Some((kind, value, positive)) = life_gate(first) {
                    if first.trigger_group == second.trigger_group && life_gate(second) == Some((kind, value, !positive)) {
                        return Some(rows.iter().filter(|row| active(row.condition_group) != Some(false))
                            .map(|row| row.value).max().unwrap_or(0));
                    }
                }
            }
            rows.into_iter().filter(|row| active(row.condition_group) != Some(false))
                .try_fold(0_i32, |sum, row| sum.checked_add(row.value))
        }).collect::<Option<_>>()?;
        Some(Self { member_bonus, notes: counts, raw: raw_counts, members_convert, snaps_convert })
    }

    fn rank_upper(&self, members: &[usize], references: &[Summary], convertible: bool) -> Option<[f64; 2]> {
        self.count_upper(members, references, if convertible { &self.notes } else { &self.raw })
    }
    fn count_upper(&self, members: &[usize], references: &[Summary], counts: &[[i32;3]]) -> Option<[f64; 2]> {
        let multiplier = members.iter().try_fold(1_i32, |sum, &member| sum.checked_add(self.member_bonus[member]))?;
        // The simulator's float32 factor additions and integer counts are
        // exact in this domain.
        if multiplier > 1 << 24 { return None; }
        let mut ranges = [0.0; 3];
        for (notes, reference) in counts.iter().zip(references) {
            for range in 0..3 {
                let count = notes[range].checked_mul(multiplier)?;
                let reference = reference.metrics[range];
                if !reference.is_finite() || reference < 0.0 { return None; }
                ranges[range] += (f64::from(count) + 1.0) / (reference + 1.0);
            }
        }
        for range in &mut ranges { *range /= self.notes.len() as f64; }
        Some([ranges.into_iter().fold(f64::INFINITY, f64::min), ranges.iter().sum()])
    }
}

pub(super) struct Wrapper<'a, 'b> {
    pub base: &'b mut dyn Objective,
    pub env: &'b Environment<'a>,
    pub charts: &'b [Chart],
    pub music: &'b [Music],
    pub plan: &'b Plan,
    programs: HashMap<Performer, usize>,
    ids: HashMap<(usize, i32), usize>,
    assignment_classes: HashMap<(u32, usize), u32>,
    allow_matching: bool,
    fields: crate::support_aliases::ContextFields,
    actors: HashMap<(usize, i32), Option<usize>>,
    metric_ranks: HashMap<[usize; 5], [f64; 2]>,
    actor_ids: HashMap<Performer, usize>,
    programs_by_id: Vec<Performer>,
    metric_bounds: bool,
    perfect_judgements: bool,
    scores: HashMap<(Vec<usize>, Vec<i32>), Exact>,
    replay: Option<SectionReplay>,
    metric_master: Master,
    floor_rank: Option<[f64; 3]>,
    inert_snapshots: bool,
    just_count_ceiling: Option<JustCountCeiling>,
    require_converter: bool,
    position_rank: Option<[f64; 3]>,
    domain_team: Option<Team>,
    just_ceiling: Option<Vec<Chart>>,
    just_ceil_cache: HashMap<Vec<usize>, [f64; 2]>,
}
impl<'a, 'b> Wrapper<'a, 'b> {
    pub fn new(
        base: &'b mut dyn Objective,
        env: &'b Environment<'a>,
        charts: &'b [Chart],
        music: &'b [Music],
        plan: &'b Plan,
        floor_rank: Option<[f64; 3]>,
        allow_matching: bool,
    ) -> Self {
        let mut metric_master = env.master.clone();
        let reused = plan.reuse.borrow_mut().take().unwrap_or_default();
        let retain = |skills: &std::collections::BTreeMap<i32, crate::master::GekisoSkill>| {
            skills
                .iter()
                .map(|(&id, skill)| {
                    let mut skill = skill.clone();
                    skill
                        .effects
                        .retain(|row| !(2000..=2005).contains(&row.kind) && row.kind != 4004);
                    (id, skill)
                })
                .collect()
        };
        metric_master.gekiso_skills = Arc::new(retain(&env.master.gekiso_skills));
        metric_master.gekiso_support_skills = Arc::new(retain(&env.master.gekiso_support_skills));
        let inert_chart = charts.iter().all(|chart| {
            chart
                .setup
                .missions
                .iter()
                .all(|&mission| mission == 1 || mission == 3)
                && chart.judgements.iter().all(|&grade| grade >= 5)
                && chart
                    .notes
                    .iter()
                    .zip(&chart.judgements)
                    .all(|(note, &grade)| {
                        !env.master.live.just_types.contains(&note.judgement_type)
                            || !chart.setup.fevers.iter().zip(&chart.setup.missions).any(
                                |(&(start, end), &mission)| {
                                    mission == 3 && start <= note.time_ms && note.time_ms <= end
                                },
                            )
                            || grade == 6
                    })
        });
        let ap_snapshots = env.snaps.iter().all(|snap| {
            let normal = snap
                .card
                .support_skills
                .into_iter()
                .zip(snap.skill_levels)
                .filter(|&(id, _)| id != 0)
                .flat_map(|(id, level)| {
                    env.master
                        .support_skills
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .filter(move |row| row.level == level)
                });
            let inert = |row: &crate::master::SkillEffect| {
                (2000..=2005).contains(&row.kind)
                    || [15000, 3004, 12004, 4004].contains(&row.kind)
                    || row.kind == 3001 && row.value >= 0 && env.master.live.life_base == 1000.0
                    || row.kind == 12006
                        && row.targets.iter().all(|id| {
                            env.master
                                .targets
                                .get(id)
                                .is_some_and(|target| target.judgement < 5)
                        })
                    || row.kind == 13005
            };
            normal.clone().all(inert)
                && snap
                    .card
                    .gekiso_support_skills
                    .into_iter()
                    .zip(snap.gekiso_skill_levels)
                    .filter(|&(id, _)| id != 0)
                    .filter_map(|(id, level)| {
                        env.master
                            .gekiso_support_skills
                            .get(&id)
                            .map(|skill| (skill, level))
                    })
                    .filter(|(skill, _)| {
                        skill.mission_type == 4
                            || charts
                                .iter()
                                .any(|chart| chart.setup.missions.contains(&skill.mission_type))
                    })
                    .all(|(skill, level)| {
                        skill
                            .effects
                            .iter()
                            .filter(|row| row.level == level)
                            .all(|row| {
                                inert(row)
                                    && !(row.kind == 13005
                                        && skill.mission_type == 4
                                        && charts
                                            .iter()
                                            .any(|chart| chart.setup.missions.contains(&1)))
                            })
                    })
        });
        let inert_snapshots = inert_chart && ap_snapshots;
        let just_ceiling = if ap_snapshots
            && charts.iter().all(|chart| {
                chart.setup.missions.iter().all(|&mission| mission == 3)
                    && chart.judgements.iter().all(|&grade| grade >= 5)
            }) {
            Some(
                charts
                    .iter()
                    .map(|chart| {
                        let grades = chart
                            .notes
                            .iter()
                            .zip(&chart.judgements)
                            .map(|(note, &grade)| {
                                if env.master.live.just_types.contains(&note.judgement_type) {
                                    6
                                } else {
                                    grade
                                }
                            })
                            .collect::<Vec<_>>();
                        chart.converted_judgements(&grades).unwrap()
                    })
                    .collect(),
            )
        } else {
            None
        };
        let fields = crate::support_aliases::ContextFields::new(&metric_master);
        let metric_bounds = fields.owner_local() && plan.opponents.iter().all(Option::is_none)
            && charts.iter().all(|chart| !gekiso::uses_full_replay(env.master, chart, &plan.seeds));
        let perfect_judgements = charts.iter().all(|chart| chart.judgements.iter().all(|&grade| grade >= 5));
        let just_count_ceiling = ((charts.len() >= 16 || base.defer_positions()) && plan.opponents.iter().all(Option::is_none))
            .then(|| JustCountCeiling::new(env, charts)).flatten();
        Self {
            base,
            env,
            charts,
            music,
            plan,
            floor_rank,
            programs: HashMap::default(),
            ids: HashMap::default(),
            assignment_classes: HashMap::default(),
            allow_matching,
            fields,
            metric_master,
            inert_snapshots,
            just_count_ceiling,
            require_converter: false,
            position_rank: None,
            domain_team: None,
            just_ceiling,
            just_ceil_cache: reused.ceilings,
            actors: reused.actors,
            metric_ranks: reused.metric_ranks,
            programs_by_id: reused.programs_by_id,
            metric_bounds,
            perfect_judgements,
            actor_ids: reused.actor_ids,
            scores: reused.scores,
            replay: reused.replay,
        }
    }
    fn bound_key(&self, score: f64) -> f64 {
        if score < self.plan.pruning_floor() {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        }
    }
    fn program(&mut self, member: usize, snap: i32) -> usize {
        if let Some(&id) = self.ids.get(&(member, snap)) {
            return id;
        }
        let actor = Performer::from_member(
            self.env.master,
            &self.env.members[member],
            (snap >= 0).then(|| &self.env.snaps[snap as usize]),
        );
        let next = self.programs.len();
        let id = *self.programs.entry(actor).or_insert(next);
        self.ids.insert((member, snap), id);
        id
    }
    fn metric_actor(&mut self, member: usize, snap: i32) -> Option<usize> {
        if let Some(&cached) = self.actors.get(&(member, snap)) {
            return cached;
        }
        let id = self.build_metric_actor(member, snap).map(|actor| {
            *self.actor_ids.entry(actor.clone()).or_insert_with(|| {
                let id = self.programs_by_id.len();
                self.programs_by_id.push(actor);
                id
            })
        });
        self.actors.insert((member, snap), id);
        id
    }

    fn build_metric_actor(&mut self, member: usize, snap: i32) -> Option<Performer> {
        let full = Performer::from_member(
            self.env.master,
            &self.env.members[member],
            (snap >= 0).then(|| &self.env.snaps[snap as usize]),
        );
        if self.charts.iter().any(|chart| {
            gekiso::replay_random_skills(self.env.master, chart, std::slice::from_ref(&full))
        }) {
            return None;
        }
        let normal = full
            .live_skill
            .into_iter()
            .flat_map(|(id, level)| {
                self.env
                    .master
                    .live_skills
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(move |row| row.level == level)
            })
            .chain(full.support_skills.iter().flat_map(|&(id, level)| {
                self.env
                    .master
                    .support_skills
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(move |row| row.level == level)
            }));
        if normal.clone().any(|row| {
            !(2000..=2005).contains(&row.kind)
                && row.kind != 15000
                && !(row.kind == 3001
                    && row.value >= 0
                    && self.env.master.live.life_base == 1000.0)
                && !(row.kind == 12006
                    && self.perfect_judgements
                    && row.targets.iter().all(|id| {
                        self.env
                            .master
                            .targets
                            .get(id)
                            .is_some_and(|target| target.judgement < 5)
                    }))
        }) {
            return None;
        }
        let mut actor = full.gekiso_only();
        actor.gekisou_support_skills.retain(|&(id, level)| {
            self.metric_master
                .gekiso_support_skills
                .get(&id)
                .is_some_and(|skill| {
                    (skill.mission_type == 4
                        || self
                            .charts
                            .iter()
                            .any(|chart| chart.setup.missions.contains(&skill.mission_type)))
                        && skill.effects.iter().any(|row| row.level == level)
                })
        });
        let rows: Vec<_> = actor
            .gekisou_skill
            .into_iter()
            .filter_map(|(id, level)| {
                self.metric_master
                    .gekiso_skills
                    .get(&id)
                    .map(|skill| (skill, level))
            })
            .chain(
                actor
                    .gekisou_support_skills
                    .iter()
                    .filter_map(|&(id, level)| {
                        self.metric_master
                            .gekiso_support_skills
                            .get(&id)
                            .map(|skill| (skill, level))
                    }),
            )
            .flat_map(|(skill, level)| {
                skill.effects.iter().filter(move |row| row.level == level)
            })
            .collect();
        if rows.iter().any(|row| {
            !((11000..=11005).contains(&row.kind)
                || (12000..=12006).contains(&row.kind)
                || (13000..=13005).contains(&row.kind)
                || [3004, 4004].contains(&row.kind))
        }) {
            return None;
        }
        if rows.iter().any(|row| row.kind == 12006 && row.value < 5) {
            return None;
        }
        if rows
            .into_iter()
            .flat_map(|row| {
                [
                    row.trigger_group,
                    row.condition_group,
                    row.release_group,
                    row.reset_group,
                ]
            })
            .flat_map(|group| {
                self.metric_master
                    .condition_sets
                    .get(&group)
                    .into_iter()
                    .flatten()
                    .flatten()
            })
            .any(|id| {
                self.metric_master
                    .conditions
                    .get(id)
                    .is_some_and(|condition| condition.kind == 4011)
            })
        {
            return None;
        }
        self.fields.normalize(&self.metric_master, &mut actor);
        Some(actor)
    }

    fn metric_rank(&mut self, team: &Team) -> Option<[f64; 2]> {
        if !self.metric_bounds { return None; }
        let mut key = [0; 5];
        for (slot, (&member, &snap)) in team.members.iter().zip(&team.snaps).enumerate() {
            key[slot] = self.metric_actor(member, snap)?;
        }
        if let Some(&cached) = self.metric_ranks.get(&key) {
            return Some(cached);
        }
        let deck = key.map(|id| self.programs_by_id[id].clone());
        // On one deterministic chart, a settled section below the incumbent's
        // weakest ratio rules out the entire formation, even before later sections play.
        let minimum = self.floor_rank.filter(|_| self.charts.len() == 1 && !self.charts[0].luck)
            .map(|floor| (floor[0], self.plan.references[0].metrics));
        let mut ranges = [0.0; 3];
        for (index, chart) in self.charts.iter().enumerate() {
            let runs = if chart.luck { self.plan.seeds.as_slice() } else { &self.plan.seeds[..1] };
            let mut totals = [0_i64; 3];
            for &seed in runs {
                let Some(observed) = gekiso::sections::metric_upper(
                    &self.metric_master, chart, &deck, seed, minimum,
                ).ok()? else {
                    let upper = [minimum.unwrap().0.next_down(), f64::INFINITY];
                    self.cache_metric_rank(key, upper);
                    return Some(upper);
                };
                for (total, value) in totals.iter_mut().zip(observed) {
                    *total += value as i64;
                }
            }
            for range in 0..3 {
                let mean = totals[range] as f64 / runs.len() as f64;
                ranges[range] += (mean + 1.0) / (self.plan.references[index].metrics[range] + 1.0);
            }
        }
        for value in &mut ranges {
            *value /= self.charts.len() as f64;
        }
        let rank = [ranges.into_iter().fold(f64::INFINITY, f64::min), ranges.iter().sum()];
        self.cache_metric_rank(key, rank);
        Some(rank)
    }

    fn cache_metric_rank(&mut self, key: [usize; 5], rank: [f64; 2]) {
        if self.metric_ranks.len() >= 32768 {
            if let Some(&first) = self.metric_ranks.keys().next() {
                self.metric_ranks.remove(&first);
            }
        }
        self.metric_ranks.insert(key, rank);
    }
    fn just_roster_upper(&mut self, members: &[usize]) -> Option<[f64; 2]> {
        if self.plan.opponents.iter().any(Option::is_some) || !self.fields.owner_local() {
            return None;
        }
        if let Some(value) = self.just_ceil_cache.get(members) {
            return Some(*value);
        }
        let charts = self.just_ceiling.as_ref()?;
        let length = charts.iter().map(|chart| chart.music_length).max()? as f64;
        let group_all = |group: i32, allowed: &dyn Fn(&crate::master::Condition) -> bool| {
            group == 0
                || self
                    .metric_master
                    .condition_sets
                    .get(&group)
                    .is_some_and(|sets| {
                        sets.iter()
                            .flatten()
                            .all(|id| self.metric_master.conditions.get(id).is_some_and(allowed))
                    })
        };
        for &member in members {
            let actor = Performer::from_member(self.env.master, &self.env.members[member], None);
            if let Some((id, level)) = actor.gekisou_skill {
                let skill = self.metric_master.gekiso_skills.get(&id)?;
                if ![3, 4].contains(&skill.mission_type) {
                    continue;
                }
                for row in skill.effects.iter().filter(|row| row.level == level) {
                    if row.kind == 3004 {
                        continue;
                    }
                    if ![13000, 13002].contains(&row.kind)
                        || row.value < 0
                        || row.limit_count != 0
                        || !(row.seconds == 0.0 && row.trigger_type == 2
                            || row.seconds * 1000.0 >= length)
                        || !group_all(row.condition_group, &|condition| {
                            [2000, 2001].contains(&condition.kind)
                        })
                        || !group_all(row.trigger_group, &|condition| {
                            condition.positive && [7010, 7020].contains(&condition.kind)
                        })
                        || !group_all(row.release_group, &|condition| {
                            condition.positive && condition.kind == 7013
                        })
                        || !group_all(row.reset_group, &|condition| {
                            condition.positive && condition.kind == 7010
                        })
                    {
                        return None;
                    }
                    if row.kind == 13000 && row.cumulative_id != 0 {
                        return None;
                    }
                    if row.kind == 13002 {
                        let cumulative = self.metric_master.cumulative.get(&row.cumulative_id)?;
                        if cumulative.kind != 1000
                            || cumulative.cap < 0
                            || cumulative.values.first().is_none_or(|value| *value <= 0.0)
                            || cumulative.targets.iter().any(|id| {
                                self.metric_master
                                    .targets
                                    .get(id)
                                    .is_none_or(|target| target.judgement != 6)
                            })
                        {
                            return None;
                        }
                    }
                }
            }
        }
        let deck = members
            .iter()
            .map(|&member| self.metric_actor(member, -1))
            .collect::<Option<Vec<_>>>()?;
        let actors: Vec<_> = deck.into_iter().map(|id| self.programs_by_id[id].clone()).collect();
        let mut ranges = [0.0; 3];
        for (index, chart) in self.just_ceiling.as_ref()?.iter().enumerate() {
            let observed = gekiso::sections::metrics(&self.metric_master, chart, &actors, 0).ok()?;
            for range in 0..3 {
                ranges[range] += (observed[range] as f64 + 1.0)
                    / (self.plan.references[index].metrics[range] + 1.0);
            }
        }
        for value in &mut ranges {
            *value /= self.charts.len() as f64;
        }
        let rank = [
            ranges.into_iter().fold(f64::INFINITY, f64::min),
            ranges.iter().sum(),
        ];
        if self.just_ceil_cache.len() >= 256 {
            self.just_ceil_cache.clear();
        }
        self.just_ceil_cache.insert(members.to_vec(), rank);
        Some(rank)
    }
}
impl Objective for Wrapper<'_, '_> {
    fn physical_positions(&self) -> bool { true }
    fn defer_positions(&self) -> bool {
        self.just_count_ceiling.is_some() && self.base.defer_positions()
    }
    fn position_bound(&mut self, members: &[usize], snaps: &[i32], totals: Totals) -> f64 {
        self.position_rank = None;
        if self.require_converter && self.just_count_ceiling.as_ref().is_some_and(|ceiling| {
            !snaps.iter().any(|&snap| snap >= 0 && ceiling.snaps_convert[snap as usize])
        }) {
            return f64::NEG_INFINITY;
        }
        let upper = self.base.position_bound(members, snaps, totals);
        if upper >= self.plan.pruning_floor() && !self.perfect_judgements {
            if let (Some(ceiling), Some(floor)) = (&self.just_count_ceiling, self.floor_rank) {
                if let Some(counts) = self.base.position_just_counts(members, snaps) {
                    if let Some([weakest,sum]) = ceiling.count_upper(members, &self.plan.references, &counts) {
                        let rank = [weakest, sum, self.plan.score_ceiling.unwrap_or(f64::INFINITY)];
                        self.position_rank = Some(rank);
                        if rank <= floor {
                            return f64::NEG_INFINITY;
                        }
                    }
                }
            }
        }
        self.bound_key(upper)
    }
    fn has_team_filter(&self) -> bool {
        true
    }
    fn filter_member_dominates(&self, _better: usize, _worse: usize) -> bool {
        false
    }
    fn filter_snap_dominates(&self, _member: usize, _better: i32, _worse: i32) -> bool {
        true
    }
    fn filter_permutation_invariant(&self) -> bool {
        false
    }
    fn feasible_team(&mut self, team: &Team, power: f64) -> Result<bool, String> {
        self.base.feasible_team(team, power)
    }
    fn feasible_assignment_domain(&self, members: &[usize], options: &[Vec<i32>]) -> bool {
        self.base.feasible_assignment_domain(members, options)
    }
    fn feasible_assignment(
        &self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        options: &[Vec<i32>],
    ) -> bool {
        self.base
            .feasible_assignment(members, assigned, from, options)
    }
    fn score_ties(&self) -> bool {
        true
    }
    fn ranked_bounds(&self) -> bool {
        true
    }
    fn rank_floor(&self) -> Option<[f64; 3]> {
        self.floor_rank
    }
    fn leaf_rank_ties(&self) -> bool {
        true
    }
    fn seed_ready(&self, detail: &Value) -> bool {
        detail["sectionPerformance"].is_object()
    }
    fn tie_rank(&self, hit: &Hit) -> [f64; 2] {
        [
            hit.detail["sectionTie"][0].as_f64().unwrap_or(0.0),
            hit.detail["sectionTie"][1].as_f64().unwrap_or(0.0),
        ]
    }
    fn skill(&mut self, member: usize, snap: i32) -> (f64, f64) {
        self.base.skill(member, snap)
    }
    fn member_bonus(&self, member: usize) -> f64 {
        self.base.member_bonus(member)
    }
    fn filter_preserves_snapshot_programs(&self) -> bool {
        self.allow_matching && self.metric_bounds
            && ((!self.base.has_team_filter() && self.plan.minimum_window.is_none()) || self.base.filter_preserves_snapshot_programs())
    }
    fn snap_program_class(&mut self, member: usize, snap: i32) -> Option<(u32, u8)> {
        let (score, quota) = self.base.snap_program_class(member, snap)?;
        // With identical base-score programs and section performers, the legal
        // maximum-power assignment preserves the section counts and score floor.
        let metric = self.metric_actor(member, snap)?;
        let next = self.assignment_classes.len() as u32;
        Some((*self.assignment_classes.entry((score, metric)).or_insert(next), quota))
    }
    fn conditional_snap_dominance(&self) -> bool {
        true
    }
    fn snap_dominance(&mut self, member: usize, snap: i32) -> Vec<f64> {
        let id = self.program(member, snap) as f64;
        let mut shape = self.base.snap_dominance(member, snap);
        shape.extend([id, -id]);
        shape
    }
    fn exchange_snap_equivalent(&mut self, member: usize, a: i32, b: i32) -> bool {
        self.program(member, a) == self.program(member, b)
            && self.base.exchange_snap_equivalent(member, a, b)
    }
    fn generic_assignment_product(&self) -> bool {
        // A section rank and a base-score product use different cutoffs.
        // The wide search already matches power and prices its score rows.
        self.just_count_ceiling.is_none()
    }
    fn product_base(&self) -> Option<f64> {
        self.base.product_base().filter(|_| self.plan.base_bounds)
    }
    fn joint_targets(&mut self, _limit: f64) -> Option<Vec<search::JointTarget>> {
        self.base.joint_targets(self.plan.pruning_floor())
    }
    fn bound(&mut self, t: Totals) -> f64 {
        let upper = self.base.bound(t);
        self.bound_key(upper)
    }
    fn prepare_members(&mut self, characters: &[Vec<usize>]) {
        self.base.prepare_members(characters);
    }
    fn prepare_leader(&mut self, leader: usize) {
        self.base.prepare_leader(leader);
    }
    fn prepare_member_domains_at(&mut self, leader: usize, power: &[f64], options: &[Vec<i32>]) {
        self.base.prepare_member_domains_at(leader, power, options);
    }
    fn early_member_bound(&mut self, members: &[usize], from: usize, _limit: f64) -> Option<f64> {
        let upper = self.base.early_member_bound(members, from, self.plan.pruning_floor())?;
        Some(self.bound_key(upper))
    }
    fn member_bound_at(
        &mut self,
        members: &[usize],
        t: Totals,
        left: usize,
        from: usize,
        _limit: f64,
    ) -> Option<f64> {
        let upper = self
            .base
            .member_bound_at(members, t, left, from, self.plan.pruning_floor())?;
        Some(self.bound_key(upper))
    }
    fn prepare_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        self.domain_team = None;
        // Without a converter, every physical layout is bounded by the
        // chart's original JUST count. Only a converter can break that tie.
        self.require_converter = self.defer_positions() && self.just_count_ceiling.as_ref().is_some_and(|ceiling| {
            if members.iter().any(|&m| ceiling.members_convert[m]) { return false; }
            let Some([primary, secondary]) = ceiling.rank_upper(members, &self.plan.references, false) else { return false; };
            let score = self.plan.score_ceiling.unwrap_or(f64::INFINITY);
            self.floor_rank.is_some_and(|floor| [primary, secondary, score] <= floor)
        });
        self.base.prepare_assignment(members, options);
    }
    fn partial_assignment_domains(&self) -> bool {
        false
    }
    fn refine_assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        if !self.metric_bounds && self.defer_positions() {
            self.base.refine_assignment_domains(members, options)
        } else { None }
    }
    fn assignment_domains(
        &mut self,
        members: &[usize],
        options: &[Vec<i32>],
    ) -> Option<Vec<Vec<Vec<i32>>>> {
        if !self.metric_bounds && self.defer_positions() {
            return self.base.assignment_domains(members, options);
        }
        if !self.metric_bounds || self.inert_snapshots || self.just_count_ceiling.is_some()
        {
            // The roster count ceiling already rejects the low-count side.
            // Apply the shared base-score bound before splitting by converters.
            return None;
        }
        let mut domains = Vec::new();
        for (&member, choices) in members.iter().zip(options) {
            let mut groups: Vec<(Option<usize>, Vec<i32>)> = Vec::new();
            for &snap in choices {
                let actor = self.metric_actor(member, snap);
                if let Some((_, group)) = groups
                    .iter_mut()
                    .find(|(key, _)| key == &actor)
                {
                    group.push(snap);
                } else {
                    groups.push((actor, vec![snap]));
                }
            }
            domains.push(groups.into_iter().map(|(_, group)| group).collect());
        }
        Some(domains)
    }
    fn prepare_assignment_domain(
        &mut self,
        members: &[usize],
        options: &[Vec<i32>],
        complete: bool,
    ) {
        if !self.metric_bounds && self.defer_positions() {
            self.domain_team = None;
            self.base.prepare_assignment_domain(members, options, complete);
            return;
        }
        self.domain_team = complete.then(|| Team {
            members: members.to_vec(),
            snaps: options.iter().map(|row| row[0]).collect(),
        });
        self.base.prepare_assignment(members, options);
    }
    fn cached_domain_rank_upper(&self, members: &[usize], options: &[Vec<i32>]) -> Option<[f64; 3]> {
        if !self.metric_bounds && self.defer_positions() {
            if self.require_converter && self.just_count_ceiling.as_ref().is_some_and(|ceiling|
                options.iter().flatten().all(|&snap| snap < 0 || !ceiling.snaps_convert[snap as usize]))
            {
                return Some([f64::NEG_INFINITY; 3]);
            }
            return None;
        }
        let mut key = [0; 5];
        for (slot, (&member, row)) in members.iter().zip(options).enumerate() {
            key[slot] = self.actors.get(&(member, row[0])).copied().flatten()?;
        }
        let rank = self.metric_ranks.get(&key)?;
        Some([rank[0], rank[1], self.plan.score_ceiling.unwrap_or(f64::INFINITY)])
    }
    fn domain_rank_upper(&mut self, floor: [f64; 3]) -> Option<[f64; 3]> {
        let team = self.domain_team.take()?;
        self.floor_rank = Some(floor);
        let rank = self.metric_rank(&team)?;
        Some([rank[0], rank[1], self.plan.score_ceiling.unwrap_or(f64::INFINITY)])
    }
    fn prepare_assignment_power(&mut self, power: f64) {
        self.base.prepare_assignment_power(power);
    }
    fn cheap_assignment_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
    ) -> f64 {
        let upper = self.base.cheap_assignment_bound(members, t, assigned, from);
        self.bound_key(upper)
    }
    fn assignment_options(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        _limit: f64,
    ) -> Option<Vec<i32>> {
        self.base.assignment_options(members, assigned, from, self.plan.pruning_floor())
    }
    fn assignment_order_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
        _limit: f64,
    ) -> Option<f64> {
        let upper =
            self.base
                .assignment_order_bound(members, t, assigned, from, self.plan.pruning_floor())?;
        Some(self.bound_key(upper))
    }
    fn interval(&mut self, team: &Team, t: Totals) -> (f64, f64) {
        let upper = self.base.interval(team, t).1;
        (f64::NEG_INFINITY, self.bound_key(upper))
    }
    fn leaf_rank_upper(&mut self, team: &Team, t: Totals) -> Option<[f64; 3]> {
        if self.defer_positions() && self.position_rank.is_some() {
            return self.position_rank;
        }
        if !self.defer_positions()
            && self.base.cheap_assignment_bound(&team.members, t, &team.snaps, 5) < self.plan.pruning_floor()
        {
            return Some([f64::NEG_INFINITY; 3]);
        }
        let metric = self.metric_rank(team)?;
        let score = self.plan.score_ceiling.unwrap_or(f64::INFINITY);
        Some([metric[0], metric[1], score])
    }
    fn roster_rank_upper(&mut self, members: &[usize]) -> Option<[f64; 3]> {
        let coarse = self.just_count_ceiling.as_ref()
            .and_then(|ceiling| ceiling.rank_upper(members, &self.plan.references, true));
        let score = self.plan.score_ceiling.unwrap_or(f64::INFINITY);
        if let Some([weakest, sum]) = coarse {
            if self.floor_rank.is_some_and(|floor| {
                weakest.total_cmp(&floor[0]).then_with(|| sum.total_cmp(&floor[1]))
                    .then_with(|| score.total_cmp(&floor[2])).is_le()
            }) {
                return Some([weakest, sum, score]);
            }
        }
        if self.defer_positions() {
            return coarse.map(|[primary, secondary]| [primary, secondary, score]);
        }
        let metric = if self.inert_snapshots {
            self.metric_rank(&Team {
                members: members.to_vec(),
                snaps: vec![-1; members.len()],
            })
        } else if coarse.is_none() {
            self.just_roster_upper(members)
        } else {
            None
        };
        let [weakest, sum] = metric.or(coarse)?;
        Some([weakest, sum, score])
    }
    fn exact(&mut self, team: &Team, _power: f64, _slots: &[f64]) -> Result<Exact, String> {
        self.score_team(team, f64::INFINITY)
            .map(|score| score.expect("unlimited section scoring"))
    }
    fn try_exact(&mut self, team: &Team, _power: f64, _slots: &[f64]) -> Result<Option<Exact>, String> {
        self.score_team(team, crate::clock::preparation_deadline())
    }
    fn try_evaluate(
        &mut self, team: &Team, power: f64, slots: &[f64], _cutoff: search::Cutoff,
    ) -> Result<Option<search::Evaluation>, String> {
        self.try_exact(team, power, slots).map(|score| score.map(search::Evaluation::Exact))
    }
}

impl Wrapper<'_, '_> {
    fn score_team(&mut self, team: &Team, deadline: f64) -> Result<Option<Exact>, String> {
        let key = (team.members.clone(), team.snaps.clone());
        if let Some(known) = self.scores.get(&key) {
            return Ok(Some(known.clone()));
        }
        if let Some(hit) = self
            .plan
            .reference_hit
            .as_ref()
            .filter(|hit| hit.team.members == team.members && hit.team.snaps == team.snaps)
        {
            return Ok(Some(Exact {
                key: hit.key,
                detail: hit.detail.clone(),
            }));
        }
        let members: Vec<_> = team
            .members
            .iter()
            .map(|&i| self.env.members[i].clone())
            .collect();
        let snaps: Vec<_> = team
            .snaps
            .iter()
            .map(|&i| (i >= 0).then(|| self.env.snaps[i as usize].clone()))
            .collect();
        let deck: Vec<_> = members
            .iter()
            .zip(&snaps)
            .map(|(member, snap)| Performer::from_member(self.env.master, member, snap.as_ref()))
            .collect();
        if self.replay.as_ref().is_none_or(|replay| replay.team != key) {
            self.replay = Some(SectionReplay {
                team: key,
                details: Vec::with_capacity(self.charts.len()),
                summaries: Vec::with_capacity(self.charts.len()),
                samples: Vec::new(),
            });
        }
        let replay = self.replay.as_mut().unwrap();
        for (index, (chart, music)) in self.charts.iter().zip(self.music).enumerate().skip(replay.details.len()) {
            if crate::clock::deadline_expired(deadline) {
                return Ok(None);
            }
            let power = power::team_power(
                self.env.master,
                self.env.player,
                &members,
                &snaps,
                0,
                Some(music),
                &[],
            )?;
            // The deterministic replay evaluates the complete layout in
            // shared score segments. A separate metric-only pass preserves
            // per-order JUST counts and never reconstructs integer awards
            // from a rounded average.
            if self.plan.opponents[index].is_none() && self.plan.window_traces[index].is_none()
                && replay.samples.is_empty() && chart.setup.missions.as_slice() == [3,3,3]
                && !gekiso::replay_random(&self.plan.full_master, chart, &deck)
            {
                let master = &self.plan.full_master;
                let scores = gekiso::replay_orders(master, chart, &deck, &[], power.total as i32)?;
                if let Some([base_mean, bonus_mean]) = scores.base_and_bonus {
                    let metrics = gekiso::sections::metric_samples(master, chart, &deck, &[0])?;
                    let mut summary = Summary {
                        base_mean, bonus_mean, range_scores: scores.range_scores,
                        total_mean: scores.scores.mean, samples: metrics.len(), ..Summary::default()
                    };
                    for range in 0..3 {
                        summary.record_metrics(range, metrics.iter().map(|row| f64::from(row[range])).collect());
                    }
                    replay.details.push(json!({"power":power.total,"slotPowers":power.slots,"detail":{"scores":scores.scores,"sectionPerformance":summary,"justWindow":summary.window}}));
                    replay.summaries.push(summary);
                    continue;
                }
            }
            let Some(rows) = crate::gekiso::sections::replay_until(
                &self.plan.full_master,
                chart,
                &deck,
                &self.plan.seeds,
                ReplayOptions {
                    power: power.total as i32,
                    opponents: self.plan.opponents[index].as_ref(),
                    window: self.plan.window_traces[index].as_ref(),
                    deadline,
                },
                &mut replay.samples,
            )? else {
                return Ok(None);
            };
            let summary = Summary::of(
                &rows,
                self.plan.opponents[index].is_some(),
                gekiso::replay_random(&self.plan.full_master, chart, &deck),
            );
            if self.plan.minimum_window.zip(summary.window).is_some_and(|(policy, window)| !policy.allows(&window)) {
                self.replay = None;
                return Ok(Some(Exact { key: f64::NEG_INFINITY, detail: Value::Null }));
            }
            let scores: Vec<_> = (0..120)
                .map(|order| {
                    rows.iter()
                        .skip(order)
                        .step_by(120)
                        .map(|row| row.total_score)
                        .sum::<f64>()
                        / (rows.len() / 120) as f64
                })
                .collect();
            replay.details.push(json!({"power":power.total,"slotPowers":power.slots,"detail":{"scores":live::summarize(power.total as i32, scores),"sectionPerformance":summary,
                "justWindow":summary.window}}));
            replay.summaries.push(summary);
        }
        let replay = self.replay.take().unwrap();
        let exact = self.plan.rank(&replay.summaries, &replay.details);
        if self.scores.len() >= (2048 / self.charts.len()).clamp(8, 128) {
            let first = self.scores.keys().next().cloned().unwrap();
            self.scores.remove(&first);
        }
        self.scores.insert(replay.team, exact.clone());
        Ok(Some(exact))
    }
}
impl Drop for Wrapper<'_, '_> {
    fn drop(&mut self) {
        self.plan.reuse.replace(Some(Reuse {
            actor_ids: std::mem::take(&mut self.actor_ids),
            actors: std::mem::take(&mut self.actors),
            metric_ranks: std::mem::take(&mut self.metric_ranks),
            programs_by_id: std::mem::take(&mut self.programs_by_id),
            ceilings: std::mem::take(&mut self.just_ceil_cache),
            scores: std::mem::take(&mut self.scores),
            replay: self.replay.take(),
        }));
    }
}
