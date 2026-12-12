//! Event settlement and ordinary live reward bounds, shared by native and WASM.
use crate::{
    chart::{self, Chart},
    master::{EventEffect, Master, Reward},
    model::RELATIVE_ERROR,
    num::i32,
    objectives::LiveCore,
    power::{self, Member, Snap},
    search::{Exact, JointTarget, Objective, Team, Totals},
};
use rustc_hash::FxHashMap as HashMap;
use serde_json::{json, Value};
use std::borrow::Cow;

pub(crate) const PLAYER_SCORE_RANKS: std::ops::RangeInclusive<i32> = 3..=7;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ManualEffect {
    resource_type: i32,
    character_id: i32,
    band_id: i32,
    card_type: i32,
    tag_id: i32,
    member_card_id: i32,
    support_card_id: i32,
    bonus_type: i32,
    per_rank: [i32; 5],
}

/// Manual single-live conditions borrow the recorded payout tables and own their effects.
pub fn resolve<'a>(
    master: &'a Master,
    goal: &Value,
) -> Result<Cow<'a, crate::master::Event>, String> {
    let id = crate::master::int(&goal["eventId"]);
    let event = master
        .events
        .get(&id)
        .ok_or_else(|| format!("unknown-event:{id}"))?;
    if goal["eventEffects"].is_null() {
        return Ok(Cow::Borrowed(event));
    }
    if goal["route"] == "challenge"
        || (goal["route"] == "skip" && crate::master::int(&goal["consumption"]) > 10)
        || goal["kind"] == "plan"
        || !goal["rewardPlan"]["autoCp"].is_null()
    {
        return Err("manual-event-route".into());
    }
    let rows: Vec<ManualEffect> = serde_json::from_value(goal["eventEffects"].clone())
        .map_err(|_| "invalid-event-effects")?;
    let mut effects = Vec::with_capacity(rows.len());
    for row in rows {
        if ![2, 3].contains(&row.resource_type)
            || !(0..=2).contains(&row.bonus_type)
            || !(0..=5).contains(&row.card_type)
            || row.tag_id != 0
            || [
                row.character_id,
                row.band_id,
                row.member_card_id,
                row.support_card_id,
            ]
            .iter()
            .any(|&id| id < 0)
            || row
                .per_rank
                .iter()
                .any(|&value| !(0..=1_000_000).contains(&value))
            || (row.character_id != 0 && !master.characters.contains_key(&row.character_id))
            || (row.band_id != 0
                && !master
                    .members
                    .values()
                    .any(|card| card.band_id == row.band_id))
            || (row.member_card_id != 0
                && (row.resource_type != 2 || !master.members.contains_key(&row.member_card_id)))
            || (row.support_card_id != 0
                && (row.resource_type != 3 || !master.snaps.contains_key(&row.support_card_id)))
        {
            return Err("invalid-event-effects".into());
        }
        effects.push(EventEffect {
            resource_type: row.resource_type,
            character_id: row.character_id,
            band_id: row.band_id,
            card_type: row.card_type,
            tag_id: row.tag_id,
            member_id: row.member_card_id,
            snap_id: row.support_card_id,
            bonus_type: row.bonus_type,
            per_rank: row.per_rank,
        });
    }
    let mut manual = event.clone();
    manual.effects = effects;
    Ok(Cow::Owned(manual))
}
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

#[derive(Clone)]
struct CurvePoint {
    x: f64,
    y: f64,
    integer: i128,
}
#[derive(Clone)]
pub(crate) struct RewardCurve {
    points: Vec<CurvePoint>,
    steps: Vec<(f64, f64)>,
    error: f64,
}
impl RewardCurve {
    pub(crate) fn new(rows: Vec<(i32, f64)>) -> Option<Self> {
        let mut values = BTreeMap::<i32, f64>::new();
        for (x, y) in rows {
            if x < 0 || !y.is_finite() || y < 0.0 {
                return None;
            }
            values.entry(x).and_modify(|v| *v = v.max(y)).or_insert(y);
        }
        let mut high = 0.0_f64;
        for y in values.values_mut() {
            high = high.max(*y);
            *y = high;
        }
        let parts = |y: f64| {
            let bits = y.to_bits();
            let exponent = ((bits >> 52) & 2047) as i32;
            let fraction = bits & ((1u64 << 52) - 1);
            let (mantissa, power) = if exponent == 0 {
                (fraction, -1074)
            } else {
                ((1u64 << 52) | fraction, exponent - 1075)
            };
            if mantissa == 0 {
                (0, 0)
            } else {
                let zeros = mantissa.trailing_zeros();
                (mantissa >> zeros, power + zeros as i32)
            }
        };
        let exponent = values
            .values()
            .filter(|&&y| y > 0.0)
            .map(|&y| parts(y).1)
            .min()
            .unwrap_or(0);
        let steps: Vec<_> = values.iter().map(|(&x, &y)| (x as f64, y)).collect();
        let mut points = Vec::<CurvePoint>::new();
        for (x, y) in values {
            let (mantissa, power) = parts(y);
            let integer = if mantissa == 0 {
                0
            } else {
                let shift = power - exponent;
                if !(0..=36).contains(&shift) {
                    // Between adjacent rank thresholds the upper envelope is linear.
                    // Round its values outward once, rather than scanning pairs per bound.
                    let mut envelope = Vec::with_capacity(steps.len());
                    let mut previous = 0.0_f64;
                    for (i, &(x, y)) in steps.iter().enumerate() {
                        let mut upper = y;
                        for &(ax, ay) in &steps[..i] {
                            for &(bx, by) in &steps[i + 1..] {
                                let fraction = ((x - ax).next_up() / (bx - ax)).next_up();
                                let value =
                                    (ay + ((by - ay).next_up() * fraction).next_up()).next_up();
                                upper = upper.max(value);
                            }
                        }
                        previous = previous.max(upper).min(high);
                        envelope.push(CurvePoint {
                            x,
                            y: previous,
                            integer: 0,
                        });
                    }
                    return Some(Self {
                        points: envelope,
                        steps,
                        error: high * (256.0 * f64::EPSILON) / (1.0 - 256.0 * f64::EPSILON),
                    });
                }
                (mantissa as i128) << shift
            };
            let point = CurvePoint {
                x: x as f64,
                y,
                integer,
            };
            while points.len() >= 2 {
                let a = &points[points.len() - 2];
                let b = &points[points.len() - 1];
                if (b.integer - a.integer) * (point.x as i128 - b.x as i128)
                    > (point.integer - b.integer) * (b.x as i128 - a.x as i128)
                {
                    break;
                }
                points.pop();
            }
            points.push(point);
        }
        let error = if points.iter().all(|p| p.integer <= (1i128 << 53) / 120) {
            0.0
        } else {
            high * (256.0 * f64::EPSILON) / (1.0 - 256.0 * f64::EPSILON)
        };
        (!points.is_empty()).then_some(Self {
            points,
            steps,
            error,
        })
    }
    pub(crate) fn upper(&self, score: f64) -> f64 {
        let last = self.points.last().unwrap();
        if !score.is_finite() || score >= last.x {
            return last.y;
        }
        let i = self.points.partition_point(|p| p.x <= score);
        if i == 0 {
            return self.points[0].y;
        }
        let (a, b) = (&self.points[i - 1], &self.points[i]);
        let fraction = ((score - a.x).next_up() / (b.x - a.x)).next_up();
        ((a.y + ((b.y - a.y).next_up() * fraction).next_up()).next_up() + self.error)
            .next_up()
            .min(last.y)
    }
    pub(crate) fn required(&self, reward: f64) -> f64 {
        let reward = (reward - self.error).max(0.0);
        let i = self.points.partition_point(|p| p.y < reward);
        if i == 0 {
            return 0.0;
        }
        if i == self.points.len() {
            return f64::INFINITY;
        }
        let (a, b) = (&self.points[i - 1], &self.points[i]);
        let value = (((reward - a.y).next_down() * (b.x - a.x)).next_down()
            / (b.y - a.y).next_up())
        .next_down();
        (a.x + value).next_down().max(0.0)
    }
    pub(crate) fn orders(&self, coefficients: &[f64], power: f64) -> f64 {
        let mut before = 0;
        let mut total = 0.0;
        let lowest = power * coefficients[0];
        let rank = self
            .steps
            .partition_point(|&(required, _)| required <= lowest)
            .saturating_sub(1);
        let mut value = self.steps[rank].1;
        for &(required, next) in self.steps.iter().skip(rank + 1) {
            if before == coefficients.len() {
                break;
            }
            let count = before
                + coefficients[before..]
                    .partition_point(|&coefficient| power * coefficient < required);
            total += (count - before) as f64 * value;
            before = count;
            value = next;
        }
        total += (coefficients.len() - before) as f64 * value;
        let mean = total / coefficients.len() as f64;
        if self.error == 0.0 {
            mean
        } else {
            (mean.next_up() + self.error)
                .next_up()
                .min(self.steps.last().unwrap().1)
        }
    }
    pub(crate) fn unordered_orders(&self, coefficients: &[f64], power: f64) -> f64 {
        self.partial_orders(coefficients, power, coefficients.len())
    }
    pub(crate) fn partial_orders(&self, coefficients: &[f64], power: f64, count: usize) -> f64 {
        let lowest = power * coefficients.iter().copied().fold(f64::INFINITY, f64::min);
        let rank = self
            .steps
            .partition_point(|&(required, _)| required <= lowest)
            .saturating_sub(1);
        let mut before = 0;
        let mut total = 0.0;
        let mut value = self.steps[rank].1;
        for &(required, next) in self.steps.iter().skip(rank + 1) {
            if before == count {
                break;
            }
            let count = coefficients
                .iter()
                .filter(|&&value| power * value < required)
                .count();
            total += (count - before) as f64 * value;
            before = count;
            value = next;
        }
        total += (count - before) as f64 * value;
        let mean = total / count as f64;
        if self.error == 0.0 {
            mean
        } else {
            (mean.next_up() + self.error)
                .next_up()
                .min(self.steps.last().unwrap().1)
        }
    }
    pub(crate) fn limited_orders(&self, coefficient: f64, power: f64, count: usize) -> f64 {
        let score = power * coefficient;
        let rank = self
            .steps
            .partition_point(|&(required, _)| required <= score)
            .saturating_sub(1);
        let maximum = self.steps.last().unwrap().1;
        let low = self.steps[rank].1 * count as f64;
        let high = maximum * (120 - count) as f64;
        if self.error == 0.0 {
            (low + high) / 120.0
        } else {
            ((((low.next_up() + high.next_up()).next_up() / 120.0).next_up() + self.error)
                .next_up())
            .min(maximum)
        }
    }

    pub(crate) fn shifted_sum(
        &self,
        coefficients: &[f64],
        power: f64,
        offset: f64,
        absolute: f64,
    ) -> f64 {
        let mut before = 0;
        let mut total = 0.0;
        let mut value = self.steps[0].1;
        for &(required, next) in self.steps.iter().skip(1) {
            let below = |coefficient: f64| {
                (((coefficient + offset).next_up() * power).next_up() + absolute).next_up()
                    < required
            };
            let count =
                if power > 0.0 && power.is_finite() && offset.is_finite() && absolute.is_finite() {
                    let hint = (required - absolute) / power - offset;
                    let mut count = coefficients.partition_point(|&coefficient| coefficient < hint);
                    if count > 0 && !below(coefficients[count - 1]) {
                        count = coefficients[..count]
                            .partition_point(|&coefficient| below(coefficient));
                    } else if count < coefficients.len() && below(coefficients[count]) {
                        count += coefficients[count..]
                            .partition_point(|&coefficient| below(coefficient));
                    }
                    count
                } else {
                    coefficients.partition_point(|&coefficient| below(coefficient))
                };
            total += (count - before) as f64 * value;
            before = count;
            value = next;
        }
        total + (coefficients.len() - before) as f64 * value
    }
    fn scores(&self, scores: &[f64]) -> f64 {
        let total: f64 = scores
            .iter()
            .map(|&score| {
                let i = self
                    .steps
                    .partition_point(|&(required, _)| required <= score)
                    .saturating_sub(1);
                self.steps[i].1
            })
            .sum();
        let mean = total / scores.len() as f64;
        if self.error == 0.0 {
            mean
        } else {
            (mean.next_up() + self.error)
                .next_up()
                .min(self.steps.last().unwrap().1)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum RouteKind {
    Live,
    Challenge,
    Skip,
}

impl RouteKind {
    pub(crate) fn uses_challenge_points(self, consumption: i32) -> bool {
        self == Self::Challenge || (self == Self::Skip && consumption > 10)
    }
}

#[derive(Clone)]
pub struct Route {
    pub kind: RouteKind,
    pub skip_rank: i32,
    pub rate: f64,
    pub reward_rate: f64,
    cp_rate: Option<i32>,
    pub points: BTreeMap<i32, i32>,
    pub rewards: Vec<Reward>,
    pub item_id: i32,
    pub challenge_points: BTreeMap<i32, i32>,
    pub effects: Vec<EventEffect>,
    /// The tables above by score rank, read on every bound.
    ranks: Vec<RankRow>,
}
#[derive(Clone, Default)]
struct RankRow {
    points: i32,
    challenge_points: i32,
    /// Item count and probability of each matching reward row, in table order.
    items: Vec<(i32, f64)>,
}
impl Route {
    pub fn for_goal(
        master: &Master,
        goal: &Value,
        kind: RouteKind,
        consumption: i32,
    ) -> Result<Self, String> {
        if goal["eventEffects"].is_null() {
            return Self::new(
                master,
                crate::master::int(&goal["eventId"]),
                kind,
                consumption,
            );
        }
        let event = resolve(master, goal)?;
        let mut route = Self::new(
            master,
            crate::master::int(&goal["eventId"]),
            kind,
            consumption,
        )?;
        route.effects = event.effects.clone();
        Ok(route)
    }
    pub fn new(
        master: &Master,
        event_id: i32,
        kind: RouteKind,
        consumption: i32,
    ) -> Result<Self, String> {
        let event = master
            .events
            .get(&event_id)
            .ok_or_else(|| format!("unknown-event:{event_id}"))?;
        let challenge = kind.uses_challenge_points(consumption);
        let table = if challenge {
            &master.challenge_boosts
        } else {
            &master.boosts
        };
        let boost = table.iter().find(|row| row.consumed == consumption);
        if consumption < 0 || consumption != 0 && boost.is_none() || challenge && consumption == 0 {
            return Err("unsupported-live-boost-cost".into());
        }
        let rate = if !challenge && consumption < 1 {
            1.0
        } else {
            boost.map(|r| r.event_point_rate).unwrap_or(1.0)
        };
        let reward_rate = if !challenge && consumption < 1 {
            1.0
        } else {
            boost.map(|r| r.reward_rate).unwrap_or(1.0)
        };
        let mut route = Self {
            kind,
            skip_rank: master.params.skip_rank,
            rate,
            reward_rate,
            cp_rate: (!challenge).then(|| i32(rate)),
            points: if challenge {
                event.challenge_points.clone()
            } else {
                event.live_points.clone()
            },
            rewards: if challenge {
                event.challenge_rewards.clone()
            } else {
                event.live_rewards.clone()
            },
            item_id: event.item_id,
            challenge_points: (*master.live_challenge_points).clone(),
            effects: event.effects.clone(),
            ranks: Vec::new(),
        };
        let top = route
            .points
            .keys()
            .chain(route.challenge_points.keys())
            .copied()
            .chain(route.rewards.iter().map(|r| r.score_rank))
            .max()
            .unwrap_or(0)
            .clamp(0, 64);
        route.ranks = (0..=top)
            .map(|rank| RankRow {
                points: *route.points.get(&rank).unwrap_or(&0),
                challenge_points: *route.challenge_points.get(&rank).unwrap_or(&0),
                items: route
                    .rewards
                    .iter()
                    .filter(|r| {
                        r.score_rank == rank
                            && (route.item_id == 0 || r.resource_id == route.item_id)
                    })
                    .map(|r| (r.count, r.probability))
                    .collect(),
            })
            .collect();
        Ok(route)
    }
    fn rank_row(&self, rank: i32) -> Option<&RankRow> {
        usize::try_from(rank).ok().and_then(|i| self.ranks.get(i))
    }
    pub fn points(&self, bonus: f64, rank: i32) -> f64 {
        let value = self.rank_row(rank).map_or(0, |row| row.points);
        event_points(value, bonus, self.rate) as f64
    }
    pub fn items(&self, bonus: f64, rank: i32) -> f64 {
        let Some(row) = self.rank_row(rank) else {
            return 0.0;
        };
        row.items.iter().fold(0.0, |sum, &(count, probability)| {
            sum + event_items(count, bonus, self.reward_rate) as f64 * probability / 10000.0
        })
    }
    pub fn cp(&self, rank: i32) -> f64 {
        self.cp_rate.map_or(0.0, |rate| {
            self.rank_row(rank).map_or(0, |row| row.challenge_points).wrapping_mul(rate) as f64
        })
    }
    pub(crate) fn reward_units(&self, points: f64, items: f64, rank: i32) -> [i128; 3] {
        let badges = self.rank_row(rank).map_or(0, |row| {
            row.items
                .iter()
                .map(|&(count, probability)| {
                    let count = event_items(count, items, self.reward_rate);
                    count as i128 * probability as i128
                })
                .sum()
        });
        [
            (self.points(points, rank) * 10000.0).round() as i128,
            (self.cp(rank) * 10000.0).round() as i128,
            badges,
        ]
    }
    pub(crate) fn fractional_items(&self) -> bool {
        self.ranks
            .iter()
            .flat_map(|row| &row.items)
            .any(|&(_, probability)| probability != 0.0 && probability != 10000.0)
    }
}

// CalculateEventPoint multiplies as Int32; ApplyEventBonus widens the item product.
fn event_points(count: i32, bonus: f64, rate: f64) -> i32 {
    i32(bonus + 10_000.0).wrapping_mul(count).wrapping_mul(i32(rate)) / 10_000
}

fn event_items(count: i32, bonus: f64, rate: f64) -> i32 {
    let product = (i32(bonus + 10_000.0) as i64)
        .wrapping_mul(count as i64)
        .wrapping_mul(i32(rate) as i64);
    (product / 10_000).min(i32::MAX as i64) as i32
}

/// Exact reachable bonus totals keep wrapped native reward products inside search bounds.
#[derive(Clone)]
pub(crate) struct BonusEnvelope {
    bonuses: Vec<i32>,
    prefixes: Vec<Vec<i128>>,
}
impl BonusEnvelope {
    pub(crate) fn new(
        route: &Route,
        members: &[Member],
        member_bonus: &[f64],
        snap_bonus: &[f64],
        points: bool,
        maximum: f64,
    ) -> Option<Self> {
        let basis = maximum as i128 + 10_000;
        let wraps = route.ranks.iter().any(|row| {
            let safe = |value: i32, rate: f64| {
                let product = value as i128 * i32(rate) as i128 * basis;
                (0..=i32::MAX as i128).contains(&basis)
                    && (0..=if points { i32::MAX as i128 } else { i64::MAX as i128 }).contains(&product)
            };
            if points {
                !safe(row.points, route.rate)
            } else {
                row.items
                    .iter()
                    .any(|&(count, _)| !safe(count, route.reward_rate))
            }
        });
        if !wraps {
            return None;
        }
        use std::collections::{BTreeMap, BTreeSet};
        let mut groups = BTreeMap::<i32, BTreeSet<i32>>::new();
        for (member, &bonus) in members.iter().zip(member_bonus) {
            groups
                .entry(member.card.character_id)
                .or_default()
                .insert(bonus as i32);
        }
        let sums = |groups: Vec<Vec<i32>>| {
            let mut states: [BTreeSet<i32>; 6] = std::array::from_fn(|_| BTreeSet::new());
            states[0].insert(0);
            for group in groups {
                for count in (1..=5).rev() {
                    let added: Vec<_> = states[count - 1]
                        .iter()
                        .flat_map(|sum| group.iter().map(move |bonus| sum + bonus))
                        .collect();
                    states[count].extend(added);
                }
            }
            states
        };
        let member_sums = sums(
            groups
                .into_values()
                .map(|values| values.into_iter().collect())
                .collect(),
        );
        let snap_sums = sums(snap_bonus.iter().map(|&v| vec![v as i32]).collect());
        let snapshots: BTreeSet<_> = snap_sums.into_iter().flatten().collect();
        let bonuses: Vec<_> = member_sums[5]
            .iter()
            .flat_map(|m| snapshots.iter().map(move |s| m + s))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let prefixes = (0..route.ranks.len())
            .map(|rank| {
                let mut maximum = 0;
                bonuses
                    .iter()
                    .map(|&bonus| {
                        let value = route.reward_units(
                            if points { bonus as f64 } else { 0.0 },
                            if points { 0.0 } else { bonus as f64 },
                            rank as i32,
                        )[if points { 0 } else { 2 }];
                        maximum = maximum.max(value);
                        maximum
                    })
                    .collect()
            })
            .collect();
        Some(Self { bonuses, prefixes })
    }
    pub(crate) fn units(&self, bonus: f64, rank: i32) -> i128 {
        let end = self.bonuses.partition_point(|&value| value as f64 <= bonus);
        self.prefixes
            .get(rank as usize)
            .and_then(|row| end.checked_sub(1).and_then(|index| row.get(index)))
            .copied()
            .unwrap_or(0)
    }
    fn upper(&self, bonus: f64, rank: i32) -> f64 {
        let units = self.units(bonus, rank);
        let value = units as f64 / 10_000.0;
        if units % 10_000 == 0 {
            value
        } else {
            (value + value.abs() * 1e-12).next_up()
        }
    }
}

fn top_five(values: impl Iterator<Item = f64>) -> f64 {
    let mut rows: Vec<_> = values.collect();
    rows.sort_by(|a, b| b.total_cmp(a));
    rows.into_iter().take(5).sum()
}
pub(crate) fn top_character_bonus(members: &[Member], values: &[f64]) -> f64 {
    let mut characters = HashMap::<i32, f64>::default();
    for (member, &value) in members.iter().zip(values) {
        characters
            .entry(member.card.character_id)
            .and_modify(|best| *best = best.max(value))
            .or_insert(value);
    }
    top_five(characters.into_values())
}
pub struct EventObjective {
    pub(crate) certify_rank: bool,
    rank_other_reward: bool,
    pub core: Option<LiveCore>,
    pub chart: Option<Chart>,
    pub route: Route,
    pub points_measure: bool,
    pub cp_weight: f64,
    pub exchange: Option<(f64, f64)>,
    pub score_cap: f64,
    member_bonus: Vec<f64>,
    snap_bonus: Vec<f64>,
    other_member: Vec<f64>,
    other_snap: Vec<f64>,
    tie: f64,
    max_other: f64,
    other_snap_top: f64,
    other_member_suffix: Vec<Vec<f64>>,
    max_bonus: f64,
    direct_envelope: Option<BonusEnvelope>,
    other_envelope: Option<BonusEnvelope>,
    suffix: [f64; 6],
    ordered: Vec<usize>,
    targets: HashMap<u64, Vec<JointTarget>>,
    curves: HashMap<(u64, u64), Option<RewardCurve>>,
    other_curves: HashMap<u64, Option<RewardCurve>>,
    cp_curve: Option<Option<RewardCurve>>,
    profiles: Vec<[f64; 5]>,
    profile_ids: HashMap<[u64; 5], u32>,
    slot_profiles: HashMap<usize, u32>,
    profile_options: Vec<Vec<i32>>,
    member_profiles: Vec<u32>,
    assignment_profiles: [u32; 5],
    coefficients: HashMap<[u32; 5], Arc<Vec<f64>>>,
    coefficient_order: VecDeque<[u32; 5]>,
    global_profiles: Vec<Option<u32>>,
    suffix_profiles: Vec<u32>,
    snap_power: Arc<Vec<f64>>,
    snap_width: usize,
    base_power: f64,
    frontiers: Vec<[Vec<(f64, f64)>; 5]>,
    mean_frontiers: Vec<Vec<(f64, f64)>>,
}
impl EventObjective {
    pub(crate) fn track_shared_rank(&mut self) {
        self.rank_other_reward = true;
        if let Some(core) = &mut self.core { core.track_reward_orders(); }
    }
    fn local_rank(&self) -> bool {
        self.rank_other_reward && self.core.as_ref().is_some_and(LiveCore::localized)
    }
    fn prepare_reward_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        if self.additive_orders() && !self.local_rank() {
            for (slot, choices) in options.iter().enumerate() {
                let member = members[slot];
                if self.member_profiles[member] == u32::MAX
                    || self.profile_options[member] != *choices
                {
                    let mut row = [0.0_f64; 5];
                    let mut frontiers: [Vec<(f64, f64)>; 5] = std::array::from_fn(|_| Vec::new());
                    let mut mean_frontier = Vec::new();
                    for &snap in choices {
                        let profile = self.slot_profile(member, snap);
                        let power = self.snap_power[member * self.snap_width
                            + if snap < 0 {
                                self.snap_width - 1
                            } else {
                                snap as usize
                            }];
                        mean_frontier.push((
                            power,
                            self.profiles[profile as usize].iter().sum::<f64>() / 5.0,
                        ));
                        for (event, frontier) in frontiers.iter_mut().enumerate() {
                            frontier.push((power, self.profiles[profile as usize][event]));
                        }
                        for (event, value) in row.iter_mut().enumerate() {
                            *value = value.max(self.profiles[profile as usize][event]);
                        }
                    }
                    for frontier in &mut frontiers {
                        frontier
                            .sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)));
                        let mut high = f64::NEG_INFINITY;
                        frontier.retain(|&(_, value)| {
                            if value > high {
                                high = value;
                                true
                            } else {
                                false
                            }
                        });
                    }
                    mean_frontier.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.total_cmp(&a.1)));
                    let mut high = f64::NEG_INFINITY;
                    mean_frontier.retain(|&(_, value)| {
                        if value > high {
                            high = value;
                            true
                        } else {
                            false
                        }
                    });
                    self.mean_frontiers[member] = mean_frontier;
                    self.frontiers[member] = frontiers;
                    self.member_profiles[member] = self.intern_profile(row);
                    self.profile_options[member] = choices.clone();
                }
                self.assignment_profiles[slot] = self.member_profiles[member];
            }
        }
        if self.tie == 0.0 && !self.rank_other_reward || self.core.is_none() { return; }
        self.suffix = [0.0; 6];
        for slot in (0..5).rev() {
            self.suffix[slot] = self.suffix[slot + 1]
                + options[slot]
                    .iter()
                    .map(|&s| self.other_snap(s))
                    .fold(f64::NEG_INFINITY, f64::max);
        }
        if self.local_rank() {
            if self.ordered.is_empty() && self.other_snap_top > 0.0 {
                self.ordered = (0..self.other_snap.len()).filter(|&index| self.other_snap[index] > 0.0).collect();
                self.ordered.sort_unstable_by(|&a, &b| self.other_snap[b].total_cmp(&self.other_snap[a]));
            }
            return;
        }
        self.ordered = options
            .iter()
            .flatten()
            .filter(|&&s| s >= 0 && self.other_snap(s) > 0.0)
            .map(|&s| s as usize)
            .collect();
        self.ordered.sort_unstable();
        self.ordered.dedup();
        self.ordered
            .sort_by(|&a, &b| self.other_snap[b].total_cmp(&self.other_snap[a]));
    }
    fn additive_orders(&self) -> bool {
        self.core.as_ref().is_some_and(|core| !core.unbounded
            && (core.input.judgements.is_none() || core.supports_play_domains()))
    }
    pub(crate) fn score_upper(&self, totals: Totals) -> f64 {
        self.core.as_ref().map_or(f64::INFINITY, |core| {
            core.score_high(totals).min(self.score_cap)
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        master: &Master,
        members: &[Member],
        snaps: &[Snap],
        chart: Option<&Chart>,
        route: Route,
        points_measure: bool,
        play: &Value,
        primary_only: bool,
        cp_weight: f64,
        exchange: Option<(f64, f64)>,
        score_cap: f64,
    ) -> Self {
        let kind = if points_measure { 0 } else { 1 };
        let member_bonus: Vec<_> = members
            .iter()
            .map(|m| power::member_event_percent(&route.effects, m, kind) as f64)
            .collect();
        let snap_bonus: Vec<_> = snaps
            .iter()
            .map(|s| power::snap_event_percent(&route.effects, s, kind) as f64)
            .collect();
        let other_member: Vec<_> = members
            .iter()
            .map(|m| power::member_event_percent(&route.effects, m, 1 - kind) as f64)
            .collect();
        let other_snap: Vec<_> = snaps
            .iter()
            .map(|s| power::snap_event_percent(&route.effects, s, 1 - kind) as f64)
            .collect();
        let tie = if primary_only { 0.0 } else { 1.0 / 16777216.0 };
        let other_snap_top = top_five(other_snap.iter().map(|v| v.max(0.0)));
        let max_other = top_character_bonus(members, &other_member) + other_snap_top;
        let max_bonus =
            top_character_bonus(members, &member_bonus) + top_five(snap_bonus.iter().copied());
        let played = route.kind != RouteKind::Skip;
        let direct_envelope = BonusEnvelope::new(
            &route,
            members,
            &member_bonus,
            &snap_bonus,
            points_measure,
            max_bonus,
        );
        let other_envelope = BonusEnvelope::new(
            &route,
            members,
            &other_member,
            &other_snap,
            !points_measure,
            max_other,
        );
        Self {
            certify_rank: false,
            rank_other_reward: false,
            core: chart
                .filter(|_| played)
                .map(|c| LiveCore::new(master, c, members, snaps, play)),
            chart: chart.filter(|_| played).cloned(),
            route,
            points_measure,
            cp_weight,
            exchange,
            score_cap,
            member_bonus,
            snap_bonus,
            other_member,
            other_snap,
            tie,
            max_other,
            other_snap_top,
            other_member_suffix: Vec::new(),
            max_bonus,
            direct_envelope,
            other_envelope,
            suffix: [0.0; 6],
            ordered: Vec::new(),
            targets: HashMap::default(),
            curves: HashMap::default(),
            other_curves: HashMap::default(),
            cp_curve: None,
            profiles: Vec::new(),
            profile_ids: HashMap::default(),
            slot_profiles: HashMap::default(),
            profile_options: vec![Vec::new(); members.len()],
            member_profiles: vec![u32::MAX; members.len()],
            assignment_profiles: [0; 5],
            coefficients: HashMap::default(),
            coefficient_order: VecDeque::new(),
            global_profiles: vec![None; members.len()],
            suffix_profiles: Vec::new(),
            snap_power: Arc::new(Vec::new()),
            snap_width: snaps.len() + 1,
            base_power: 0.0,
            frontiers: (0..members.len())
                .map(|_| std::array::from_fn(|_| Vec::new()))
                .collect(),
            mean_frontiers: vec![Vec::new(); members.len()],
        }
    }
    /// Ranks by `measure + cp·CP + other·(the other reward)`, the weights already divided by the measure's weight.
    pub fn with_weights(mut self, cp: f64, other: f64) -> Self {
        self.targets.clear();
        self.curves.clear();
        self.other_curves.clear();
        self.cp_weight = cp;
        self.exchange = None;
        self.tie = other;
        self
    }
    fn direct(&self, bonus: f64, rank: i32) -> f64 {
        if self.points_measure {
            self.route.points(bonus, rank)
        } else {
            self.route.items(bonus, rank)
        }
    }
    fn other(&self, bonus: f64, rank: i32) -> f64 {
        if self.points_measure {
            self.route.items(bonus, rank)
        } else {
            self.route.points(bonus, rank)
        }
    }
    fn value(&self, bonus: f64, rank: i32) -> f64 {
        let direct = self.direct(bonus, rank);
        let cp = self.route.cp(rank);
        if let Some((n, d)) = self.exchange {
            direct * d + cp * n
        } else {
            direct + self.cp_weight * cp
        }
    }
    pub(crate) fn nonmonotone(&self) -> bool {
        self.direct_envelope.is_some() || self.other_envelope.is_some()
            || self.core.as_ref().is_some_and(|core| core.unbounded)
    }
    fn other_upper(&self, bonus: f64, rank: i32) -> f64 {
        self.other_envelope.as_ref().map_or_else(
            || self.other(bonus, rank),
            |values| values.upper(bonus, rank),
        )
    }
    fn value_upper(&self, bonus: f64, rank: i32) -> f64 {
        let direct = self.direct_envelope.as_ref().map_or_else(
            || self.direct(bonus, rank),
            |values| values.upper(bonus, rank),
        );
        let cp = self.route.cp(rank);
        if let Some((n, d)) = self.exchange {
            direct * d + cp * n
        } else {
            direct + self.cp_weight * cp
        }
    }
    fn reward_bound(&self, bonus: f64, rank: i32) -> f64 {
        let value = |grade| {
            let main = self.value_upper(bonus, grade);
            if self.tie == 0.0 { main } else { main + self.tie * self.other_upper(self.max_other, grade) }
        };
        if self.nonmonotone() {
            (2..=rank).map(value).fold(0.0, f64::max)
        } else {
            value(rank)
        }
    }
    fn rank_points(&self) -> Vec<(i32, i32)> {
        std::iter::once((2, 0))
            .chain(
                self.chart
                    .as_ref()
                    .unwrap()
                    .ranks
                    .iter()
                    .filter(|r| r.rank > 2 && r.required as f64 <= self.score_cap)
                    .map(|r| (r.rank, r.required)),
            )
            .collect()
    }
    fn curve(&mut self, bonus: f64, other: f64) -> Option<&RewardCurve> {
        let key = (
            bonus.to_bits(),
            if self.tie == 0.0 { 0 } else { other.to_bits() },
        );
        if !self.curves.contains_key(&key) {
            let mut curve = RewardCurve::new(
                self.rank_points()
                    .into_iter()
                    .map(|(rank, score)| {
                        (
                            score,
                            self.value_upper(bonus, rank)
                                + self.tie * self.other_upper(other, rank),
                        )
                    })
                    .collect(),
            );
            if self.tie != 0.0 {
                if let Some(curve) = &mut curve {
                    curve.error = curve.error.max(
                        curve.points.last().unwrap().y * (256.0 * f64::EPSILON)
                            / (1.0 - 256.0 * f64::EPSILON),
                    );
                }
            }
            if self.curves.len() >= 256 {
                self.curves.clear();
            }
            self.curves.insert(key, curve);
        }
        self.curves.get(&key).and_then(Option::as_ref)
    }
    fn mean_bound(&mut self, bonus: f64, other: f64, score: f64) -> f64 {
        self.curve(bonus, other)
            .map_or(f64::INFINITY, |curve| curve.upper(score))
    }
    fn cp_curve(&mut self) -> Option<&RewardCurve> {
        if self.cp_curve.is_none() {
            let points = self
                .rank_points()
                .into_iter()
                .map(|(rank, score)| (score, self.route.cp(rank)))
                .collect();
            self.cp_curve = Some(RewardCurve::new(points));
        }
        self.cp_curve.as_ref().and_then(Option::as_ref)
    }
    pub(crate) fn cp_member_upper(
        &mut self,
        members: &[usize],
        from: usize,
        power: f64,
    ) -> Option<f64> {
        if !self.additive_orders() {
            return None;
        }
        let ids = std::array::from_fn(|slot| {
            if slot < members.len() {
                self.global_profile(members[slot])
            } else {
                self.suffix_profiles[from]
            }
        });
        let coefficients = self.order_coefficients(ids);
        self.cp_curve()
            .map(|curve| curve.orders(&coefficients, power))
    }
    pub(crate) fn cp_assignment_upper(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        power: f64,
    ) -> Option<f64> {
        if !self.additive_orders() {
            return None;
        }
        let ids = std::array::from_fn(|slot| {
            if slot < from {
                self.slot_profile(members[slot], assigned[slot])
            } else {
                self.assignment_profiles[slot]
            }
        });
        let coefficients = self.order_coefficients(ids);
        self.cp_curve()
            .map(|curve| curve.orders(&coefficients, power))
    }
    fn other_mean_bound(&mut self, bonus: f64, score: f64) -> f64 {
        let key = bonus.to_bits();
        if !self.other_curves.contains_key(&key) {
            let curve = RewardCurve::new(
                self.rank_points()
                    .into_iter()
                    .map(|(rank, score)| (score, self.other_upper(bonus, rank)))
                    .collect(),
            );
            if self.other_curves.len() >= 256 {
                self.other_curves.clear();
            }
            self.other_curves.insert(key, curve);
        }
        self.other_curves
            .get(&key)
            .and_then(Option::as_ref)
            .map_or(f64::INFINITY, |curve| curve.upper(score))
    }
    fn intern_profile(&mut self, row: [f64; 5]) -> u32 {
        let key = row.map(f64::to_bits);
        let next = self.profiles.len() as u32;
        *self.profile_ids.entry(key).or_insert_with(|| {
            self.profiles.push(row);
            next
        })
    }
    fn slot_profile(&mut self, member: usize, snap: i32) -> u32 {
        let shape = self.core.as_ref().unwrap().shape(member, snap);
        if let Some(&id) = self.slot_profiles.get(&shape) {
            return id;
        }
        let row = self
            .core
            .as_mut()
            .unwrap()
            .weight(member, snap)
            .high
            .per_event;
        let id = self.intern_profile(row);
        self.slot_profiles.insert(shape, id);
        id
    }
    fn order_coefficients(&mut self, mut ids: [u32; 5]) -> Arc<Vec<f64>> {
        ids.sort_unstable();
        if let Some(coefficients) = self.coefficients.get(&ids) {
            return Arc::clone(coefficients);
        }
        let core = self.core.as_ref().unwrap();
        let mut coefficients: Vec<_> = crate::live::orders()
            .iter()
            .map(|order| {
                let skill = order
                    .iter()
                    .enumerate()
                    .map(|(event, &slot)| self.profiles[ids[slot] as usize][event])
                    .sum::<f64>();
                (core.high.total + skill) / core.input.converted_count as f64
                    * (1.0 + RELATIVE_ERROR)
                    * (1.0 + 16.0 * f64::EPSILON)
            })
            .collect();
        coefficients.sort_by(f64::total_cmp);
        let coefficients = Arc::new(coefficients);
        if self.coefficients.len() >= 2048 {
            if let Some(key) = self.coefficient_order.pop_front() {
                self.coefficients.remove(&key);
            }
        }
        self.coefficient_order.push_back(ids);
        self.coefficients.insert(ids, Arc::clone(&coefficients));
        coefficients
    }
    pub(crate) fn mean_assignment_score_upper(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        power: f64,
    ) -> Option<f64> {
        let core = self.core.as_ref()?;
        if !self.additive_orders() || self.score_cap != f64::INFINITY
            || !(0.0..=i32::MAX as f64).contains(&power)
        {
            return None;
        }
        let base = core.high.total;
        let count = core.input.converted_count as f64;
        if !base.is_finite() || base < 0.0 || count == 0.0 { return None; }
        // Each slot visits every skill position equally over the 120 orders.
        // This average is an upper bound without building the whole vector.
        let mut skill = 0.0_f64;
        for (slot, &member) in members.iter().enumerate() {
            let id = if slot < from {
                self.slot_profile(member, assigned[slot])
            } else {
                self.assignment_profiles[slot]
            };
            let row = self.profiles.get(id as usize)?;
            if row.iter().any(|&value| value < 0.0 || !value.is_finite()) { return None; }
            let total = row.iter().fold(0.0_f64, |sum, value| (sum + value).next_up());
            skill = (skill + (total / 5.0).next_up()).next_up();
        }
        if !skill.is_finite() { return None; }
        let coefficient = ((base + skill).next_up() / count).next_up();
        Some((((coefficient * (1.0 + RELATIVE_ERROR)).next_up()
            * (1.0 + 256.0 * f64::EPSILON)).next_up() * power).next_up())
    }

    pub(crate) fn score_upper_orders(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        power: f64,
    ) -> Option<[f64; 120]> {
        if !self.additive_orders() {
            return None;
        }
        let ids = std::array::from_fn(|slot| {
            if slot < from {
                self.slot_profile(members[slot], assigned[slot])
            } else {
                self.assignment_profiles[slot]
            }
        });
        let coefficients = self.order_coefficients(ids);
        Some(std::array::from_fn(|i| {
            (power * coefficients[i]).min(self.score_cap)
        }))
    }
    fn projection(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        t: Totals,
        other: f64,
    ) -> Option<(f64, f64)> {
        if !self.additive_orders() {
            return None;
        }
        let ids = std::array::from_fn(|slot| {
            if slot < from {
                self.slot_profile(members[slot], assigned[slot])
            } else {
                self.assignment_profiles[slot]
            }
        });
        let coefficients = self.order_coefficients(ids);
        let primary = self
            .curve(t.bonus, other)
            .map_or(f64::INFINITY, |curve| curve.orders(&coefficients, t.power));
        let key = other.to_bits();
        self.other_mean_bound(other, f64::INFINITY);
        let secondary = self
            .other_curves
            .get(&key)
            .and_then(Option::as_ref)
            .map_or(f64::INFINITY, |curve| curve.orders(&coefficients, t.power));
        Some((primary, secondary))
    }
    fn paired_projection(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        t: Totals,
        other: f64,
    ) -> Option<(f64, f64, f64)> {
        let core = self.core.as_ref()?;
        if !self.additive_orders() { return None; }
        let (base, converted) = (core.high.total, core.input.converted_count as f64);
        let lambda = ((base + t.skill) / t.power).sqrt();
        if !lambda.is_finite() || lambda <= 0.0 {
            return None;
        }
        let mut rows = [[0.0; 5]; 5];
        for slot in 0..5 {
            let member = members[slot];
            if slot < from {
                let snap = assigned[slot];
                let id = self.slot_profile(member, snap);
                let power = self.snap_power[member * self.snap_width
                    + if snap < 0 {
                        self.snap_width - 1
                    } else {
                        snap as usize
                    }];
                for (event, value) in rows[slot].iter_mut().enumerate() {
                    *value = ((lambda * power).next_up()
                        + (self.profiles[id as usize][event] / lambda).next_up())
                    .next_up();
                }
            } else {
                for (event, value) in rows[slot].iter_mut().enumerate() {
                    *value = self.frontiers[member][event]
                        .iter()
                        .map(|&(power, weight)| {
                            ((lambda * power).next_up() + (weight / lambda).next_up()).next_up()
                        })
                        .fold(0.0, f64::max);
                }
            }
        }
        let constant = ((lambda * self.base_power).next_up() + (base / lambda).next_up()).next_up();
        let scores: [f64; 120] = std::array::from_fn(|i| {
            let sum = crate::live::orders()[i]
                .iter()
                .enumerate()
                .fold(constant, |sum, (event, &slot)| {
                    (sum + rows[slot][event]).next_up()
                });
            (((sum * sum).next_up() / (4.0 * converted)).next_up() * (1.0 + RELATIVE_ERROR))
                .next_up()
        });
        let mut mean_sum = constant;
        for slot in 0..5 {
            let member = members[slot];
            let value = if slot < from {
                let snap = assigned[slot];
                let id = self.slot_profile(member, snap);
                let power = self.snap_power[member * self.snap_width
                    + if snap < 0 {
                        self.snap_width - 1
                    } else {
                        snap as usize
                    }];
                ((lambda * power).next_up()
                    + (self.profiles[id as usize].iter().sum::<f64>() / 5.0 / lambda).next_up())
                .next_up()
            } else {
                self.mean_frontiers[member]
                    .iter()
                    .map(|&(power, weight)| {
                        ((lambda * power).next_up() + (weight / lambda).next_up()).next_up()
                    })
                    .fold(0.0, f64::max)
            };
            mean_sum = (mean_sum + value).next_up();
        }
        let mean_bound = (((mean_sum * mean_sum).next_up() / (4.0 * converted)).next_up()
            * (1.0 + RELATIVE_ERROR))
            .next_up();
        let mean = self.core.as_ref().unwrap().score_high(t).min(mean_bound);
        let primary = self
            .curve(t.bonus, other)
            .map_or(f64::INFINITY, |curve| curve.scores(&scores));
        self.other_mean_bound(other, f64::INFINITY);
        let secondary = self
            .other_curves
            .get(&other.to_bits())
            .and_then(Option::as_ref)
            .map_or(f64::INFINITY, |curve| curve.scores(&scores));
        Some((primary, secondary, mean))
    }
    fn global_profile(&mut self, member: usize) -> u32 {
        if let Some(profile) = self.global_profiles[member] {
            return profile;
        }
        let mut row = [0.0_f64; 5];
        for snap in -1..self.snap_bonus.len() as i32 {
            let profile = self.slot_profile(member, snap);
            for (event, value) in row.iter_mut().enumerate() {
                *value = value.max(self.profiles[profile as usize][event]);
            }
        }
        let profile = self.intern_profile(row);
        self.global_profiles[member] = Some(profile);
        profile
    }
    fn prepare_profile_members(&mut self, characters: &[Vec<usize>]) {
        if !self.additive_orders() { return; }
        let mut suffix = [0.0_f64; 5];
        self.suffix_profiles = vec![0; characters.len() + 1];
        self.suffix_profiles[characters.len()] = self.intern_profile(suffix);
        for (from, members) in characters.iter().enumerate().rev() {
            for &member in members {
                let id = self.global_profile(member);
                for (event, value) in suffix.iter_mut().enumerate() {
                    *value = value.max(self.profiles[id as usize][event]);
                }
            }
            self.suffix_profiles[from] = self.intern_profile(suffix);
        }
    }
    fn member_projection(
        &mut self,
        members: &[usize],
        t: Totals,
        from: usize,
        other: f64,
    ) -> Option<(f64, f64)> {
        if !self.additive_orders() {
            return None;
        }
        let ids = std::array::from_fn(|slot| {
            if slot < members.len() {
                self.global_profile(members[slot])
            } else {
                self.suffix_profiles[from]
            }
        });
        let coefficients = self.order_coefficients(ids);
        let primary = self
            .curve(t.bonus, other)
            .map_or(f64::INFINITY, |curve| curve.orders(&coefficients, t.power));
        self.other_mean_bound(other, f64::INFINITY);
        let secondary = self
            .other_curves
            .get(&other.to_bits())
            .and_then(Option::as_ref)
            .map_or(f64::INFINITY, |curve| curve.orders(&coefficients, t.power));
        Some((primary, secondary))
    }
    fn mean_targets(&mut self, limit: f64) -> Option<Vec<JointTarget>> {
        let targets = self.joint_targets(limit)?;
        let bonus = targets
            .iter()
            .map(|target| target.bonus)
            .fold(f64::INFINITY, f64::min);
        let scale =
            self.core.as_ref().unwrap().input.converted_count as f64 / (1.0 + RELATIVE_ERROR);
        let required = self
            .curve(self.max_bonus, self.max_other)
            .map_or(0.0, |curve| curve.required(limit));
        Some(if targets.is_empty() {
            Vec::new()
        } else {
            vec![JointTarget {
                bonus,
                product: (required * scale).next_down().max(0.0),
            }]
        })
    }
    fn other_snap(&self, snap: i32) -> f64 {
        if snap < 0 {
            0.0
        } else {
            self.other_snap[snap as usize]
        }
    }
    fn other_bonus(&self, team: &Team) -> f64 {
        team.members
            .iter()
            .map(|&m| self.other_member[m])
            .sum::<f64>()
            + team.snaps.iter().map(|&s| self.other_snap(s)).sum::<f64>()
    }
    fn assignment_other_bonus(&self, members: &[usize], assigned: &[i32], from: usize) -> f64 {
        let distinct = self
            .ordered
            .iter()
            .filter(|&&snap| !assigned[..from].contains(&(snap as i32)))
            .take(5 - from)
            .map(|&snap| self.other_snap[snap])
            .sum::<f64>();
        members
            .iter()
            .map(|&member| self.other_member[member])
            .sum::<f64>()
            + assigned[..from]
                .iter()
                .map(|&snap| self.other_snap(snap))
                .sum::<f64>()
            + self.suffix[from].min(distinct)
    }
    fn team_bonus(&self, team: &Team) -> f64 {
        team.members
            .iter()
            .map(|&m| self.member_bonus[m])
            .sum::<f64>()
            + team
                .snaps
                .iter()
                .filter(|&&s| s >= 0)
                .map(|&s| self.snap_bonus[s as usize])
                .sum::<f64>()
    }
    fn rank(&self, score: f64) -> i32 {
        chart::score_rank(self.chart.as_ref().unwrap(), score)
    }
    fn replay_reward_scores(&mut self, team: &Team, power: i32) -> Result<Option<std::sync::Arc<crate::live::Scores>>, String> {
        let Some(core) = &mut self.core else { return Ok(None); };
        let scores = core.evaluate(team, power)?;
        Ok((scores.scores.len() == crate::live::orders().len()
            && scores.min.is_finite() && scores.max.is_finite()).then_some(scores))
    }

    pub(crate) fn replay_point_sum(&mut self, team: &Team, power: i32) -> Result<Option<(i64, usize)>, String> {
        let Some(scores) = self.replay_reward_scores(team, power)? else { return Ok(None); };
        let count = scores.scores.len();
        let bonus = self.team_bonus(team);
        let rank = self.rank(scores.min);
        let points = |rank| self.route.points(bonus, rank) as i64;
        if rank == self.rank(scores.max) {
            return Ok(Some((points(rank) * count as i64, count)));
        }
        let total = scores.scores.iter().map(|&score| points(self.rank(score))).sum();
        Ok(Some((total, count)))
    }
    fn rank_bound(&self, score: f64) -> i32 {
        self.rank(score.min(self.score_cap))
    }

    fn minimum_rank_score(&self, minimum: i32) -> f64 {
        if minimum <= 2 {
            return f64::NEG_INFINITY;
        }
        self.chart
            .as_ref()
            .expect("played event has a chart")
            .ranks
            .iter()
            .filter(|rank| rank.rank >= minimum)
            .map(|rank| rank.required as f64)
            .fold(f64::INFINITY, f64::min)
    }

    pub(crate) fn minimum_rank_impossible(&self, minimum: i32) -> bool {
        self.core.as_ref().is_some_and(|core| {
            let required = self.minimum_rank_score(minimum);
            required == f64::INFINITY || !core.uses_reachable_timing() && self.score_cap < required
        })
    }

    pub(crate) fn rank_bound_misses(&self, totals: Totals, minimum: i32) -> bool {
        self.core.as_ref().is_some_and(|core| {
            !core.uses_reachable_timing()
                && self.score_upper(totals) < self.minimum_rank_score(minimum)
        })
    }

    pub(crate) fn assignment_misses_rank(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        power: f64,
        minimum: i32,
    ) -> bool {
        if !(0.0..=i32::MAX as f64).contains(&power)
            || self.core.as_ref().is_none_or(|core| core.uses_reachable_timing())
        {
            return false;
        }
        let required = self.minimum_rank_score(minimum);
        self.score_upper_orders(members, assigned, from, power)
            .is_some_and(|orders| orders[0].next_up() < required)
    }

    pub(crate) fn meets_minimum_rank(
        &mut self,
        team: &Team,
        power: f64,
        minimum: i32,
    ) -> Result<bool, String> {
        if self.core.is_none() {
            // An unplayed event does not have the per-order rank distribution.
            return Ok(false);
        }
        let required = self.minimum_rank_score(minimum);
        if required == f64::INFINITY {
            return Ok(false);
        }
        let core = self.core.as_mut().unwrap();
        let power = power as i32;
        // Match the nominal score model used by the per-order bounds.
        if !core.uses_reachable_timing() {
            if self.score_cap < required {
                return Ok(false);
            }
            if power > 0 && required > 0.0 {
                let (lows, highs) = core.order_bounds(team, power as f64);
                if highs.iter().any(|&high| high.is_finite() && high < required) {
                    return Ok(false);
                }
                if lows.iter().zip(&highs).all(|(&low, &high)| {
                    low.is_finite() && high.is_finite() && low >= required && low <= high
                }) {
                    return Ok(true);
                }
            }
        }
        let scores = core.evaluate(team, power)?;
        Ok(!scores.scores.is_empty()
            && scores.scores.iter().all(|&score| self.rank(score) >= minimum))
    }
}
impl Objective for EventObjective {
    fn generic_assignment_product(&self) -> bool { self.core.is_some() }
    fn seed_objective(&self) -> Option<Box<dyn Objective>> {
        (!self.points_measure
            && self
                .core
                .as_ref()
                .is_some_and(|core| core.input.judgements.is_none()))
        .then(|| {
            Box::new(BonusSurrogate {
                members: self.member_bonus.clone(),
                snaps: self.snap_bonus.clone(),
                weight: 16777216.0,
            }) as Box<dyn Objective>
        })
    }
    fn seed_ceiling(&self) -> f64 {
        self.reward_bound(self.max_bonus, self.rank_bound(self.score_cap))
    }
    fn seed_rank(&self, key: f64, detail: &Value) -> [f64; 3] {
        [
            key,
            detail["otherMean"].as_f64().unwrap_or(0.0),
            detail["scores"]["mean"].as_f64().unwrap_or(0.0),
        ]
    }
    fn seed_skill(&mut self, member: usize, snap: i32) -> f64 {
        self.core
            .as_mut()
            .map_or(0.0, |core| core.weight(member, snap).high.mean)
    }
    fn seed_direct_bound(&self, totals: Totals) -> Option<f64> {
        if self.nonmonotone() || self.cp_weight <= 0.0 && self.exchange.is_none_or(|(numerator, _)| numerator <= 0.0) {
            return None;
        }
        self.core
            .as_ref()
            .map(|core| self.direct(totals.bonus, self.rank_bound(core.score_high(totals))))
    }
    fn seed_ready(&self, detail: &Value) -> bool {
        !self.nonmonotone()
            && self.tie == 0.0
            && detail["bonus"].as_f64() == Some(self.max_bonus)
            && ["6", "7"].iter().any(|rank| {
                detail["ranks"][rank].as_u64() == Some(crate::live::orders().len() as u64)
            })
    }
    fn exchange_snap_equivalent(&mut self, member: usize, a: i32, b: i32) -> bool {
        if self.core.as_ref().is_some_and(|core| core.unbounded) { return false; }
        self.core
            .as_ref()
            .is_none_or(|core| core.shape(member, a) == core.shape(member, b))
    }
    fn preserve_snap_options(&self) -> bool {
        self.nonmonotone()
    }
    fn conditional_snap_dominance(&self) -> bool {
        self.core.is_some() && !self.nonmonotone()
    }
    fn canonical_leader(&self) -> bool {
        !self.core.as_ref().is_some_and(|core| core.unbounded)
    }
    fn numeric_member_dominance(&mut self, better: usize, worse: usize, power_delta: f64) -> bool {
        !self.nonmonotone()
            && self.other_member[better] >= self.other_member[worse]
            && self
                .core
                .as_mut()
                .is_some_and(|c| c.numeric_member_dominance(better, worse, power_delta))
    }
    fn needs_power_cap(&self) -> bool {
        self.core
            .as_ref()
            .is_some_and(|c| c.input.judgements.is_none() || c.supports_play_domains())
    }
    fn prepare_dominance(&mut self, power_cap: f64) {
        if let Some(core) = &mut self.core {
            core.prepare_dominance(power_cap);
        }
    }
    fn numeric_snap_dominance(
        &mut self,
        member: usize,
        better: i32,
        worse: i32,
        power_delta: f64,
    ) -> bool {
        !self.nonmonotone()
            && self.other_snap(better) >= self.other_snap(worse)
            && self
                .core
                .as_mut()
                .is_some_and(|c| c.numeric_dominance(member, better, worse, power_delta))
    }

    fn skill(&mut self, member: usize, snap: i32) -> (f64, f64) {
        if let Some(core) = &mut self.core {
            let w = core.weight(member, snap);
            (w.low.worst, w.high.best)
        } else {
            let bonus = if self.tie != 0.0 {
                self.other_member[member] + self.other_snap(snap)
            } else {
                0.0
            };
            (bonus, bonus)
        }
    }
    fn member_bonus(&self, member: usize) -> f64 {
        self.member_bonus[member]
    }
    fn snap_bonus(&self, snap: usize) -> f64 {
        self.snap_bonus[snap]
    }
    fn snap_program_class(&mut self, member: usize, snap: i32) -> Option<(u32, u8)> {
        let core = self.core.as_ref()?;
        if !self.rank_other_reward || !core.supports_play_domains() || self.nonmonotone() { return None; }
        Some((core.shape(member, snap).try_into().ok()?, 0))
    }
    fn snap_dominance(&mut self, member: usize, snap: i32) -> Vec<f64> {
        let mut values = if self.tie != 0.0 {
            vec![self.other_snap(snap)]
        } else {
            Vec::new()
        };
        if let Some(core) = &self.core {
            let shape = core.shape(member, snap) as f64;
            values.extend([shape, -shape]);
        }
        values
    }
    fn prepare_power(&mut self, snapshots: Arc<Vec<f64>>, width: usize) {
        if let Some(core) = &mut self.core { core.prepare_power_table(Arc::clone(&snapshots), width); }
        if !Arc::ptr_eq(&self.snap_power, &snapshots) && *self.snap_power != *snapshots {
            self.member_profiles.fill(u32::MAX);
        }
        self.snap_power = snapshots;
        self.snap_width = width;
    }
    fn prepare_assignment_power(&mut self, power: f64) {
        self.base_power = power;
        if let Some(core) = &mut self.core { core.set_assignment_power(power); }
    }
    fn prepare_members(&mut self, characters: &[Vec<usize>]) {
        self.prepare_profile_members(characters);
        if self.tie != 0.0 {
            self.other_member_suffix = crate::search::suffix_tops(
                &characters
                    .iter()
                    .map(|members| {
                        members
                            .iter()
                            .map(|&member| self.other_member[member])
                            .fold(0.0, f64::max)
                    })
                    .collect::<Vec<_>>(),
            );
        }
    }
    fn member_bound_at(
        &mut self,
        members: &[usize],
        t: Totals,
        left: usize,
        from: usize,
        _limit: f64,
    ) -> Option<f64> {
        let other = if self.tie == 0.0 {
            self.max_other
        } else {
            members
                .iter()
                .map(|&member| self.other_member[member])
                .sum::<f64>()
                + self.other_member_suffix[from][left]
                + self.other_snap_top
        };
        self.member_projection(members, t, from, other)
            .map(|bounds| bounds.0)
    }
    fn product_base(&self) -> Option<f64> {
        self.core.as_ref().map(|c| c.high.total)
    }
    fn bound(&mut self, t: Totals) -> f64 {
        if let Some(core) = &self.core {
            self.reward_bound(t.bonus, self.rank_bound(core.score_high(t)))
        } else {
            self.value_upper(t.bonus, self.route.skip_rank) + self.tie * self.other_upper(t.skill, self.route.skip_rank)
        }
    }
    fn cheap_assignment_bound(
        &mut self,
        members: &[usize],
        totals: Totals,
        assigned: &[i32],
        from: usize,
    ) -> f64 {
        if self.nonmonotone() || self.tie == 0.0 || self.core.is_none() {
            return self.bound(totals);
        }
        let other = self.assignment_other_bonus(members, assigned, from);
        let rank = self.rank_bound(self.core.as_ref().unwrap().score_high(totals));
        self.value(totals.bonus, rank) + self.tie * self.other(other, rank)
    }
    fn ranked_assignment_upper(
        &mut self, members: &[usize], totals: Totals, assigned: &[i32], from: usize,
    ) -> Option<[f64; 3]> {
        if !self.rank_other_reward { return None; }
        let core = self.core.as_ref()?;
        let global = self.score_upper(totals).min(core.coarse_score_upper(totals).unwrap_or(f64::INFINITY));
        let score = core.played_score_upper(totals.power, assigned, from, true).map_or(global, |played| global.min(played));
        let rank = self.rank_bound(score);
        let mean = core.played_score_upper(totals.power, assigned, from, false);
        let bonus = self.assignment_other_bonus(members, assigned, from);
        let secondary = if self.nonmonotone() {
            (2..=rank).map(|grade| self.other_upper(bonus, grade)).fold(0.0, f64::max)
        } else {
            self.other_upper(bonus, rank)
        };
        let mut upper = [self.reward_bound(totals.bonus, rank), secondary, score];
        if !self.nonmonotone() {
            let domain = core.reward_domain_curves(totals.power, &assigned[..from]);
            let curve = (from == 5).then(|| core.reward_order_curve(members, assigned, totals.power)).flatten();
            for (orders, scale, loss) in curve.map(|(curve, scale)| (curve, scale, 0.0)).into_iter().chain(domain) {
                // Integer rewards accumulate exactly across the 120 orders.
                // Fractional item expectations retain the outward-rounded bound.
                let projected = |value: f64| ((value * scale).next_up() - loss).next_up();
                let least = projected(*orders.first()?);
                let most = projected(*orders.last()?);
                let mut previous = self.rank(least);
                if previous >= rank { continue; }
                if previous == self.rank(most) {
                    upper[0] = upper[0].min(self.value_upper(totals.bonus, previous));
                    upper[1] = upper[1].min(self.other_upper(bonus, previous));
                    continue;
                }
                let mut start = 0;
                let mut sums = [0.0_f64; 2];
                for threshold in &self.chart.as_ref()?.ranks {
                    let required = threshold.required as f64;
                    if required <= least || required > most { continue; }
                    let end = orders.partition_point(|value| projected(*value) < required);
                    if end < start { return Some(upper); }
                    if end != start {
                        let count = (end - start) as f64;
                        sums[0] += count * self.value_upper(totals.bonus, previous);
                        sums[1] += count * self.other_upper(bonus, previous);
                    }
                    previous = previous.max(threshold.rank);
                    start = end;
                }
                let count = (orders.len() - start) as f64;
                sums[0] += count * self.value_upper(totals.bonus, previous);
                sums[1] += count * self.other_upper(bonus, previous);
                let integer = !self.route.fractional_items() && self.exchange.is_none() && self.cp_weight == 0.0;
                for axis in 0..2 {
                    let mean = sums[axis] / orders.len() as f64;
                    let rank_bound = if integer && sums[axis] < (1u64 << 53) as f64 { mean }
                        else { (mean * (1.0 + 256.0 * f64::EPSILON)).next_up() };
                    upper[axis] = upper[axis].min(rank_bound);
                }
            }
        }
        if let Some(mean) = mean {
            if self.rank(mean) < rank {
                upper[0] = upper[0].min(self.mean_bound(totals.bonus, bonus, mean));
                upper[1] = upper[1].min(self.other_mean_bound(bonus, mean));
            }
            upper[2] = upper[2].min(mean);
        }
        Some(upper)
    }
    fn ranking_score_upper(
        &mut self, members: &[usize], totals: Totals, assigned: &[i32], from: usize,
    ) -> Option<f64> {
        if self.local_rank() { return self.core.as_ref()?.played_score_upper(totals.power, assigned, from, false); }
        self.mean_assignment_score_upper(members, assigned, from, totals.power)
    }
    fn joint_targets(&mut self, limit: f64) -> Option<Vec<JointTarget>> {
        if self.nonmonotone() {
            return None;
        }
        let scale = self.core.as_ref()?.input.converted_count as f64 / (1.0 + RELATIVE_ERROR);
        if let Some(rows) = self.targets.get(&limit.to_bits()) {
            return Some(rows.clone());
        }
        let mut targets = Vec::new();
        for (rank, required) in self.rank_points() {
            if self.reward_bound(self.max_bonus, rank) < limit {
                continue;
            }
            let (mut low, mut high) = (0i64, self.max_bonus as i64);
            while low < high {
                let mid = (low + high) >> 1;
                if self.reward_bound(mid as f64, rank) >= limit {
                    high = mid;
                } else {
                    low = mid + 1;
                }
            }
            targets.push(JointTarget {
                bonus: low as f64,
                product: (required as f64 * scale).next_down().max(0.0),
            });
        }
        if self.targets.len() >= 64 {
            self.targets.clear();
        }
        self.targets.insert(limit.to_bits(), targets.clone());
        Some(targets)
    }
    fn bonus_floor(&mut self, limit: f64) -> Option<f64> {
        self.joint_targets(limit).map(|targets| {
            targets
                .iter()
                .map(|t| t.bonus)
                .fold(f64::INFINITY, f64::min)
        })
    }
    fn assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        self.core.as_mut()?.play_domains(members, options, false)
    }
    fn refine_assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        self.core.as_mut()?.play_domains(members, options, true)
    }
    fn partial_assignment_domains(&self) -> bool {
        !self.local_rank() && (self.rank_other_reward || self.core.as_ref().is_none_or(|core| !core.supports_play_domains()))
    }
    fn partial_refined_assignment_domains(&self) -> bool { true }
    fn prepare_assignment_domain(&mut self, members: &[usize], options: &[Vec<i32>], complete: bool) {
        self.prepare_reward_assignment(members, options);
        if let Some(core) = &mut self.core { core.prepare_play_domain(members, options, complete); }
    }
    fn prepare_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        self.prepare_reward_assignment(members, options);
        if let Some(core) = &mut self.core { core.prepare_play_roster(members, options); }
    }
    fn assignment_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
    ) -> Option<f64> {
        if self.tie == 0.0 || self.core.is_none() {
            return None;
        }
        let score = self
            .core
            .as_ref()
            .unwrap()
            .score_high(t)
            .min(self.score_cap);
        let bonus = self.assignment_other_bonus(members, assigned, from);
        Some(self.mean_bound(t.bonus, bonus, score))
    }
    fn assignment_order_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
        limit: f64,
    ) -> Option<f64> {
        let other = if self.tie == 0.0 {
            self.max_other
        } else {
            self.assignment_other_bonus(members, assigned, from)
        };
        if let Some(mean) = self.core.as_ref()?.played_score_upper(t.power, assigned, from, false) {
            return Some(self.mean_bound(t.bonus, other, mean));
        }
        if self.local_rank() { return None; }
        let upper = self.projection(members, assigned, from, t, other)?.0;
        if upper <= limit {
            return Some(upper);
        }
        Some(
            self.paired_projection(members, assigned, from, t, other)
                .map_or(upper, |bounds| upper.min(bounds.0)),
        )
    }
    fn leaf_bound(&mut self, team: &Team, t: Totals) -> Option<f64> {
        let other = self.other_bonus(team);
        if let Some(bounds) = self.projection(&team.members, &team.snaps, 5, t, other) {
            return Some(bounds.0);
        }

        if let Some(core) = &mut self.core {
            let skill = team
                .members
                .iter()
                .enumerate()
                .map(|(slot, &m)| core.weight(m, team.snaps[slot]).high.mean)
                .sum();
            let score = core
                .team_high(team, Totals { skill, ..t })
                .min(self.score_cap);
            Some(self.mean_bound(t.bonus, other, score))
        } else {
            Some(self.value(t.bonus, self.route.skip_rank) + self.tie * self.other(other, self.route.skip_rank))
        }
    }
    fn interval(&mut self, team: &Team, t: Totals) -> (f64, f64) {
        let other = self.other_bonus(team);
        let Some(core) = &self.core else {
            let key =
                self.value(t.bonus, self.route.skip_rank) + self.tie * self.other(other, self.route.skip_rank);
            return (key, key);
        };
        let rank = self.rank(core.score_low(t));
        let score = core.score_high(t).min(self.score_cap);
        let low = self
            .rank_points()
            .into_iter()
            .filter(|&(r, _)| r >= rank)
            .map(|(r, _)| self.value(t.bonus, r) + self.tie * self.other(other, r))
            .fold(f64::INFINITY, f64::min);
        (low, self.mean_bound(t.bonus, other, score))
    }
    fn event_order_rank_upper(&self, team: &Team, power: i32) -> Option<[f64; 3]> {
        if !self.rank_other_reward || self.nonmonotone() { return None; }
        let scores = self.core.as_ref()?.played_reward_scores(team, power)?;
        let bonus = self.team_bonus(team);
        let other = self.other_bonus(team);
        let mut sums = [0.0; 3];
        let mut min = [f64::INFINITY; 2];
        let mut max = [f64::NEG_INFINITY; 2];
        let mut payouts = [None; 8];
        for score in scores {
            let rank = self.rank(score);
            let payout = payouts.get_mut(rank as usize)?.get_or_insert_with(|| [self.value(bonus, rank), self.other(other, rank)]);
            for axis in 0..2 {
                min[axis] = min[axis].min(payout[axis]);
                max[axis] = max[axis].max(payout[axis]);
                sums[axis] = (sums[axis] + payout[axis]).next_up();
            }
            sums[2] = (sums[2] + score).next_up();
        }
        let mut mean = sums.map(|v| (v / 120.0).next_up());
        for axis in 0..2 {
            mean[axis] = if min[axis] == max[axis] { max[axis] }
                else { (mean[axis] * (1.0 + 256.0 * f64::EPSILON)).next_up().min(max[axis]) };
        }
        Some(mean)
    }
    fn event_settlement_rank(&mut self, team: &Team, power: i32) -> Result<Option<[f64; 3]>, String> {
        if self.tie != 0.0 || self.certify_rank { return Ok(None); }
        let Some(scores) = self.replay_reward_scores(team, power)? else { return Ok(None); };
        let bonus = self.team_bonus(team);
        let other = self.other_bonus(team);
        let payout = |rank| [self.value(bonus, rank), self.other(other, rank)];
        let min = self.rank(scores.min);
        if min == self.rank(scores.max) {
            let [primary, secondary] = payout(min);
            return Ok(Some([primary, secondary, scores.mean]));
        }
        // Keep the same addition order and clamping as exact settlement.
        let mut payouts = [None; 8];
        let mut sums = [0.0; 2];
        let mut low = [f64::INFINITY; 2];
        let mut high = [f64::NEG_INFINITY; 2];
        for &score in &scores.scores {
            let rank = self.rank(score);
            let row = payouts.get_mut(rank as usize).map_or_else(|| payout(rank), |entry| {
                *entry.get_or_insert_with(|| payout(rank))
            });
            for index in 0..2 {
                sums[index] += row[index];
                low[index] = low[index].min(row[index]);
                high[index] = high[index].max(row[index]);
            }
        }
        let mean = |index: usize| (sums[index] / scores.scores.len() as f64).clamp(low[index], high[index]);
        Ok(Some([mean(0), mean(1), scores.mean]))
    }
    fn event_primary_upper(&mut self, team: &Team, power: i32) -> Result<Option<f64>, String> {
        Ok(self.event_settlement_rank(team, power)?.map(|rank| rank[0]))
    }

    fn exact(&mut self, team: &Team, power: f64, _slots: &[f64]) -> Result<Exact, String> {
        let bonus = self.team_bonus(team);
        let other = self.other_bonus(team);
        let certificate = if self.certify_rank {
            self.core.as_mut().map(|core| core.order_bounds(team, power as i32 as f64))
                .and_then(|(lows, highs)| {
                    let mut ranks = Vec::with_capacity(lows.len());
                    let (mut minimum, mut maximum) = (f64::INFINITY, f64::NEG_INFINITY);
                    for (low, high) in lows.into_iter().zip(highs) {
                        let high = high.min(self.score_cap);
                        if !low.is_finite() || !high.is_finite() || low > high || self.rank(low) != self.rank(high) {
                            return None;
                        }
                        ranks.push(self.rank(low));
                        minimum = minimum.min(low);
                        maximum = maximum.max(high);
                    }
                    Some((ranks, minimum, maximum))
                })
        } else { None };
        let Some(core) = &mut self.core else {
            let rank = self.route.skip_rank;
            let mean = self.value(bonus, rank);
            let direct = self.direct(bonus, rank);
            let other_mean = self.other(other, rank);
            return Ok(Exact {
                key: mean + self.tie * other_mean,
                detail: json!({"mean":mean,"bonus":bonus,"directMean":direct,"otherMean":other_mean,"directMin":direct,"directMax":direct,"challengePoints":self.route.cp(rank)}),
            });
        };
        #[cfg(debug_assertions)]
        if let Some((ranks, low, high)) = &certificate {
            let scores = core.evaluate(team, power as i32)?;
            debug_assert!(scores.scores.iter().zip(ranks).all(|(&score, &rank)| *low <= score && score <= *high
                && chart::score_rank(self.chart.as_ref().unwrap(), score) == rank),
                "ordinary reward rank certificate");
        }
        let scores = if certificate.is_none() { Some(core.evaluate(team, power as i32)?) } else { None };
        let order_ranks = certificate.as_ref().map(|value| value.0.clone()).unwrap_or_else(|| {
            scores.as_ref().unwrap().scores.iter().map(|&score| self.rank(score)).collect()
        });
        let mut per_order = Vec::with_capacity(order_ranks.len());
        let mut payouts = BTreeMap::new();
        let (mut total, mut cp, mut reward_sum, mut direct_min, mut direct_max, mut other_sum) =
            (0.0, 0.0, 0.0, f64::INFINITY, f64::NEG_INFINITY, 0.0);
        let mut other_min = f64::INFINITY;
        let mut other_max = f64::NEG_INFINITY;
        let mut key_min = f64::INFINITY;
        let mut key_max = f64::NEG_INFINITY;
        // The payout is constant for a rank within this team. Accumulate in
        // order so weighted non-integer rewards keep the original rounding.
        for &rank in &order_ranks {
            let entry = payouts.entry(rank).or_insert_with(|| {
                (
                    0,
                    self.value(bonus, rank),
                    self.route.cp(rank),
                    self.direct(bonus, rank),
                    self.other(other, rank),
                )
            });
            entry.0 += 1;
            let (_, value, challenge, reward, other) = *entry;
            per_order.push(value);
            total += value;
            cp += challenge;
            reward_sum += reward;
            direct_min = direct_min.min(reward);
            direct_max = direct_max.max(reward);
            other_sum += other;
            other_min = other_min.min(other);
            other_max = other_max.max(other);
            let key = value + self.tie * other;
            key_min = key_min.min(key);
            key_max = key_max.max(key);
        }
        // Each rank's payout lets a reader price strategies that keep only some ranks, such as restarting below one.
        let rank_payouts: BTreeMap<_, _> = payouts.iter().map(|(&rank, payout)| (rank, [payout.3, payout.4, payout.2])).collect();
        let ranks: BTreeMap<_, _> = payouts.into_iter().map(|(rank, payout)| (rank, payout.0)).collect();
        let count = order_ranks.len() as f64;
        let mean = (total / count).clamp(
            per_order.iter().copied().fold(f64::INFINITY, f64::min),
            per_order.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        let other_mean = (other_sum / count).clamp(other_min, other_max);
        let mut detail = json!({"scores":scores.as_deref(),"perOrder":per_order,"mean":mean,"bonus":bonus,"ranks":ranks,"rewardSum":reward_sum,"comparisonSum":total,"directMin":direct_min,"directMax":direct_max,"directMean":reward_sum/count,"otherMean":other_mean,"challengePoints":cp/count,"rankPayouts":rank_payouts});
        if let Some((_, low, high)) = certificate {
            detail["pendingScores"] = json!(true);
            detail["rankCertificate"] = json!({"ranks":detail["ranks"],"orders":order_ranks.len(),"scoreLow":low,"scoreHigh":high});
        }
        Ok(Exact {
            key: (mean + self.tie * other_mean).clamp(key_min, key_max),
            detail,
        })
    }
}

/// Refine an exact primary-reward group by the other reward, then mean score.
pub struct ScoreTie {
    pub event: EventObjective,
    pub mean: crate::objectives::LiveObjective,
    pub target: f64,
    pub excluded: Vec<Vec<usize>>,
    pub rank_other: bool,
    pub allow_dominance: bool,
    pub other_target: Option<f64>,
    other_suffix: [f64; 6],
    member_suffix: Vec<Vec<f64>>,
    other_snaps: f64,
    other_ordered: Vec<i32>,
    other_order: Vec<i32>,
    other_allowed: Vec<bool>,
    prepared_options: Vec<Vec<i32>>,
    floor: Option<Option<f64>>,
    reward_targets: Option<Vec<JointTarget>>,
    mean_targets: Option<Vec<JointTarget>>,
}
impl ScoreTie {
    pub fn new(
        mut event: EventObjective,
        mean: crate::objectives::LiveObjective,
        target: f64,
        teams: &[Team],
    ) -> Self {
        let excluded = teams
            .iter()
            .map(|t| {
                let mut key = t.members.clone();
                key.sort_unstable();
                key
            })
            .collect();
        let other_snaps = top_five(event.other_snap.iter().copied());
        let mut other_order: Vec<_> = (0..event.other_snap.len()).map(|i| i as i32).collect();
        other_order.sort_by(|&a, &b| event.other_snap(b).total_cmp(&event.other_snap(a)));
        let other_allowed = vec![false; event.other_snap.len()];
        let reward_targets = event.joint_targets(target);
        let mean_targets = event.mean_targets(target);
        Self {
            event,
            mean,
            target,
            excluded,
            rank_other: false,
            allow_dominance: false,
            other_target: None,
            other_suffix: [0.0; 6],
            member_suffix: Vec::new(),
            other_snaps,
            other_ordered: Vec::new(),
            other_order,
            other_allowed,
            prepared_options: Vec::new(),
            floor: None,
            reward_targets,
            mean_targets,
        }
    }
    fn other_upper(&mut self, t: Totals, bonus: f64) -> f64 {
        let score = self.mean.core.score_high(t).min(self.event.score_cap);
        if self.rank_other {
            let rank=self.event.rank_bound(score);
            if self.event.nonmonotone() {(2..=rank).map(|grade|self.event.other_upper(bonus,grade)).fold(0.0,f64::max)}
            else {self.event.other(bonus,rank)}
        } else {
            self.event.other_mean_bound(bonus, score)
        }
    }
    fn ranked_upper(&mut self, t: Totals, bonus: f64) -> f64 {
        if (if self.rank_other {
            &self.reward_targets
        } else {
            &self.mean_targets
        })
        .as_ref()
        .is_some_and(|targets| {
            let product = t.power * (self.mean.core.high.total + t.skill);
            !targets
                .iter()
                .any(|target| t.bonus >= target.bonus && product >= target.product)
        }) {
            return f64::NEG_INFINITY;
        }
        let upper = self.other_upper(t, bonus);
        if self.other_target.is_some_and(|target| upper < target) {
            f64::NEG_INFINITY
        } else if self.rank_other {
            upper
        } else {
            self.mean.bound(t)
        }
    }
    fn eligible(&self, team: &Team) -> bool {
        !self.excludes(&team.members)
    }
    fn excludes(&self, members: &[usize]) -> bool {
        if self.excluded.is_empty() {
            return false;
        }
        let mut key = [0; 5];
        let key = &mut key[..members.len()];
        key.copy_from_slice(members);
        key.sort_unstable();
        self.excluded.iter().any(|team| team[..] == key[..])
    }
    fn event_totals(&mut self, team: &Team, t: Totals) -> Totals {
        let (mut low, mut high) = (0.0, 0.0);
        for (slot, &member) in team.members.iter().enumerate() {
            let (a, b) = self.event.skill(member, team.snaps[slot]);
            low += a;
            high += b;
        }
        Totals {
            skill: high,
            skill_low: low,
            ..t
        }
    }
}
impl Objective for ScoreTie {
    fn exchange_snap_equivalent(&mut self, member: usize, a: i32, b: i32) -> bool {
        !self.mean.core.unbounded && self.mean.core.shape(member, a) == self.mean.core.shape(member, b)
    }
    fn conditional_snap_dominance(&self) -> bool {
        true
    }
    fn canonical_leader(&self) -> bool {
        self.event.canonical_leader()
    }
    fn numeric_member_dominance(&mut self, better: usize, worse: usize, power_delta: f64) -> bool {
        self.excluded.is_empty()
            && self
                .event
                .numeric_member_dominance(better, worse, power_delta)
    }
    fn needs_power_cap(&self) -> bool {
        self.event.needs_power_cap()
    }
    fn prepare_dominance(&mut self, power_cap: f64) {
        self.event.prepare_dominance(power_cap);
    }
    fn numeric_snap_dominance(
        &mut self,
        member: usize,
        better: i32,
        worse: i32,
        power_delta: f64,
    ) -> bool {
        self.event
            .numeric_snap_dominance(member, better, worse, power_delta)
    }

    fn preserve_snap_options(&self) -> bool {
        !self.allow_dominance || self.event.nonmonotone()
    }
    fn snap_dominance(&mut self, member: usize, snap: i32) -> Vec<f64> {
        let shape = self.mean.core.shape(member, snap) as f64;
        vec![self.event.other_snap(snap), shape, -shape]
    }
    fn skill(&mut self, m: usize, s: i32) -> (f64, f64) {
        if self.rank_other {
            self.event.skill(m, s)
        } else {
            self.mean.skill(m, s)
        }
    }
    fn member_bonus(&self, m: usize) -> f64 {
        self.event.member_bonus(m)
    }
    fn snap_bonus(&self, s: usize) -> f64 {
        self.event.snap_bonus(s)
    }
    fn bound(&mut self, t: Totals) -> f64 {
        self.ranked_upper(t, self.event.max_other)
    }
    fn prepare_power(&mut self, snapshots: Arc<Vec<f64>>, width: usize) {
        self.event.prepare_power(snapshots, width);
    }
    fn prepare_assignment_power(&mut self, power: f64) {
        self.event.prepare_assignment_power(power);
    }
    fn prepare_members(&mut self, characters: &[Vec<usize>]) {
        self.event.prepare_profile_members(characters);
        self.member_suffix = crate::search::suffix_tops(
            &characters
                .iter()
                .map(|members| {
                    members
                        .iter()
                        .map(|&m| self.event.other_member[m])
                        .fold(f64::NEG_INFINITY, f64::max)
                })
                .collect::<Vec<_>>(),
        );
    }
    fn member_bound_at(
        &mut self,
        members: &[usize],
        t: Totals,
        left: usize,
        from: usize,
        _limit: f64,
    ) -> Option<f64> {
        if self
            .bonus_floor(f64::NEG_INFINITY)
            .is_some_and(|floor| t.bonus < floor - 1e-6)
        {
            return Some(f64::NEG_INFINITY);
        }
        let bonus = members
            .iter()
            .map(|&m| self.event.other_member[m])
            .sum::<f64>()
            + self.member_suffix[from][left]
            + self.other_snaps;
        if let Some((primary, other)) = self.event.member_projection(members, t, from, bonus) {
            if primary < self.target || self.other_target.is_some_and(|target| other < target) {
                return Some(f64::NEG_INFINITY);
            }
            if self.rank_other {
                return Some(other);
            }
        }
        Some(self.ranked_upper(t, bonus))
    }
    fn product_base(&self) -> Option<f64> {
        self.mean.product_base()
    }
    fn joint_targets(&mut self, limit: f64) -> Option<Vec<JointTarget>> {
        if self.rank_other {
            self.reward_targets.clone()
        } else {
            let score = (limit.max(0.0) * self.mean.core.input.converted_count as f64
                / (1.0 + RELATIVE_ERROR))
                .next_down()
                .max(0.0);
            self.mean_targets.as_ref().map(|targets| {
                targets
                    .iter()
                    .map(|t| JointTarget {
                        bonus: t.bonus,
                        product: t.product.max(score),
                    })
                    .collect()
            })
        }
    }
    fn bonus_floor(&mut self, _limit: f64) -> Option<f64> {
        let target = self.target;
        let event = &mut self.event;
        *self.floor.get_or_insert_with(|| {
            event.joint_targets(target).map(|targets| {
                targets
                    .iter()
                    .map(|t| t.bonus)
                    .fold(f64::INFINITY, f64::min)
            })
        })
    }
    fn prepare_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        self.event.prepare_assignment(members, options);
        if self.prepared_options != options {
            self.other_allowed.fill(false);
            for &s in options.iter().flatten() {
                if s >= 0 {
                    self.other_allowed[s as usize] = true;
                }
            }
            self.other_ordered.clear();
            self.other_ordered.extend(
                self.other_order
                    .iter()
                    .copied()
                    .filter(|&s| self.other_allowed[s as usize]),
            );
            self.other_suffix = [0.0; 6];
            for slot in (0..5).rev() {
                self.other_suffix[slot] = self.other_suffix[slot + 1]
                    + options[slot]
                        .iter()
                        .map(|&s| self.event.other_snap(s))
                        .fold(f64::NEG_INFINITY, f64::max);
            }
            self.prepared_options = options.to_vec();
        }
    }
    fn assignment_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
    ) -> Option<f64> {
        if self.excludes(members) {
            return Some(f64::NEG_INFINITY);
        }
        let bound = if self.rank_other {
            self.event
                .assignment_bound(members, t, assigned, from)
                .unwrap_or_else(|| self.event.bound(t))
        } else {
            f64::INFINITY
        };
        let distinct = self
            .other_ordered
            .iter()
            .filter(|s| !assigned[..from].contains(s))
            .take(5 - from)
            .map(|&s| self.event.other_snap(s))
            .sum::<f64>();
        let bonus = members
            .iter()
            .map(|&m| self.event.other_member[m])
            .sum::<f64>()
            + assigned
                .iter()
                .take(from)
                .map(|&s| self.event.other_snap(s))
                .sum::<f64>()
            + self.other_suffix[from].min(distinct);
        Some(if bound < self.target {
            f64::NEG_INFINITY
        } else {
            self.ranked_upper(t, bonus)
        })
    }
    fn assignment_order_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
        limit: f64,
    ) -> Option<f64> {
        let distinct = self
            .other_ordered
            .iter()
            .filter(|s| !assigned[..from].contains(s))
            .take(5 - from)
            .map(|&s| self.event.other_snap(s))
            .sum::<f64>();
        let bonus = members
            .iter()
            .map(|&m| self.event.other_member[m])
            .sum::<f64>()
            + assigned[..from]
                .iter()
                .map(|&s| self.event.other_snap(s))
                .sum::<f64>()
            + self.other_suffix[from].min(distinct);
        let (primary, other) = self.event.projection(members, assigned, from, t, bonus)?;
        let upper =
            if primary < self.target || self.other_target.is_some_and(|target| other < target) {
                f64::NEG_INFINITY
            } else if self.rank_other {
                other
            } else {
                self.mean.bound(t)
            };
        if upper <= limit {
            return Some(upper);
        }
        if let Some((primary, other, mean)) = self
            .event
            .paired_projection(members, assigned, from, t, bonus)
        {
            if primary < self.target || self.other_target.is_some_and(|target| other < target) {
                return Some(f64::NEG_INFINITY);
            }
            return Some(upper.min(if self.rank_other { other } else { mean }));
        }
        Some(upper)
    }
    fn leaf_bound(&mut self, team: &Team, t: Totals) -> Option<f64> {
        if !self.eligible(team) {
            return Some(f64::NEG_INFINITY);
        }
        let totals = self.event_totals(team, t);
        let bound = self
            .event
            .leaf_bound(team, totals)
            .unwrap_or_else(|| self.event.bound(totals));
        Some(if bound < self.target {
            f64::NEG_INFINITY
        } else {
            self.ranked_upper(t, self.event.other_bonus(team))
        })
    }
    fn interval(&mut self, team: &Team, t: Totals) -> (f64, f64) {
        if !self.eligible(team) {
            return (f64::NEG_INFINITY, f64::NEG_INFINITY);
        }
        let totals = self.event_totals(team, t);
        let (low, high) = self.event.interval(team, totals);
        if high < self.target || low > self.target {
            return (f64::NEG_INFINITY, f64::NEG_INFINITY);
        }
        let bonus = self.event.other_bonus(team);
        let (lows, highs) = self
            .event
            .core
            .as_mut()
            .unwrap()
            .order_bounds(team, t.power);
        let (other_low, other_high) = if self.event.nonmonotone() {
            let (low,high)=lows.iter().zip(&highs).fold((0.0_f64,0.0_f64),|(low,high),(&a,&b)|{
                let values:Vec<_>=(self.event.rank(a)..=self.event.rank_bound(b)).map(|rank|self.event.other(bonus,rank)).collect();
                ((low+values.iter().copied().fold(f64::INFINITY,f64::min)).next_down(),
                 (high+values.iter().copied().fold(f64::NEG_INFINITY,f64::max)).next_up())
            });
            ((low/120.0).next_down(),(high/120.0).next_up())
        } else {
            (lows.iter().map(|&v|self.event.other(bonus,self.event.rank(v))).sum::<f64>()/120.0,
             highs.iter().map(|&v|self.event.other(bonus,self.event.rank_bound(v))).sum::<f64>()/120.0)
        };
        if self
            .other_target
            .is_some_and(|target| other_low > target || other_high < target)
        {
            return (f64::NEG_INFINITY, f64::NEG_INFINITY);
        }
        if self.rank_other {
            return (
                if low == self.target && high == self.target {
                    other_low
                } else {
                    f64::NEG_INFINITY
                },
                other_high,
            );
        }
        let (a, b) = self.mean.interval(team, t);
        (
            if low == self.target
                && high == self.target
                && self
                    .other_target
                    .is_none_or(|target| other_low == target && other_high == target)
            {
                a
            } else {
                f64::NEG_INFINITY
            },
            b,
        )
    }
    fn exact(&mut self, team: &Team, power: f64, slots: &[f64]) -> Result<Exact, String> {
        let mut result = self.event.exact(team, power, slots)?;
        result.detail["signedRewardTie"] = serde_json::json!(true);
        let other = crate::master::number(&result.detail["otherMean"], 0.0);
        let key = if self.eligible(team)
            && result.key == self.target
            && self.other_target.is_none_or(|target| target == other)
        {
            if self.rank_other {
                other
            } else {
                crate::master::number(&result.detail["scores"]["mean"], 0.0)
            }
        } else {
            f64::NEG_INFINITY
        };
        Ok(Exact {
            key,
            detail: result.detail,
        })
    }
}

pub struct SkipTie {
    pub event: EventObjective,
    pub target: f64,
}
impl Objective for SkipTie {
    fn canonical_leader(&self) -> bool {
        true
    }
    fn preserve_snap_options(&self) -> bool {
        true
    }
    fn skill(&mut self, m: usize, s: i32) -> (f64, f64) {
        let bonus = self.event.other_member[m] + self.event.other_snap(s);
        (bonus, bonus)
    }
    fn member_bonus(&self, m: usize) -> f64 {
        self.event.member_bonus[m]
    }
    fn snap_bonus(&self, s: usize) -> f64 {
        self.event.snap_bonus[s]
    }
    fn bound(&mut self, t: Totals) -> f64 {
        let rank = self.event.route.skip_rank;
        if self.event.reward_bound(t.bonus, rank) < self.target {
            f64::NEG_INFINITY
        } else {
            self.event.other_upper(t.skill, rank)
        }
    }
    fn interval(&mut self, team: &Team, t: Totals) -> (f64, f64) {
        let rank = self.event.route.skip_rank;
        let primary = self.event.value(t.bonus, rank)
            + self.event.tie * self.event.other(t.skill, rank);
        let key = if primary == self.target {
            self.event
                .other(self.event.other_bonus(team), rank)
        } else {
            f64::NEG_INFINITY
        };
        (key, key)
    }
    fn exact(&mut self, team: &Team, power: f64, slots: &[f64]) -> Result<Exact, String> {
        let mut result = self.event.exact(team, power, slots)?;
        result.detail["signedRewardTie"] = serde_json::json!(true);
        result.key = if result.key == self.target {
            crate::master::number(&result.detail["otherMean"], 0.0)
        } else {
            f64::NEG_INFINITY
        };
        Ok(result)
    }
}

pub struct BonusSurrogate {
    pub members: Vec<f64>,
    pub snaps: Vec<f64>,
    pub weight: f64,
}
impl Objective for BonusSurrogate {
    fn exchange_snap_equivalent(&mut self, _member: usize, _a: i32, _b: i32) -> bool {
        true
    }
    fn conditional_snap_dominance(&self) -> bool {
        true
    }
    fn canonical_leader(&self) -> bool {
        true
    }
    fn linear_assignment(&self) -> Option<(f64, f64, f64)> {
        Some((1.0, 0.0, self.weight))
    }
    fn skill(&mut self, _m: usize, _s: i32) -> (f64, f64) {
        (0.0, 0.0)
    }
    fn member_bonus(&self, m: usize) -> f64 {
        self.members[m]
    }
    fn snap_bonus(&self, s: usize) -> f64 {
        self.snaps[s]
    }
    fn bound(&mut self, t: Totals) -> f64 {
        t.bonus * self.weight + t.power
    }
    fn interval(&mut self, _team: &Team, t: Totals) -> (f64, f64) {
        let key = self.bound(t);
        (key, key)
    }
    fn exact(&mut self, team: &Team, power: f64, _slots: &[f64]) -> Result<Exact, String> {
        let bonus = team.members.iter().map(|&m| self.members[m]).sum::<f64>()
            + team
                .snaps
                .iter()
                .filter(|&&s| s >= 0)
                .map(|&s| self.snaps[s as usize])
                .sum::<f64>();
        Ok(Exact {
            key: bonus * self.weight + power,
            detail: Value::Null,
        })
    }
}
pub struct ChallengePoints {
    pub mean: crate::objectives::LiveObjective,
    pub chart: Chart,
    pub route: Route,
    curve: Option<RewardCurve>,
}
impl ChallengePoints {
    pub fn new(mean: crate::objectives::LiveObjective, chart: Chart, route: Route) -> Self {
        let curve = RewardCurve::new(
            std::iter::once((2, 0))
                .chain(
                    chart
                        .ranks
                        .iter()
                        .filter(|r| r.rank > 2)
                        .map(|r| (r.rank, r.required)),
                )
                .map(|(rank, score)| {
                    (
                        score,
                        *route.challenge_points.get(&rank).unwrap_or(&0) as f64 * route.rate,
                    )
                })
                .collect(),
        );
        Self {
            mean,
            chart,
            route,
            curve,
        }
    }
    fn value(&self, score: f64) -> f64 {
        *self
            .route
            .challenge_points
            .get(&chart::score_rank(&self.chart, score))
            .unwrap_or(&0) as f64
            * self.route.rate
    }
}
impl Objective for ChallengePoints {
    fn exchange_snap_equivalent(&mut self, member: usize, a: i32, b: i32) -> bool {
        self.mean.exchange_snap_equivalent(member, a, b)
    }
    fn needs_power_cap(&self) -> bool {
        self.mean.needs_power_cap()
    }
    fn prepare_dominance(&mut self, power: f64) {
        self.mean.prepare_dominance(power);
    }
    fn numeric_snap_dominance(&mut self, m: usize, a: i32, b: i32, power: f64) -> bool {
        self.mean.numeric_snap_dominance(m, a, b, power)
    }
    fn numeric_member_dominance(&mut self, a: usize, b: usize, power: f64) -> bool {
        self.mean.numeric_member_dominance(a, b, power)
    }
    fn snap_dominance(&mut self, m: usize, s: i32) -> Vec<f64> {
        self.mean.snap_dominance(m, s)
    }

    fn preserve_snap_options(&self) -> bool {
        self.mean.preserve_snap_options()
    }
    fn conditional_snap_dominance(&self) -> bool {
        self.mean.conditional_snap_dominance()
    }
    fn canonical_leader(&self) -> bool {
        self.mean.canonical_leader()
    }
    fn skill(&mut self, m: usize, s: i32) -> (f64, f64) {
        self.mean.skill(m, s)
    }
    fn bound(&mut self, t: Totals) -> f64 {
        let score = self.mean.bound(t);
        self.curve
            .as_ref()
            .map_or(f64::INFINITY, |curve| curve.upper(score))
            + score / 68719476736.0
    }
    fn interval(&mut self, team: &Team, t: Totals) -> (f64, f64) {
        let (lows, highs) = self.mean.core.order_bounds(team, t.power);
        let count = lows.len() as f64;
        (
            lows.iter().map(|&s| self.value(s)).sum::<f64>() / count
                + lows.iter().sum::<f64>() / count / 68719476736.0,
            highs.iter().map(|&s| self.value(s)).sum::<f64>() / count
                + highs.iter().sum::<f64>() / count / 68719476736.0,
        )
    }
    fn exact(&mut self, team: &Team, power: f64, slots: &[f64]) -> Result<Exact, String> {
        let result = self.mean.exact(team, power, slots)?;
        let scores = &result.detail["scores"];
        let per_order: Vec<_> = crate::master::rows(&scores["scores"])
            .into_iter()
            .map(|s| self.value(crate::master::number(s, 0.0)))
            .collect();
        let mean = per_order.iter().sum::<f64>() / per_order.len() as f64;
        Ok(Exact {
            key: mean + crate::master::number(&scores["mean"], 0.0) / 68719476736.0,
            detail: json!({"scores":scores,"perOrder":per_order,"mean":mean,"bonus":0,"challengePoints":mean}),
        })
    }
}
