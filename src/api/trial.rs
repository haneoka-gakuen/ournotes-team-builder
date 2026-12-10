//! Trial Goals rank teams by the share of complete replays meeting the selected rule.
use super::{constraints, gekiso_ranks, search_box, Engine};
use crate::full::{conditions::Performer, play::Accuracy};
use crate::objectives::LiveCore;
use crate::power::{self, Member, Snap};
use crate::search::{self, Evaluation, Exact, Objective, Team, Totals};
use crate::{chart, gekiso, live, master::Master};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    Score,
    Life,
    Judgement,
    Combo,
    GekisoScore,
    Just,
    GekisoCombo,
    Luck,
}

impl Kind {
    fn gekiso(self) -> bool {
        matches!(self, Self::GekisoScore | Self::Just | Self::GekisoCombo | Self::Luck)
    }

    fn mission(self) -> Option<i32> {
        match self {
            Self::GekisoCombo => Some(1),
            Self::Luck => Some(2),
            Self::Just => Some(3),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Rule {
    kind: Kind,
    target: u32,
    #[serde(default)]
    judgement: usize,
    #[serde(default)]
    full_combo: bool,
}

impl Rule {
    fn passes_live(self, score: f64, life: f64, grades: &[usize]) -> bool {
        match self.kind {
            Kind::Score => score >= f64::from(self.target),
            Kind::Life => life >= f64::from(self.target),
            Kind::Judgement => {
                grades.iter().filter(|&&grade| grade <= self.judgement).count() <= self.target as usize
            }
            Kind::Combo if self.full_combo => grades.iter().all(|&grade| grade > 2),
            Kind::Combo => {
                let mut combo = 0;
                let mut best = 0;
                for &grade in grades {
                    combo = if grade > 2 { combo + 1 } else { 0 };
                    best = best.max(combo);
                }
                best >= self.target
            }
            _ => false,
        }
    }
}

enum Replay {
    Live(Box<LiveCore>),
    Gekiso(Box<gekiso::Chart>, u32),
}

struct TrialObjective<'a> {
    master: &'a Master,
    members: &'a [Member],
    snaps: &'a [Snap],
    replay: Replay,
    rule: Rule,
    deadline: f64,
    now: &'a dyn Fn() -> f64,
    generation: u64,
}

impl TrialObjective<'_> {
    fn replay(&mut self, team: &Team, power: i32) -> Result<Option<(live::Scores, u64, u64)>, String> {
        let deadline = self.deadline;
        let now = self.now;
        let generation = self.generation;
        let stopped = || now() >= deadline || crate::cancellation_generation() != generation;
        let rule = self.rule;
        match &mut self.replay {
            Replay::Live(core) => {
                core.input.power = power;
                core.input.slots = team.members.iter().zip(&team.snaps)
                    .map(|(&member, &snap)| core.slot(member, snap).clone())
                    .collect();
                Ok(live::trial_scores(&core.input, |score, life, grades| rule.passes_live(score, life, grades), stopped)
                    .map(|(scores, passed)| (scores, passed as u64, 120)))
            }
            Replay::Gekiso(chart, samples) => {
                let deck: Vec<_> = team.members.iter().zip(&team.snaps)
                    .map(|(&member, &snap)| Performer::from_member(
                        self.master,
                        &self.members[member],
                        self.snaps.get(snap as usize),
                    ))
                    .collect();
                let runs = if gekiso::replay_random(self.master, chart, &deck) { *samples } else { 1 };
                let mut passed = 0;
                let mut scores = vec![0.0; 120];
                for seed in 0..runs {
                    for (order, score) in scores.iter_mut().enumerate() {
                        if stopped() { return Ok(None); }
                        let value = gekiso::replay_order_until(
                            self.master, chart, &deck, power, order, (seed as i32, false), (None, deadline),
                        )?;
                        let Some(value) = value else { return Ok(None) };
                        *score += value.score;
                        let reached = match rule.kind.mission() {
                            Some(kind) => value.missions.iter().zip(&chart.setup.missions)
                                .any(|(&count, &mission)| mission == kind && i64::from(count) >= i64::from(rule.target)),
                            None => value.score >= f64::from(rule.target),
                        };
                        if reached && value.cleared && value.valid { passed += 1; }
                    }
                }
                scores.iter_mut().for_each(|score| *score /= f64::from(runs));
                Ok(Some((live::summarize(power, scores), passed, u64::from(runs) * 120)))
            }
        }
    }

    fn candidate(&mut self, team: &Team, power: f64) -> Result<Option<Exact>, String> {
        Ok(self.replay(team, power as i32)?.map(|(scores, passed, trials)| Exact {
            key: passed as f64 / trials as f64,
            detail: json!({"scores": scores, "trial": {"passed": passed, "attempts": trials}}),
        }))
    }
}

impl Objective for TrialObjective<'_> {
    fn has_team_filter(&self) -> bool { true }
    fn physical_positions(&self) -> bool { self.rule.kind.gekiso() }
    fn preserve_snap_options(&self) -> bool { true }

    fn skill(&mut self, member: usize, snap: i32) -> (f64, f64) {
        let hint = match (&self.rule.kind, &self.replay) {
            (Kind::Life, Replay::Live(core)) => f64::from(core.slot(member, snap).recovery) / 1000.0,
            _ => 0.0,
        };
        (hint, hint)
    }

    fn bound(&mut self, _totals: Totals) -> f64 { 1.0 }
    fn interval(&mut self, _team: &Team, _totals: Totals) -> (f64, f64) { (0.0, 1.0) }
    fn exact(&mut self, team: &Team, power: f64, _slots: &[f64]) -> Result<Exact, String> {
        self.candidate(team, power)?.ok_or("trial-search-interrupted".into())
    }
    fn try_exact(&mut self, team: &Team, power: f64, _slots: &[f64]) -> Result<Option<Exact>, String> {
        self.candidate(team, power)
    }
    fn try_evaluate(
        &mut self, team: &Team, power: f64, _slots: &[f64], _cutoff: search::Cutoff,
    ) -> Result<Option<Evaluation>, String> {
        Ok(self.candidate(team, power)?.map(Evaluation::Exact))
    }
}

impl Engine {
    pub(super) fn search_trial(&self, request: &Value, started: f64, now: &dyn Fn() -> f64) -> Result<Value, String> {
        let rule: Rule = serde_json::from_value(request["trialObjective"].clone()).map_err(|_| "invalid-trial-objective")?;
        let goal = &request["goal"];
        if rule.kind.gekiso() != (goal["kind"] == "gekiso")
            || (matches!(rule.kind, Kind::Judgement) && !(1..=6).contains(&rule.judgement))
        {
            return Err("invalid-trial-objective".into());
        }

        let song = &goal["songs"][0];
        let id = crate::master::int(&song["songId"]);
        let difficulty = crate::master::int(&song["difficulty"]);
        let compiled = self.charts.get(&(id, difficulty)).ok_or("missing-trial-chart")?;
        let cards = search_box(&self.master, request)?;
        crate::progress::keys(&cards.members, &cards.snaps);
        let player = power::player_state(&self.master, &request["player"]);
        let mut challenge = goal["challengeEventId"].as_i64().map(|value| value as i32);
        if rule.kind.gekiso() { challenge = None; }
        let music = power::music_view(&self.master, id, challenge)?;
        let effects = challenge.and_then(|id| self.master.events.get(&id)).map_or(&[][..], |event| event.effects.as_slice());
        let member_pct = |member: &Member| power::member_event_percent(effects, member, 2);
        let snap_pct = |snap: &Snap| power::snap_event_percent(effects, snap, 2);
        let replay = if rule.kind.gekiso() {
            let source = self.sources.get(&(id, difficulty)).ok_or("missing-trial-chart")?;
            let accuracy: Accuracy = serde_json::from_value(goal["accuracy"].clone()).map_err(|_| "invalid-trial-accuracy")?;
            let mut chart = gekiso::Chart::new(&self.master, source, compiled.difficulty.play_level,
                compiled.song.missions.clone(), accuracy, gekiso_ranks(goal))?;
            chart.music_type = music.music_type;
            if rule.kind.mission().is_some_and(|value| !chart.setup.missions.contains(&value)) {
                return Err("trial-section-unavailable".into());
            }
            Replay::Gekiso(Box::new(chart), crate::master::int(&goal["seeds"]).max(1) as u32)
        } else {
            Replay::Live(Box::new(LiveCore::new(
                &self.master, compiled, &cards.members, &cards.snaps, &goal["play"],
            )))
        };
        let deadline = request["deadline"].as_f64().unwrap_or(f64::INFINITY);
        let mut objective = TrialObjective {
            master: &self.master, members: &cards.members, snaps: &cards.snaps,
            replay, rule, deadline, now, generation: crate::cancellation_generation(),
        };
        let k = crate::master::int(&request["k"]).clamp(1, 20) as usize;
        let output = search::search(search::Input {
            master: &self.master, player: &player, members: &cards.members, snaps: &cards.snaps,
            music: Some(&music), objective: &mut objective,
            constraints: constraints(&self.master, &request["constraints"], &cards.members, &cards.snaps),
            k, deadline, now, seeds: Vec::new(), shard: None, owns: None, floor: f64::NEG_INFINITY,
            floor_exclusive: false, streaming: true, disable_snap_dominance: true,
            member_power_percent: Some(&member_pct), snap_power_percent: Some(&snap_pct),
            on_candidate: None, progress: None,
        })?;
        let hits: Vec<_> = output.hits.iter().map(|hit| {
            let scores = &hit.detail["scores"];
            let orders = crate::master::rows(&scores["scores"]);
            let mut sorted: Vec<_> = orders.iter().map(|value| crate::master::number(value, 0.0)).collect();
            sorted.sort_by(f64::total_cmp);
            let mut ranks = BTreeMap::<i32, i32>::new();
            for &score in &sorted {
                let rank = if rule.kind.gekiso() { chart::battle_rank(compiled, score) } else { chart::score_rank(compiled, score) };
                *ranks.entry(rank).or_default() += 1;
            }
            let keys = |order: &Value| live::orders()[crate::master::int(order) as usize]
                .map(|slot| cards.members[hit.team.members[slot]].key.clone());
            json!({
                "song": song, "power": hit.power, "slotPowers": hit.slot_powers, "key": hit.key,
                "members": hit.team.members.iter().map(|&id| &cards.members[id].key).collect::<Vec<_>>(),
                "snaps": hit.team.snaps.iter().map(|&id| cards.snaps.get(id as usize).map(|snap| &snap.key)).collect::<Vec<_>>(),
                "trial": hit.detail["trial"],
                "score": {
                    "mean": scores["mean"], "max": scores["max"], "min": scores["min"],
                    "orders": orders, "ranks": ranks, "median": (sorted[59] + sorted[60]) / 2.0,
                    "bestOrder": keys(&scores["maxOrder"]), "worstOrder": keys(&scores["minOrder"]),
                },
            })
        }).collect();
        let proven = output.proven || output.hits.get(k - 1).is_some_and(|hit| hit.key == 1.0);
        Ok(json!({
            "results": [{"song": song, "hits": hits, "proven": proven,
                "bound": if proven { None } else { output.bound }, "stats": output.stats}],
            "overall": hits, "unknownCards": cards.unknown, "elapsedMs": now() - started,
        }))
    }
}
