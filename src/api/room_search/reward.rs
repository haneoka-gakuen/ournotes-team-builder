use crate::{
    chart::battle_room_total,
    event::{Route, RouteKind},
    master::{Master, Song},
    power::{member_event_percent, snap_event_percent, Member, Snap},
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EventRoom {
    pub event_id: i32,
    pub boost: i32,
}

pub(super) type Units = [i128; 3];

pub(super) struct Payouts {
    by_rank: Vec<Units>,
    bonus: [f64; 2],
}

impl Payouts {
    pub(super) fn new(route: &Route, members: &[Member], snaps: &[Option<Snap>]) -> Self {
        let bonus = [0, 1].map(|kind| {
            members
                .iter()
                .map(|m| f64::from(member_event_percent(&route.effects, m, kind)))
                .chain(snaps.iter().flatten().map(|s| {
                    f64::from(snap_event_percent(&route.effects, s, kind))
                }))
                .sum::<f64>()
        });
        Self {
            bonus,
            by_rank: (2..=7)
                .map(|rank| route.reward_units(bonus[0], bonus[1], rank))
                .collect(),
        }
    }

    pub(super) fn units(&self, rank: usize) -> Units {
        self.by_rank[rank - 2]
    }

    pub(super) fn max(&self, axis: usize) -> i128 {
        self.by_rank.iter().map(|r| r[axis]).max().unwrap()
    }

    pub(super) fn summary(&self, sum: &Units, samples: usize) -> Value {
        let mean = |axis: usize| sum[axis] as f64 / (10_000.0 * samples as f64);
        json!({
            "points":mean(0), "cp":mean(1), "badges":mean(2),
            "pointsBonus":self.bonus[0] / 100.0, "badgeBonus":self.bonus[1] / 100.0
        })
    }
}

impl EventRoom {
    pub(crate) fn route(self, master: &Master, seat: &Value) -> Result<Route, String> {
        let boost = match seat.get("boost") {
            None => self.boost,
            Some(v) => v.as_i64().and_then(|n| i32::try_from(n).ok())
                .ok_or("invalid room LIVE BOOST")?,
        };
        Route::new(master, self.event_id, RouteKind::Live, boost)
    }

    pub(crate) fn grade_lines(master: &Master, song: &Song, seats: usize)
        -> Result<Vec<(usize, i64)>, String>
    {
        let mut ranks = master.score_ranks.get(&song.rank_group).cloned()
            .ok_or("missing battle grades")?;
        ranks.sort_by_key(|row| row.required);
        let lines: Vec<_> = ranks.iter().filter(|r| r.rank == 2 || r.battle_required > 0)
            .map(|r| (r.rank as usize, battle_room_total(r.battle_required, seats as u64)))
            .collect();
        if lines.iter().map(|&(rank, _)| rank).ne(2..=7) {
            return Err("missing battle grades".into());
        }
        Ok(lines)
    }

    pub(super) fn rank(lines: &[(usize, i64)], total: i64) -> usize {
        lines.iter().take_while(|(_, line)| *line <= total)
            .last().map_or(2, |&(rank, _)| rank)
    }
}
