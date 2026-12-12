//! Replay a fixed opening repair quota once per distinct JUST conversion.
//! The same judgement sequence drives every physical layout and skill order
//! only when no other effect can change it.
use super::{Chart, Criterion, HashMap, Master, Member, Performer, SkillEffect, Snap};
use crate::rewards::static_gk_group;
use std::sync::Arc;

#[derive(Default, Clone, Copy, PartialEq, Eq, Hash)]
struct Path {
    repairs: usize,
    converter: Option<(i32, i32, i32)>,
}
struct Program {
    path: Path,
    actor: Performer,
    slot: Arc<crate::live::Slot>,
}

type Scenario = (Path, Option<(i32, i32, i32)>);
type Compiled = (Chart, crate::just_bound::Compiler, [i32; 3]);

pub(super) struct Paths<'a> {
    master: &'a Master,
    members: &'a [Member],
    snaps: &'a [Snap],
    programs: HashMap<(usize, i32), Option<Program>>,
    charts: HashMap<Scenario, Option<Compiled>>,
    last_counts: Option<([usize; 5], [i32; 5], [i32; 3])>,
    ambiguous: std::collections::HashSet<i32>,
    view: Master,
}
impl<'a> Paths<'a> {
    pub(super) fn new(
        master: &'a Master,
        relaxed: &Master,
        chart: &Chart,
        members: &'a [Member],
        snaps: &'a [Snap],
    ) -> Option<Self> {
        if chart.setup.missions.as_slice() != [3, 3, 3]
            || chart.luck
            || !chart.play.frames.first()?.judged.is_empty()
            || chart.full.events.len() != 5
            || !chart
                .full
                .events
                .iter()
                .enumerate()
                .all(|(index, &(event, _))| event == index)
        {
            return None;
        }
        crate::rewards::JustContext::new(master, chart, members, snaps, true)?;
        // The game caches targets by raw effect ID across the skill tables.
        let mut masks = HashMap::default();
        let mut ambiguous = std::collections::HashSet::new();
        let mut groups = master
            .live_skills
            .values()
            .chain(master.support_skills.values())
            .flatten()
            .chain(
                master
                    .gekiso_skills
                    .values()
                    .chain(master.gekiso_support_skills.values())
                    .flat_map(|s| &s.effects),
            )
            .filter(|r| matches!(r.kind, 12006 | 13005));
        groups.try_for_each(|r| {
            let mask = r.targets.iter().try_fold(0u32, |mask, target| {
                Some(mask | 1u32.checked_shl(master.targets.get(target)?.judgement as u32)?)
            })?;
            if masks.insert(r.id, mask).is_some_and(|prior| prior != mask) {
                ambiguous.insert(r.id);
            }
            Some(())
        })?;
        let mut view = relaxed.clone();
        view.gekiso_support_skills = Arc::new(
            view.gekiso_support_skills
                .iter()
                .map(|(&id, skill)| {
                    let mut v = skill.clone();
                    v.effects.retain(|r| r.kind != 13005);
                    (id, v)
                })
                .collect(),
        );
        Some(Self {
            master,
            members,
            snaps,
            programs: HashMap::default(),
            charts: HashMap::default(),
            last_counts: None,
            ambiguous,
            view,
        })
    }
    fn program(
        &self,
        master: &Master,
        chart: &Chart,
        member: &Member,
        snapshot: Option<&Snap>,
    ) -> Option<Program> {
        let owner = Performer::from_member(master, member, snapshot);
        let mut path = Path::default();
        if let Some((id, level)) = owner.live_skill {
            if master.live_skills.get(&id)?.iter().any(|r| {
                r.level == level
                    && (!matches!(r.kind, 2000 | 2004)
                        || r.cumulative_id != 0
                        || r.trigger_group != 0
                        || r.reset_group != 0)
            }) {
                return None;
            }
        }
        for &(id, level) in &owner.support_skills {
            for r in master
                .support_skills
                .get(&id)?
                .iter()
                .filter(|e| e.level == level)
            {
                if matches!(r.kind, 15000 | 3001) {
                    continue;
                }
                if r.kind != 12006
                    || r.value != 3
                    || r.trigger_type != 1
                    || r.execute_limit != 1
                    || r.reset_group != 0
                    || r.release_group != 0
                    || r.limit_count <= 0
                    || !r.seconds.is_finite()
                    || r.seconds * 1000.0 < chart.music_length as f64 + 1000.0
                    || r.trigger_group == 0
                    || master
                        .condition_sets
                        .get(&r.trigger_group)?
                        .iter()
                        .all(Vec::is_empty)
                    || self.ambiguous.contains(&r.id)
                    || r.targets.iter().try_fold(0u32, |mask, target| {
                        Some(
                            mask | 1u32
                                .checked_shl(master.targets.get(target)?.judgement as u32)?,
                        )
                    })? != 6
                {
                    return None;
                }
                if static_gk_group(master, r.condition_group, &owner)?
                    && static_gk_group(master, r.trigger_group, &owner)?
                {
                    path.repairs = path.repairs.checked_add(r.limit_count as usize)?;
                }
            }
        }
        let mut actor = owner.support_only();
        actor.gekisou_support_skills.retain(|&(id, _)| {
            master
                .gekiso_support_skills
                .get(&id)
                .is_some_and(|skill| matches!(skill.mission_type, 3 | 4))
        });
        for &(id, level) in &actor.gekisou_support_skills {
            for r in master
                .gekiso_support_skills
                .get(&id)?
                .effects
                .iter()
                .filter(|e| e.level == level)
            {
                if !static_gk_group(master, r.condition_group, &owner)? {
                    continue;
                }
                match r.kind {
                    2001 if master.cumulative.get(&r.cumulative_id).is_some_and(|c| {
                        c.kind == 1000
                            && c.targets
                                .iter()
                                .all(|id| master.targets.get(id).is_some_and(|t| t.judgement == 6))
                    }) => {}
                    4004 => {}
                    13005
                        if !self.ambiguous.contains(&r.id)
                            && Self::perfect_trigger(master, r)
                            && path.converter.is_none() =>
                    {
                        path.converter = Some((id, level, r.id))
                    }
                    _ => return None,
                }
            }
        }
        let mut unsupported = Vec::new();
        let slot = crate::skills::resolve(&self.view, member, snapshot, &mut unsupported);
        if !unsupported.is_empty()
            || !slot.cumulative.is_empty()
            || slot
                .effects
                .iter()
                .any(|e| e.delta < 0 || e.judgements.contains(&3))
        {
            return None;
        }
        Some(Program {
            path,
            actor,
            slot: Arc::new(slot),
        })
    }
    fn perfect_trigger(master: &Master, row: &SkillEffect) -> bool {
        let phase = |group, kind| {
            group == 0
                || master.condition_sets.get(&group).is_some_and(|sets| {
                    sets.iter().flatten().all(|id| {
                        master
                            .conditions
                            .get(id)
                            .is_some_and(|c| c.positive && c.kind == kind)
                    })
                })
        };
        if row.trigger_type != 1
            || !phase(row.reset_group, 7010)
            || !phase(row.release_group, 7013)
            || row.cumulative_id != 0
        {
            return false;
        }
        let Some([set]) = master
            .condition_sets
            .get(&row.trigger_group)
            .map(Vec::as_slice)
        else {
            return false;
        };
        let [range, input] = set.as_slice() else {
            return false;
        };
        master
            .conditions
            .get(range)
            .is_some_and(|c| c.positive && c.kind == 7020)
            && master.conditions.get(input).is_some_and(|c| {
                c.positive
                    && c.kind == 1030
                    && !c.targets.is_empty()
                    && c.targets
                        .iter()
                        .all(|id| master.targets.get(id).is_some_and(|t| t.judgement == 5))
            })
    }
    pub(super) fn counts(&self, members: &[usize], snaps: &[i32]) -> Option<[i32; 3]> {
        let (team, assigned, counts) = self.last_counts?;
        (team == members && assigned == snaps).then_some(counts)
    }
    pub(super) fn cap(
        &mut self,
        chart: &Chart,
        team: &[usize],
        assigned: &[i32],
        power: f64,
        criterion: Criterion,
    ) -> Option<f64> {
        if criterion != Criterion::Mean {
            return None;
        }
        let (master, members, snaps) = (self.master, self.members, self.snaps);
        let mut path = Path::default();
        let mut converters = Vec::new();
        let mut slots = Vec::with_capacity(5);
        let mut actors = Vec::with_capacity(5);
        for (&m, &s) in team.iter().zip(assigned) {
            if !self.programs.contains_key(&(m, s)) {
                let row = self.program(
                    master,
                    chart,
                    &members[m],
                    (s >= 0).then(|| &snaps[s as usize]),
                );
                self.programs.insert((m, s), row);
            }
            let row = self.programs.get(&(m, s))?.as_ref()?;
            if let Some(key) = row.path.converter {
                if converters.len() == 2 {
                    return None;
                }
                let mut actor = row.actor.clone();
                actor.gekisou_support_skills.retain(|&(id, _)| id == key.0);
                converters.push((key, actor));
            }
            path.repairs = path.repairs.checked_add(row.path.repairs)?;
            slots.push(Arc::clone(&row.slot));
            actors.push(row.actor.clone());
        }
        // A pair of converters can fire on the same frame. Use the higher
        // ceiling from both owner orders, including when the leader is fixed.
        let mut upper = 0.0_f64;
        let mut counts = [0; 3];
        for _ in 0..converters.len().max(1) {
            path.converter = converters.first().map(|v| v.0);
            let key = (path, converters.get(1).map(|v| v.0));
            if self.charts.len() >= 16 && !self.charts.contains_key(&key) {
                return None;
            }
            let precise = self.charts.entry(key).or_insert_with(|| {
                // Newer JUST conversions have priority over the opening
                // GOOD repairs, which never satisfy the PERFECT counter.
                let mut grades = if converters.is_empty() {
                    chart.judgements.clone()
                } else {
                    let deck: Vec<_> = converters.iter().map(|v| v.1.clone()).collect();
                    crate::gekiso::context_fixed(master, chart, &deck, &[0])
                        .ok()?
                        .judgement
                        .as_ref()
                        .clone()
                };
                let mut left = path.repairs;
                for input in chart.play.frames.iter().flat_map(|frame| &frame.judged) {
                    let index = chart.score_note_index(input.note_id)?;
                    if left > 0 && matches!(grades[index], 1 | 2) {
                        grades[index] = 3;
                        left -= 1;
                    }
                }
                let combo = chart.combo(master, &grades).into_owned();
                let mut converted = chart.converted_judgements(&grades)?;
                converted.combo_factor = combo;
                let mut hits = [0; 3];
                for input in converted
                    .play
                    .frames
                    .iter()
                    .flat_map(|f| &f.judged)
                    .filter(|n| n.judgement == 6)
                {
                    let note = converted
                        .full
                        .notes
                        .get(input.note_id.checked_sub(1)? as usize)?;
                    if note.id != input.note_id {
                        return None;
                    }
                    for (range, &(start, end)) in converted.setup.fevers.iter().enumerate() {
                        if (start..=end).contains(&note.time_ms) {
                            hits[range] += 1;
                        }
                    }
                }
                Some((converted, crate::just_bound::Compiler::default(), hits))
            });
            let (chart, compiler, hits) = precise.as_mut()?;
            for i in 0..3 {
                counts[i] = counts[i].max(hits[i]);
            }
            let bound = compiler.upper(&self.view, chart, &actors).ok()??;
            upper = upper.max(bound.position_mean(&self.view, chart, &slots, power, true)?);
            converters.reverse();
        }
        self.last_counts = Some((team.try_into().ok()?, assigned.try_into().ok()?, counts));
        Some(upper)
    }
}
