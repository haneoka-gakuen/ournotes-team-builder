//! Ordinary master-data effects whose activation changes an all-PERFECT score.
use crate::{
    chart::Chart,
    full::{
        conditions::Performer,
        model::{Model, Params, PreparedNotes},
        play::{self, Accuracy, Play},
    },
    live::{self, FrameClock, Scores, Slot},
    master::Master,
    power::{Member, Snap},
    skills,
};
use std::sync::OnceLock;

fn observes_recovery(master: &Master, slots: &[Slot]) -> bool {
    slots.iter().any(|slot| slot.recovery != 0)
        && slots.iter().flat_map(|slot| &slot.effects).any(|effect| {
            effect.gate.blocks(master.live.life_base)
                != effect.gate.blocks(master.live.life_base * 2.0)
        })
}

pub(crate) fn needs_team_scoring<'a>(
    master: &Master,
    mut snaps: impl Iterator<Item = &'a Snap>,
    slots: &[Slot],
) -> bool {
    observes_recovery(master, slots)
        || snaps.any(|snap| skills::perfect_conversions(master, snap).next().is_some())
}

pub(crate) fn needs_replay<'a>(
    master: &Master,
    mut snaps: impl Iterator<Item = &'a Snap> + Clone,
    slots: &[Slot],
) -> bool {
    observes_recovery(master, slots)
        || snaps
            .clone()
            .any(|snap| skills::perfect_conversions(master, snap).next().is_some())
            && !snaps.all(|snap| skills::only_live_conversion(master, snap))
}

pub(crate) struct Replay {
    master: Master,
    chart: play::Chart,
    notes: PreparedNotes,
    frames: OnceLock<Result<Play, String>>,
    clock: FrameClock,
    music_type: i32,
    note_indices: Vec<Option<usize>>,
}

impl Replay {
    pub(crate) fn for_team(
        master: &Master,
        chart: &Chart,
        input: &live::Input,
        members: &[Member],
        snaps: &[Option<Snap>],
        music_type: i32,
    ) -> Option<(Self, Vec<Performer>)> {
        if input
            .judgements
            .as_ref()
            .is_some_and(|grades| grades.iter().any(|&grade| grade != 5))
            || !needs_replay(master, snaps.iter().flatten(), &input.slots)
        {
            return None;
        }
        let deck = members
            .iter()
            .zip(snaps)
            .map(|(member, snap)| Performer::from_member(master, member, snap.as_ref()))
            .collect();
        Some((Self::new(master, chart, input.clock, music_type), deck))
    }

    pub(crate) fn new(master: &Master, chart: &Chart, clock: FrameClock, music_type: i32) -> Self {
        let full = play::compile_notes(
            master,
            &chart.enumeration,
            &chart.skill_times,
            &chart.fevers,
            chart.difficulty.play_level,
        );
        let mut indices = std::collections::BTreeMap::<_, Vec<_>>::new();
        for (index, &source) in chart.judged_indices.iter().enumerate().rev() {
            let n = &chart.notes[source];
            indices
                .entry((n.time_ms, n.operate_type, n.judgement_type))
                .or_default()
                .push(index);
        }
        let note_indices = full
            .notes
            .iter()
            .map(|n| {
                indices
                    .get_mut(&(n.time_ms, n.op, n.judgement_type))
                    .and_then(Vec::pop)
            })
            .collect();
        let notes = PreparedNotes::new(&full.notes, false);
        Self {
            master: master.clone(),
            chart: full,
            notes,
            frames: OnceLock::new(),
            clock,
            music_type,
            note_indices,
        }
    }

    pub(crate) fn frames(&self, clock: FrameClock) -> Result<Play, String> {
        play::judgement_stream_with_clock(
            &self.master,
            &self.chart,
            None,
            Accuracy::default(),
            clock,
        )
    }

    pub(crate) fn order(
        &self,
        deck: &[Performer],
        power: i32,
        order: &[usize; 5],
        play: &Play,
        mut trace: Option<(&mut [usize], &mut live::Lives)>,
    ) -> Result<f64, String> {
        let params = Params {
            power,
            music_type: self.music_type,
            level: self.chart.level,
            converted: self.chart.converted,
            music_length: self.chart.last_timing + 1000,
            assist: 1.0,
        };
        let generation = crate::cancellation_generation();
        let ordered = order.map(|slot| deck[slot].clone());
        let mut model = Model::with_prepared_notes(
            &self.master,
            &ordered,
            &self.notes,
            &self.chart.events,
            params,
            None,
            (0, false, None),
        )?;
        if trace.is_some() {
            model.live_life = Some(Vec::new());
            model.score.score.replay = Some(Vec::new());
        }
        for (index, (frame, &dt)) in play.frames.iter().zip(&play.dt).enumerate() {
            if index.is_multiple_of(256) {
                crate::input_timing::poll(generation)?;
            }
            model.frame(frame.time_ms, &frame.judged, dt)?;
            if let Some((grades, life)) = &mut trace {
                for command in model.score.score.replay.as_mut().unwrap().drain(..) {
                    if let crate::full::score::ReplayCommand::Note(note) = command {
                        if let Some(index) = self.note_indices[(note.id - 1) as usize] {
                            life.note[index] = f64::from(note.life);
                        }
                    }
                }
                for &(id, grade, _) in model.converted_inputs() {
                    let index =
                        self.note_indices[(id - 1) as usize].ok_or("ordinary-replay-note")?;
                    grades[index] = grade as usize;
                }
            }
        }
        if let Some((_, life)) = trace {
            life.final_life = f64::from(model.life.current);
            let gates = model.live_life.unwrap();
            for &(event, at) in &self.chart.events {
                let value = gates.iter().find(|&&(time, _)| time == at)
                    .map_or(life.final_life, |&(_, value)| f64::from(value));
                life.gate.insert(event, value);
            }
        }
        Ok(f64::from(model.score.score.score))
    }

    pub(crate) fn scores(&self, deck: &[Performer], power: i32) -> Result<Scores, String> {
        let play = self
            .frames
            .get_or_init(|| self.frames(self.clock))
            .as_ref()
            .map_err(Clone::clone)?;
        let mut scores = Vec::with_capacity(120);
        for order in live::orders() {
            scores.push(self.order(deck, power, order, play, None)?);
        }
        Ok(live::summarize(power, scores))
    }
}

pub(crate) struct Pool {
    pub(crate) replay: Replay,
    members: Vec<Member>,
    snaps: Vec<Snap>,
    pub(crate) raw: std::sync::Arc<Vec<Slot>>,
}

impl Pool {
    pub(crate) fn new(
        master: &Master,
        chart: &Chart,
        clock: FrameClock,
        members: &[Member],
        snaps: &[Snap],
        raw: std::sync::Arc<Vec<Slot>>,
    ) -> Self {
        Self {
            replay: Replay::new(master, chart, clock, chart.song.music_type),
            members: members.to_vec(),
            snaps: snaps.to_vec(),
            raw,
        }
    }

    pub(crate) fn deck(
        &self,
        team: &crate::search::Team,
        slots: &[Slot],
    ) -> Option<Vec<Performer>> {
        let pairs = team
            .members
            .iter()
            .zip(&team.snaps)
            .map(|(&member, &snap)| {
                (
                    &self.members[member],
                    usize::try_from(snap).ok().map(|i| &self.snaps[i]),
                )
            });
        needs_replay(
            &self.replay.master,
            pairs.clone().filter_map(|(_, snap)| snap),
            slots,
        )
        .then(|| {
            pairs
                .map(|(member, snap)| Performer::from_member(&self.replay.master, member, snap))
                .collect()
        })
    }
}
