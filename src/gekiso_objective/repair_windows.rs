//! Grade and combo ceilings for teams with limited MISS/BAD conversion.
mod paths;
use std::sync::Arc;

use super::{
    conversion_masks, replay_bound, replay_combo_ceiling, Chart, Criterion, HashMap, Master,
    Member, Performer, SkillEffect, Snap,
};
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
// Highest grade attainable outside and inside a possible activation window.
struct RepairGrades([u8; 2]);
impl RepairGrades {
    fn join(self, other: Self) -> Self {
        Self([self.0[0].max(other.0[0]), self.0[1].max(other.0[1])])
    }
}

/// Bounds and assignment domains for one chart and one physical card pool.
pub(super) struct Prepared<'a> {
    paths: Option<paths::Paths<'a>>,
    master: &'a Master,
    members: &'a [Member],
    snapshots: &'a [Snap],
    relaxed: Master,
    power: Option<Arc<Vec<f64>>>,
    width: usize,
    rows: Vec<RepairGrades>,
    notes: HashMap<i32, usize>,
    roster: [usize; 5],
    options: Vec<Vec<i32>>,
    allowed: Vec<[bool; 5]>,
    suffix: [RepairGrades; 6],
    domain: u64,
    cache_limit: usize,
    joint_candidate: bool,
    variants: HashMap<
        RepairGrades,
        (
            Option<crate::rewards::DeterministicBound>,
            u64,
            Vec<super::shared::SharedPrice>,
        ),
    >,
}
impl<'a> Prepared<'a> {
    pub(super) fn new(
        master: &'a Master,
        relaxed: &Master,
        chart: &Chart,
        members: &'a [Member],
        snapshots: &'a [Snap],
        cache_limit: usize,
    ) -> Option<Self> {
        if chart.accuracy.miss_every == 0 && chart.accuracy.great == 0.0
            || chart.setup.missions.iter().any(|&mission| mission != 3)
            || chart
                .judge_frac
                .iter()
                .any(|value| !value.is_finite() || *value < 0.0)
            || chart
                .judge_frac
                .windows(2)
                .any(|values| values[0] > values[1])
        {
            return None;
        }
        let frames = &chart.play.frames;
        let ranges = &chart.setup.fevers;
        if ranges.len() != 3
            || frames
                .windows(2)
                .any(|pair| !(1..=40).contains(&pair[1].time_ms.saturating_sub(pair[0].time_ms)))
        {
            return None;
        }
        let mut closures = Vec::new();
        let mut previous_end = None;
        for &(start, end) in ranges {
            let start_frame = frames.partition_point(|frame| frame.time_ms < start);
            let end_frame = frames.partition_point(|frame| frame.time_ms < end);
            if start < 0
                || start_frame.saturating_add(3) >= end_frame
                || end_frame >= frames.len()
                || previous_end.is_some_and(|last: usize| last.saturating_add(3) >= start_frame)
            {
                return None;
            }
            // The conversion is applied before skill state changes in each frame.
            // An activation immediately before END can still be in EXECUTE on
            // the release frame, so allow it to survive until a later END.
            let safe_release = frames[end_frame - 1].judged.is_empty();
            closures.push((start_frame, end_frame, safe_release));
            previous_end = Some(end_frame);
        }
        let masks = conversion_masks(master);
        let mut notes = HashMap::default();
        let mut active = false;
        for (index, frame) in frames.iter().enumerate() {
            if closures.iter().any(|&(start, _, _)| start == index) {
                active = true;
            }
            for note in &frame.judged {
                if matches!(note.judgement, 1 | 2) {
                    notes.insert(note.note_id, usize::from(active));
                }
            }
            if closures.iter().any(|&(_, end, safe)| end == index && safe) {
                active = false;
            }
        }
        if notes.is_empty() && chart.accuracy.great == 0.0 {
            return None;
        }
        // The active-range checker must see every END even when no judgement
        // occurs. Factory builds these conditions in source order with AND
        // short-circuiting, so require it to be first.
        let group_requires_range = |group: i32| {
            let Some([set]) = master.condition_sets.get(&group).map(Vec::as_slice) else {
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
                    c.positive && matches!(c.kind, 1000 | 1010 | 1020 | 1030 | 1040)
                })
        };
        let must_release = |group: i32| {
            let Some([set]) = master.condition_sets.get(&group).map(Vec::as_slice) else {
                return false;
            };
            let [id] = set.as_slice() else { return false };
            master
                .conditions
                .get(id)
                .is_some_and(|c| c.positive && c.kind == 7013)
        };
        let classify = |row: &SkillEffect, member: &Performer, live: bool| {
            let grade = if row.kind == 13005 {
                6
            } else if row.kind == 12006 && (1..=6).contains(&row.value) {
                row.value as u8
            } else {
                return RepairGrades::default();
            };
            if masks.get(&row.id).is_none_or(|&targets| targets & 6 == 0)
                || crate::rewards::static_gk_group(master, row.condition_group, member)
                    == Some(false)
                || !live
                    && crate::rewards::static_gk_group(master, row.trigger_group, member)
                        == Some(false)
            {
                return RepairGrades::default();
            }
            let confined = !live
                && row.trigger_type == 1
                && group_requires_range(row.trigger_group)
                && must_release(row.release_group);
            RepairGrades([if confined { 0 } else { grade }, grade])
        };
        let width = snapshots.len() + 1;
        let mut rows = Vec::with_capacity(members.len() * width);
        for member in members {
            let actor = Performer::from_member(master, member, None);
            let normal = master
                .live_skills
                .get(&member.card.live_skill_id)
                .into_iter()
                .flatten()
                .filter(|row| row.level == member.growth.live_skill_level)
                .map(|row| classify(row, &actor, true));
            let gk = master
                .gekiso_skills
                .get(&member.card.gekiso_skill_id)
                .filter(|skill| matches!(skill.mission_type, 3 | 4))
                .into_iter()
                .flat_map(|skill| &skill.effects)
                .filter(|row| row.level == member.growth.gekiso_skill_level)
                .map(|row| classify(row, &actor, false));
            let base = normal
                .chain(gk)
                .fold(RepairGrades::default(), RepairGrades::join);
            rows.push(base);
            for snap in snapshots {
                let normal = snap
                    .card
                    .support_skills
                    .into_iter()
                    .zip(snap.skill_levels)
                    .flat_map(|(id, level)| {
                        master
                            .support_skills
                            .get(&id)
                            .into_iter()
                            .flatten()
                            .filter(move |row| row.level == level)
                    });
                let gk = snap
                    .card
                    .gekiso_support_skills
                    .into_iter()
                    .zip(snap.gekiso_skill_levels)
                    .flat_map(|(id, level)| {
                        master
                            .gekiso_support_skills
                            .get(&id)
                            .filter(|skill| matches!(skill.mission_type, 3 | 4))
                            .into_iter()
                            .flat_map(|skill| &skill.effects)
                            .filter(move |row| row.level == level)
                    });
                rows.push(
                    normal
                        .chain(gk)
                        .map(|row| classify(row, &actor, false))
                        .fold(base, RepairGrades::join),
                );
            }
        }
        if rows
            .iter()
            .all(|grade| *grade == RepairGrades::default() || grade.0 == [6, 6])
        {
            return None;
        }
        Some(Self {
            master,
            paths: paths::Paths::new(master, relaxed, chart, members, snapshots),
            relaxed: relaxed.clone(),
            power: None,
            members,
            snapshots,
            width,
            rows,
            notes,
            roster: [usize::MAX; 5],
            options: vec![],
            allowed: vec![[false; 5]; width],
            suffix: [RepairGrades::default(); 6],
            domain: 0,
            cache_limit,
            joint_candidate: false,
            variants: HashMap::default(),
        })
    }
    pub(super) fn for_joint_candidate(mut self) -> Self {
        self.joint_candidate = true;
        self
    }

    pub(super) fn domain_grade(&self, members: &[usize], options: &[Vec<i32>]) -> [u8; 2] {
        members
            .iter()
            .zip(options)
            .flat_map(|(&member, row)| {
                row.iter()
                    .map(move |&snap| self.rows[member * self.width + (snap + 1) as usize])
            })
            .fold(RepairGrades::default(), RepairGrades::join)
            .0
    }

    /// The joint search adds each chart's certified coefficient rows before
    /// pricing the common assignment of physical snapshots.
    pub(super) fn mean_rows(
        &mut self,
        chart: &Chart,
        members: &[usize],
    ) -> Option<(f64, Vec<f64>)> {
        self.upper(chart, members, &[], 0, 1.0, Criterion::Mean, None)?;
        self.variants
            .get(&self.suffix[0])?
            .0
            .as_ref()?
            .shared_assignment_mean_rows(members)
    }
    pub(super) fn set_power(&mut self, rows: Arc<Vec<f64>>) {
        if self
            .power
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &rows))
        {
            return;
        }
        for (bound, domain, prices) in self.variants.values_mut() {
            prices.clear();
            if let Some(bound) = bound {
                bound.snapshot_power(Arc::clone(&rows));
            }
            *domain = 0;
        }
        self.power = Some(rows);
    }

    /// Split physical options by the best grade allowed outside or inside a
    /// section. Every legal snapshot occurs in exactly one group in each row.
    pub(super) fn groups(
        &self,
        members: &[usize],
        options: &[Vec<i32>],
        inside: bool,
    ) -> Option<Vec<Vec<Vec<i32>>>> {
        let mut split = false;
        let groups = members
            .iter()
            .zip(options)
            .map(|(&member, options)| {
                let mut ids = [usize::MAX; 7];
                let mut groups = Vec::<Vec<i32>>::new();
                for &snap in options {
                    let grade = self.rows[member * self.width + (snap + 1) as usize].0
                        [usize::from(inside)] as usize;
                    if ids[grade] == usize::MAX {
                        ids[grade] = groups.len();
                        groups.push(Vec::new());
                    }
                    groups[ids[grade]].push(snap);
                }
                split |= groups.len() > 1;
                groups
            })
            .collect();
        split.then_some(groups)
    }

    pub(super) fn prepare(&mut self, members: &[usize], options: &[Vec<i32>]) {
        if self.roster == members && self.options == options {
            return;
        }
        self.roster.copy_from_slice(members);
        self.allowed.fill([false; 5]);
        for (slot, row) in options.iter().enumerate() {
            for &snap in row {
                self.allowed[(snap + 1) as usize][slot] = true;
            }
        }
        self.options = options.to_vec();
        self.domain += 1;
        for slot in (0..5).rev() {
            self.suffix[slot] = options[slot]
                .iter()
                .map(|&snap| self.rows[members[slot] * self.width + (snap + 1) as usize])
                .fold(self.suffix[slot + 1], RepairGrades::join);
        }
    }
    pub(super) fn just_counts(&self, members: &[usize], assigned: &[i32]) -> Option<[i32; 3]> {
        self.paths.as_ref()?.counts(members, assigned)
    }
    pub(super) fn order_ceilings(
        &mut self,
        chart: &Chart,
        members: &[usize],
        snaps: &[i32],
        power: f64,
    ) -> Option<[f64; 120]> {
        self.upper(chart, members, snaps, 5, power, Criterion::Mean, None)?;
        let grade = (0..5)
            .map(|slot| self.rows[members[slot] * self.width + (snaps[slot] + 1) as usize])
            .fold(RepairGrades::default(), RepairGrades::join);
        Some(
            self.variants
                .get(&grade)?
                .0
                .as_ref()?
                .formation_order_ceilings(members, snaps, power),
        )
    }

    pub(super) fn upper(
        &mut self,
        chart: &Chart,
        team: &[usize],
        assigned: &[i32],
        fixed: usize,
        power: f64,
        criterion: Criterion,
        pricing: Option<(f64, crate::search::Totals, f64)>,
    ) -> Option<f64> {
        if self.roster != team
            || assigned[..fixed]
                .iter()
                .enumerate()
                .any(|(slot, &snap)| !self.allowed[(snap + 1) as usize][slot])
        {
            return None;
        }
        if self.notes.is_empty() {
            if fixed != 5 { return None; }
            return self.paths.as_mut()?.cap(chart, team, assigned, power, criterion);
        }
        let grade = (0..fixed)
            .map(|slot| self.rows[team[slot] * self.width + (assigned[slot] + 1) as usize])
            .fold(self.suffix[fixed], RepairGrades::join);
        if grade == RepairGrades::default() || grade == RepairGrades([6, 6]) {
            return None;
        }
        // Once the local cache is full, the ordinary whole-pool upper bound still applies.
        if self.variants.len() >= self.cache_limit && !self.variants.contains_key(&grade) {
            return None;
        }
        let (bound, last, prices) = self.variants.entry(grade).or_insert_with(|| {
            let repaired = self
                .notes
                .iter()
                .filter(|&(_, &area)| grade.0[area] >= 3)
                .map(|(&id, _)| id)
                .collect();
            let combo = replay_combo_ceiling(self.master, chart, 0, Some(&repaired));
            let grades = chart
                .notes
                .iter()
                .zip(&chart.judgements)
                .map(|(note, &raw)| {
                    self.notes
                        .get(&note.id)
                        .map_or(raw, |&area| raw.max(usize::from(grade.0[area])))
                })
                .collect::<Vec<_>>();
            let mut bound = replay_bound(
                self.master,
                &self.relaxed,
                chart,
                self.members,
                self.snapshots,
                &combo,
                None,
                Some(&grades),
                &mut None,
                None,
                None,
            )
            .ok()
            .flatten();
            if let (Some(bound), Some(power)) = (&mut bound, &self.power) {
                if self.cache_limit >= 6 {
                    bound.retain_single_chart_prices();
                }
                bound.snapshot_power(Arc::clone(power));
            }
            (bound, 0, Vec::new())
        });
        let bound = bound.as_mut()?;
        if *last != self.domain {
            if self.joint_candidate {
                bound.prepare_fixed_score_assignment(&self.roster, &self.options);
            } else if criterion == Criterion::Mean {
                bound.prepare_mean_prices(&self.roster, &self.options);
            } else {
                bound.prepare_score_assignment(&self.roster, &self.options);
            }
            prices.clear();
            *last = self.domain;
        }
        let mut upper = bound.score_ceiling(team, assigned, fixed, power, criterion);
        if fixed == 5 {
            if let Some(precise) = self.paths.as_mut().and_then(|paths|
                paths.cap(chart, team, assigned, power, criterion))
            {
                upper = upper.min(precise);
            }
        }
        if let Some((base, totals, limit)) =
            pricing.filter(|&(_, _, limit)| fixed < 5 && upper >= limit && self.power.is_some())
        {
            if criterion == Criterion::Mean {
                if fixed == 0
                    && prices.is_empty()
                    && self
                        .options
                        .iter()
                        .map(Vec::len)
                        .fold(1usize, usize::saturating_mul)
                        >= 128
                {
                    if let Some((constant, rows)) = bound.shared_assignment_mean_rows(team) {
                        let profiles: Vec<_> = rows.into_iter().map(|value| [value; 5]).collect();
                        let powers = self.power.as_ref().unwrap();
                        let mut packed = Vec::with_capacity(self.width * 5);
                        for &member in team {
                            packed.extend_from_slice(
                                &powers[member * self.width..(member + 1) * self.width],
                            );
                        }
                        *prices = super::shared::SharedPrice::for_options(
                            base,
                            constant,
                            self.width,
                            &profiles,
                            &packed,
                            &self.options,
                        );
                    }
                }
                for price in prices.iter() {
                    upper = upper.min(price.upper(assigned, fixed));
                }
                if upper < limit {
                    return Some(upper);
                }
            }
            return Some(upper.min(bound.joint_score_ceiling(
                team,
                assigned,
                fixed,
                base,
                (totals, limit),
                criterion,
            )));
        }
        Some(upper)
    }
}
