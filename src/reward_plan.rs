//! Explicit reward sums, ordered reward levels and optional score/power ties.
use crate::{
    chart::Chart,
    event::{BonusEnvelope, EventObjective, Route, RouteKind, PLAYER_SCORE_RANKS},
    power::{self, Member, Snap},
    rewards::RewardObjective,
    search::{self, Cutoff, Evaluation, Exact, Hit, JointTarget, Objective, Team, Totals},
};
use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{ToPrimitive, Zero};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Metric {
    Points,
    ChallengePoints,
    Items,
}
impl Metric {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Points => 0,
            Self::ChallengePoints => 1,
            Self::Items => 2,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Term {
    pub metric: Metric,
    pub weight: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Song {
    pub song_id: i32,
    pub difficulty: i32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AutoCp {
    pub songs: Vec<Song>,
    pub consumption: i32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Aggregation {
    #[default]
    Mean,
    Max,
    Min,
    /// A play left before its result is refunded, so plays below a rank are restarted:
    /// the mean over the skill orders that reach the rank.
    Restart,
}

/// Plays started until one reaches a rank; without a rank, the highest rank reached often enough.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Restart {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<i32>,
    /// Percent of plays that must reach the automatic rank.
    #[serde(default = "Restart::default_chance")]
    pub chance: u32,
}
impl Restart {
    fn default_chance() -> u32 { 25 }
    /// The rank kept and the share of plays reaching it, from `(rank, count)` rows.
    pub(crate) fn rank(&self, rows: &[(i32, u64)]) -> Option<i32> {
        let total: u64 = rows.iter().map(|&(_, count)| count).sum();
        if total == 0 { return None; }
        if let Some(rank) = self.rank {
            return rows.iter().any(|&(at, count)| at >= rank && count > 0).then_some(rank);
        }
        let mut sorted = rows.to_vec();
        sorted.sort_by(|a, b| b.0.cmp(&a.0));
        let mut reached = 0u64;
        for (rank, count) in sorted.into_iter().filter(|(rank, _)| PLAYER_SCORE_RANKS.contains(rank)) {
            reached += count;
            if reached * 100 >= total * self.chance as u64 { return Some(rank); }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TieBreak { Power, Score }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Plan {
    pub unit: u32,
    #[serde(default)]
    pub criterion: Aggregation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_rank: Option<i32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maximize_bonus: bool,
    pub levels: Vec<Vec<Term>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tie_break: Option<TieBreak>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_cp: Option<AutoCp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<Restart>,
}
impl Plan {
    pub(crate) fn power_tie(&self) -> bool { self.tie_break.is_some() }
    pub(crate) fn score_tie(&self) -> bool { self.tie_break == Some(TieBreak::Score) }
    pub(crate) fn tail_len(&self) -> usize { usize::from(self.power_tie()) + usize::from(self.score_tie()) }
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        let plan: Self = serde_json::from_value(value.clone()).map_err(|_| "reward-plan-format")?;
        if plan.minimum_rank.is_some_and(|rank| !PLAYER_SCORE_RANKS.contains(&rank)) { return Err("reward-plan-rank".into()); }
        if (plan.criterion == Aggregation::Restart) != plan.restart.is_some()
            || plan.restart.is_some_and(|restart| {
                restart.rank.is_some_and(|rank| !PLAYER_SCORE_RANKS.contains(&rank)) || !(1..=100).contains(&restart.chance)
            })
        {
            return Err("reward-plan-restart".into());
        }
        if plan.unit == 0
            || plan.unit > 1_000_000_000
            || plan.levels.is_empty()
            || plan.levels.len() > 3
        {
            return Err("reward-plan-levels".into());
        }
        let mut used = [false; 3];
        for (index, level) in plan.levels.iter().enumerate() {
            if level.is_empty() || level.len() > 3 || index > 0 && level.len() != 1 {
                return Err("reward-plan-levels".into());
            }
            for term in level {
                if term.weight == 0
                    || term.weight > 9_007_199_254_740_991
                    || used[term.metric.index()]
                {
                    return Err("reward-plan-terms".into());
                }
                used[term.metric.index()] = true;
            }
        }
        if plan.levels[0][0].weight != plan.unit as u64 {
            return Err("reward-plan-unit".into());
        }
        if plan.maximize_bonus
            && (plan.unit != 1 || plan.minimum_rank.is_none() || plan.levels.len() != 1
                || plan.levels[0].len() != 1 || plan.levels[0][0].metric == Metric::ChallengePoints
                || plan.criterion != Aggregation::Mean || plan.auto_cp.is_some())
        {
            return Err("reward-plan-bonus".into());
        }
        if let Some(auto) = &plan.auto_cp {
            if auto.songs.is_empty()
                || auto.consumption <= 0
                || used[Metric::ChallengePoints.index()]
            {
                return Err("reward-plan-challenge".into());
            }
        }
        Ok(plan)
    }
    pub(crate) fn uses(&self, metric: Metric) -> bool {
        self.levels
            .iter()
            .flatten()
            .any(|term| term.metric == metric)
    }
    pub(crate) fn anchor(&self) -> Metric {
        self.levels
            .iter()
            .flatten()
            .find(|term| term.metric != Metric::ChallengePoints)
            .map_or(Metric::Points, |term| term.metric)
    }
    pub(crate) fn gk_anchor(&self) -> Metric {
        if self.levels[0].len() == 1 && self.levels[0][0].metric == Metric::ChallengePoints {
            if let Some(level) = self.levels.get(1) {
                return if level[0].metric == Metric::Items {
                    Metric::Points
                } else {
                    Metric::Items
                };
            }
        }
        self.anchor()
    }
    pub(crate) fn rank(&self, rewards: &[Fraction; 3]) -> Vec<Fraction> {
        self.levels
            .iter()
            .map(|level| {
                Fraction(level.iter().fold(BigRational::zero(), |sum, term| {
                    sum + &rewards[term.metric.index()].0 * BigInt::from(term.weight)
                }))
            })
            .collect()
    }
    pub(crate) fn primary_display(&self, value: &Fraction) -> f64 {
        value.divided(if self.maximize_bonus { 100 } else { self.unit }).value()
    }
    pub(crate) fn upper(&self, rewards: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|index| {
            self.levels.get(index).map_or(0.0, |level| {
                level.iter().fold(0.0, |sum, term| {
                    let raw = rewards[term.metric.index()];
                    let product = raw * term.weight as f64;
                    let product = if raw.fract() == 0.0 && product.abs() < (1u64 << 53) as f64 {
                        product
                    } else {
                        product.next_up()
                    };
                    let total = sum + product;
                    if sum.fract() == 0.0
                        && product.fract() == 0.0
                        && total.abs() < (1u64 << 53) as f64
                    {
                        total
                    } else {
                        total.next_up()
                    }
                })
            })
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct Fraction(BigRational);
impl Fraction {
    pub(crate) fn mean(values: &[Self]) -> Self {
        Self(
            values
                .iter()
                .fold(BigRational::zero(), |sum, value| sum + &value.0)
                / BigInt::from(values.len()),
        )
    }
    pub(crate) fn new(numerator: i128, denominator: i128) -> Self {
        Self(BigRational::new(
            BigInt::from(numerator),
            BigInt::from(denominator),
        ))
    }
    pub(crate) fn from_value(value: f64) -> Option<Self> {
        BigRational::from_float(value).map(Self)
    }
    pub(crate) fn value(&self) -> f64 {
        self.0.to_f64().unwrap_or(f64::INFINITY)
    }
    pub(crate) fn lower(&self) -> f64 {
        let value = self.value();
        if BigRational::from_float(value).is_none_or(|rounded| rounded > self.0) {
            value.next_down()
        } else {
            value
        }
    }
    pub(crate) fn upper(&self) -> f64 {
        let value = self.value();
        if BigRational::from_float(value).is_some_and(|rounded| rounded < self.0) {
            value.next_up()
        } else {
            value
        }
    }
    pub(crate) fn next_grid_lower(&self, denominator: usize) -> Option<f64> {
        let denominator = BigInt::from(denominator);
        (&self.0 * &denominator).is_integer().then(|| {
            Self(&self.0 + BigRational::new(BigInt::from(1), denominator)).lower()
        })
    }
    pub(crate) fn divided(&self, value: u32) -> Self {
        Self(&self.0 / BigInt::from(value))
    }
    pub(crate) fn rounded(&self) -> Option<u64> {
        self.0.round().to_integer().to_u64()
    }
    pub(crate) fn json(&self) -> Value {
        json!({"numerator":self.0.numer().to_string(), "denominator":self.0.denom().to_string(), "value":self.value()})
    }
    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        let numerator: BigInt = value["numerator"].as_str()?.parse().ok()?;
        let denominator: BigInt = value["denominator"].as_str()?.parse().ok()?;
        (denominator > BigInt::zero())
            .then(|| Self(BigRational::new(numerator, denominator)))
    }
}

pub(crate) fn ranking(value: &Value) -> Option<Vec<Fraction>> {
    value.as_array()?.iter().map(Fraction::from_json).collect()
}
pub(crate) fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    Some(ranking(a)?.cmp(&ranking(b)?))
}

pub(crate) enum Source<'a> {
    Ordinary(Box<EventObjective>),
    Gekiso(Box<RewardObjective<'a>>),
}
impl<'a> Source<'a> {
    fn objective(&mut self) -> &mut (dyn Objective + 'a) {
        match self {
            Self::Ordinary(value) => value.as_mut(),
            Self::Gekiso(value) => value.as_mut(),
        }
    }
    fn view(&self) -> &(dyn Objective + 'a) {
        match self {
            Self::Ordinary(value) => value.as_ref(),
            Self::Gekiso(value) => value.as_ref(),
        }
    }
    fn maximum_assignment_score(&mut self, members: &[usize], assigned: &[i32], from: usize, power: f64) -> f64 {
        match self {
            Self::Ordinary(value) => value.score_upper_orders(members, assigned, from, power).map(|scores| scores.into_iter().fold(f64::NEG_INFINITY, f64::max)),
            Self::Gekiso(value) => value.maximum_assignment_score(members, assigned, from, power),
        }.unwrap_or(f64::INFINITY)
    }
    fn score_upper(&self, totals: Totals) -> f64 {
        match self {
            Self::Ordinary(value) => value.score_upper(totals),
            Self::Gekiso(value) => value.score_upper(totals),
        }
    }
    fn mean_assignment_score(&mut self, members: &[usize], assigned: &[i32], from: usize, totals: Totals) -> f64 {
        let upper = match self {
            Self::Ordinary(value) => value.mean_assignment_score_upper(members, assigned, from, totals.power)
                .or_else(|| value.score_upper_orders(members, assigned, from, totals.power)
                    .map(|scores| (scores.into_iter().fold(0.0, |sum, score| (sum + score).next_up()) / 120.0).next_up())),
            Self::Gekiso(value) => value.mean_assignment_score(members, assigned, from, totals.power),
        };
        upper.unwrap_or_else(|| self.score_upper(totals))
    }
}

pub(crate) struct Context<'a> {
    pub plan: Plan,
    pub source_anchor: Metric,
    pub route: Route,
    pub chart: Option<&'a Chart>,
    pub members: &'a [Member],
    pub snaps: &'a [Snap],
    pub k: usize,
    pub floor: f64,
    pub observations: usize,
}
type BonusCache = rustc_hash::FxHashMap<(u64, i32), f64>;
type TeamKey = ([usize; 5], [i32; 5], u64);
pub(crate) struct Ranked<'a> {
    source: Source<'a>,
    context: Context<'a>,
    anchor: usize,
    anchor_metric: Metric,
    member_bonus: [Vec<f64>; 2],
    snap_bonus: [Vec<f64>; 2],
    bonus_max: [f64; 2],
    envelopes: [Option<BonusEnvelope>; 2],
    snap_top: [f64; 2],
    member_suffix: [Vec<Vec<f64>>; 2],
    choice_suffix: [[f64; 6]; 2],
    payout_cache: [BonusCache; 2],
    caps: [Fraction; 3],
    cap_levels: Vec<Fraction>,
    incumbent: Option<Vec<Fraction>>,
    raw_floor: f64,
    composite: Option<(u64, u64)>,
    source_lex: bool,
    source_incumbent: Option<f64>,
    rounding: f64,
    integer_rewards: bool,
    last: Option<(TeamKey, [f64; 3])>,
}
impl<'a> Ranked<'a> {
    pub(crate) fn new(mut source: Source<'a>, context: Context<'a>) -> Self {
        let anchor_metric = context.source_anchor;
        let anchor = usize::from(anchor_metric == Metric::Items);
        let member_bonus = std::array::from_fn(|kind| {
            context
                .members
                .iter()
                .map(|member| {
                    power::member_event_percent(&context.route.effects, member, kind as i32) as f64
                })
                .collect::<Vec<_>>()
        });
        let snap_bonus = std::array::from_fn(|kind| {
            context
                .snaps
                .iter()
                .map(|snap| {
                    power::snap_event_percent(&context.route.effects, snap, kind as i32) as f64
                })
                .collect::<Vec<_>>()
        });
        let snap_top = snap_bonus.each_ref().map(|row| {
            let mut row = row.clone();
            row.sort_unstable_by(|a, b| b.total_cmp(a));
            row.into_iter()
                .take(5)
                .map(|value| value.max(0.0))
                .sum::<f64>()
        });
        let bonus_max = std::array::from_fn(|kind| {
            crate::event::top_character_bonus(context.members, &member_bonus[kind]) + snap_top[kind]
        });
        let envelopes = std::array::from_fn(|kind| {
            BonusEnvelope::new(
                &context.route,
                context.members,
                &member_bonus[kind],
                &snap_bonus[kind],
                kind == 0,
                bonus_max[kind],
            )
        });
        let global_rank = if context.route.kind == RouteKind::Skip {
            context.route.skip_rank
        } else if let Source::Ordinary(value) = &source {
            context
                .chart
                .unwrap()
                .ranks
                .iter()
                .filter(|row| row.required as f64 <= value.score_cap)
                .map(|row| row.rank)
                .fold(2, i32::max)
        } else {
            7
        };
        let mut units = [0i128; 3];
        for rank in 2..=global_rank {
            let mut row = context.route.reward_units(bonus_max[0], bonus_max[1], rank);
            for kind in 0..2 {
                if let Some(values) = &envelopes[kind] {
                    row[if kind == 0 { 0 } else { 2 }] = values.units(bonus_max[kind], rank);
                }
            }
            for (high, value) in units.iter_mut().zip(row) {
                *high = (*high).max(value);
            }
        }
        let caps = units.map(|value| Fraction::new(value, 10_000));
        let cap_levels = if context.plan.maximize_bonus {
            vec![Fraction::new(bonus_max[anchor] as i128, 1)]
        } else {
            context.plan.rank(&caps)
        };
        let own = context.plan.levels[0]
            .iter()
            .find(|term| term.metric == anchor_metric);
        let cp = context.plan.levels[0]
            .iter()
            .find(|term| term.metric == Metric::ChallengePoints);
        let cp_only = context.plan.levels[0].len() == 1 && cp.is_some();
        let mut composite = None;
        let mut source_cap = caps[anchor_metric.index()].upper();
        if let (Source::Gekiso(inner), Some(cp)) = (&mut source, cp.filter(|_| context.plan.criterion == Aggregation::Mean)) {
            if own.is_some() || cp_only {
                let own_weight = own.map_or(0, |term| term.weight);
                let cap = ((source_cap * own_weight as f64).next_up()
                    + (caps[1].upper() * cp.weight as f64).next_up())
                .next_up();
                if (cap * context.observations as f64).next_up() <= (1u64 << 52) as f64 {
                    inner.set_reward_weights(cp.weight as f64, own_weight as f64);
                    composite = Some((cp.weight, own_weight));
                    source_cap = cap;
                }
            }
        }
        let cp_tie = context
            .plan
            .levels
            .get(1)
            .is_some_and(|level| level[0].metric == Metric::ChallengePoints);
        if cp_tie {
            if let Source::Gekiso(inner) = &mut source {
                inner.tie_challenge_points();
            }
        }
        let secondary_matches = context.plan.levels.get(1).is_none_or(|level| {
            level[0].metric == Metric::ChallengePoints
                || level[0].metric
                    == if anchor_metric == Metric::Points {
                        Metric::Items
                    } else {
                        Metric::Points
                    }
        });
        let secondary_metric = if cp_tie {
            Metric::ChallengePoints
        } else if anchor_metric == Metric::Points {
            Metric::Items
        } else {
            Metric::Points
        };
        let prefix_items = context
            .plan
            .levels
            .iter()
            .take(2)
            .flatten()
            .any(|term| term.metric == Metric::Items);
        let lex_precision = (source_cap * context.observations as f64).next_up()
            <= (1u64 << 52) as f64
            && context.plan.levels.get(1).is_none_or(|_| {
                (caps[secondary_metric.index()].upper() * context.observations as f64).next_up()
                    <= (1u64 << 52) as f64
            })
            && (!prefix_items || !context.route.fractional_items());
        let source_lex = !context.plan.maximize_bonus && context.plan.criterion == Aggregation::Mean
            && matches!(source, Source::Gekiso(_))
            && lex_precision
            && secondary_matches
            && (context.plan.levels[0].len() == 1 && (own.is_some() || composite.is_some())
                || composite.is_some() && context.plan.levels[0].len() == 2);
        if source_lex {
            if let Source::Gekiso(inner) = &mut source {
                inner.reward_ties(
                    None,
                    context.plan.levels.len() > 1,
                    context.plan.levels.len() <= 2 && !context.plan.power_tie(),
                );
            }
        }
        let fractional = anchor == 1
            && !composite.is_some_and(|(_, own)| own == 0)
            && context.route.fractional_items();
        let steps = (context.observations as f64 * 8.0 + 1024.0) * f64::EPSILON;
        let rounding = source_cap * steps / (1.0 - steps);
        let integer_rewards =
            !fractional && source_cap * context.observations as f64 <= (1u64 << 53) as f64;
        let mut result = Self {
            source,
            context,
            anchor,
            anchor_metric,
            member_bonus,
            snap_bonus,
            bonus_max,
            envelopes,
            snap_top,
            member_suffix: std::array::from_fn(|_| Vec::new()),
            choice_suffix: [[0.0; 6]; 2],
            payout_cache: std::array::from_fn(|_| BonusCache::default()),
            caps,
            cap_levels,
            incumbent: None,
            raw_floor: f64::NEG_INFINITY,
            composite,
            source_lex,
            source_incumbent: None,
            rounding,
            integer_rewards,
            last: None,
        };
        result.update_floor();
        result
    }
    fn key(team: &Team, power: f64) -> TeamKey {
        (
            std::array::from_fn(|i| team.members[i]),
            std::array::from_fn(|i| team.snaps[i]),
            power.to_bits(),
        )
    }
    fn snap_value(&self, kind: usize, snap: i32) -> f64 {
        if snap < 0 {
            0.0
        } else {
            self.snap_bonus[kind][snap as usize]
        }
    }
    fn bonuses(&self, members: &[usize], assigned: &[i32], from: usize) -> [f64; 2] {
        std::array::from_fn(|kind| {
            members
                .iter()
                .map(|&member| self.member_bonus[kind][member])
                .sum::<f64>()
                + assigned
                    .iter()
                    .take(from)
                    .map(|&snap| self.snap_value(kind, snap))
                    .sum::<f64>()
                + self.choice_suffix[kind][from]
        })
    }
    fn rank_cap(&self, score: f64) -> i32 {
        if self.context.route.kind == RouteKind::Skip {
            return self.context.route.skip_rank;
        }
        let gekiso = matches!(self.source, Source::Gekiso(_));
        self.context
            .chart
            .unwrap()
            .ranks
            .iter()
            .filter(|row| {
                (if gekiso {
                    row.battle_required
                } else {
                    row.required
                }) as f64
                    <= score
            })
            .map(|row| row.rank)
            .fold(2, i32::max)
    }
    fn raw_upper(&mut self, totals: Totals, bonuses: [f64; 2], anchor_upper: f64) -> [f64; 3] {
        self.raw_upper_at(totals, bonuses, anchor_upper, f64::INFINITY)
    }
    fn raw_upper_at(&mut self, totals: Totals, bonuses: [f64; 2], anchor_upper: f64, score_cap: f64) -> [f64; 3] {
        if self.source_lex && self.source_incumbent.is_some_and(|key| anchor_upper < key) {
            let mut result = [0.0; 3];
            result[self.context.plan.levels[0][0].metric.index()] = f64::NEG_INFINITY;
            return result;
        }
        let rank = self.rank_cap(self.source.score_upper(totals).min(score_cap));
        let mut result = [0.0_f64; 3];
        if self.context.plan.maximize_bonus {
            result[self.anchor_metric.index()] = if self.context.plan.minimum_rank.is_some_and(|minimum| rank < minimum) {
                f64::NEG_INFINITY
            } else {
                bonuses[self.anchor].floor()
            };
            return result;
        }
        for (kind, &bonus) in bonuses.iter().enumerate() {
            if self.payout_cache[kind].len() >= 4096 {
                self.payout_cache[kind].clear();
            }
            let key = (bonus.floor().to_bits(), rank);
            let value = *self.payout_cache[kind].entry(key).or_insert_with(|| {
                let mut maximum = 0;
                for grade in 2..=rank {
                    if let Some(values) = &self.envelopes[kind] {
                        maximum = maximum.max(values.units(bonus.floor(), grade));
                        continue;
                    }
                    maximum = maximum.max(
                        self.context.route.reward_units(
                            if kind == 0 { bonus.floor() } else { 0.0 },
                            if kind == 1 { bonus.floor() } else { 0.0 },
                            grade,
                        )[if kind == 0 { 0 } else { 2 }],
                    );
                }
                Fraction::new(maximum, 10_000).upper()
            });
            result[if kind == 0 { 0 } else { 2 }] = value;
        }
        result[1] = (2..=rank)
            .map(|grade| self.context.route.cp(grade))
            .fold(0.0, f64::max);
        if self.context.plan.criterion != Aggregation::Mean { return result; }
        let at = if self.anchor == 0 { 0 } else { 2 };
        let source = if self.integer_rewards && anchor_upper.fract() == 0.0 {
            anchor_upper
        } else {
            (anchor_upper + self.rounding).next_up()
        };
        let source = if let Some((cp, own)) = self.composite {
            if own == 0 {
                let cp_bound = source / cp as f64;
                result[1] = result[1].min(if cp_bound.fract() == 0.0 {
                    cp_bound
                } else {
                    cp_bound.next_up()
                });
                return result;
            }
            ((source - (result[1] * cp as f64).next_down()).next_up() / own as f64).next_up()
        } else {
            source
        };
        result[at] = result[at].min(source);
        result
    }
    fn needs_score_upper(&self, rewards: [f64; 3]) -> bool {
        self.context.plan.score_tie() && self.incumbent.as_ref().is_some_and(|incumbent| {
            self.context.plan.upper(rewards).iter().take(self.context.plan.levels.len())
                .zip(incumbent).all(|(&upper, known)| upper == known.lower())
        })
    }
    fn upper(&self, rewards: [f64; 3], power: f64, score: f64) -> f64 {
        let values = self.context.plan.upper(rewards);
        if let Some(incumbent) = &self.incumbent {
            if !self.context.plan.power_tie() && *incumbent == self.cap_levels {
                return incumbent[0].lower().next_down();
            }
            for (&upper, known) in values.iter().take(self.context.plan.levels.len()).zip(incumbent) {
                match upper.total_cmp(&known.lower()) {
                    Ordering::Greater => return values[0],
                    Ordering::Less => return values[0].min(incumbent[0].lower().next_down()),
                    Ordering::Equal => {}
                }
            }
            if self.context.plan.score_tie() {
                let known = incumbent[self.context.plan.levels.len()].lower();
                match score.partial_cmp(&known) {
                    Some(Ordering::Less) => return values[0].min(incumbent[0].lower().next_down()),
                    Some(Ordering::Equal) => {}
                    _ => return values[0],
                }
            }
            if self.context.plan.power_tie()
                && power.partial_cmp(&incumbent.last().unwrap().next_grid_lower(1).unwrap()) != Some(Ordering::Less)
            {
                return values[0];
            }
            return values[0].min(incumbent[0].lower().next_down());
        }
        values[0]
    }
    fn primary_floor(&self, value: f64) -> f64 {
        if self.context.plan.maximize_bonus || self.context.plan.criterion != Aggregation::Mean || !value.is_finite() {
            return f64::NEG_INFINITY;
        }
        let Some(value) = Fraction::from_value(value.next_down()) else {
            return f64::NEG_INFINITY;
        };
        let level = &self.context.plan.levels[0];
        if self.composite.is_some() {
            let others = level
                .iter()
                .filter(|term| {
                    term.metric != self.anchor_metric && term.metric != Metric::ChallengePoints
                })
                .fold(BigRational::zero(), |sum, term| {
                    sum + &self.caps[term.metric.index()].0 * BigInt::from(term.weight)
                });
            return Fraction(value.0 - others).lower() - self.rounding;
        }
        let Some(own) = level.iter().find(|term| term.metric == self.anchor_metric) else {
            return f64::NEG_INFINITY;
        };
        let others = level
            .iter()
            .filter(|term| term.metric != own.metric)
            .fold(BigRational::zero(), |sum, term| {
                sum + &self.caps[term.metric.index()].0 * BigInt::from(term.weight)
            });
        Fraction((value.0 - others) / BigInt::from(own.weight)).lower() - self.rounding
    }
    fn update_floor(&mut self) {
        if self.context.plan.maximize_bonus || self.context.plan.criterion != Aggregation::Mean { return; }
        self.raw_floor = self.primary_floor(self.context.floor);
        let Some(incumbent) = &self.incumbent else {
            return;
        };
        if self.composite.is_some() {
            self.raw_floor = self.raw_floor.max(self.primary_floor(incumbent[0].lower()));
            return;
        }
        for (index, level) in self.context.plan.levels.iter().enumerate() {
            if let Some(own) = level.iter().find(|term| term.metric == self.anchor_metric) {
                let others = level
                    .iter()
                    .filter(|term| term.metric != own.metric)
                    .fold(BigRational::zero(), |sum, term| {
                        sum + &self.caps[term.metric.index()].0 * BigInt::from(term.weight)
                    });
                let floor = Fraction((&incumbent[index].0 - others) / BigInt::from(own.weight))
                    .lower()
                    - self.rounding;
                self.raw_floor = self.raw_floor.max(floor);
                break;
            }
            if self.cap_levels[index] > incumbent[index] {
                break;
            }
        }
    }
    fn finish(&mut self, team: &Team, power: f64, mut exact: Exact) -> Result<Exact, String> {
        let bonuses: [f64; 2] = std::array::from_fn(|kind| {
            team.members
                .iter()
                .enumerate()
                .map(|(slot, &member)| {
                    self.member_bonus[kind][member] + self.snap_value(kind, team.snaps[slot])
                })
                .sum()
        });
        let gekiso = matches!(self.source, Source::Gekiso(_));
        let settlement = if gekiso {
            &exact.detail["settlement"]
        } else {
            &exact.detail
        };
        let ranks = settlement["ranks"].as_object().and_then(|rows| {
            rows.iter()
                .map(|(rank, count)| Some((rank.parse::<i32>().ok()?, count.as_u64()?)))
                .collect::<Option<Vec<_>>>()
        });
        let rewards = if self.context.route.kind == RouteKind::Skip {
            self.context
                .route
                .reward_units(bonuses[0], bonuses[1], self.context.route.skip_rank)
                .map(|value| Fraction::new(value, 10_000))
        } else if let Some(rows) = ranks.filter(|rows| rows.iter().any(|&(_, count)| count > 0)) {
            let restart = self.context.plan.restart.map(|restart| restart.rank(&rows));
            let mut totals = [0i128; 3];
            let mut observations = 0i128;
            let mut maximum: Option<(Vec<Fraction>, [i128; 3], i32)> = None;
            for (rank, count) in rows.iter().copied().filter(|&(rank, _)| match restart {
                Some(Some(kept)) => rank >= kept,
                Some(None) => false,
                None => true,
            }) {
                let units = self
                    .context
                    .route
                    .reward_units(bonuses[0], bonuses[1], rank);
                if count > 0 && matches!(self.context.plan.criterion, Aggregation::Max | Aggregation::Min) {
                    let rank_values = units.map(|value| Fraction::new(value, 10_000));
                    let key = self.context.plan.rank(&rank_values);
                    if maximum.as_ref().is_none_or(|old| if self.context.plan.criterion == Aggregation::Min { key < old.0 } else { key > old.0 }) { maximum = Some((key, units, rank)); }
                }
                for (total, value) in totals.iter_mut().zip(units) {
                    *total += value * count as i128;
                }
                observations += count as i128;
            }
            if let Some((_, values, rank)) = maximum {
                exact.detail["rewardRank"] = json!(rank);
                values.map(|value| Fraction::new(value, 10_000))
            } else if observations == 0 {
                // No skill order reaches the rank: nothing is ever completed.
                [Fraction::new(0, 1), Fraction::new(0, 1), Fraction::new(0, 1)]
            } else {
                if let Some(Some(rank)) = restart {
                    let total: u64 = rows.iter().map(|&(_, count)| count).sum();
                    exact.detail["restart"] = json!({ "rank": rank, "chance": observations as f64 / total as f64 });
                }
                totals.map(|total| Fraction::new(total, observations * 10_000))
            }
        } else {
            if self.context.plan.criterion != Aggregation::Mean { return Err("reward-plan-ranks".into()); }
            let (direct, other, cp) = if gekiso {
                let count = settlement["observations"]
                    .as_f64()
                    .ok_or("reward-plan-observations")?;
                (
                    settlement["rewardSum"]
                        .as_f64()
                        .ok_or("reward-plan-value")?
                        / count,
                    settlement["otherMean"]
                        .as_f64()
                        .ok_or("reward-plan-value")?,
                    settlement["cpSum"].as_f64().ok_or("reward-plan-value")? / count,
                )
            } else {
                (
                    settlement["directMean"]
                        .as_f64()
                        .ok_or("reward-plan-value")?,
                    settlement["otherMean"]
                        .as_f64()
                        .ok_or("reward-plan-value")?,
                    settlement["challengePoints"]
                        .as_f64()
                        .ok_or("reward-plan-value")?,
                )
            };
            let values = if self.anchor == 0 {
                [direct, cp, other]
            } else {
                [other, cp, direct]
            };
            let mut caps = [0i128; 3];
            for rank in 2..=7 {
                for (cap, value) in caps.iter_mut().zip(
                    self.context
                        .route
                        .reward_units(bonuses[0], bonuses[1], rank),
                ) {
                    *cap = (*cap).max(value);
                }
            }
            let rows = values
                .into_iter()
                .zip(caps)
                .map(|(value, cap)| {
                    Fraction::from_value(value.min(Fraction::new(cap, 10_000).value()))
                        .ok_or("reward-plan-value")
                })
                .collect::<Result<Vec<_>, _>>()?;
            rows.try_into().unwrap()
        };
        let mut ranked = if self.context.plan.maximize_bonus {
            vec![Fraction::new(bonuses[self.anchor] as i128, 1)]
        } else {
            self.context.plan.rank(&rewards)
        };
        if self.context.plan.score_tie() {
            ranked.push(Fraction::from_value(exact.detail["scores"]["mean"].as_f64().unwrap_or(0.0))
                .ok_or("reward-plan-score")?);
        }
        if self.context.plan.power_tie() {
            ranked.push(Fraction::from_value(power).ok_or("reward-plan-power")?);
        }
        exact.key = ranked[0].value();
        exact.detail["rewardRanking"] =
            json!(ranked.iter().map(Fraction::json).collect::<Vec<_>>());
        exact.detail["rewardValues"] = json!({
            "points":rewards[0].json(), "challenge-points":rewards[1].json(), "items":rewards[2].json()
        });
        exact.detail["rewardPlan"] = json!(self.context.plan);
        exact.detail["planMean"] = json!(self.context.plan.primary_display(&ranked[0]));
        Ok(exact)
    }
    fn cp_members(&mut self, rewards: &mut [f64; 3], members: &[usize], from: usize, power: f64) {
        if self.context.plan.criterion == Aggregation::Mean && self.context.plan.uses(Metric::ChallengePoints) {
            if let Source::Ordinary(source) = &mut self.source {
                if let Some(bound) = source.cp_member_upper(members, from, power) {
                    rewards[1] = rewards[1].min(if bound.fract() == 0.0 {
                        bound
                    } else {
                        bound.next_up()
                    });
                }
            }
        }
    }
    fn cp_assignment(
        &mut self,
        rewards: &mut [f64; 3],
        members: &[usize],
        assigned: &[i32],
        from: usize,
        power: f64,
    ) {
        if self.context.plan.criterion == Aggregation::Mean && self.context.plan.uses(Metric::ChallengePoints) {
            if let Source::Ordinary(source) = &mut self.source {
                if let Some(bound) = source.cp_assignment_upper(members, assigned, from, power) {
                    rewards[1] = rewards[1].min(if bound.fract() == 0.0 {
                        bound
                    } else {
                        bound.next_up()
                    });
                }
            }
        }
    }
    fn assignment_upper(&mut self, members: &[usize], totals: Totals, assigned: &[i32], from: usize, anchor_upper: f64) -> [f64; 3] {
        let bonuses = self.bonuses(members, assigned, from);
        let score = if self.context.plan.criterion != Aggregation::Mean {
            self.source.maximum_assignment_score(members, assigned, from, totals.power)
        } else { f64::INFINITY };
        self.raw_upper_at(totals, bonuses, anchor_upper, score)
    }
    fn cheap_assignment_rewards(
        &mut self,
        members: &[usize],
        totals: Totals,
        assigned: &[i32],
        from: usize,
    ) -> [f64; 3] {
        let raw = self.source.objective().cheap_assignment_bound(members, totals, assigned, from);
        let mut rewards = self.assignment_upper(members, totals, assigned, from, raw);
        self.cp_assignment(&mut rewards, members, assigned, from, totals.power);
        rewards
    }
    fn team_upper(&mut self, team: &Team, totals: Totals, anchor_upper: f64) -> [f64; 3] {
        let mut result = self.assignment_upper(&team.members, totals, &team.snaps, 5, anchor_upper);
        self.cp_assignment(&mut result, &team.members, &team.snaps, 5, totals.power);
        self.last = Some((Self::key(team, totals.power), result));
        result
    }
    fn prepare_choices(&mut self, options: &[Vec<i32>]) {
        for kind in 0..2 {
            self.choice_suffix[kind][5] = 0.0;
            for slot in (0..5).rev() {
                let high = options[slot]
                    .iter()
                    .map(|&snap| self.snap_value(kind, snap))
                    .fold(f64::NEG_INFINITY, f64::max);
                self.choice_suffix[kind][slot] =
                    (self.choice_suffix[kind][slot + 1] + high).next_up();
            }
        }
    }
}

impl Objective for Ranked<'_> {
    fn filter_member_dominates(&self, better: usize, worse: usize) -> bool { self.source.view().filter_member_dominates(better, worse) }
    fn filter_permutation_invariant(&self) -> bool { self.source.view().filter_permutation_invariant() }

    fn filter_snap_dominates(&self, member: usize, better: i32, worse: i32) -> bool {
        self.source.view().filter_snap_dominates(member, better, worse)
    }
    fn has_team_filter(&self) -> bool {
        self.context.plan.minimum_rank.is_some() || self.source.view().has_team_filter()
    }
    fn team_filter_impossible(&self) -> bool {
        self.source.view().team_filter_impossible()
            || matches!((&self.source, self.context.plan.minimum_rank),
                (Source::Ordinary(source), Some(minimum)) if source.minimum_rank_impossible(minimum))
    }
    fn feasible_team(&mut self, team: &Team, power: f64) -> Result<bool, String> {
        if !self.source.objective().feasible_team(team, power)? { return Ok(false); }
        let Some(minimum) = self.context.plan.minimum_rank else { return Ok(true); };
        match &mut self.source {
            Source::Ordinary(source) => {
                let feasible = source.meets_minimum_rank(team, power, minimum)?;
                crate::progress::checked_reward_team();
                Ok(feasible)
            }
            Source::Gekiso(source) => {
                let exact = source.exact(team, power, &[])?;
                Ok(exact.detail["settlement"]["ranks"].as_object().is_some_and(|rows| {
                    !rows.is_empty() && rows.iter().all(|(rank, count)| {
                        count.as_u64().unwrap_or(0) == 0 || rank.parse::<i32>().is_ok_and(|rank| rank >= minimum)
                    })
                }))
            }
        }
    }
    fn feasible_assignment(
        &self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        options: &[Vec<i32>],
    ) -> bool {
        self.source.view().feasible_assignment(members, assigned, from, options)
    }
    fn score_ties(&self) -> bool {
        !self.context.plan.maximize_bonus || self.context.plan.power_tie()
    }
    fn seed_objective(&self) -> Option<Box<dyn Objective>> {
        self.source.view().seed_objective().or_else(|| {
            (self.context.plan.power_tie()
                && matches!(self.source, Source::Gekiso(_))
                && self.context.plan.levels[0].iter().any(|term| term.metric == self.anchor_metric))
                .then(|| Box::new(crate::event::BonusSurrogate {
                    members: self.member_bonus[self.anchor].clone(),
                    snaps: self.snap_bonus[self.anchor].clone(),
                    weight: 16_777_216.0,
                }) as Box<dyn Objective>)
        })
    }
    fn compare_rank(&self, a: &Hit, b: &Hit) -> Option<Ordering> {
        compare(&a.detail["rewardRanking"], &b.detail["rewardRanking"])
    }
    fn observe_hits(&mut self, hits: &[Hit]) {
        if let Some(hit) = hits.first().filter(|_| !self.context.plan.maximize_bonus) {
            let mut source_hit = hit.clone();
            source_hit.key = hit.detail["settlement"]["mean"].as_f64().unwrap_or(hit.key);
            self.source.objective().observe_hit(&source_hit);
        }
        let kth = hits.get(self.context.k - 1);
        self.incumbent = kth.and_then(|hit| ranking(&hit.detail["rewardRanking"]));
        if self.source_lex {
            let incumbent = kth.map(|hit| {
                [
                    hit.detail["settlement"]["mean"].as_f64().unwrap(),
                    hit.detail["settlement"]["otherMean"].as_f64().unwrap(),
                    hit.detail["scores"]["mean"].as_f64().unwrap(),
                ]
            });
            self.source_incumbent = incumbent.map(|row| row[0]);
            if let Source::Gekiso(source) = &mut self.source {
                source.reward_ties(
                    incumbent,
                    self.context.plan.levels.len() > 1,
                    self.context.plan.levels.len() <= 2 && !self.context.plan.power_tie(),
                );
            }
        }
        self.update_floor();
    }
    fn seed_ceiling(&self) -> f64 {
        if self.context.plan.levels.len() == 1 {
            self.cap_levels[0].value()
        } else {
            f64::INFINITY
        }
    }
    fn seed_ready(&self, detail: &Value) -> bool {
        ranking(&detail["rewardRanking"]).is_some_and(|values| {
            for (index, level) in self.context.plan.levels.iter().enumerate() {
                if values[index] != self.cap_levels[index] {
                    return false;
                }
                if level.iter().any(|term| term.metric == self.anchor_metric) {
                    return true;
                }
            }
            false
        })
    }

    fn seed_rank(&self, key: f64, detail: &Value) -> [f64; 3] {
        [
            key,
            detail["rewardRanking"][1]["value"].as_f64().unwrap_or(0.0),
            detail["rewardRanking"][2]["value"].as_f64().unwrap_or(0.0),
        ]
    }
    fn seed_skill(&mut self, member: usize, snap: i32) -> f64 {
        self.source.objective().seed_skill(member, snap)
    }
    fn conditional_snap_dominance(&self) -> bool {
        self.source.view().conditional_snap_dominance()
    }
    fn canonical_leader(&self) -> bool {
        self.source.view().canonical_leader()
    }
    fn needs_power_cap(&self) -> bool {
        self.source.view().needs_power_cap()
    }
    fn prepare_dominance(&mut self, cap: f64) {
        self.source.objective().prepare_dominance(cap);
    }
    fn exchange_snap_equivalent(&mut self, member: usize, a: i32, b: i32) -> bool {
        [Metric::Points, Metric::Items]
            .iter()
            .enumerate()
            .all(|(kind, &metric)| {
                !self.context.plan.uses(metric)
                    || self.snap_value(kind, a) == self.snap_value(kind, b)
            })
            && self
                .source
                .objective()
                .exchange_snap_equivalent(member, a, b)
    }
    fn numeric_member_dominance(&mut self, better: usize, worse: usize, delta: f64) -> bool {
        // A stronger member can lower the mean over the orders that reach a rank.
        if matches!(self.context.plan.criterion, Aggregation::Min | Aggregation::Restart) || self.context.plan.minimum_rank.is_some() { return false; }
        [Metric::Points, Metric::Items]
            .iter()
            .enumerate()
            .all(|(kind, &metric)| {
                !self.context.plan.uses(metric)
                    || self.member_bonus[kind][better] >= self.member_bonus[kind][worse]
            })
            && self
                .source
                .objective()
                .numeric_member_dominance(better, worse, delta)
    }
    fn numeric_snap_dominance(
        &mut self,
        member: usize,
        better: i32,
        worse: i32,
        delta: f64,
    ) -> bool {
        // A stronger member can lower the mean over the orders that reach a rank.
        if matches!(self.context.plan.criterion, Aggregation::Min | Aggregation::Restart) || self.context.plan.minimum_rank.is_some() { return false; }
        [Metric::Points, Metric::Items]
            .iter()
            .enumerate()
            .all(|(kind, &metric)| {
                !self.context.plan.uses(metric)
                    || self.snap_value(kind, better) >= self.snap_value(kind, worse)
            })
            && self
                .source
                .objective()
                .numeric_snap_dominance(member, better, worse, delta)
    }
    fn skill(&mut self, member: usize, snap: i32) -> (f64, f64) {
        self.source.objective().skill(member, snap)
    }
    fn member_bonus(&self, member: usize) -> f64 {
        self.source.view().member_bonus(member)
    }
    fn snap_bonus(&self, snap: usize) -> f64 {
        self.source.view().snap_bonus(snap)
    }
    fn snap_dominance(&mut self, member: usize, snap: i32) -> Vec<f64> {
        let mut values = self.source.objective().snap_dominance(member, snap);
        for (kind, metric) in [Metric::Points, Metric::Items].into_iter().enumerate() {
            if self.context.plan.uses(metric) {
                values.push(self.snap_value(kind, snap));
            }
        }
        values
    }
    fn preserve_snap_options(&self) -> bool {
        self.source.view().preserve_snap_options()
    }
    fn bound(&mut self, totals: Totals) -> f64 {
        if matches!((&self.source, self.context.plan.minimum_rank),
            (Source::Ordinary(source), Some(minimum)) if source.rank_bound_misses(totals, minimum))
        {
            return f64::NEG_INFINITY;
        }
        let raw = self.source.objective().bound(totals);
        let mut bonuses = self.bonus_max;
        bonuses[self.anchor] = bonuses[self.anchor].min(totals.bonus);
        let rewards = self.raw_upper(totals, bonuses, raw);
        self.upper(rewards, totals.power, self.source.score_upper(totals))
    }
    fn cheap_assignment_bound(
        &mut self,
        members: &[usize],
        totals: Totals,
        assigned: &[i32],
        from: usize,
    ) -> f64 {
        if matches!((&self.source, self.context.plan.minimum_rank),
            (Source::Ordinary(source), Some(minimum)) if source.rank_bound_misses(totals, minimum))
        {
            return f64::NEG_INFINITY;
        }
        let rewards = self.cheap_assignment_rewards(members, totals, assigned, from);
        let score = if self.needs_score_upper(rewards) {
            self.ranking_score_upper(members, totals, assigned, from).unwrap_or(f64::INFINITY)
        } else { f64::INFINITY };
        self.upper(rewards, totals.power, score)
    }
    fn ranking_score_upper(&mut self, members: &[usize], totals: Totals, assigned: &[i32], from: usize) -> Option<f64> {
        self.context.plan.score_tie().then(|| {
            if self.context.route.kind == RouteKind::Skip { 0.0 }
            else { self.source.mean_assignment_score(members, assigned, from, totals) }
        })
    }
    fn ranked_assignment_upper(
        &mut self,
        members: &[usize],
        totals: Totals,
        assigned: &[i32],
        from: usize,
    ) -> Option<[f64; 3]> {
        let rewards = self.cheap_assignment_rewards(members, totals, assigned, from);
        Some(self.context.plan.upper(rewards))
    }
    fn prepare_power(&mut self, power: Arc<Vec<f64>>, width: usize) {
        self.source.objective().prepare_power(power, width);
    }
    fn prepare_assignment_power(&mut self, power: f64) {
        self.source.objective().prepare_assignment_power(power);
    }
    fn prepare_member_domains_at(&mut self, leader: usize, power: &[f64], options: &[Vec<i32>]) {
        self.source
            .objective()
            .prepare_member_domains_at(leader, power, options);
    }
    fn prepare_members(&mut self, characters: &[Vec<usize>]) {
        self.source.objective().prepare_members(characters);
        self.member_suffix = std::array::from_fn(|kind| {
            search::suffix_tops(
                &characters
                    .iter()
                    .map(|group| {
                        group
                            .iter()
                            .map(|&member| self.member_bonus[kind][member])
                            .fold(0.0, f64::max)
                    })
                    .collect::<Vec<_>>(),
            )
        });
    }
    fn member_bound_at(
        &mut self,
        members: &[usize],
        totals: Totals,
        left: usize,
        from: usize,
        _limit: f64,
    ) -> Option<f64> {
        let floor = self.raw_floor;
        let raw = self
            .source
            .objective()
            .member_bound_at(members, totals, left, from, floor)
            .unwrap_or_else(|| self.source.objective().bound(totals));
        let bonuses = std::array::from_fn(|kind| {
            members
                .iter()
                .map(|&member| self.member_bonus[kind][member])
                .sum::<f64>()
                + self.member_suffix[kind][from][left]
                + self.snap_top[kind]
        });
        let score = if self.context.plan.criterion != Aggregation::Mean {
            match &mut self.source {
                Source::Gekiso(source) => source.maximum_member_score(members, from, totals.power).unwrap_or(f64::INFINITY),
                Source::Ordinary(_) => f64::INFINITY,
            }
        } else { f64::INFINITY };
        let mut rewards = self.raw_upper_at(totals, bonuses, raw, score);
        self.cp_members(&mut rewards, members, from, totals.power);
        Some(self.upper(rewards, totals.power, self.source.score_upper(totals)))
    }
    fn early_member_bound(&mut self, members: &[usize], from: usize, _limit: f64) -> Option<f64> {
        let floor = self.raw_floor;
        let raw = self
            .source
            .objective()
            .early_member_bound(members, from, floor)?;
        let bonuses = std::array::from_fn(|kind| {
            members
                .iter()
                .map(|&member| self.member_bonus[kind][member])
                .sum::<f64>()
                + self.member_suffix[kind][from][5 - members.len()]
                + self.snap_top[kind]
        });
        let totals = Totals {
            power: f64::INFINITY,
            bonus: bonuses[self.anchor],
            ..Totals::default()
        };
        let rewards = self.raw_upper(totals, bonuses, raw);
        Some(self.upper(rewards, totals.power, self.source.score_upper(totals)))
    }
    fn roster_bound(&mut self, members: &[usize], totals: Totals, _limit: f64) -> Option<f64> {
        let floor = self.raw_floor;
        let raw = self
            .source
            .objective()
            .roster_bound(members, totals, floor)
            .unwrap_or_else(|| self.source.objective().bound(totals));
        let bonuses = std::array::from_fn(|kind| {
            members
                .iter()
                .map(|&member| self.member_bonus[kind][member])
                .sum::<f64>()
                + self.snap_top[kind]
        });
        let mut rewards = self.raw_upper(totals, bonuses, raw);
        self.cp_members(&mut rewards, members, 0, totals.power);
        Some(self.upper(rewards, totals.power, self.source.score_upper(totals)))
    }
    fn prepare_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        self.source.objective().prepare_assignment(members, options);
        self.prepare_choices(options);
    }
    fn assignment_domains(
        &mut self,
        members: &[usize],
        options: &[Vec<i32>],
    ) -> Option<Vec<Vec<Vec<i32>>>> {
        self.source.objective().assignment_domains(members, options)
    }
    fn assignment_options(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        _limit: f64,
    ) -> Option<Vec<i32>> {
        self.source
            .objective()
            .assignment_options(members, assigned, from, self.raw_floor)
    }
    fn reused_assignment_bound(
        &mut self,
        members: &[usize],
        options: &[Vec<i32>],
        power: f64,
        _limit: f64,
    ) -> Option<f64> {
        let raw = self.source.objective().reused_assignment_bound(
            members,
            options,
            power,
            self.raw_floor,
        )?;
        let bonuses = std::array::from_fn(|kind| {
            members
                .iter()
                .map(|&member| self.member_bonus[kind][member])
                .sum::<f64>()
                + self.snap_top[kind]
        });
        let totals = Totals {
            power,
            skill: f64::INFINITY,
            bonus: bonuses[self.anchor],
            ..Totals::default()
        };
        let rewards = self.raw_upper(totals, bonuses, raw);
        Some(self.upper(rewards, power, self.source.score_upper(totals)))
    }
    fn prepare_assignment_domain(
        &mut self,
        members: &[usize],
        options: &[Vec<i32>],
        complete: bool,
    ) {
        self.source
            .objective()
            .prepare_assignment_domain(members, options, complete);
        self.prepare_choices(options);
    }
    fn assignment_order_bound(
        &mut self,
        members: &[usize],
        totals: Totals,
        assigned: &[i32],
        from: usize,
        _limit: f64,
    ) -> Option<f64> {
        if let (Source::Ordinary(source), Some(minimum)) = (&mut self.source, self.context.plan.minimum_rank) {
            if source.rank_bound_misses(totals, minimum)
                || source.assignment_misses_rank(members, assigned, from, totals.power, minimum)
            {
                return Some(f64::NEG_INFINITY);
            }
        }
        let floor = self.raw_floor;
        let raw = self
            .source
            .objective()
            .assignment_order_bound(members, totals, assigned, from, floor)
            .unwrap_or_else(|| self.source.objective().bound(totals));
        let mut rewards = self.assignment_upper(members, totals, assigned, from, raw);
        self.cp_assignment(&mut rewards, members, assigned, from, totals.power);
        let score = if self.needs_score_upper(rewards) {
            self.ranking_score_upper(members, totals, assigned, from).unwrap_or(f64::INFINITY)
        } else { f64::INFINITY };
        Some(self.upper(rewards, totals.power, score))
    }
    fn generic_assignment_product(&self) -> bool {
        self.source.view().generic_assignment_product()
    }
    fn member_snapshot_prices(&self) -> bool {
        self.source.view().member_snapshot_prices()
    }
    fn product_base(&self) -> Option<f64> {
        self.source.view().product_base()
    }
    fn joint_targets(&mut self, _limit: f64) -> Option<Vec<JointTarget>> {
        self.source.objective().joint_targets(self.raw_floor)
    }
    fn bonus_floor(&mut self, _limit: f64) -> Option<f64> {
        self.source.objective().bonus_floor(self.raw_floor)
    }
    fn prefer_snap(&self, member: usize, snap: i32) -> f64 {
        self.source.view().prefer_snap(member, snap)
    }
    fn prefer_member(&self, member: usize) -> f64 {
        self.source.view().prefer_member(member)
    }
    fn leaf_bound(&mut self, team: &Team, totals: Totals) -> Option<f64> {
        let raw = self
            .source
            .objective()
            .leaf_bound(team, totals)
            .unwrap_or_else(|| self.source.objective().bound(totals));
        let rewards = self.team_upper(team, totals, raw);
        let score = if self.needs_score_upper(rewards) {
            self.ranking_score_upper(&team.members, totals, &team.snaps, 5).unwrap_or(f64::INFINITY)
        } else { f64::INFINITY };
        Some(self.upper(rewards, totals.power, score))
    }
    fn interval(&mut self, team: &Team, totals: Totals) -> (f64, f64) {
        let (_, raw) = self.source.objective().interval(team, totals);
        let rewards = self.team_upper(team, totals, raw);
        let score = if self.needs_score_upper(rewards) {
            self.ranking_score_upper(&team.members, totals, &team.snaps, 5).unwrap_or(f64::INFINITY)
        } else { f64::INFINITY };
        let upper = self.upper(rewards, totals.power, score);
        (if self.envelopes.iter().any(Option::is_some) { f64::NEG_INFINITY } else { upper.min(0.0) }, upper)
    }
    fn exact(&mut self, team: &Team, power: f64, slots: &[f64]) -> Result<Exact, String> {
        let result = self.source.objective().exact(team, power, slots)?;
        self.finish(team, power, result)
    }
    fn event_primary_upper(&mut self, team: &Team, power: i32) -> Result<Option<f64>, String> {
        let plan = &self.context.plan;
        let [term] = plan.levels[0].as_slice() else { return Ok(None); };
        if plan.maximize_bonus || plan.criterion != Aggregation::Mean || term.metric != Metric::Points {
            return Ok(None);
        }
        let Source::Ordinary(event) = &mut self.source else { return Ok(None); };
        Ok(event.replay_point_sum(team, power)?.map(|(points, count)| {
            ((points as f64 * term.weight as f64).next_up() / count as f64).next_up()
        }))
    }
    fn evaluate(
        &mut self,
        team: &Team,
        power: f64,
        slots: &[f64],
        cutoff: Cutoff,
    ) -> Result<Evaluation, String> {
        let rewards = if let Some((_, rewards)) = self
            .last
            .as_ref()
            .filter(|(key, _)| *key == Self::key(team, power))
        {
            *rewards
        } else {
            let skill = team
                .members
                .iter()
                .zip(&team.snaps)
                .map(|(&member, &snap)| self.source.objective().skill(member, snap).1)
                .sum();
            let totals = Totals {
                power,
                skill,
                bonus: team
                    .members
                    .iter()
                    .enumerate()
                    .map(|(slot, &member)| {
                        self.member_bonus[self.anchor][member]
                            + self.snap_value(self.anchor, team.snaps[slot])
                    })
                    .sum(),
                ..Totals::default()
            };
            let raw = self.source.objective().bound(totals);
            self.team_upper(team, totals, raw)
        };
        let score_totals = Totals { power, skill: f64::INFINITY, ..Totals::default() };
        let score = if self.needs_score_upper(rewards) {
            self.ranking_score_upper(&team.members, score_totals, &team.snaps, 5).unwrap_or(f64::INFINITY)
        } else { f64::INFINITY };
        let upper = self.upper(rewards, power, score);
        if upper < cutoff.key {
            return Ok(Evaluation::Pruned(upper));
        }
        if self.context.plan.criterion != Aggregation::Mean {
            return self.exact(team, power, slots).map(Evaluation::Exact);
        }
        let floor = self.raw_floor.max(self.primary_floor(cutoff.key));
        match self.source.objective().evaluate(
            team,
            power,
            slots,
            Cutoff {
                key: floor,
                prune_equal: false,
            },
        )? {
            Evaluation::Exact(result) => self.finish(team, power, result).map(Evaluation::Exact),
            Evaluation::Pruned(raw) => {
                let bonuses = self.bonuses(&team.members, &team.snaps, 5);
                let totals = Totals {
                    power,
                    skill: f64::INFINITY,
                    bonus: bonuses[self.anchor],
                    ..Totals::default()
                };
                let rewards = self.raw_upper(totals, bonuses, raw);
                let upper = self.upper(rewards, power, score);
                if upper < cutoff.key {
                    Ok(Evaluation::Pruned(upper))
                } else {
                    self.exact(team, power, slots).map(Evaluation::Exact)
                }
            }
        }
    }
}

pub(crate) fn decorate(value: &mut Value, detail: &Value) {
    if detail["rewardRanking"].is_null() {
        return;
    }
    value["rewardRanking"] = detail["rewardRanking"].clone();
    value["event"]["rewardValues"] = detail["rewardValues"].clone();
    value["event"]["rewardPlan"] = detail["rewardPlan"].clone();
    value["event"]["mean"] = detail["planMean"].clone();
    if !detail["rewardRank"].is_null() { value["event"]["rewardRank"] = detail["rewardRank"].clone(); }
    if !detail["restart"].is_null() { value["event"]["restart"] = detail["restart"].clone(); }
}

#[cfg(test)]
mod tests {
    use super::{Plan, Restart};
    use serde_json::json;

    #[test]
    fn player_selected_reward_ranks_accept_c_through_ss() {
        let plan = json!({ "unit": 1, "levels": [[{ "metric": "points", "weight": 1 }]] });
        let mut minimum = plan.clone();
        let mut restart = plan;
        restart["criterion"] = json!("restart");
        restart["restart"] = json!({});
        assert!(Plan::parse(&minimum).is_ok());
        assert!(Plan::parse(&restart).is_ok());
        for rank in 0..=8 {
            minimum["minimumRank"] = json!(rank);
            restart["restart"]["rank"] = json!(rank);
            if (3..=7).contains(&rank) {
                assert!(Plan::parse(&minimum).is_ok());
                assert!(Plan::parse(&restart).is_ok());
            } else {
                assert_eq!(Plan::parse(&minimum).unwrap_err(), "reward-plan-rank");
                assert_eq!(Plan::parse(&restart).unwrap_err(), "reward-plan-restart");
            }
        }
    }

    #[test]
    fn automatic_restart_keeps_the_highest_rank_reached_often_enough() {
        let rows = [(7, 1), (6, 30), (5, 89)];
        assert_eq!(Restart { rank: None, chance: 25 }.rank(&rows), Some(6));
        // One order in 120 is under 1%: never the automatic rank.
        assert_eq!(Restart { rank: None, chance: 1 }.rank(&rows), Some(6));
        assert_eq!(Restart { rank: None, chance: 100 }.rank(&rows), Some(5));
        assert_eq!(Restart { rank: Some(7), chance: 25 }.rank(&rows), Some(7));
        assert_eq!(Restart { rank: Some(7), chance: 25 }.rank(&[(6, 120)]), None);
        assert_eq!(Restart { rank: None, chance: 1 }.rank(&[(2, 120)]), None);
        let mixed = [(3, 30), (2, 90)];
        assert_eq!(Restart { rank: None, chance: 25 }.rank(&mixed), Some(3));
        assert_eq!(Restart { rank: None, chance: 26 }.rank(&mixed), None);
    }
}
