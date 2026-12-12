//! Equal-weight objectives retain one formation across every selected chart.
use super::*;
use std::cmp::Ordering;
use crate::{
    event::{EventObjective, Route, RouteKind},
    objectives::{Criterion, LiveCore, LiveObjective, RescueCeiling},
    reward_plan::{Context, Fraction, Metric, Plan, Ranked},
    search::{self, Exact, Objective, Team, Totals},
};

// Five slots of three integer components each sum exactly in binary64 at this magnitude.
const EXACT_POWER_COMPONENT: u64 = 1 << 49;

struct ScoreOffers {
    power: Vec<(i32, f64)>,
    high: Vec<(i32, f64)>,
    low: Vec<(i32, f64)>,
    bonus: Vec<(i32, f64)>,
}

struct SongObjective<'a> {
    objective: Box<dyn Objective + 'a>,
    music: power::Music,
    bases: Arc<Vec<power::SlotBase>>,
    snap_power: Arc<Vec<f64>>,
    skills: Vec<(f64, f64)>,
    cap: f64,
    linear: Option<(f64, f64)>,
    unbounded: bool,
    slots: Arc<Vec<Vec<f64>>>,
    base_power: f64,
    opening: Vec<i32>,
    member_base: Vec<f64>,
    domain_power: Vec<f64>,
    ranking_totals: Totals,
    score_offers: Option<[Arc<ScoreOffers>; 5]>,
    offer_cache: Vec<rustc_hash::FxHashMap<Vec<i32>, Arc<ScoreOffers>>>,
    rescue_ceiling: Option<RescueCeiling>,
}
impl SongObjective<'_> {
    fn prepare_score_offers(&mut self, members: &[usize], options: &[Vec<i32>], width: usize) {
        let column = |snap: i32| if snap < 0 { width - 1 } else { snap as usize };
        let high = |a: &(i32, f64), b: &(i32, f64)| b.1.total_cmp(&a.1);
        let low = |a: &(i32, f64), b: &(i32, f64)| a.1.total_cmp(&b.1);
        self.score_offers = Some(std::array::from_fn(|slot| {
            // The leader changes a whole row's base, never its snapshot order.
            let cache = &mut self.offer_cache[members[slot]];
            if let Some(offer) = cache.get(&options[slot]) { return Arc::clone(offer); }
            let start = members[slot] * width;
            let offer = Arc::new(ScoreOffers {
                power: crate::assignment::snapshot_offers(&options[slot], |snap| self.snap_power[start + column(snap)], high),
                high: crate::assignment::snapshot_offers(&options[slot], |snap| self.skills[start + column(snap)].1, high),
                low: crate::assignment::snapshot_offers(&options[slot], |snap| self.skills[start + column(snap)].0, low),
                bonus: crate::assignment::snapshot_offers(&options[slot], |snap| {
                    if snap < 0 { 0.0 } else { self.objective.snap_bonus(snap as usize) }
                }, high),
            });
            if cache.len() >= 12 { cache.clear(); }
            cache.insert(options[slot].clone(), Arc::clone(&offer));
            offer
        }));
    }
    fn prefix_bonus(&self, members: &[usize], used: &[i32]) -> Option<f64> {
        let offers = self.score_offers.as_ref()?;
        Some(members.iter().enumerate().map(|(slot, &member)| {
            let bonus = if let Some(&snap) = used.get(slot) {
                if snap < 0 { 0.0 } else { self.objective.snap_bonus(snap as usize).max(0.0) }
            } else {
                crate::assignment::available_snapshot_offer(&offers[slot].bonus, used).unwrap_or(0.0).max(0.0)
            };
            self.objective.member_bonus(member) + bonus
        }).sum())
    }
    fn score_prefix_totals(
        &self, members: &[usize], assigned: &[i32], from: usize, width: usize, bonus: Option<f64>,
    ) -> Option<Totals> {
        let offers = self.score_offers.as_ref()?;
        let mut t = Totals::default();
        let used = &assigned[..from];
        for (slot, &member) in members.iter().enumerate() {
            let (power, skill, low) = if slot < from {
                let snap = assigned[slot];
                let col = if snap < 0 { width - 1 } else { snap as usize };
                let (low, high) = self.skills[member * width + col];
                (self.slots[slot][col].max(f64::NEG_INFINITY),
                    high.max(f64::NEG_INFINITY), low.min(f64::INFINITY))
            } else {
                let offer = &offers[slot];
                let power = offer.power.iter().find(|(snap, _)| *snap < 0 || !used.contains(snap))
                    .map(|&(snap, _)| self.slots[slot][if snap < 0 { width - 1 } else { snap as usize }])
                    .unwrap_or(f64::NEG_INFINITY);
                (power,
                    crate::assignment::available_snapshot_offer(&offer.high, used).unwrap_or(f64::NEG_INFINITY),
                    crate::assignment::available_snapshot_offer(&offer.low, used).unwrap_or(f64::INFINITY))
            };
            t.power = (t.power + power).next_up();
            t.skill = (t.skill + skill).next_up();
            t.skill_low += low;
        }
        t.bonus = bonus.or_else(|| self.prefix_bonus(members, used))?;
        Some(t)
    }
}
struct LinearGroup {
    song: usize,
    songs: Vec<usize>,
    base: f64,
    skills: Vec<f64>,
}
struct PartialPower {
    song: usize,
    cap: f64,
    suffix: Vec<[f64; 6]>,
}
impl PartialPower {
    fn new(song: usize, cap: f64, values: &[f64], groups: &[Vec<usize>]) -> Self {
        let mut suffix = vec![[f64::NEG_INFINITY; 6]; groups.len() + 1];
        suffix[groups.len()][0] = 0.0;
        for index in (0..groups.len()).rev() {
            suffix[index] = suffix[index + 1];
            let value = groups[index].iter().map(|&member| values[member]).fold(f64::NEG_INFINITY, f64::max);
            for count in 1..=5 {
                let previous = suffix[index + 1][count - 1];
                if previous.is_finite() { suffix[index][count] = suffix[index][count].max((previous + value).next_up()); }
            }
        }
        Self { song, cap, suffix }
    }
    fn bound(&self, values: &[f64], members: &[usize], from: usize, left: usize) -> f64 {
        members.iter().fold(self.suffix[from][left], |sum, &member| (sum + values[member]).next_up())
    }
}
fn linear_groups(songs: &[SongObjective<'_>]) -> Vec<LinearGroup> {
    if songs.iter().any(|song| song.linear.is_none_or(|(base, scale)| {
        !base.is_finite() || base < 0.0 || !scale.is_finite() || scale < 0.0
    }) || song.skills.iter().any(|skill| !skill.1.is_finite())) {
        return Vec::new();
    }
    let mut groups: Vec<LinearGroup> = Vec::new();
    for (index, song) in songs.iter().enumerate() {
        let (base, scale) = song.linear.unwrap();
        let group = groups.iter_mut().find(|group| {
            let other = &songs[group.song];
            song.music.music_type == other.music.music_type
                && song.snap_power == other.snap_power
                && song.bases.iter().zip(other.bases.iter()).all(|(a, b)| {
                    a.common == b.common && a.fixed_points == b.fixed_points
                })
        });
        let group = match group {
            Some(group) => group,
            None => {
                groups.push(LinearGroup { song: index, songs: Vec::new(), base: 0.0, skills: vec![0.0; song.skills.len()] });
                groups.last_mut().unwrap()
            }
        };
        group.songs.push(index);
        group.base = (group.base + base).next_up();
        for (total, skill) in group.skills.iter_mut().zip(&song.skills) {
            *total = (*total + (scale * skill.1.max(0.0)).next_up()).next_up();
        }
    }
    groups
}
struct JointNorm {
    rows: Vec<Vec<(i32, f64)>>,
    suffix: PartialPower,
    members: Vec<f64>,
    prices: f64,
    count: f64,
}
impl JointNorm {
    fn upper(&self, sum: f64) -> f64 {
        ((sum.next_up().max(0.0).powi(2).next_up() / (4.0 * self.count)).next_up()
            * (1.0 + 3e-12)).next_up()
    }
    fn prefix(&self, members: &[usize], from: usize, left: usize) -> f64 {
        self.upper((self.prices + self.suffix.bound(&self.members, members, from, left)).next_up())
    }
    fn roster(&self, members: &[usize], columns: usize, matching: &mut crate::assignment::Scratch) -> f64 {
        let rows = std::array::from_fn(|slot| self.rows[members[slot]].iter().map(|&(snap, value)|
            (if snap < 0 { columns + slot } else { snap as usize }, value)).collect());
        self.upper(matching.sparse_upper(&rows, columns))
    }
}

#[derive(Default)]
struct ChartPrefix {
    assigned: Vec<i32>,
    suffix: Vec<f64>,
    valid: bool,
}

struct Combined<'a> {
    master: &'a Master,
    player: &'a power::Player,
    members: &'a [power::Member],
    snaps: &'a [power::Snap],
    effects: &'a [master::EventEffect],
    songs: Vec<SongObjective<'a>>,
    linear_groups: Vec<LinearGroup>,
    power_groups: Vec<usize>,
    prepared_power_members: Option<Vec<usize>>,
    reuse_rank_power: bool,
    program_groups: Vec<usize>,
    leader_profiles: Vec<power::LeaderProfile>,
    options: Vec<Vec<i32>>,
    min_combo: i32,
    event: bool,
    prune_chart_replay: bool,
    ordinary_event: bool,
    event_snap_dominance: bool,
    event_other_snap: Vec<f64>,
    event_programs: Vec<u32>,
    event_bonus_floor: Option<(u64, Option<f64>)>,
    ordinary_cutoff: Option<[f64; 3]>,
    chart_prefixes: [ChartPrefix; 6],
    same_bonus: Option<f64>,
    cheap_prefix: Option<([i32; 5], usize, f64)>,
    domain_checked: Option<bool>,
    domain_rejected: bool,
    song_evaluations: u64,
    skipped_song_evaluations: u64,
    replay_order: Vec<usize>,
    replay_gaps: Vec<f64>,
    replay_order_refresh: u64,
    plan: Option<Plan>,
    affine: Option<f64>,
    leader: usize,
    domains: Vec<Vec<i32>>,
    joint_members: Vec<f64>,
    joint_suffix: Vec<[f64; 6]>,
    member_groups: Vec<Vec<usize>>,
    joint_frontiers: Vec<Vec<(f64, f64)>>,
    partial_power: Vec<PartialPower>,
    joint_slots: Vec<Vec<f64>>,
    joint_matching: crate::assignment::Scratch,
    joint_norm: Option<JointNorm>,
    joint_zero: bool,
    priority: Vec<f64>,
    floor: f64,
    reward_grid: Option<usize>,
    reward_cutoff: Option<Vec<RankCutoff>>,
    k: usize,
}

struct RankCutoff {
    value: Fraction,
    lower: f64,
    upper: f64,
    next: Option<f64>,
}

fn rank_bound_order(
    sums: impl IntoIterator<Item = f64>,
    songs: usize,
    cutoff: &[RankCutoff],
) -> Ordering {
    for (sum, level) in sums.into_iter().zip(cutoff) {
        let upper = (sum / songs as f64).next_up();
        if upper < level.lower {
            return Ordering::Less;
        }
        // A bound below the next attainable value can at most tie this level.
        if let Some(next) = level.next {
            if upper < next { continue; }
            return Ordering::Greater;
        }
        if upper > level.upper { return Ordering::Greater; }
        let Some(value) = Fraction::from_value(sum) else { return Ordering::Greater; };
        match value.divided(songs as u32).cmp(&level.value) {
            Ordering::Less => return Ordering::Less,
            Ordering::Greater => return Ordering::Greater,
            Ordering::Equal => {}
        }
    }
    Ordering::Equal
}

impl Combined<'_> {
    fn bonus_without_ties(&self) -> bool {
        self.plan.as_ref().is_some_and(|plan| plan.maximize_bonus && !plan.power_tie())
    }
    fn joint_linear(&self) -> bool {
        !self.event
            && self.songs.iter().all(|song| {
                song.linear.is_some_and(|(base, scale)| {
                    base.is_finite() && base >= 0.0 && scale.is_finite() && scale >= 0.0
                })
            })
    }
    fn joint_weight(&self, member: usize, snap: i32, caps: &[f64], slot: Option<usize>) -> f64 {
        let width = self.snaps.len() + 1;
        let col = if snap < 0 { width - 1 } else { snap as usize };
        let mut total = 0.0_f64;
        if !self.linear_groups.is_empty() {
            for group in &self.linear_groups {
                let song = &self.songs[group.song];
                let power = slot.map_or_else(
                    || song.member_base[member] + song.snap_power[member * width + col],
                    |slot| song.slots[slot][col],
                );
                let high = ((group.base * power).next_up()
                    + (caps[group.song] * group.skills[member * width + col]).next_up()).next_up();
                total = (total + high).next_up();
            }
            return (((total / self.songs.len() as f64).next_up()) * (1.0 + 3e-12)).next_up();
        }
        for (song, &cap) in self.songs.iter().zip(caps) {
            let (base, scale) = song.linear.unwrap();
            let power = slot.map_or_else(
                || song.member_base[member] + song.snap_power[member * width + col],
                |slot| song.slots[slot][col],
            );
            let skill = song.skills[member * width + col].1.max(0.0);
            let high =
                ((base * power).next_up() + (cap * (scale * skill).next_up()).next_up()).next_up();
            total = (total + high).next_up();
        }
        (((total / self.songs.len() as f64).next_up()) * (1.0 + 3e-12)).next_up()
    }
    // Per power group g, 2 sqrt(Pg * Sg) <= lambda*Pg + Sg/lambda.
    // Taking a Euclidean norm across groups, then the triangle inequality
    // across slots, gives one additive price per physical member/snapshot.
    fn joint_norm(&self, groups: &[Vec<usize>], caps: &[f64]) -> Option<JointNorm> {
        if self.linear_groups.is_empty() || groups.len() < 4 || self.snaps.len() > 4090 { return None; }
        let width = self.snaps.len() + 1;
        let mut scales = Vec::with_capacity(self.linear_groups.len());
        for group in &self.linear_groups {
            let peak = group.skills.iter().copied().fold(0.0_f64, f64::max);
            let scale = ((group.base + 4.0 * peak) / caps[group.song]).sqrt();
            if !scale.is_finite() || scale <= 0.0 { return None; }
            // Move the attainable rescue increment from the common base onto
            // its eligible edges. The matching can use its snapshot only once.
            let mut gain = 0.0_f64;
            let mut column = usize::MAX;
            let mut gains = vec![0.0; self.members.len()];
            for &index in &group.songs {
                let Some(rescue) = &self.songs[index].rescue_ceiling else { continue; };
                if column != usize::MAX && column != rescue.column { continue; }
                column = rescue.column;
                let factor = self.songs[index].linear?.1;
                gain = (gain + (rescue.maximum * factor).next_down()).next_down();
                for (entry, delta) in gains.iter_mut().zip(&rescue.gains) {
                    *entry = (*entry + (delta * factor).next_up()).next_up();
                }
            }
            let base = ((group.base - gain).next_up() / 5.0).next_up();
            scales.push((scale, base, column, gains));
        }
        let mut rows = Vec::with_capacity(self.members.len());
        let mut maxima = Vec::with_capacity(self.members.len());
        for (member, options) in self.domains.iter().enumerate() {
            let mut row = Vec::with_capacity(options.len());
            for &snap in options {
                let at = member * width + if snap < 0 { width - 1 } else { snap as usize };
                let mut norm = 0.0;
                for (group, &(scale, base, column, ref gains)) in self.linear_groups.iter().zip(&scales) {
                    let song = &self.songs[group.song];
                    let power = song.member_base[member] + song.snap_power[at];
                    let score = ((base + group.skills[at]).next_up() + if snap >= 0 && column == snap as usize { gains[member] } else { 0.0 }).next_up();
                    let weight = ((scale * power).next_up() + (score / scale).next_up()).next_up();
                    norm = (norm + (weight * weight).next_up()).next_up();
                }
                if !norm.is_finite() { return None; }
                row.push((snap, norm.sqrt().next_up()));
            }
            row.sort_unstable_by(|a,b| b.1.total_cmp(&a.1));
            maxima.push(row.first().map_or(f64::NEG_INFINITY, |entry| entry.1));
            rows.push(row);
        }
        let mut actors: Vec<_> = groups.iter().filter_map(|group| group.iter().copied()
            .max_by(|&a, &b| maxima[a].total_cmp(&maxima[b]))).collect();
        actors.sort_unstable_by(|&a, &b| maxima[b].total_cmp(&maxima[a]));
        actors.truncate(4);
        actors.push(self.leader);
        let columns = width + 4;
        let matrix: Vec<_> = actors.iter().map(|&actor| {
            let mut values = vec![-1e100; columns];
            for &(snap, value) in &rows[actor] {
                if snap < 0 { values[width-1..].fill(value); } else { values[snap as usize] = value; }
            }
            values
        }).collect();
        let mut matching = crate::assignment::Scratch::default();
        matching.maximum(&matrix, columns, Some(&mut [0; 5]));
        let prices = matching.column_prices(columns);
        let sum = prices[..width-1].iter().fold(0.0_f64, |sum, price| (sum + *price).next_up());
        if !sum.is_finite() || sum > 1e20 { return None; }
        let members: Vec<_> = rows.iter().map(|row| row.iter().map(|&(snap, weight)| {
            if snap < 0 { weight } else { (weight - prices[snap as usize]).next_up() }
        }).fold(f64::NEG_INFINITY, f64::max)).collect();
        // At most four other slots occupy columns of a selected member.
        for row in &mut rows { row.truncate(5); }
        let suffix = PartialPower::new(0, 0.0, &members, groups);
        Some(JointNorm { rows, suffix, members, prices: sum, count: self.songs.len() as f64 })
    }
    fn joint_member_bound(&self, members: &[usize], from: usize, left: usize) -> Option<f64> {
        let suffix = self.joint_suffix.get(from)?[left];
        let original = members.iter().fold(suffix, |sum, &member| {
            (sum + self.joint_members[member]).next_up()
        });
        let original = self.joint_norm.as_ref().map_or(original, |norm| original.min(norm.prefix(members, from, left)));
        if original < self.floor { return Some(original); }
        Some(self.partial_member_bound(members, from, left).map_or(original, |bound| bound.min(original)))
    }
    fn partial_member_bound(&self, members: &[usize], from: usize, left: usize) -> Option<f64> {
        if self.partial_power.is_empty() || self.joint_frontiers.is_empty() { return None; }
        let mut ratio = 0.0_f64;
        for power in &self.partial_power {
            let cap = power.bound(&self.songs[power.song].domain_power, members, from, left);
            if !cap.is_finite() { return None; }
            if power.cap > 0.0 { ratio = ratio.max((cap / power.cap).next_up().min(1.0)); }
        }
        let member_bound = |member: usize| self.joint_frontiers[member].iter()
            .map(|&(base, skill)| (base + (ratio * skill).next_up()).next_up())
            .fold(f64::NEG_INFINITY, f64::max);
        let mut best = [f64::NEG_INFINITY; 5];
        for group in &self.member_groups[from..] {
            let mut value = group.iter().map(|&member| member_bound(member)).fold(f64::NEG_INFINITY, f64::max);
            for best in best.iter_mut().take(left) {
                if value > *best { std::mem::swap(best, &mut value); }
            }
        }
        let bound = members.iter().fold(0.0_f64, |sum, &member| (sum + member_bound(member)).next_up());
        Some(best[..left].iter().fold(bound, |sum, &value| (sum + value).next_up()))
    }
    fn joint_assignment_bound(&mut self, assigned: &[i32], from: usize) -> Option<f64> {
        if self.joint_slots.is_empty() {
            return None;
        }
        let col = |snap: i32| {
            if snap < 0 {
                self.snaps.len()
            } else {
                snap as usize
            }
        };
        let independent = self
            .joint_slots
            .iter()
            .enumerate()
            .fold(0.0_f64, |sum, (slot, row)| {
                let value = if slot < from {
                    row[col(assigned[slot])]
                } else {
                    self.options[slot]
                        .iter()
                        .copied()
                        .filter(|&snap| snap < 0 || !assigned[..from].contains(&snap))
                        .map(|snap| row[col(snap)])
                        .fold(f64::NEG_INFINITY, f64::max)
                };
                (sum + value).next_up()
            });
        if independent < self.floor || from == 5 {
            return Some(independent);
        }
        let columns = self.snaps.len() + 5 - from;
        let weights: Vec<_> = (from..5)
            .map(|slot| {
                let mut row = vec![-1e100; columns];
                for &snap in &self.options[slot] {
                    if snap < 0 {
                        row[self.snaps.len()..].fill(self.joint_slots[slot][self.snaps.len()]);
                    } else if !assigned[..from].contains(&snap) {
                        row[snap as usize] = self.joint_slots[slot][snap as usize];
                    }
                }
                row
            })
            .collect();
        let fixed = (0..from).fold(0.0_f64, |sum, slot| {
            (sum + self.joint_slots[slot][col(assigned[slot])]).next_up()
        });
        Some(
            independent
                .min((fixed + self.joint_matching.maximum_upper(&weights, columns)).next_up()),
        )
    }
    fn program_domains(&mut self, members: &[usize], options: &[Vec<i32>], refined: bool) -> Option<Vec<Vec<Vec<i32>>>> {
        if self.event && !self.ordinary_event { return None; }
        let mut combined: Option<Vec<Vec<Vec<i32>>>> = None;
        for song in &mut self.songs {
            let next = if refined { song.objective.refine_assignment_domains(members, options) }
                else { song.objective.assignment_domains(members, options) };
            let Some(next) = next else { continue; };
            if let Some(groups) = &mut combined {
                if *groups == next { continue; }
                for (row, next) in groups.iter_mut().zip(next) {
                    *row = row.iter().flat_map(|group| next.iter().filter_map(|other| {
                        let shared: Vec<_> = group.iter().copied().filter(|snap| other.contains(snap)).collect();
                        (!shared.is_empty()).then_some(shared)
                    })).collect();
                }
            } else { combined = Some(next); }
        }
        combined.filter(|rows| !refined || rows.iter().any(|row| row.len() > 1))
    }
    fn eligible(&self, team: &Team) -> bool {
        self.songs.iter().all(|song| {
            song.opening.is_empty()
                || 1 + team.members.iter().map(|&m| song.opening[m]).sum::<i32>() >= self.min_combo
        })
    }
    fn upper(&mut self, members: &[usize], assigned: &[i32], from: usize) -> f64 {
        if self.joint_zero {
            return 0.0;
        }
        let joint = self
            .joint_assignment_bound(assigned, from)
            .unwrap_or(f64::INFINITY);
        if joint < self.floor {
            return joint;
        }
        let width = self.snaps.len() + 1;
        let mut sum = 0.0_f64;
        let mut power_sum = 0.0_f64;
        let score_tie = self.ordinary_cutoff.is_some() || self.plan.as_ref().is_some_and(Plan::score_tie);
        let mut ordinary_sums = self.ordinary_cutoff.map(|_| [0.0; 3]);
        let mut rank_sums = self.reward_cutoff.as_ref().map(|_| [0.0_f64; 3]);
        let event_bonus = self.prune_chart_replay.then(|| {
            if let Some(bonus) = self.same_bonus { return bonus; }
            if let Some(bonus) = self.songs[0].prefix_bonus(members, &assigned[..from]) { return bonus; }
            let objective = &self.songs[0].objective;
            members.iter().enumerate().map(|(slot, &member)| {
                let choices = if slot < from {
                    std::slice::from_ref(&assigned[slot])
                } else {
                    &self.options[slot]
                };
                let snap_bonus = choices.iter().filter(|&&snap| snap >= 0
                    && (slot < from || !assigned[..from].contains(&snap)))
                    .map(|&snap| objective.snap_bonus(snap as usize))
                    .fold(0.0_f64, f64::max);
                objective.member_bonus(member) + snap_bonus
            }).sum::<f64>()
        });
        let count = self.songs.len();
        let reuse = self.ordinary_cutoff.is_some() && count > 2;
        let (ancestors, current) = self.chart_prefixes.split_at_mut(from);
        let parent = ancestors.last().filter(|prior| reuse && prior.valid && assigned.starts_with(&prior.assigned));
        let current = &mut current[0];
        current.valid = false;
        if reuse { current.suffix.resize(count + 1, 0.0); }
        for (index, song) in self.songs.iter_mut().enumerate() {
            let mut t = Totals::default();
            if let Some(score_totals) = song.score_prefix_totals(
                members, assigned, from, width, event_bonus.or((!self.event).then_some(0.0)),
            ) {
                t = score_totals;
            } else {
                for (slot, &m) in members.iter().enumerate() {
                    let choices = if slot < from {
                        std::slice::from_ref(&assigned[slot])
                    } else {
                        &self.options[slot]
                    };
                    let (mut power, mut skill, mut skill_low, mut bonus) =
                        (f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, 0.0_f64);
                    for &snap in choices {
                        if slot >= from && snap >= 0 && assigned[..from].contains(&snap) {
                            continue;
                        }
                        let col = if snap < 0 { width - 1 } else { snap as usize };
                        let weights = song.skills[m * width + col];
                        power = power.max(song.slots[slot][col]);
                        skill = skill.max(weights.1);
                        skill_low = skill_low.min(weights.0);
                        if event_bonus.is_none() && snap >= 0 {
                            bonus = bonus.max(song.objective.snap_bonus(snap as usize));
                        }
                    }
                    t.power = (t.power + power).next_up();
                    t.skill = (t.skill + skill).next_up();
                    t.skill_low += skill_low;
                    if event_bonus.is_none() {
                        t.bonus += song.objective.member_bonus(m) + bonus;
                    }
                }
            }
            if let Some(bonus) = event_bonus { t.bonus = bonus; }
            power_sum = (power_sum + t.power).next_up();
            if score_tie { song.ranking_totals = t; }
            let ranked = (rank_sums.is_some() || ordinary_sums.is_some()).then(|| {
                song.objective.ranked_assignment_upper(members, t, assigned, from)
            }).flatten();
            let mut bound = match ranked {
                Some(levels) if event_bonus.is_some() => levels[0],
                Some(levels) => levels[0].min(song.objective.bound(t)),
                None => song.objective.cheap_assignment_bound(members, t, assigned, from)
                    .min(song.objective.bound(t)),
            };
            if let Some(value) = song.objective.assignment_bound(members, t, assigned, from) {
                bound = bound.min(value);
            }
            sum = (sum + bound).next_up();
            if reuse {
                current.suffix[index] = bound;
                // The parent allows a superset of every remaining assignment.
                // Stop once even its untouched charts cannot recover the deficit.
                if let Some(prior) = parent.filter(|_| sum >= 0.0 && index + 1 < count) {
                    let rest = prior.suffix[index + 1];
                    let upper = (((sum + rest).next_up() * (1.0 + 2.0 * count as f64 * f64::EPSILON))
                        .next_up() / count as f64).next_up();
                    if upper < self.floor { return upper; }
                }
            }
            if let (Some(sums), Some(levels)) = (&mut ordinary_sums, ranked) {
                // score_team accumulates chart means in this same order. IEEE
                // addition and division preserve component-wise upper bounds.
                sums[0] += bound;
                sums[1] += levels[1];
                sums[2] += levels[2];
            } else { ordinary_sums = None; }
            if let (Some(sums), Some(levels)) = (&mut rank_sums, ranked) {
                for (sum, &upper) in sums[1..].iter_mut().zip(&levels[1..]) {
                    *sum = (*sum + upper).next_up();
                }
            } else {
                rank_sums = None;
            }
        }
        if reuse && current.suffix.iter().all(|&bound| bound >= 0.0 && bound.is_finite()) {
            current.valid = true;
            current.assigned.clear();
            current.assigned.extend_from_slice(&assigned[..from]);
            for index in (0..count).rev() {
                current.suffix[index] = (current.suffix[index] + current.suffix[index + 1]).next_up();
            }
        }
        let bound = joint.min((sum / self.songs.len() as f64).next_up());
        if let (Some(sums), Some(floor)) = (ordinary_sums, self.ordinary_cutoff) {
            let count = self.songs.len() as f64;
            let mut bounds = sums.map(|value| value / count);
            if bounds[0] == floor[0] && bounds[1] == floor[1] && bounds[2] >= floor[2] {
                let mean = self.songs.iter_mut().map(|song| song.objective.ranking_score_upper(
                    members, song.ranking_totals, assigned, from).unwrap_or(f64::INFINITY)).sum::<f64>() / count;
                bounds[2] = bounds[2].min(mean);
            }
            if bounds < floor { return self.floor.next_down(); }
        }
        // Event bonus uses the same integer basis points on every chart of this event.
        if self.bonus_without_ties() {
            return bound.floor();
        }
        if let (Some(mut sums), Some(cutoff)) = (rank_sums, &self.reward_cutoff) {
            sums[0] = sum;
            let rewards = self.plan.as_ref().unwrap().levels.len();
            match rank_bound_order(sums.into_iter().take(rewards), self.songs.len(), &cutoff[..rewards]) {
                Ordering::Less => return bound.min(self.floor.next_down()),
                Ordering::Greater => return bound,
                Ordering::Equal => {}
            }
            let score_sum = if score_tie {
                self.songs.iter_mut().fold(0.0_f64, |sum, song| {
                    let score = song.objective.ranking_score_upper(members, song.ranking_totals, assigned, from).unwrap_or(f64::INFINITY);
                    (sum + score).next_up()
                })
            } else { 0.0 };
            let tail = [score_sum, power_sum];
            let from = if score_tie { 0 } else if self.plan.as_ref().is_some_and(Plan::power_tie) { 1 } else { 2 };
            let order = rank_bound_order(tail[from..].iter().copied(), self.songs.len(), &cutoff[rewards..]);
            if order.is_lt() || order.is_eq() && self.k == 1 {
                return bound.min(self.floor.next_down());
            }
        }
        bound
    }
}
impl Objective for Combined<'_> {
    fn prefer_member(&self, member: usize) -> f64 {
        if self.needs_power_cap() && self.filter_permutation_invariant() { self.prefer_leader(member) } else { 0.0 }
    }
    fn prefer_leader(&self, member: usize) -> f64 {
        if self.event || self.priority.is_empty() { return 0.0; }
        let width = self.snaps.len() + 1;
        self.priority[member * width..(member + 1) * width].iter().copied().fold(f64::NEG_INFINITY, f64::max)
    }
    fn prepare_leader(&mut self, leader: usize) { self.leader = leader; }
    fn needs_power_cap(&self) -> bool {
        (self.joint_linear() || self.event_snap_dominance)
            && self.songs.iter().all(|song| song.objective.needs_power_cap())
    }
    fn prepare_dominance(&mut self, _power_cap: f64) {
        for song in &mut self.songs { song.objective.prepare_dominance(song.cap); }
    }
    fn numeric_member_dominance(&mut self, better: usize, worse: usize, _power_delta: f64) -> bool {
        let profile = &self.leader_profiles[self.leader];
        let width = self.snaps.len() + 1;
        self.songs.iter_mut().all(|song| {
            let delta = if profile.simple {
                let points = |member: usize| song.bases[member].fixed_points + power::leader_points(&song.bases[member],
                    &power::leader_percent_bound(self.master, profile, &self.members[member]));
                (points(better) - points(worse)) as f64
            } else {
                if song.bases[better].common.iter().zip(song.bases[worse].common).any(|(&a, b)| a < b)
                    || profile.effects.iter().any(|effect| effect.value < 0) { return false; }
                (song.bases[better].fixed_points - song.bases[worse].fixed_points) as f64
            };
            let snap_delta = (0..width).map(|snap| song.snap_power[better * width + snap] - song.snap_power[worse * width + snap])
                .fold(f64::INFINITY, f64::min);
            song.objective.numeric_member_dominance(better, worse, delta + snap_delta)
        })
    }
    fn numeric_snap_dominance(&mut self, member: usize, better: i32, worse: i32, _power_delta: f64) -> bool {
        let width = self.snaps.len() + 1;
        let col = |snap| if snap < 0 { width - 1 } else { snap as usize };
        self.songs.iter_mut().all(|song| {
            let delta = song.snap_power[member * width + col(better)] - song.snap_power[member * width + col(worse)];
            song.objective.numeric_snap_dominance(member, better, worse, delta)
        })
    }
    fn filter_member_dominates(&self, better: usize, worse: usize) -> bool { self.songs.iter().all(|song| song.objective.filter_member_dominates(better, worse)) }
    fn filter_permutation_invariant(&self) -> bool { self.songs.iter().all(|song| song.objective.filter_permutation_invariant()) }

    fn filter_snap_dominates(&self, member: usize, better: i32, worse: i32) -> bool {
        self.songs.iter().all(|song| song.objective.filter_snap_dominates(member, better, worse))
    }
    fn has_team_filter(&self) -> bool { self.songs.iter().any(|song| song.objective.has_team_filter()) }
    fn team_filter_impossible(&self) -> bool { self.songs.iter().any(|song| song.objective.team_filter_impossible()) }
    fn feasible_assignment(&self, members: &[usize], assigned: &[i32], from: usize, options: &[Vec<i32>]) -> bool {
        self.songs.iter().all(|song| song.objective.feasible_assignment(members, assigned, from, options))
    }
    fn feasible_team(&mut self, team: &Team, _power: f64) -> Result<bool, String> {
        if team.members.len() == 5 && team.snaps.len() == 5
            && self.reuse_rank_power
            && self.prepared_power_members.as_deref() == Some(team.members.as_slice())
        {
            let empty = self.snaps.len();
            for song in &mut self.songs {
                let power = song.slots.iter().zip(&team.snaps).map(|(row, &snap)| {
                    row[if snap < 0 { empty } else { snap as usize }]
                }).sum::<f64>();
                if !song.objective.feasible_team(team, power)? { return Ok(false); }
            }
            return Ok(true);
        }
        let members: Vec<_> = team.members.iter().map(|&index| self.members[index].clone()).collect();
        let snaps: Vec<_> = team.snaps.iter().map(|&index| (index >= 0).then(|| self.snaps[index as usize].clone())).collect();
        for song in &mut self.songs {
            let power = power::team_power(self.master, self.player, &members, &snaps, 0, Some(&song.music), &[])?.total;
            if !song.objective.feasible_team(team, power as f64)? { return Ok(false); }
        }
        Ok(true)
    }
    fn prefer_snap(&self, member: usize, snap: i32) -> f64 {
        self.priority
            .get(
                member * (self.snaps.len() + 1)
                    + if snap < 0 {
                        self.snaps.len()
                    } else {
                        snap as usize
                    },
            )
            .copied()
            .unwrap_or(0.0)
    }
    fn observe_hits(&mut self, hits: &[search::Hit]) {
        self.cheap_prefix = None;
        let hit = hits.get(self.k - 1);
        self.floor = hit.map_or(f64::NEG_INFINITY, |hit| hit.key);
        self.ordinary_cutoff = hit.filter(|_| self.ordinary_event).map(|hit| {
            let tie = self.tie_rank(hit);
            [hit.key, tie[0], tie[1]]
        });
        self.reward_cutoff = self.reward_grid.and_then(|grid| {
            let ranks = crate::reward_plan::ranking(&hit?.detail["rewardRanking"])?;
            let rewards = self.plan.as_ref().unwrap().levels.len();
            let power = self.plan.as_ref().is_some_and(Plan::power_tie);
            let count = ranks.len();
            Some(ranks
                .into_iter()
                .enumerate()
                .map(|(index, value)| RankCutoff {
                    lower: value.lower(), upper: value.upper(),
                    next: if index < rewards { value.next_grid_lower(grid) }
                        else if power && index + 1 == count { value.next_grid_lower(self.songs.len()) } else { None },
                    value,
                }).collect())
        });
    }
    fn seed_objective(&self) -> Option<Box<dyn Objective>> {
        if self.prune_chart_replay && !self.has_team_filter() {
            // A power-only seed can miss the activity's bonus cards. Search
            // the same legal deck domain for a high-bonus witness first.
            return Some(Box::new(crate::event::BonusSurrogate {
                members: (0..self.members.len()).map(|member| self.member_bonus(member)).collect(),
                snaps: (0..self.snaps.len()).map(|snap| self.snap_bonus(snap)).collect(),
                weight: 16777216.0,
            }));
        }
        if !self.event {
            if let Some(seed) = self.songs.first()?.objective.seed_objective() {
                return Some(seed);
            }
        }
        Some(Box::new(super::PowerObjective))
    }
    fn seed_ready(&self, detail: &Value) -> bool {
        detail["songs"].is_array()
    }
    fn canonical_leader(&self) -> bool {
        self.songs.iter().all(|s| s.objective.canonical_leader())
    }
    fn preserve_snap_options(&self) -> bool {
        self.event && !self.event_snap_dominance || self.songs.iter().any(|song| song.unbounded)
    }
    fn conditional_snap_dominance(&self) -> bool {
        !self.preserve_snap_options()
    }
    fn bonus_snapshot_programs(&self) -> bool { !self.event_programs.is_empty() }
    fn snap_program_class(&mut self, member: usize, snap: i32) -> Option<(u32, u8)> {
        let column = if snap < 0 { self.snaps.len() } else { snap as usize };
        self.event_programs.get(member * (self.snaps.len() + 1) + column).map(|&class| (class, 0))
    }
    fn snap_dominance(&mut self, member: usize, snap: i32) -> Vec<f64> {
        let width = self.snaps.len() + 1;
        let col = if snap < 0 { width - 1 } else { snap as usize };
        let mut values = Vec::new();
        if self.event_snap_dominance {
            values.push(if snap < 0 { 0.0 } else { self.event_other_snap[snap as usize] });
        }
        for index in 0..self.songs.len() {
            let song = &mut self.songs[index];
            if self.program_groups[index] == index { values.extend(song.objective.snap_dominance(member, snap)); }
            if self.power_groups[index] == index { values.push(song.snap_power[member * width + col]); }
            if song.objective.snap_program_identity().is_none() { values.push(song.skills[member * width + col].1); }
        }
        values
    }
    fn score_ties(&self) -> bool {
        self.event && !self.bonus_without_ties()
    }
    fn tie_rank(&self, hit: &search::Hit) -> [f64; 2] {
        [
            master::number(&hit.detail["otherMean"], 0.0),
            master::number(&hit.detail["scores"]["mean"], 0.0),
        ]
    }
    fn compare_rank(&self, a: &search::Hit, b: &search::Hit) -> Option<std::cmp::Ordering> {
        crate::reward_plan::compare(&a.detail["rewardRanking"], &b.detail["rewardRanking"])
    }
    fn skill(&mut self, m: usize, s: i32) -> (f64, f64) {
        let col = if s < 0 { self.snaps.len() } else { s as usize };
        if self.affine.is_some() {
            let high = self.songs.iter().fold(0.0_f64, |sum, song| {
                (sum + (song.skills[m * (self.snaps.len() + 1) + col].1.max(0.0)
                    * song.linear.unwrap().1)
                    .next_up())
                .next_up()
            });
            return (0.0, (high / self.songs.len() as f64).next_up());
        }
        (
            0.0,
            self.songs
                .iter()
                .map(|song| song.skills[m * (self.snaps.len() + 1) + col].1)
                .fold(0.0, f64::max),
        )
    }
    fn member_bonus(&self, m: usize) -> f64 {
        self.songs
            .iter()
            .map(|s| s.objective.member_bonus(m))
            .fold(0.0, f64::max)
    }
    fn snap_bonus(&self, s: usize) -> f64 {
        self.songs
            .iter()
            .map(|song| song.objective.snap_bonus(s))
            .fold(0.0, f64::max)
    }
    fn bonus_floor(&mut self, limit: f64) -> Option<f64> {
        if !self.ordinary_event || !limit.is_finite() || limit <= 0.0 { return None; }
        if let Some((key, floor)) = self.event_bonus_floor {
            if key == limit.to_bits() { return floor; }
        }
        // At least one chart must reach the average. Allow for rounding when
        // the independently settled chart rewards are summed into the mean.
        let threshold = (limit * (1.0 - 2.0 * self.songs.len() as f64 * f64::EPSILON)).next_down();
        let floor = self.songs.iter_mut().try_fold(f64::INFINITY, |min, song| {
            song.objective.bonus_floor(threshold).map(|floor| min.min(floor))
        });
        self.event_bonus_floor = Some((limit.to_bits(), floor));
        floor
    }
    fn product_base(&self) -> Option<f64> {
        self.affine
    }
    fn joint_targets(&mut self, limit: f64) -> Option<Vec<search::JointTarget>> {
        self.affine?;
        Some(vec![search::JointTarget {
            bonus: 0.0,
            product: (limit.next_down() / (1.0 + 3e-12)).next_down(),
        }])
    }
    fn bound(&mut self, t: Totals) -> f64 {
        if self.joint_zero {
            return 0.0;
        }
        if let Some(base) = self.affine {
            return ((t.power * (base + t.skill).next_up()).next_up() * (1.0 + 3e-12)).next_up();
        }
        let sum = self.songs.iter_mut().fold(0.0_f64, |sum, song| {
            (sum + song.objective.bound(Totals {
                power: song.cap,
                ..t
            }))
            .next_up()
        });
        let upper = (sum / self.songs.len() as f64).next_up();
        if self.bonus_without_ties() { upper.floor() } else { upper }
    }
    fn prepare_members(&mut self, groups: &[Vec<usize>]) {
        for song in &mut self.songs {
            song.objective.prepare_members(groups);
        }
        self.joint_norm = None;
        self.joint_members.clear();
        self.joint_suffix.clear();
        self.member_groups.clear();
        self.joint_frontiers.clear();
        self.partial_power.clear();
        self.joint_zero = false;
        if self.ordinary_event && self.songs.iter().all(|song| song.domain_power.len() == self.members.len()) {
            self.partial_power = self.songs.iter().enumerate().filter(|(index, _)| self.power_groups[*index] == *index)
                .map(|(index, song)| PartialPower::new(index, song.cap, &song.domain_power, groups)).collect();
        }
        if !self.joint_linear()
            || self
                .songs
                .iter()
                .any(|song| song.domain_power.len() != self.members.len())
        {
            return;
        }
        let caps: Vec<_> = self
            .songs
            .iter()
            .map(|song| {
                let mut powers: Vec<_> = groups
                    .iter()
                    .map(|group| {
                        group
                            .iter()
                            .map(|&member| song.domain_power[member])
                            .fold(f64::NEG_INFINITY, f64::max)
                    })
                    .collect();
                powers.sort_unstable_by(|a, b| b.total_cmp(a));
                powers
                    .iter()
                    .take(4)
                    .fold(song.domain_power[self.leader], |sum, &power| {
                        (sum + power).next_up()
                    })
            })
            .collect();
        if caps
            .iter()
            .any(|cap| !(0.0..=i32::MAX as f64).contains(cap))
        {
            return;
        }
        let width = self.snaps.len() + 1;
        let domains = &self.domains;
        self.joint_zero = self.songs.iter_mut().zip(&caps).all(|(song, &power)| {
            domains.iter().enumerate().all(|(member, options)| {
                options.iter().all(|&snap| {
                    song.skills[member * width + if snap < 0 { width - 1 } else { snap as usize }].1
                        <= 0.0
                })
            }) && song.objective.bound(Totals {
                power,
                ..Totals::default()
            }) == 0.0
        });
        if self.joint_zero {
            return;
        }
        if !self.linear_groups.is_empty() {
            self.joint_norm = self.joint_norm(groups, &caps);
            self.member_groups = groups.to_vec();
            self.joint_frontiers = (0..self.members.len()).map(|member| {
                let mut lines: Vec<_> = self.domains[member].iter().map(|&snap| {
                    let col = if snap < 0 { width - 1 } else { snap as usize };
                    let (mut base, mut skill) = (0.0_f64, 0.0_f64);
                    for group in &self.linear_groups {
                        let song = &self.songs[group.song];
                        let power = song.member_base[member] + song.snap_power[member * width + col];
                        base = (base + (group.base * power).next_up()).next_up();
                        skill = (skill + (caps[group.song] * group.skills[member * width + col]).next_up()).next_up();
                    }
                    let scale = |value: f64| ((value / self.songs.len() as f64).next_up() * (1.0 + 3e-12)).next_up();
                    (scale(base), scale(skill))
                }).collect();
                lines.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)));
                let mut skill = f64::NEG_INFINITY;
                lines.retain(|line| { if line.1 <= skill { false } else { skill = line.1; true } });
                lines
            }).collect();
            self.partial_power = self.linear_groups.iter().map(|group| {
                PartialPower::new(group.song, caps[group.song], &self.songs[group.song].domain_power, groups)
            }).collect();
        }
        self.joint_members = (0..self.members.len())
            .map(|member| {
                self.domains[member]
                    .iter()
                    .map(|&snap| self.joint_weight(member, snap, &caps, None))
                    .fold(f64::NEG_INFINITY, f64::max)
            })
            .collect();
        self.joint_suffix = vec![[f64::NEG_INFINITY; 6]; groups.len() + 1];
        self.joint_suffix[groups.len()][0] = 0.0;
        for index in (0..groups.len()).rev() {
            self.joint_suffix[index] = self.joint_suffix[index + 1];
            let value = groups[index]
                .iter()
                .map(|&member| self.joint_members[member])
                .fold(f64::NEG_INFINITY, f64::max);
            for count in 1..=5 {
                let previous = self.joint_suffix[index + 1][count - 1];
                if previous.is_finite() {
                    self.joint_suffix[index][count] =
                        self.joint_suffix[index][count].max((previous + value).next_up());
                }
            }
        }
    }
    fn prepare_member_domains_at(&mut self, leader: usize, _power: &[f64], options: &[Vec<i32>]) {
        self.leader = leader;
        self.joint_zero = false;
        if !self.joint_linear() && !self.ordinary_event { return; }
        self.domains = options.to_vec();
        let profile = power::leader_profile(self.master, &self.members[leader]);
        let width = self.snaps.len() + 1;
        let mut valid = true;
        for index in 0..self.songs.len() {
            let representative = self.power_groups[index];
            if representative != index {
                self.songs[index].member_base = self.songs[representative].member_base.clone();
                self.songs[index].domain_power = self.songs[representative].domain_power.clone();
                continue;
            }
            let song = &mut self.songs[index];
            song.member_base = self
                .members
                .iter()
                .enumerate()
                .map(|(member, card)| {
                    song.bases[member].fixed_points as f64
                        + power::leader_points(
                            &song.bases[member],
                            &power::leader_percent_bound(self.master, &profile, card),
                        ) as f64
                })
                .collect();
            song.domain_power = self
                .domains
                .iter()
                .enumerate()
                .map(|(member, options)| {
                    options
                        .iter()
                        .map(|&snap| {
                            let power = song.member_base[member]
                                + song.snap_power[member * width
                                    + if snap < 0 { width - 1 } else { snap as usize }];
                            valid &= (0.0..=i32::MAX as f64).contains(&power)
                                && song.skills[member * width
                                    + if snap < 0 { width - 1 } else { snap as usize }]
                                .1
                                .is_finite();
                            power
                        })
                        .fold(f64::NEG_INFINITY, f64::max)
                })
                .collect();
        }
        if !valid {
            for song in &mut self.songs {
                song.domain_power.clear();
            }
        }
    }
    fn early_member_bound(&mut self, members: &[usize], from: usize, _limit: f64) -> Option<f64> {
        self.joint_member_bound(members, from, 5 - members.len())
    }
    fn roster_bound(&mut self, members: &[usize], _totals: Totals, limit: f64) -> Option<f64> {
        if let Some(norm) = &self.joint_norm {
            let bound = norm.roster(members, self.snaps.len(), &mut self.joint_matching);
            if bound < limit { return Some(bound); }
        }
        if let Some(bound) = self.partial_member_bound(members, self.member_groups.len(), 0) {
            if bound < limit { return Some(bound); }
        }
        if !self.joint_linear() || self.domains.len() != self.members.len()
            || self.songs.iter().any(|song| song.domain_power.len() != self.members.len()) {
            return None;
        }
        let caps: Vec<_> = self.songs.iter().map(|song| {
            members.iter().fold(0.0_f64, |sum, &member| (sum + song.domain_power[member]).next_up())
        }).collect();
        if caps.iter().any(|cap| !(0.0..=i32::MAX as f64).contains(cap)) { return None; }
        let upper = members.iter().fold(0.0_f64, |sum, &member| {
            (sum + self.domains[member].iter().map(|&snap| self.joint_weight(member, snap, &caps, None))
                .fold(f64::NEG_INFINITY, f64::max)).next_up()
        });
        Some(upper)
    }
    fn member_bound_at(
        &mut self,
        members: &[usize],
        totals: Totals,
        left: usize,
        from: usize,
        limit: f64,
    ) -> Option<f64> {
        if !self.ordinary_event || self.partial_power.is_empty() {
            return self.joint_member_bound(members, from, left);
        }
        let mut sum = 0.0_f64;
        for (index, song) in self.songs.iter_mut().enumerate() {
            let group = self.partial_power.iter().find(|group| group.song == self.power_groups[index])?;
            let power = group.bound(&song.domain_power, members, from, left).min(song.cap);
            if !(0.0..=i32::MAX as f64).contains(&power) { return None; }
            let chart_totals = Totals { power, ..totals };
            let coarse = song.objective.bound(chart_totals);
            let upper = song.objective.member_bound_at(members, chart_totals, left, from, limit)
                .map_or(coarse, |value| value.min(coarse));
            sum = (sum + upper).next_up();
        }
        Some((sum / self.songs.len() as f64).next_up())
    }
    fn prepare_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        self.cheap_prefix = None;
        for prior in &mut self.chart_prefixes { prior.valid = false; }
        self.domain_checked = None;
        self.domain_rejected = false;
        self.same_bonus = (self.prune_chart_replay && options.iter().flatten().all(|&snap|
            snap < 0 || self.songs[0].objective.snap_bonus(snap as usize) == 0.0))
            .then(|| members.iter().map(|&m| self.songs[0].objective.member_bonus(m)).sum());
        self.options = options.to_vec();
        let mut power_exact = self.prepared_power_members.is_some();
        if let Some(prepared) = &mut self.prepared_power_members {
            prepared.clear();
        }
        let roster: Vec<_> = members.iter().map(|&m| self.members[m].clone()).collect();
        let profile = &self.leader_profiles[members[0]];
        let width = self.snaps.len() + 1;
        for index in 0..self.songs.len() {
            let representative = self.power_groups[index];
            if representative != index {
                self.songs[index].slots = Arc::clone(&self.songs[representative].slots);
                self.songs[index].base_power = self.songs[representative].base_power;
            } else {
                let song = &mut self.songs[index];
                let percents =
                    power::leader_percents(self.master, profile, &roster, 0, Some(&song.music));
                let bases: Vec<_> = members
                    .iter()
                    .enumerate()
                    .map(|(slot, &m)| {
                        let base = song.bases[m].fixed_points;
                        let leader = power::leader_points(&song.bases[m], &percents[slot]);
                        power_exact = power_exact
                            && base.unsigned_abs() <= EXACT_POWER_COMPONENT
                            && leader.unsigned_abs() <= EXACT_POWER_COMPONENT;
                        (base + leader) as f64
                    })
                    .collect();
                song.base_power = bases.iter().sum();
                song.slots = Arc::new(members
                    .iter()
                    .enumerate()
                    .map(|(slot, &m)| {
                        (0..width)
                            .map(|s| bases[slot] + song.snap_power[m * width + s])
                            .collect()
                    })
                    .collect());
            }
            let song = &mut self.songs[index];
            song.objective
                .prepare_power(Arc::clone(&song.snap_power), width);
            song.objective.prepare_assignment_power(song.base_power);
            song.objective.prepare_assignment(members, options);
            song.prepare_score_offers(members, options, width);
        }
        if power_exact {
            self.prepared_power_members.as_mut().unwrap().extend_from_slice(members);
        }
        self.joint_slots.clear();
        if self.joint_linear() {
            let finite_skills = !self.linear_groups.is_empty();
            if self.songs.iter().enumerate().any(|(index, song)| {
                if self.power_groups[index] != index { return false; }
                options.iter().enumerate().any(|(slot, options)| {
                    options.iter().any(|&snap| {
                        let col = if snap < 0 { width - 1 } else { snap as usize };
                        !(0.0..=i32::MAX as f64).contains(&song.slots[slot][col])
                            || !finite_skills && !song.skills[members[slot] * width + col].1.is_finite()
                    })
                })
            }) {
                self.joint_zero = false;
                return;
            }
            let mut caps: Vec<f64> = Vec::with_capacity(self.songs.len());
            for (index, song) in self.songs.iter().enumerate() {
                let cap = if self.power_groups[index] != index { caps[self.power_groups[index]] } else {
                    options
                        .iter()
                        .enumerate()
                        .fold(0.0_f64, |sum, (slot, options)| {
                            (sum + options
                                .iter()
                                .map(|&snap| {
                                    song.slots[slot]
                                        [if snap < 0 { width - 1 } else { snap as usize }]
                                })
                                .fold(f64::NEG_INFINITY, f64::max))
                            .next_up()
                        })
                };
                caps.push(cap);
            }
            if caps
                .iter()
                .any(|cap| !(0.0..=i32::MAX as f64).contains(cap))
            {
                self.joint_zero = false;
                return;
            }
            if self.joint_zero {
                return;
            }
            self.joint_slots = members
                .iter()
                .enumerate()
                .map(|(slot, &member)| {
                    (0..width)
                        .map(|col| {
                            self.joint_weight(
                                member,
                                if col == width - 1 { -1 } else { col as i32 },
                                &caps,
                                Some(slot),
                            )
                        })
                        .collect()
                })
                .collect();
        }
    }
    fn assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        self.program_domains(members, options, false)
    }
    fn refine_assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        self.program_domains(members, options, true)
    }
    fn partial_assignment_domains(&self) -> bool { self.songs.iter().all(|song| song.objective.partial_assignment_domains()) }
    fn partial_refined_assignment_domains(&self) -> bool { self.songs.iter().all(|song| song.objective.partial_refined_assignment_domains()) }
    fn prepare_assignment_domain(&mut self, members: &[usize], options: &[Vec<i32>], complete: bool) {
        if self.domain_checked == Some(complete) && self.options == options { return; }
        self.cheap_prefix = None;
        for prior in &mut self.chart_prefixes { prior.valid = false; }
        self.domain_checked = Some(complete);
        self.domain_rejected = false;
        self.options = options.to_vec();
        let width = self.snaps.len() + 1;
        let count = self.songs.len();
        let screen = self.floor.is_finite() && self.floor > 0.0 && !self.has_team_filter()
            && (self.ordinary_event && self.same_bonus.is_some() || self.joint_linear())
            && self.songs.iter().any(|song| song.rescue_ceiling.is_some());
        let mut sum = 0.0_f64;
        if screen {
            for song in &mut self.songs {
                let mut t = Totals { bonus: self.same_bonus.unwrap_or(0.0), ..Totals::default() };
                let mut possible = 0.0_f64;
                let mut peaks = [0.0_f64; 5];
                for (slot, choices) in options.iter().enumerate() {
                    let mut power = 0.0_f64;
                    let mut skill = 0.0_f64;
                    for &snap in choices {
                        let col = if snap < 0 { width - 1 } else { snap as usize };
                        let at = members[slot] * width + col;
                        power = power.max(song.slots[slot][col]);
                        skill = skill.max(song.skills[at].1);
                        if let Some(rescue) = &song.rescue_ceiling {
                            if rescue.column == col { possible = possible.max(rescue.gains[members[slot]]); }
                        }
                    }
                    peaks[slot] = power;
                    t.power = (t.power + power).next_up();
                    t.skill = (t.skill + skill).next_up();
                }
                // Charge the minimum guaranteed base score for each unit
                // of power a skill choice gives up on this chart.
                let gap = song.rescue_ceiling.as_ref().map_or(0.0, |rescue| rescue.maximum);
                if let Some(base) = song.objective.product_base().filter(|&base| base > gap && t.power > 0.0) {
                    let price = ((base - gap).next_down() / t.power).next_down().max(0.0);
                    let mut adjusted = 0.0_f64;
                    for (slot, choices) in options.iter().enumerate() {
                        let mut best = 0.0_f64;
                        for &snap in choices {
                            let col = if snap < 0 { width - 1 } else { snap as usize };
                            let diff = (peaks[slot] - song.slots[slot][col]).next_down();
                            let weight = song.skills[members[slot] * width + col].1.max(0.0);
                            best = best.max((weight - (diff * price).next_down()).next_up());
                        }
                        adjusted = (adjusted + best).next_up();
                    }
                    t.skill = t.skill.min(adjusted);
                }
                if let Some(rescue) = &song.rescue_ceiling {
                    t.skill = ((t.skill - rescue.maximum).next_up() + possible).next_up();
                }
                song.ranking_totals = t;
                sum = (sum + song.objective.bound(t)).next_up();
            }
            let upper = (sum / count as f64).next_up();
            if upper < self.floor {
                self.domain_rejected = true;
                return;
            }
        }
        for index in 0..count {
            let song = &mut self.songs[self.replay_order[index]];
            song.objective.prepare_assignment_domain(members, options, complete);
            if screen && self.ordinary_event {
                let t = song.ranking_totals;
                if let Some(rank) = song.objective.ranked_assignment_upper(members, t, &[-1; 5], 0) {
                    sum = ((sum - song.objective.bound(t)).next_up() + rank[0]).next_up();
                    let upper = ((sum * (1.0 + 2.0 * count as f64 * f64::EPSILON)).next_up() / count as f64).next_up();
                    if upper < self.floor {
                        self.domain_rejected = true;
                        return;
                    }
                }
            }
        }
        for song in &mut self.songs { song.prepare_score_offers(members, options, width); }
    }
    fn assignment_order_bound(&mut self, members: &[usize], _t: Totals, assigned: &[i32], from: usize, limit: f64) -> Option<f64> {
        if self.event && !self.ordinary_event { return None; }
        if self.domain_rejected { return Some(self.floor.next_down()); }
        let coarse = self.cheap_prefix.take().filter(|(key, length, _)| *length == from && key[..from] == assigned[..from])
            .map_or_else(|| self.upper(members, assigned, from), |(_, _, value)| value);
        if coarse < limit || !self.event_programs.is_empty() && self.ordinary_cutoff.is_some() { return Some(coarse); }
        let width = self.snaps.len() + 1;
        let bonus = if self.ordinary_event { self.songs[0].prefix_bonus(members, &assigned[..from])? } else { 0.0 };
        let totals: Vec<_> = self.songs.iter().map(|song| {
            if let Some(totals) = song.score_prefix_totals(members, assigned, from, width, Some(bonus)) { return totals; }
            let mut t = Totals { bonus, ..Totals::default() };
            for (slot, &member) in members.iter().enumerate() {
                let choices = if slot < from { std::slice::from_ref(&assigned[slot]) } else { self.options[slot].as_slice() };
                let (mut power, mut skill) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                for &snap in choices {
                    if slot >= from && snap >= 0 && assigned[..from].contains(&snap) { continue; }
                    let col = if snap < 0 { width - 1 } else { snap as usize };
                    power = power.max(song.slots[slot][col]);
                    skill = skill.max(song.skills[member * width + col].1);
                }
                t.power = (t.power + power).next_up(); t.skill = (t.skill + skill).next_up();
            }
            t
        }).collect();
        let mut bounds: Vec<_> = self.songs.iter_mut().zip(&totals).map(|(song, &t)| song.objective.bound(t)
            .min(song.objective.cheap_assignment_bound(members, t, assigned, from))).collect();
        let count = bounds.len() as f64;
        for (index, song) in self.songs.iter_mut().enumerate() {
            let others = bounds.iter().enumerate().filter(|&(other, _)| other != index)
                .fold(0.0_f64, |sum, (_, &value)| (sum + value).next_up());
            let target = if limit.is_finite() { (limit * count - others).max(0.0) } else { 0.0 };
            if let Some(value) = song.objective.assignment_order_bound(members, totals[index], assigned, from, target) { bounds[index] = bounds[index].min(value); }
            let upper = (bounds.iter().fold(0.0_f64, |sum, &value| (sum + value).next_up()) / count).next_up();
            if upper < limit { return Some(coarse.min(upper)); }
        }
        Some(coarse.min((bounds.iter().fold(0.0_f64, |sum, &value| (sum + value).next_up()) / count).next_up()))
    }
    fn cheap_assignment_bound(
        &mut self,
        members: &[usize],
        _t: Totals,
        assigned: &[i32],
        from: usize,
    ) -> f64 {
        let upper = self.upper(members, assigned, from);
        if self.ordinary_event {
            let mut key = [-1; 5];
            key[..from].copy_from_slice(&assigned[..from]);
            self.cheap_prefix = Some((key, from, upper));
        }
        upper
    }
    fn assignment_bound(
        &mut self,
        members: &[usize],
        _totals: Totals,
        assigned: &[i32],
        from: usize,
    ) -> Option<f64> {
        (from == 5 && (self.reward_cutoff.is_some() || self.ordinary_cutoff.is_some())).then(|| self.upper(members, assigned, from))
    }
    fn interval(&mut self, team: &Team, _t: Totals) -> (f64, f64) {
        let fallback = (
            if self.songs.iter().any(|song| song.unbounded) {
                f64::NEG_INFINITY
            } else {
                0.0
            },
            f64::INFINITY,
        );
        if !self.joint_linear() && !self.ordinary_event { return fallback; }
        let bonus = if self.ordinary_event {
            team.members.iter().map(|&member| self.songs[0].objective.member_bonus(member)).sum::<f64>()
                + team.snaps.iter().filter(|&&snap| snap >= 0).map(|&snap| self.songs[0].objective.snap_bonus(snap as usize)).sum::<f64>()
        } else { 0.0 };
        let width = self.snaps.len() + 1;
        let (mut low, mut high) = (0.0_f64, 0.0_f64);
        let mut exact_zero = true;
        for song in &mut self.songs {
            if song.slots.len() != 5 {
                return fallback;
            }
            let mut totals = Totals { bonus, ..Totals::default() };
            for (slot, (&member, &snap)) in team.members.iter().zip(&team.snaps).enumerate() {
                let col = if snap < 0 { width - 1 } else { snap as usize };
                let power = song.slots[slot][col];
                if !(0.0..=i32::MAX as f64).contains(&power) {
                    return fallback;
                }
                totals.power += power;
                let skill = song.skills[member * width + col];
                totals.skill_low = (totals.skill_low + skill.0).next_down();
                totals.skill = (totals.skill + skill.1).next_up();
            }
            if totals.power > i32::MAX as f64 {
                return fallback;
            }
            let mut range = song.objective.interval(team, totals);
            if self.ordinary_event {
                if let Some(upper) = song.objective.leaf_bound(team, totals) { range.1 = range.1.min(upper); }
            }
            exact_zero &= range.0 == 0.0 && range.1 == 0.0;
            low = (low + range.0).next_down();
            high = (high + range.1).next_up();
        }
        if exact_zero {
            return (0.0, 0.0);
        }
        (
            (low / self.songs.len() as f64).next_down(),
            (high / self.songs.len() as f64).next_up(),
        )
    }
    fn exact(&mut self, team: &Team, _power: f64, _slots: &[f64]) -> Result<Exact, String> {
        let search::Evaluation::Exact(exact) = self.score_team(team, None)? else {
            unreachable!("evaluation without a cutoff cannot prune");
        };
        Ok(exact)
    }
    fn evaluate(&mut self, team: &Team, power: f64, slots: &[f64], cutoff: search::Cutoff) -> Result<search::Evaluation, String> {
        if self.prune_chart_replay && cutoff.key.is_finite() {
            return self.score_team(team, Some(cutoff.key));
        }
        if !self.joint_linear() || !cutoff.key.is_finite() {
            return self.exact(team, power, slots).map(search::Evaluation::Exact);
        }
        let powers = self.team_powers(team)?;
        let mut upper = Vec::with_capacity(self.songs.len());
        let width = self.snaps.len() + 1;
        for (song, power) in self.songs.iter_mut().zip(&powers) {
            let mut totals = Totals { power: power.total as f64, ..Totals::default() };
            for (&member, &snap) in team.members.iter().zip(&team.snaps) {
                let skill = song.skills[member * width + if snap < 0 { width - 1 } else { snap as usize }];
                totals.skill = (totals.skill + skill.1).next_up();
                totals.skill_low = (totals.skill_low + skill.0).next_down();
            }
            upper.push(song.objective.interval(team, totals).1);
        }
        if powers.iter().any(|power| !(0..=i32::MAX as i64).contains(&power.total)
            || power.slots.iter().any(|slot| !(0..=i32::MAX as i64).contains(slot))) {
            return self.exact(team, power, slots).map(search::Evaluation::Exact);
        }
        let mut sum = 0.0;
        let count = self.songs.len() as f64;
        for (index, (song, power)) in self.songs.iter_mut().zip(&powers).enumerate() {
            let slots = power.slots.map(|value| value as f64);
            sum += song.objective.exact_value(team, power.total as f64, &slots)?;
            let bound = (upper[index + 1..].iter().fold(sum, |sum, &value| (sum + value).next_up()) / count).next_up();
            if bound < cutoff.key || cutoff.prune_equal && bound == cutoff.key {
                return Ok(search::Evaluation::Pruned(bound));
            }
        }
        let mean = sum / count;
        if mean < cutoff.key || cutoff.prune_equal && mean == cutoff.key {
            return Ok(search::Evaluation::Pruned(mean));
        }
        self.exact(team, power, slots).map(search::Evaluation::Exact)
    }
}

#[derive(Copy, Clone)]
struct TeamScorePower {
    total: i64,
    slots: [i64; 5],
}

impl Combined<'_> {
    fn team_powers(&self, team: &Team) -> Result<Vec<TeamScorePower>, String> {
        let prepared = self.prepared_power_members.as_deref() == Some(team.members.as_slice());
        let resolved = (!prepared).then(|| {
            let members: Vec<_> = team.members.iter().map(|&m| self.members[m].clone()).collect();
            let snaps: Vec<_> = team.snaps.iter()
                .map(|&s| (s >= 0).then(|| self.snaps[s as usize].clone()))
                .collect();
            (members, snaps)
        });
        let empty = self.snaps.len();
        let mut powers = Vec::with_capacity(self.songs.len());
        for (index, song) in self.songs.iter().enumerate() {
            let representative = self.power_groups[index];
            let power = if representative != index {
                powers[representative]
            } else if let Some((members, snaps)) = &resolved {
                let power = power::team_power(self.master, self.player, members, snaps, 0, Some(&song.music), self.effects)?;
                TeamScorePower { total: power.total, slots: power.slots.try_into().map_err(|_| "shared-team-size")? }
            } else {
                // prepare_assignment certifies that all components and their
                // five-slot sum fit exactly in binary64.
                let slots = std::array::from_fn(|slot| {
                    let snap = team.snaps[slot];
                    song.slots[slot][if snap < 0 { empty } else { snap as usize }] as i64
                });
                TeamScorePower { total: slots.iter().sum(), slots }
            };
            powers.push(power);
        }
        Ok(powers)
    }

    fn score_team(&mut self, team: &Team, cutoff: Option<f64>) -> Result<search::Evaluation, String> {
        if !self.eligible(team) {
            return Ok(search::Evaluation::Exact(Exact {
                key: f64::NEG_INFINITY,
                detail: Value::Null,
            }));
        }
        let chart_count = self.songs.len();
        let powers = self.team_powers(team)?;
        if let Some(floor) = self.ordinary_cutoff.filter(|floor| cutoff.is_some_and(|limit| limit >= floor[0])) {
            let rank = self.songs.iter().zip(&powers).try_fold([0.0; 3], |sums, (song, power)| {
                let upper = song.objective.event_order_rank_upper(team, power.total.try_into().ok()?)?;
                Some(std::array::from_fn::<_, 3, _>(|axis| sums[axis] + upper[axis]))
            });
            if rank.is_some_and(|values| values.map(|v| v / chart_count as f64) < floor) {
                self.skipped_song_evaluations += chart_count as u64;
                return Ok(search::Evaluation::Pruned(floor[0].next_down()));
            }
        }
        let bound = cutoff.filter(|_| {
            !self.songs.iter().any(|song| song.unbounded)
                && powers.iter().all(|power| {
                    (0..=i32::MAX as i64).contains(&power.total)
                        && power.slots.iter().all(|slot| (0..=i32::MAX as i64).contains(slot))
                })
        }).and_then(|limit| {
            let width = self.snaps.len() + 1;
            let mut suffix = vec![0.0_f64; chart_count + 1];
            let mut chart_uppers = vec![0.0; chart_count];
            let objective = &self.songs[0].objective;
            let mut bonus = 0.0;
            for (&member, &snap) in team.members.iter().zip(&team.snaps) {
                bonus += objective.member_bonus(member);
                if snap >= 0 { bonus += objective.snap_bonus(snap as usize); }
            }
            for (index, (song, power)) in self.songs.iter_mut().zip(&powers).enumerate().rev() {
                let mut totals = Totals { power: power.total as f64, bonus, ..Totals::default() };
                for (&member, &snap) in team.members.iter().zip(&team.snaps) {
                    let column = if snap < 0 { width - 1 } else { snap as usize };
                    totals.skill = (totals.skill + song.skills[member * width + column].1).next_up();
                }
                let upper = song.objective.bound(totals);
                if !upper.is_finite() { return None; }
                chart_uppers[index] = upper;
                suffix[index] = (upper + suffix[index + 1]).next_up();
            }
            Some((limit, suffix, chart_uppers))
        });
        // Most losing formations only need a prefix of the reward totals. Keep
        // the score replays cached and assemble the full details for survivors.
        let mut replayed = vec![false; chart_count];
        if let Some((limit, suffix, caps)) = bound.as_ref().filter(|(_, _, caps)| {
            self.prune_chart_replay && caps.iter().all(|&upper| upper >= 0.0)
        }) {
            let prioritize = chart_count >= 8;
            if prioritize && self.song_evaluations >= self.replay_order_refresh {
                self.replay_order.sort_unstable_by(|&a, &b| {
                    (caps[b] * self.replay_gaps[b]).total_cmp(&(caps[a] * self.replay_gaps[a]))
                        .then(a.cmp(&b))
                });
                self.replay_order_refresh = self.song_evaluations.saturating_add(256);
            }
            let mut sum = suffix[0];
            let mut checked = 0;
            let mut ranks = self.ordinary_cutoff.filter(|floor| floor[0] <= *limit)
                .map(|floor| (floor, vec![[0.0; 3]; chart_count]));
            let rounding = (1.0 + chart_count as f64 * f64::EPSILON).next_up();
            let mean = |sum: f64| ((sum * rounding).next_up() / chart_count as f64).next_up();
            for position in 0..chart_count {
                let upper = mean(sum);
                if upper < *limit {
                    self.skipped_song_evaluations += (chart_count - checked) as u64;
                    return Ok(search::Evaluation::Pruned(upper));
                }
                let index = if prioritize { self.replay_order[position] } else { position };
                let song = &mut self.songs[index];
                let value = if let Some((_, rows)) = &mut ranks {
                    let Some(rank) = song.objective.event_settlement_rank(team, powers[index].total as i32)? else { break; };
                    rows[index] = rank;
                    rank[0]
                } else {
                    let Some(value) = song.objective.event_primary_upper(team, powers[index].total as i32)? else { break; };
                    value
                };
                if !value.is_finite() || value < 0.0 { break; }
                if prioritize && caps[index] > 0.0 {
                    let gap = ((caps[index] - value) / caps[index]).clamp(0.0, 1.0);
                    self.replay_gaps[index] += (gap - self.replay_gaps[index]) * 0.125;
                }
                replayed[index] = true;
                checked += 1;
                self.song_evaluations += 1;
                sum = ((sum - caps[index]).next_up() + value.min(caps[index])).next_up();
            }
            let upper = mean(sum);
            if checked == chart_count {
                if upper < *limit { return Ok(search::Evaluation::Pruned(upper)); }
                if let Some((floor, rows)) = ranks {
                    let rank = std::array::from_fn(|axis| rows.iter().map(|row| row[axis]).sum::<f64>() / chart_count as f64);
                    if rank < floor || self.k == 1 && rank == floor {
                        return Ok(search::Evaluation::Pruned(floor[0].next_down()));
                    }
                }
            }
        }
        let mut prefix = 0.0_f64;
        let mut parts = Vec::with_capacity(chart_count);
        for (index, (song, p)) in self.songs.iter_mut().zip(&powers).enumerate() {
            if let Some((limit, suffix, _)) = &bound {
                let remaining = (prefix + suffix[index]).next_up();
                let rounding = (1.0 + chart_count as f64 * f64::EPSILON).next_up();
                let upper = ((remaining * rounding).next_up() / chart_count as f64).next_up();
                // A PT tie can still improve another reward, score, or power.
                if upper < *limit {
                    self.skipped_song_evaluations += (chart_count - index) as u64;
                    return Ok(search::Evaluation::Pruned(upper));
                }
            }
            let mut exact = song.objective.exact(
                team,
                p.total as f64,
                &p.slots.map(|value| value as f64),
            )?;
            if self.prune_chart_replay && !replayed[index] { self.song_evaluations += 1; }
            if bound.is_some() {
                let upper = self.plan.as_ref().map_or(exact.key, |_| {
                    Fraction::from_json(&exact.detail["rewardRanking"][0]).unwrap().upper()
                });
                prefix = (prefix + upper).next_up();
            }
            if exact.detail["settlement"].is_object() {
                exact.detail["otherMean"] = exact.detail["settlement"]["otherMean"].clone();
            }
            parts.push(
                json!({"key":exact.key,"detail":exact.detail,"power":p.total,"slotPowers":p.slots}),
            );
        }
        let count = parts.len() as f64;
        let mean = |path: &[&str]| {
            parts
                .iter()
                .map(|part| {
                    let mut value = part;
                    for key in path {
                        value = &value[*key];
                    }
                    master::number(value, 0.0)
                })
                .sum::<f64>()
                / count
        };
        let mut detail = json!({"songs":parts,"otherMean":mean(&["detail","otherMean"]),"scores":{"mean":mean(&["detail","scores","mean"])}});
        if let Some(window) = crate::just_window::aggregate(parts.iter().map(|part| &part["detail"]["justWindow"])) { detail["justWindow"] = window; }
        let mut key = mean(&["key"]);
        if let Some(plan) = &self.plan {
            let ranks: Vec<_> = (0..plan.levels.len() + plan.tail_len())
                .map(|i| {
                    Fraction::mean(
                        &parts
                            .iter()
                            .map(|p| Fraction::from_json(&p["detail"]["rewardRanking"][i]).unwrap())
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            key = ranks[0].lower();
            detail["rewardRanking"] = json!(ranks.iter().map(Fraction::json).collect::<Vec<_>>());
            detail["rewardPlan"] = json!(plan);
            detail["planMean"] = json!(plan.primary_display(&ranks[0]));
            detail["rewardValues"] = json!({});
            for metric in ["points", "challenge-points", "items"] {
                detail["rewardValues"][metric] = Fraction::mean(
                    &parts
                        .iter()
                        .map(|p| Fraction::from_json(&p["detail"]["rewardValues"][metric]).unwrap())
                        .collect::<Vec<_>>(),
                )
                .json();
            }
        }
        Ok(search::Evaluation::Exact(Exact { key, detail }))
    }
}

impl Engine {
    pub(super) fn uses_combined_event_song(&self, request: &Value) -> bool {
        let goal = &request["goal"];
        let plain_live = goal["route"] == "live" && goal["gekiso"].is_null()
            && goal["rewardPlan"].is_null() && goal["weights"].is_null()
            && goal["challengeEventId"].is_null() && goal["measure"] != "challenge-points"
            && (goal["ranking"].is_null() || goal["ranking"] == "primary");
        let direct_search = ["rewardPhase", "cutoff", "rewardCutoff", "rewardIncumbent"].iter()
            .all(|field| request[field].is_null()) && request["cooperativeFloor"] != true
            && request["rewardLexicographic"] != true;
        let valid_exchange = goal["cpExchange"].is_null() || goal["cpExchange"].is_object()
            && master::number(&goal["cpExchange"]["denominator"], 1.0) > 0.0;
        plain_live && direct_search && valid_exchange && ["miss", "bad", "good", "great", "missEvery"]
            .iter().any(|field| master::number(&goal["play"][field], 0.0) > 0.0)
    }
    pub(super) fn run_shared(
        &mut self,
        input: &Value,
        started: f64,
        now: &dyn Fn() -> f64,
    ) -> Result<Value, String> {
        self.run_combined(input, started, now, false)
    }
    pub(super) fn run_combined(
        &mut self,
        input: &Value,
        started: f64,
        now: &dyn Fn() -> f64,
        single: bool,
    ) -> Result<Value, String> {
        let request = &input["request"];
        let goal = &request["goal"];
        let songs: Vec<_> = master::rows(&goal["songs"]).into_iter().cloned().collect();
        if songs.is_empty() {
            return Err("shared-songs-missing".into());
        }
        if goal["kind"] == "gekiso" {
            return self.run_arena(input, started, now);
        }
        let event = goal["kind"] == "event";
        if !event && goal["kind"] != "score" || goal["route"] == "skip" {
            return Err("shared-goal-unsupported".into());
        }
        if !event && (goal["criterion"] != "mean" || goal["target"].is_object()) {
            return Err("shared-mean-required".into());
        }
        if event && goal["ranking"] == "pt-only" {
            let issues = crate::pt::validate(&self.master, request)?;
            if !issues.is_empty() {
                return Err(format!("pt-input:{}", issues.join(",")));
            }
        }
        let _scope = crate::objectives::slot_table_scope();
        let mut sources = Vec::new();
        let mut charts = Vec::new();
        for song in &songs {
            self.load_source(input, song)?;
            let key = (
                master::int(&song["songId"]),
                master::int(&song["difficulty"]),
            );
            if goal["ranking"] == "pt-only" {
                crate::pt::validate_chart(&self.master, key.0, key.1, &self.sources[&key])?;
            }
            sources.push(self.sources[&key].clone());
            charts.push(self.charts[&key].clone());
        }
        let cards = search_box(&self.master, request)?;
        crate::progress::keys(&cards.members, &cards.snaps);
        let result_song = if single { &songs[0] } else { &Value::Null };
        if input["reportRankChecks"] == true {
            crate::progress::song(result_song);
            crate::progress::report_rank_checks(true);
        }
        let player = power::player_state(&self.master, &request["player"]);
        let route_kind = if goal["route"] == "challenge" {
            RouteKind::Challenge
        } else {
            RouteKind::Live
        };
        let route = event
            .then(|| {
                Route::for_goal(
                    &self.master,
                    goal,
                    route_kind,
                    master::int(&goal["consumption"]),
                )
            })
            .transpose()?;
        let challenge = if route_kind == RouteKind::Challenge {
            Some(master::int(&goal["eventId"]))
        } else {
            goal["challengeEventId"].as_i64().map(|v| v as i32)
        };
        let effects = if let Some(id) = challenge {
            self.master
                .events
                .get(&id)
                .map(|e| e.effects.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let plan = (!goal["rewardPlan"].is_null())
            .then(|| Plan::parse(&goal["rewardPlan"]))
            .transpose()?;
        let k = master::number(&request["k"], 1.0).max(1.0) as usize;
        let battle = goal["gekiso"].is_object();
        if battle {
            for chart in &mut charts {
                if let std::borrow::Cow::Owned(projected) = crate::chart::reward_chart(chart, &goal["rewardRoom"])? { *chart = projected; }
            }
        }
        let ordinary_event = event && !battle && plan.is_none() && goal["measure"] != "challenge-points";
        let mut objectives = Vec::new();
        let mut bases_by_music = rustc_hash::FxHashMap::default();
        let event_member_power: Vec<_> = cards.members.iter()
            .map(|member| power::member_event_percent(&effects, member, 2)).collect();
        let event_snap_power: Vec<_> = cards.snaps.iter()
            .map(|snap| power::snap_event_percent(&effects, snap, 2)).collect();
        let profiles: Vec<_> = cards.members.iter().map(|member| power::leader_profile(&self.master, member)).collect();
        for ((song, chart), source) in songs.iter().zip(&charts).zip(&sources) {
            let music = power::music_view(&self.master, master::int(&song["songId"]), challenge)?;
            let anchor = plan.as_ref().map_or(
                if goal["measure"] == "items" {
                    Metric::Items
                } else {
                    Metric::Points
                },
                Plan::anchor,
            );
            let exchange = (plan.is_none() && goal["cpExchange"].is_object()).then(|| {
                (
                    master::number(&goal["cpExchange"]["numerator"], 0.0),
                    master::number(&goal["cpExchange"]["denominator"], 1.0),
                )
            });
            let mut linear = None;
            let mut rescue_ceiling = None;
            let unbounded;
            let mut objective: Box<dyn Objective> = if let Some(route) = &route {
                let raw = if battle {
                    let mut gk = crate::gekiso::Chart::new(
                        &self.master,
                        source,
                        chart.difficulty.play_level,
                        chart.song.missions.clone(),
                        crate::full::play::Accuracy {
                            just: master::number(&goal["gekiso"]["just"], 1.0),
                            ..Default::default()
                        },
                        vec![1; 3],
                    )?;
                    gk.music_type = music.music_type;
                    let mut objective = crate::rewards::RewardObjective::new(
                            &self.master,
                            &cards.members,
                            &cards.snaps,
                            chart,
                            gk,
                            route.clone(),
                            anchor == Metric::Points,
                            master::int(&goal["gekiso"]["luckSamples"]),
                            exchange,
                        );
                    if let Some(minimum) = crate::just_window::Policy::read(&goal["gekiso"])? { objective.set_min_just_window(minimum)?; }
                    crate::reward_plan::Source::Gekiso(Box::new(objective))
                } else {
                    let mut event = EventObjective::new(
                        &self.master,
                        &cards.members,
                        &cards.snaps,
                        Some(chart),
                        route.clone(),
                        anchor == Metric::Points,
                        &goal["play"],
                        true,
                        0.0,
                        exchange,
                        f64::INFINITY,
                    );
                    if ordinary_event {
                        event.track_shared_rank();
                        rescue_ceiling = event.core.as_ref().and_then(LiveCore::rescue_ceiling);
                    }
                    crate::reward_plan::Source::Ordinary(Box::new(event))
                };
                unbounded = match &raw {
                    crate::reward_plan::Source::Ordinary(event) => {
                        event.core.as_ref().is_some_and(|core| core.unbounded)
                    }
                    crate::reward_plan::Source::Gekiso(_) => false,
                };
                if let Some(plan) = &plan {
                    Box::new(Ranked::new(
                        raw,
                        Context {
                            plan: plan.clone(),
                            source_anchor: anchor,
                            route: route.clone(),
                            chart: Some(chart),
                            members: &cards.members,
                            snaps: &cards.snaps,
                            k,
                            floor: f64::NEG_INFINITY,
                            observations: 120
                                * if battle {
                                    master::int(&goal["gekiso"]["luckSamples"]).max(1) as usize
                                } else {
                                    1
                                },
                        },
                    ))
                } else if goal["measure"] == "challenge-points" {
                    Box::new(crate::event::ChallengePoints::new(
                        LiveObjective {
                            core: LiveCore::new(
                                &self.master,
                                chart,
                                &cards.members,
                                &cards.snaps,
                                &goal["play"],
                            ),
                            criterion: Criterion::Mean,
                            target: None,
                        },
                        chart.clone(),
                        route.clone(),
                    ))
                } else {
                    match raw {
                        crate::reward_plan::Source::Ordinary(v) => v,
                        crate::reward_plan::Source::Gekiso(v) => v,
                    }
                }
            } else {
                let core = LiveCore::new(
                    &self.master,
                    chart,
                    &cards.members,
                    &cards.snaps,
                    &goal["play"],
                );
                let scale = ((1.0 + crate::model::RELATIVE_ERROR)
                    / core.input.converted_count as f64)
                    .next_up();
                unbounded = core.unbounded;
                rescue_ceiling = core.rescue_ceiling();
                linear = (!unbounded).then(|| ((core.high.total * scale).next_up(), scale));
                Box::new(LiveObjective {
                    core,
                    criterion: Criterion::Mean,
                    target: None,
                })
            };
            let width = cards.snaps.len() + 1;
            let bases = Arc::clone(bases_by_music.entry(music.slot_base_key(&player)).or_insert_with(|| {
                Arc::new(cards.members.iter().zip(&event_member_power).map(|(member, &bonus)| {
                    power::slot_base(&self.master, &player, member, Some(&music), bonus)
                }).collect::<Vec<_>>())
            }));
            let shared = objectives.iter().find(|song: &&SongObjective<'_>| Arc::ptr_eq(&song.bases, &bases)
                || song.bases.iter().zip(bases.iter()).all(|(a, b)| a.common == b.common && a.fixed_points == b.fixed_points));
            let snap_power = shared.map(|song| Arc::clone(&song.snap_power));
            let shared_cap = shared.map(|song| song.cap);
            let master = &self.master;
            let snap_power = snap_power.unwrap_or_else(|| Arc::new(cards.members.iter().enumerate().flat_map(|(m, member)| {
                let base = &bases[m];
                cards.snaps.iter().map(Some).zip(event_snap_power.iter().copied())
                    .chain(std::iter::once((None, 0))).map(move |(snap, bonus)|
                        power::snap_points(master, base, member, snap, bonus) as f64)
            }).collect()));
            let skills = (0..cards.members.len()).flat_map(|m| (0..width).map(move |s| (m, s)))
                .map(|(m, s)| objective.skill(m, if s == width - 1 { -1 } else { s as i32 })).collect();
            let cap = shared_cap.unwrap_or_else(|| {
                let mut caps: Vec<_> = cards.members.iter().enumerate().map(|(m, member)| {
                    (bases[m].fixed_points + profiles.iter().map(|p| power::leader_points(&bases[m], &power::leader_percent_bound(&self.master, p, member))).max().unwrap_or(0)) as f64
                        + snap_power[m * width..(m + 1) * width].iter().copied().fold(0.0, f64::max)
                }).collect();
                caps.sort_by(|a, b| b.total_cmp(a));
                caps.iter().take(5).fold(0.0_f64, |sum, value| (sum + value).next_up())
            });
            objective.prepare_power(Arc::clone(&snap_power), width);
            let opening = if battle && chart.song.missions.iter().any(|m| *m == 1 || *m == 4) {
                crate::gekiso_objective::opening_combo_bonuses(
                    &self.master,
                    &cards.members,
                    &chart.song.missions,
                )
            } else {
                Vec::new()
            };
            objectives.push(SongObjective {
                objective,
                music,
                bases,
                snap_power,
                skills,
                cap,
                linear,
                unbounded,
                slots: Arc::new(Vec::new()),
                base_power: 0.0,
                opening,
                member_base: Vec::new(),
                domain_power: Vec::new(),
                ranking_totals: Totals::default(),
                score_offers: None,
                offer_cache: vec![Default::default(); cards.members.len()],
                rescue_ceiling,
            });
        }
        let affine = (effects.is_empty()
            && objectives.iter().all(|song| {
                song.linear.is_some()
                    && song.music.music_type == objectives[0].music.music_type
                    && song
                        .bases
                        .iter()
                        .zip(objectives[0].bases.iter())
                        .all(|(a, b)| a.common == b.common && a.fixed_points == b.fixed_points)
            }))
        .then(|| {
            (objectives.iter().fold(0.0_f64, |sum, song| {
                (sum + song.linear.unwrap().0).next_up()
            }) / objectives.len() as f64)
                .next_up()
        });
        let music = objectives[0].music.clone();
        let width = cards.snaps.len() + 1;
        let priority = if !event
            && objectives.iter().all(|song| {
                song.linear.is_some_and(|(base, scale)| {
                    base.is_finite() && base >= 0.0 && scale.is_finite() && scale >= 0.0
                }) && (0.0..=i32::MAX as f64).contains(&song.cap)
                    && song.skills.iter().all(|skill| skill.1.is_finite())
            }) {
            (0..cards.members.len())
                .flat_map(|member| {
                    let objectives = &objectives;
                    (0..width).map(move |col| {
                        objectives
                            .iter()
                            .map(|song| {
                                let (base, scale) = song.linear.unwrap();
                                base * (song.bases[member].fixed_points as f64
                                    + song.snap_power[member * width + col])
                                    + song.cap
                                        * scale
                                        * song.skills[member * width + col].1.max(0.0)
                            })
                            .sum()
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let linear_groups = linear_groups(&objectives);
        // The shared Snapshot table implies equal SlotBases. Music type is
        // additionally required because leader conditions can depend on it.
        let power_groups: Vec<_> = objectives.iter().enumerate().map(|(index, song)| {
            objectives[..index].iter().position(|previous|
                previous.music.music_type == song.music.music_type
                    && Arc::ptr_eq(&previous.snap_power, &song.snap_power)
            ).unwrap_or(index)
        }).collect();
        let mut seen_programs = std::collections::HashMap::new();
        let program_groups = objectives.iter().enumerate().map(|(index, song)| song.objective.snap_program_identity()
            .map_or(index, |identity| *seen_programs.entry(identity).or_insert(index))).collect();
        // Ordinary event settlement averages integer reward units (1/10,000)
        // over the same complete set of skill orders on every chart.
        let reward_grid = if plan.as_ref().is_some_and(|plan| {
            plan.power_tie() || !battle && plan.criterion == crate::reward_plan::Aggregation::Mean && plan.levels.len() > 1
        }) {
            (crate::live::orders().len() * 10_000).checked_mul(songs.len())
        } else {
            None
        };
        let prune_chart_replay = event && !battle && route_kind == RouteKind::Live && (single || songs.len() > 1)
            && plan.as_ref().is_none_or(|plan| {
                plan.criterion == crate::reward_plan::Aggregation::Mean
                    && matches!(plan.levels[0].as_slice(), [term] if term.metric == Metric::Points)
            });
        // The rank gate calls team_power with no event effects. The assignment tables
        // only match that call when they were built for each song without effects.
        let reuse_rank_power = event && !battle && route_kind == RouteKind::Live && effects.is_empty()
            && plan.as_ref().is_some_and(|plan| plan.minimum_rank == Some(7));
        let exact_power = objectives.iter().enumerate().all(|(index, song)| power_groups[index] != index
            || song.snap_power.iter().all(|value| value.abs() <= EXACT_POWER_COMPONENT as f64));
        let event_snap_dominance = ordinary_event && objectives.iter().all(|song| {
            !song.unbounded && !song.objective.preserve_snap_options() && song.objective.conditional_snap_dominance()
        });
        let event_other_snap: Vec<f64> = if event_snap_dominance {
            let kind = if goal["measure"] == "items" { 0 } else { 1 };
            cards.snaps.iter().map(|snap| power::snap_event_percent(&route.as_ref().unwrap().effects, snap, kind) as f64).collect()
        } else { Vec::new() };
        let mut event_programs = Vec::new();
        if event_snap_dominance && effects.is_empty() && exact_power {
            // The shared physical matching maximizes first-chart power. Within
            // a class every chart has the same delta to that power, program
            // and secondary bonus for a replacement in this member's slot.
            'classes: for member in 0..cards.members.len() {
                let mut classes = rustc_hash::FxHashMap::default();
                let mut key = Vec::with_capacity(1 + 2 * objectives.len());
                for column in 0..width {
                    let snap = if column + 1 == width { -1 } else { column as i32 };
                    key.clear();
                    key.push(if snap < 0 { 0 } else { event_other_snap[column].to_bits() });
                    let index = member * width + column;
                    let reference = objectives[0].snap_power[index];
                    for (i, song) in objectives.iter_mut().enumerate() {
                        let Some((program, 0)) = song.objective.snap_program_class(member, snap) else {
                            event_programs.clear();
                            break 'classes;
                        };
                        key.push(program as u64);
                        if power_groups[i] == i { key.push((song.snap_power[index] - reference).to_bits()); }
                    }
                    let class = if let Some(&class) = classes.get(&key) { class } else {
                        let id = classes.len() as u32;
                        classes.insert(key.clone(), id);
                        id
                    };
                    event_programs.push(class);
                }
            }
        }
        let mut combined = Combined {
            master: &self.master,
            player: &player,
            members: &cards.members,
            snaps: &cards.snaps,
            effects: &effects,
            songs: objectives,
            linear_groups,
            power_groups,
            prepared_power_members: exact_power.then(|| Vec::with_capacity(5)),
            reuse_rank_power,
            program_groups,
            leader_profiles: profiles,
            options: Vec::new(),
            min_combo: master::int(&goal["gekiso"]["minComboBonus"]).max(1),
            event,
            prune_chart_replay,
            ordinary_event,
            event_snap_dominance,
            event_other_snap,
            event_programs,
            event_bonus_floor: None,
            ordinary_cutoff: None,
            chart_prefixes: Default::default(),
            same_bonus: None,
            cheap_prefix: None,
            domain_checked: None,
            domain_rejected: false,
            song_evaluations: 0,
            skipped_song_evaluations: 0,
            replay_order: (0..songs.len()).collect(),
            replay_gaps: vec![0.125; songs.len()],
            replay_order_refresh: 0,
            plan,
            affine,
            leader: 0,
            domains: Vec::new(),
            joint_members: Vec::new(),
            joint_suffix: Vec::new(),
            member_groups: Vec::new(),
            joint_frontiers: Vec::new(),
            partial_power: Vec::new(),
            joint_slots: Vec::new(),
            joint_matching: crate::assignment::Scratch::default(),
            joint_norm: None,
            joint_zero: false,
            priority,
            floor: f64::NEG_INFINITY,
            reward_grid,
            reward_cutoff: None,
            k,
        };
        let deadline = request["deadline"].as_f64().unwrap_or_else(|| {
            request["timeLimitMs"]
                .as_f64()
                .map_or(f64::INFINITY, |v| started + v)
        });
        let format_hit = |h: &search::Hit| {
            if single {
                let detail = &h.detail["songs"][0]["detail"];
                let inner = search::Hit { detail: detail.clone(), ..h.clone() };
                let exchange = goal["cpExchange"].is_object().then(|| (
                    master::number(&goal["cpExchange"]["numerator"], 0.0),
                    master::number(&goal["cpExchange"]["denominator"], 1.0),
                ));
                ordinary_event_hit(&inner, result_song, &cards, Some(&charts[0]), goal["ranking"] == "pt-only", exchange)
            } else { shared_hit(h, &songs, &charts, &cards.members, &cards.snaps, battle, event, goal) }
        };
        let mut publish = |hits: &[search::Hit]| {
            crate::progress::emit_document(&json!({"song":result_song,"hits":hits.iter().map(&format_hit).collect::<Vec<_>>()}))
        };
        let output = search::search_current(search::Input {
            master: &self.master,
            player: &player,
            members: &cards.members,
            snaps: &cards.snaps,
            music: Some(&music),
            objective: &mut combined,
            constraints: constraints(&self.master, &request["constraints"], &cards.members, &cards.snaps),
            k,
            deadline,
            now,
            seeds: seed_teams(request, result_song, &cards.members, &cards.snaps),
            shard: request["shard"].is_object().then(|| {
                (
                    master::int(&request["shard"]["index"]) as usize,
                    master::int(&request["shard"]["count"]) as usize,
                )
            }),
            owns: None,
            floor: f64::NEG_INFINITY,
            floor_exclusive: false,
            streaming: true,
            disable_snap_dominance: event && !event_snap_dominance,
            member_power_percent: None,
            snap_power_percent: None,
            on_candidate: Some(&mut publish),
            progress: None,
        })?;
        crate::progress::flush_rank_checks();
        let hits: Vec<_> = output.hits.iter().map(format_hit).collect();
        let mut stats = json!(output.stats);
        if combined.prune_chart_replay {
            stats["songEvaluations"] = json!(combined.song_evaluations);
            stats["skippedSongEvaluations"] = json!(combined.skipped_song_evaluations);
        }
        Ok(
            json!({"results":[{"song":result_song,"hits":hits,"proven":output.proven,"bound":output.bound,"stats":stats}],"overall":hits,"unknownCards":cards.unknown,"cachedCharts":self.cached_chart_keys(),"elapsedMs":now()-started,"stopReason":if output.proven {"complete"} else if now()>=deadline {"budget"} else {"cancelled"}}),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn shared_hit(
    hit: &search::Hit,
    songs: &[Value],
    charts: &[Chart],
    members: &[power::Member],
    snaps: &[power::Snap],
    battle: bool,
    event: bool,
    goal: &Value,
) -> Value {
    let parts: Vec<_> = master::rows(&hit.detail["songs"]).into_iter().enumerate().map(|(i,p)| {
        let child = search::Hit {team:hit.team.clone(),power:master::number(&p["power"],0.0),slot_powers:master::rows(&p["slotPowers"]).iter().map(|v|master::number(v,0.0)).collect(),key:master::number(&p["key"],0.0),detail:p["detail"].clone(),totals:Totals::default()};
        let mut row=hit_json(&child,&songs[i],members,snaps,Some(&charts[i]),battle);
        let d=&child.detail;
        row["comboBonus"]=d["comboBonus"].clone();
        if event {
            let settlement=&d["settlement"];
            let count=master::number(&settlement["observations"],120.0);
            let direct=if battle {master::number(&settlement["rewardSum"],0.0)/count} else {master::number(&d["directMean"],0.0)};
            let cp=if battle {master::number(&settlement["cpSum"],0.0)/count} else {master::number(&d["challengePoints"],0.0)};
            let mean=if goal["rewardPlan"].is_object() {0.0} else if battle {master::number(&settlement["comparisonSum"],child.key*count)/count/master::number(&goal["cpExchange"]["denominator"],1.0)} else {master::number(&d["mean"],child.key)/master::number(&goal["cpExchange"]["denominator"],1.0)};
            row["event"]=json!({"mean":mean,"bonusPercent":master::number(&d["bonus"],0.0)/100.0,"challengePoints":cp,"directMean":direct,"otherMean":if battle {&settlement["otherMean"]} else {&d["otherMean"]},"perPlayMin":if battle {&settlement["directMin"]} else {&d["directMin"]},"perPlayMax":if battle {&settlement["directMax"]} else {&d["directMax"]},"rankPayouts":if battle {&settlement["rankPayouts"]} else {&d["rankPayouts"]}});
            if battle { row["score"]["ranks"]=settlement["ranks"].clone(); }
            crate::reward_plan::decorate(&mut row,d);
        }
        row
    }).collect();
    let count = parts.len() as f64;
    let avg = |path: &[&str]| {
        parts
            .iter()
            .map(|p| {
                let mut v = p;
                for key in path {
                    v = &v[*key];
                }
                master::number(v, 0.0)
            })
            .sum::<f64>()
            / count
    };
    let mut row = hit_json(hit, &Value::Null, members, snaps, None, battle);
    row["power"] = json!(avg(&["power"]));
    row["slotPowers"] = json!((0..5)
        .map(|i| parts
            .iter()
            .map(|p| master::number(&p["slotPowers"][i], 0.0))
            .sum::<f64>()
            / count)
        .collect::<Vec<_>>());
    row["score"] = json!({"mean":avg(&["score","mean"]),"min":avg(&["score","min"]),"max":avg(&["score","max"]),"median":avg(&["score","median"]),"orders":[],"ranks":{},"bestOrder":[],"worstOrder":[]});
    if event {
        row["event"] = json!({});
        for key in [
            "mean",
            "bonusPercent",
            "challengePoints",
            "directMean",
            "otherMean",
            "perPlayMin",
            "perPlayMax",
        ] {
            row["event"][key] = json!(avg(&["event", key]));
        }
        crate::reward_plan::decorate(&mut row, &hit.detail);
    }
    row["aggregate"] = json!({"kind":"mean","songs":parts});
    row
}
