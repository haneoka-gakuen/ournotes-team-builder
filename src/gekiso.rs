//! Gekiso context simulation, nominal lottery expectation and per-order scores.
pub mod room;
pub mod ss_reference;
pub(crate) mod sections;
mod factored;
pub(crate) use factored::{locked_just_positions_equivalent, scored_distribution};
pub(crate) use factored::upper::{OrdinaryUpper, OrdinaryWindow, SampleCeilings, formation_projection, mean_upper as replay_tape_mean_upper};
use crate::{
    chart::Source,
    full::{
        conditions::{performer_matches, Context as CheckContext, Factory, Performer},
        core::{self, Life, Random},
        gekisou,
        model::{LuckRecord, Model, Params, PreparedNotes},
        play::{self, Accuracy, LiveNote, Setup},
        score::{note_factor_mill, Calculator, FactorCommand, Incremental, ReplayCommand},
    },
    live::{self, Scores, Slot},
    luck,
    master::Master,
    num::f,
};
use rustc_hash::FxHashMap as HashMap;
use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
};
#[derive(Clone)]
pub struct MissRule {
    pub value: i32,
    pub chance: f64,
}
#[derive(Clone)]
pub struct Recorded {
    pub input: luck::Input,
    pub curve: luck::Output,
}
pub struct Chart {
    factored:Mutex<factored::Cache>,
    pub music_type: i32,
    pub full: play::Chart,
    pub setup: Setup,
    pub play: play::Play,
    pub accuracy: Accuracy,
    pub notes: Vec<LiveNote>,
    note_indices: Arc<Vec<usize>>,
    grade_mask: u8,
    pub times: Vec<i32>,
    pub note_frac: Vec<f64>,
    pub judgements: Vec<usize>,
    pub range_of: Vec<i32>,
    pub range_percent: Vec<i32>,
    pub luck: bool,
    pub difficulty_factor: f64,
    pub music_length: i32,
    pub combo_factor: Vec<f64>,
    pub judge_frac: [f64; 7],
    pub span: (usize, usize),
    pub(crate) delivery_radius_ms: i32,
    pub(crate) deterministic_ranges: OnceLock<Option<Vec<(i32, i32)>>>,
    pub(crate) factor_operations: OnceLock<usize>,
    sparse_inputs: OnceLock<Vec<usize>>,
    prepared_notes: Arc<OnceLock<PreparedNotes>>,
    replay_layout: OnceLock<ReplayLayout>,
    curves: HashMap<Vec<u64>, Arc<Recorded>>,
    curve_bytes: usize,
    /// Lottery frame streams by their recorded range states: decks almost always share one.
    frame_streams: HashMap<Vec<u64>, (u64, Arc<Vec<luck::Frame>>)>,
    next_stream: u64,
    pub(crate) performer_ids: HashMap<String, u32>,
    pub(crate) performer_json: Vec<String>,
    pub(crate) seeded: HashMap<String, Vec<crate::search::Hit>>,
    pub(crate) contexts: HashMap<(i32, Vec<u32>), crate::gekiso_objective::Cached>,
    pub(crate) context_order: std::collections::VecDeque<(i32, Vec<u32>)>,
    pub(crate) context_bytes: usize,
    /// Cached contexts per shared lottery record (by address), whose bytes count once.
    pub(crate) context_records: HashMap<usize, usize>,
    /// Note weights by deck key, retained in a bounded second-chance cache.
    pub(crate) weights: HashMap<(i32, Vec<u32>), (Arc<crate::gekiso_objective::Weights>, bool)>,
    pub(crate) weight_order: std::collections::VecDeque<((i32, Vec<u32>), usize)>,
    pub(crate) weight_bytes: usize,
}
#[derive(Clone)]
pub struct Nominal {
    pub probabilities: [Vec<f64>; 4],
    pub note_up: Vec<f64>,
    pub rush_up: f64,
    pub rush_factor: f64,
    pub recorded: Arc<Recorded>,
    linear_scores: Arc<OnceLock<Option<NominalLinear>>>,
}
#[derive(Clone)]
pub struct Context {
    pub(crate) life: Option<Arc<Vec<i32>>>,
    pub(crate) live_life: Option<Arc<Vec<i32>>>,
    pub judgement: Arc<Vec<usize>>,
    pub gk: Arc<Vec<f64>>,
    pub up: Vec<f64>,
    pub luck: Arc<Vec<f64>>,
    pub seeds: usize,
    pub(crate) factor_commands: usize,
    pub(crate) factor_peak: f64,
    pub(crate) rush_changes: usize,
    pub(crate) rush_trace: Option<Vec<ReplayCommand>>,
    pub draws: Vec<Arc<Context>>,
    pub nominal: Option<Nominal>,
}
impl Context {
    pub(crate) fn retained_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + 3 * (std::mem::size_of::<Vec<usize>>() + 2 * std::mem::size_of::<usize>())
            + self.judgement.capacity() * std::mem::size_of::<usize>()
            + (self.gk.capacity() + self.up.capacity() + self.luck.capacity()) * 8
            + self.draws.capacity() * std::mem::size_of::<Arc<Context>>();
        if let Some(life)=&self.life {bytes+=life.capacity()*4;}
        if let Some(life)=&self.live_life {bytes+=life.capacity()*4;}
        bytes += self
            .draws
            .iter()
            .map(|draw| draw.retained_bytes())
            .sum::<usize>();
        if let Some(trace) = &self.rush_trace {
            bytes += trace.capacity() * std::mem::size_of::<ReplayCommand>();
            bytes += trace.iter().map(|command| match command { ReplayCommand::Input(notes) => std::mem::size_of_val(notes.as_ref()) + 2 * std::mem::size_of::<usize>(), _ => 0 }).sum::<usize>();
        }
        if let Some(nominal) = &self.nominal {
            bytes += std::mem::size_of::<Nominal>()
                + nominal
                    .probabilities
                    .iter()
                    .map(|p| p.capacity() * 8)
                    .sum::<usize>()
                + nominal.note_up.capacity() * 8
                + (nominal.note_up.len() + 1) * std::mem::size_of::<[f64; 2]>()
                    * nominal_grades(&self.judgement).map_or(7, |grades| grades[1..].iter().filter(|&&value| value).count() + 1);
        }
        bytes
    }
    /// The shared lottery record this context keeps alive: its address and bytes.
    pub(crate) fn shared_record(&self) -> Option<(usize, usize)> {
        self.nominal.as_ref().map(|nominal| {
            let recorded = &nominal.recorded;
            (
                Arc::as_ptr(recorded) as usize,
                recorded.input.retained_bytes()
                    + recorded.curve.curve.len() * 96
                    + recorded.curve.residues.capacity() * 8,
            )
        })
    }
}
pub(crate) fn combo_factors(master: &Master, times: &[i32], judgements: &[usize]) -> Vec<f64> {
    let (mut before, mut pending, mut last) = (0, 0, -1);
    times
        .iter()
        .zip(judgements)
        .map(|(&time, &judgement)| {
            if time != last {
                before = pending;
                last = time;
            }
            let value = master
                .live
                .combo
                .get(&0)
                .into_iter()
                .flatten()
                .take_while(|(required, _)| *required <= before)
                .last()
                .map(|(_, value)| *value)
                .unwrap_or(0.0);
            pending = if judgement <= 2 { 0 } else { pending + 1 };
            f(value.min(1.0) + 1.0)
        })
        .collect()
}

fn grade_bit(grade: i32) -> u8 {
    // The final bit records a grade outside the game's damage table.
    1 << (grade as u32).min(7)
}

impl Chart {
    fn lottery_prefix_frame(&self) -> Option<usize> {
        self.setup.fevers.iter().zip(&self.setup.missions)
            .filter_map(|(&(start, _), &mission)| (mission == 2).then_some(start))
            .min()
            .map(|time| self.play.frames.partition_point(|frame| frame.time_ms < time))
            .filter(|&index| index >= 120)
    }

    pub(crate) fn before_wake(&self, next: usize, wake: i32) -> usize {
        if next == 0 || self.play.frames[next - 1].time_ms < wake { next }
        else { self.play.frames[..next].partition_point(|frame| frame.time_ms < wake) }
    }
    pub(crate) fn idle_until(&self, model: &Model<'_>, current: usize, next: usize) -> usize {
        if next <= current + 1 { return next; }
        self.before_wake(next, model.next_score_frame(self.play.frames[current].time_ms))
    }
    pub(crate) fn sparse_inputs(&self) -> &[usize] {
        self.sparse_inputs.get_or_init(|| {
            let mut required: Vec<_> = self.play.frames.iter().map(|frame| !frame.judged.is_empty()).chain(std::iter::once(true)).collect();
            for time in self.full.events.iter().map(|event| event.1).chain(self.setup.fevers.iter()
                .flat_map(|&(start, end)| [start.saturating_sub(4000), start, end]))
                .chain(std::iter::once(self.music_length))
                .chain(self.play.frames.iter().flat_map(|frame| &frame.judged)
                    .flat_map(|note| {
                        let time = self.full.notes[(note.note_id - 1) as usize].time_ms;
                        [time, time.saturating_add(1)]
                    })) {
                let index = self.play.frames.partition_point(|frame| frame.time_ms < time);
                required[index] = true;
            }
            let mut next = vec![self.play.frames.len(); required.len()];
            let mut after = self.play.frames.len();
            for index in (0..self.play.frames.len()).rev() {
                if required[index] { after = index; }
                next[index] = after;
            }
            next
        })
    }
    pub(crate) fn change_play_judgements(&mut self, grade: impl Fn(i32) -> Option<i32>) {
        let mut mask = 0;
        for note in self.play.frames.iter_mut().flat_map(|frame| &mut frame.judged) {
            if let Some(updated) = grade(note.note_id) {
                note.judgement = updated;
            }
            mask |= grade_bit(note.judgement);
        }
        self.grade_mask = mask;
    }

    pub(crate) fn fixed_life(&self, model: &mut Model<'_>) {
        let damage_free = model.master.live.damage.iter().enumerate().fold(0u8, |mask, (grade, &damage)| {
            mask | if damage == 0.0 { 1 << grade } else { 0 }
        });
        if self.grade_mask & !damage_free == 0 {
            model.fixed_life();
        }
    }
    pub(crate) fn combo<'a>(&'a self, master: &Master, judgements: &[usize]) -> Cow<'a, [f64]> {
        if self
            .judgements
            .iter()
            .zip(judgements)
            .all(|(&a, &b)| (a <= 2) == (b <= 2))
        {
            Cow::Borrowed(&self.combo_factor)
        } else {
            Cow::Owned(combo_factors(master, &self.times, judgements))
        }
    }

    pub fn new(
        master: &Master,
        source: &Source,
        level: f64,
        missions: Vec<i32>,
        accuracy: Accuracy,
        ranks: Vec<i32>,
    ) -> Result<Self, String> {
        let full = play::compile(master, source, level)?;
        Self::from_full(master, full, missions, accuracy, ranks)
    }
    pub(crate) fn all_just(&self, master: &Master) -> Result<Self, String> {
        let mut chart = Self::from_full(
            master,
            self.full.clone(),
            self.setup.missions.clone(),
            Accuracy {
                just: 1.0,
                ..Accuracy::default()
            },
            self.setup.ranks.clone(),
        )?;
        chart.music_type = self.music_type;
        chart.prepared_notes = Arc::clone(&self.prepared_notes);
        chart.delivery_radius_ms = chart.delivery_radius_ms.max(self.delivery_radius_ms);
        Ok(chart)
    }
    fn from_full(
        master: &Master,
        full: play::Chart,
        missions: Vec<i32>,
        accuracy: Accuracy,
        ranks: Vec<i32>,
    ) -> Result<Self, String> {
        let setup = Setup {
            fevers: full.fevers.clone(),
            missions,
            ranks: ranks.clone(),
        };
        let play = play::judgement_stream(master, &full, Some(&setup), accuracy)?;
        let mut grade_mask = 0;
        let mut judgements_by_id = vec![5; full.notes.len() + 1];
        for judged in play.frames.iter().flat_map(|frame| &frame.judged) {
            grade_mask |= grade_bit(judged.judgement);
            judgements_by_id[judged.note_id as usize] = judged.judgement;
        }
        let mut notes: Vec<_> = full
            .notes
            .iter()
            .filter(|note| {
                play::is_judged(note.op) && master.live.note_percent.contains_key(&note.op)
            })
            .cloned()
            .collect();
        notes.sort_by_key(|n| (n.time_ms, n.id));
        let n = notes.len();
        let mut note_indices = vec![usize::MAX; full.notes.len() + 1];
        for (index, note) in notes.iter().enumerate() {
            note_indices[note.id as usize] = index;
        }
        let times: Vec<_> = notes.iter().map(|n| n.time_ms).collect();
        let note_frac = notes
            .iter()
            .map(|n| f(master.live.note_percent.get(&n.op).copied().unwrap_or(0.0) / 100.0))
            .collect();
        let judgements: Vec<_> = notes
            .iter()
            .map(|n| judgements_by_id[n.id as usize] as usize)
            .collect();
        let mission = |i| setup.missions.get(i).copied().unwrap_or(0);
        let factors = gekisou::ranking_factors(
            &master.live.gekiso,
            gekisou::mission_pattern(mission(0), mission(1), mission(2)),
        );
        let ranges: Vec<_> = full.fevers.iter().take(3).copied().collect();
        let range_percent = (0..ranges.len())
            .map(|r| {
                let rank = ranks.get(r).copied().unwrap_or(1);
                if (1..=5).contains(&rank) {
                    factors[r][rank as usize - 1]
                } else {
                    0
                }
            })
            .collect();
        let mut range_of = vec![-1; n];
        for (i, note) in notes.iter().enumerate() {
            let frame = core::frame(note.time_ms);
            for (r, &(start, end)) in ranges.iter().enumerate() {
                if core::frame(start) < frame && frame <= core::frame(end) && range_of[i] == -1 {
                    range_of[i] = r as i32;
                }
            }
        }
        let combo_factor = combo_factors(master, &times, &judgements);
        let mut judge_frac = [0.0; 7];
        for kind in 1..=6 {
            judge_frac[7 - kind] = f(master
                .live
                .judge_percent
                .get(&(kind as i32))
                .copied()
                .unwrap_or(0.0)
                / 100.0);
        }
        let mut span = (0, 0);
        if !ranges.is_empty() {
            let first = ranges.iter().map(|r| r.0).min().unwrap();
            let last = ranges.iter().map(|r| r.1).max().unwrap();
            let end = play
                .frames
                .iter()
                .position(|frame| {
                    frame.time_ms as f64 >= last as f64 + master.live.after_ms + 1200.0
                })
                .unwrap_or(play.frames.len());
            let start = play
                .frames
                .iter()
                .position(|frame| frame.time_ms >= first - 4500)
                .map(|i| i.saturating_sub(1))
                .unwrap_or(0);
            span = (start, end);
        }
        let luck = setup.missions.iter().take(ranges.len()).any(|&m| m == 2);
        let difficulty_factor = f(f(f(crate::num::i32(full.level - 5.0) as f64) * f(0.005)) + 1.0);
        let music_length = full.last_timing + 1000;
        let delivery_radius_ms = play.frames.iter().flat_map(|frame| frame.judged.iter().map(move |judged| (frame.time_ms, judged.note_id)))
            .map(|(time,id)| (i64::from(time)-i64::from(full.notes[(id-1) as usize].time_ms)).abs().min(i64::from(i32::MAX)) as i32)
            .max().unwrap_or(0);
        Ok(Self {
            factored:Mutex::new(factored::Cache::default()),
            music_type: 0,
            full,
            setup,
            play,
            accuracy,
            notes,
            note_indices: Arc::new(note_indices),
            grade_mask,
            times,
            note_frac,
            judgements,
            range_of,
            range_percent,
            luck,
            difficulty_factor,
            music_length,
            combo_factor,
            judge_frac,
            span,
            delivery_radius_ms,
            deterministic_ranges: OnceLock::new(),
            factor_operations: OnceLock::new(),
            sparse_inputs: OnceLock::new(),
            replay_layout: OnceLock::new(),
            prepared_notes: Arc::new(OnceLock::new()),
            curves: HashMap::default(),
            curve_bytes: 0,
            frame_streams: HashMap::default(),
            next_stream: 0,
            performer_ids: HashMap::default(),
            performer_json: Vec::new(),
            seeded: HashMap::default(),
            contexts: HashMap::default(),
            context_order: std::collections::VecDeque::new(),
            context_bytes: 0,
            context_records: HashMap::default(),
            weights: HashMap::default(),
            weight_order: std::collections::VecDeque::new(),
            weight_bytes: 0,
        })
    }
    pub(crate) fn converted_judgements(&self, judgement: &[usize]) -> Option<Self> {
        let mut play = self.play.clone();
        let mut grade_mask = 0;
        for frame in &mut play.frames {
            for note in &mut frame.judged {
                note.judgement = judgement[self.score_note_index(note.note_id)?] as i32;
                grade_mask |= grade_bit(note.judgement);
            }
        }
        Some(Self {
            factored:Mutex::new(factored::Cache::default()),
            music_type: self.music_type,
            full: self.full.clone(),
            setup: self.setup.clone(),
            play,
            accuracy: self.accuracy,
            notes: self.notes.clone(),
            note_indices: Arc::clone(&self.note_indices),
            grade_mask,
            times: self.times.clone(),
            note_frac: self.note_frac.clone(),
            judgements: judgement.to_vec(),
            range_of: self.range_of.clone(),
            range_percent: self.range_percent.clone(),
            luck: self.luck,
            difficulty_factor: self.difficulty_factor,
            music_length: self.music_length,
            combo_factor: self.combo_factor.clone(),
            judge_frac: self.judge_frac,
            span: self.span,
            delivery_radius_ms: self.delivery_radius_ms,
            deterministic_ranges: self.deterministic_ranges.clone(),
            factor_operations: self.factor_operations.clone(),
            sparse_inputs: self.sparse_inputs.clone(),
            replay_layout: OnceLock::new(),
            prepared_notes: Arc::clone(&self.prepared_notes),
            curves: HashMap::default(),
            curve_bytes: 0,
            frame_streams: HashMap::default(),
            next_stream: 0,
            performer_ids: HashMap::default(),
            performer_json: Vec::new(),
            seeded: HashMap::default(),
            contexts: HashMap::default(),
            context_order: Default::default(),
            context_bytes: 0,
            context_records: HashMap::default(),
            weights: HashMap::default(),
            weight_order: Default::default(),
            weight_bytes: 0,
        })
    }
    pub(crate) fn params(&self) -> Params {
        Params {
            music_type: self.music_type,
            power: 1,
            level: self.full.level,
            converted: self.full.converted,
            music_length: self.music_length,
            assist: 1.0,
        }
    }
    pub(crate) fn score_note_index(&self, id: i32) -> Option<usize> {
        self.note_indices.get(id as usize).copied().filter(|&index| index != usize::MAX)
    }
    pub(crate) fn prepared_notes(&self) -> &PreparedNotes {
        self.prepared_notes.get_or_init(|| PreparedNotes::new(&self.full.notes, true))
    }
}
fn readers(
    master: &Master,
    deck: &[Performer],
    music_type: i32,
) -> Result<(f64, Vec<MissRule>), String> {
    let initial = master.live.life_base as i32;
    let factory = Factory {
        master,
        deck,
        initial_life: initial,
        music_type,
        initial_time: 0,
    };
    let mut life = Life::new(initial, master.live.damage, 1000);
    let mut random = Random::new(0);
    let mut ctx = CheckContext {
        previous_rank: None,
        life: &mut life,
        random: &mut random,
        time: 0,
        combo: 0,
        judged: &[],
        events: &[],
        gk: None,
        record: true,
    };
    let reads = |group: i32, kind: i32, value: Option<f64>| {
        master
            .condition_sets
            .get(&group)
            .into_iter()
            .flatten()
            .any(|set| {
                set.iter().any(|id| {
                    master.conditions.get(id).is_some_and(|c| {
                        c.kind == kind && value.is_none_or(|v| c.values.first() == Some(&v))
                    })
                })
            })
    };
    let mut rush = 0.0;
    let mut misses = Vec::new();
    for (k, p) in deck.iter().enumerate() {
        if p.gekisou_skill.is_none() && p.mission_only.unwrap_or(0) == 0 {
            continue;
        }
        for &(id, level) in &p.gekisou_support_skills {
            let Some(skill) = master.gekiso_support_skills.get(&id) else {
                continue;
            };
            if skill.mission_type != 2 && skill.mission_type != 4 {
                continue;
            }
            for row in &skill.effects {
                if row.level != level {
                    continue;
                }
                let mut chance = || {
                    factory
                        .group(row.condition_group, k)?
                        .map(|mut checker| checker.chance(&mut ctx))
                        .unwrap_or(Ok(1.0))
                };
                if row.kind == 2000 && reads(row.trigger_group, 7021, None) {
                    if chance()? > 0.5 {
                        rush = f(rush
                            + f(note_factor_mill(f(f(row.value as f64) / 10000.0)) as f64
                                / 100000.0));
                    }
                } else if row.kind == 11003 && reads(row.trigger_group, 7000, Some(0.0)) {
                    let chance = chance()?;
                    if chance > 0.0 {
                        misses.push(MissRule {
                            value: row.value,
                            chance,
                        });
                    }
                }
            }
        }
    }
    Ok((rush, misses))
}
fn frame_stream(record: &LuckRecord, frames: &[play::Frame]) -> Vec<luck::Frame> {
    record
        .frames
        .iter()
        .enumerate()
        .map(|(i, frame)| luck::Frame {
            time: frames[i].time_ms,
            states: frame.states.to_vec(),
            updates: frame.updates.clone(),
            playing: frame.playing,
            judged: frames[i]
                .judged
                .iter()
                .map(|j| luck::Judged {
                    id: j.note_id,
                    time: j.time_ms,
                    scores: [0; 4],
                })
                .collect(),
        })
        .collect()
}
fn lottery_input(
    master: &Master,
    record: &LuckRecord,
    frames: Arc<Vec<luck::Frame>>,
    ranges: Vec<usize>,
    misses: &[MissRule],
) -> luck::Input {
    luck::Input {
        maximum: master.live.gekiso.gauge_max as usize,
        rush_maximum: master.live.gekiso.gauge_max_rush as usize,
        base: master.live.gekiso.base.clone(),
        lots: master.live.gekiso.lots.clone(),
        ranges,
        frames,
        notes: record
            .notes
            .iter()
            .map(|n| luck::Note {
                frame: n.frame,
                range: n.range,
                op: n.op,
                judgement: n.judgement,
                time: n.time,
                speed: n.speed,
                buff: n.buff,
            })
            .collect(),
        actions: record
            .actions
            .iter()
            .map(|a| luck::Action {
                frame: a.frame,
                range: a.range as usize,
                kind: a.kind,
                value: a.value,
                chance: a.chance,
            })
            .collect(),
        miss: misses.iter().map(|m| (m.value, m.chance)).collect(),
        modulus: 0,
        initial: 0,
    }
}
pub fn context(
    master: &Master,
    chart: &mut Chart,
    deck: &[Performer],
    seeds: &[i32],
) -> Result<Context, String> {
    if chart.luck && seeds.is_empty() {
        return expected(master, chart, deck);
    }
    context_fixed(master, chart, deck, seeds)
}
pub(crate) fn nominal_with_rush(
    master: &Master,
    chart: &Chart,
    mut context: Arc<Context>,
    deck: &[Performer],
) -> Result<Arc<Context>, String> {
    let (rush, _) = readers(master, deck, chart.music_type)?;
    if context.nominal.as_ref().is_none_or(|nominal| nominal.rush_up.to_bits() == rush.to_bits()) {
        return Ok(context);
    }
    let changed = Arc::make_mut(&mut context);
    let nominal = changed.nominal.as_mut().unwrap();
    let bonus = (100 + master.live.gekiso.rush_percent).min(200) as f64 / 100.0 - 1.0;
    for (index, note) in chart.notes.iter().enumerate() {
        let [_, support, both] = nominal.recorded.curve.curve.get(&note.id).copied().unwrap_or([0.0; 3]);
        changed.up[index] = nominal.note_up[index] * changed.luck[index] + rush * (support + bonus * both);
    }
    nominal.rush_up = rush;
    nominal.linear_scores = Arc::new(OnceLock::new());
    Ok(context)
}
/// A context that needs no lottery expectation (a lottery-free chart, or fixed seeds): it only reads the chart.
pub fn context_fixed(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
) -> Result<Context, String> {
    if let Some(context)=factored::just_context(master,chart,deck){
        #[cfg(debug_assertions)]{
            let (original,_)=context_fixed_observed(master,chart,deck,seeds,false,false,None)?;
            debug_assert_eq!(context.judgement,original.judgement,"constant JUST judgements");
            debug_assert_eq!(context.gk,original.gk,"constant JUST factors");
            debug_assert_eq!(context.up,original.up,"constant JUST score factors");
            debug_assert_eq!(context.luck,original.luck,"constant JUST lottery");
            if original.life.is_some(){debug_assert_eq!(context.life,original.life,"constant JUST LIFE");debug_assert_eq!(context.live_life,original.live_life,"constant JUST gates");}
        }
        return Ok(context);
    }
    if chart.luck && seeds.len() > 1 {
        return sampled_context(master, chart, deck, seeds, false);
    }
    context_fixed_observed(master, chart, deck, seeds, false, false, None)
        .map(|(context, _)| context)
}
pub(crate) fn context_fixed_rush(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seed: i32,
) -> Result<(Context, Vec<bool>), String> {
    context_fixed_observed(master, chart, deck, &[seed], true, false, None)
}
pub(crate) fn context_fixed_luck_trace(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
) -> Result<Context, String> {
    if seeds.len() == 1 {
        return context_fixed_observed(master, chart, deck, seeds, false, true, None)
            .map(|(context, _)| context);
    }
    sampled_context(master, chart, deck, seeds, true)
}

fn sampled_context(
    master: &Master, chart: &Chart, deck: &[Performer], seeds: &[i32], trace_rush: bool,
) -> Result<Context, String> {
    let n = chart.notes.len();
    let reduced: Vec<_> = deck.iter().map(Performer::gekiso_only).collect();
    let jobs: Vec<_> = seeds
        .chunks(seeds.len().div_ceil(crate::parallel::preparation_workers()))
        .collect();
    let draws: Vec<_> = crate::parallel::map(&jobs, |batch| {
        let mut initial = Model::with_prepared_notes(
            master,
            &reduced,
            chart.prepared_notes(),
            &chart.full.events,
            chart.params(),
            Some(&chart.setup),
            (seeds[0], false, None),
        )?;
        if trace_rush {
            initial.observe_luck_rush_support()?;
            initial.score.score.replay = Some(Vec::new());
        }
        chart.fixed_life(&mut initial);
        if chart.setup.missions.iter().all(|&mission| mission == 2) {
            initial.prepare_lottery_record();
        }
        let whole = uses_full_replay(master, chart, seeds);
        let (start, end) = if whole { (0, chart.play.frames.len()) } else { chart.span };
        let mut from = start;
        if let Some(frame) = chart.lottery_prefix_frame().map(|frame| frame.min(end)).filter(|&frame| frame > start) {
            let mut prefix = initial.clone();
            prefix.score.score.calculator.factors_only = true;
            prefix.live_life = whole.then(Vec::new);
            advance_context(&mut prefix, chart, start, frame)?;
            if prefix.random.draws == 0 {
                initial = prefix;
                from = frame;
            }
        }

        batch
            .iter()
            .map(|&seed| {
                context_fixed_observed(
                    master,
                    chart,
                    deck,
                    &[seed],
                    false,
                    trace_rush,
                    Some((&initial, from)),
                )
                .map(|(context, _)| Arc::new(context))
            })
            .collect::<Result<Vec<_>, String>>()
    })?
    .into_iter()
    .flatten()
    .collect();
    let last = draws.last().unwrap();
    let average = |select: fn(&Context) -> &[f64]| {
        (0..n)
            .map(|i| draws.iter().map(|draw| select(draw)[i]).sum::<f64>() / draws.len() as f64)
            .collect()
    };
    Ok(Context {
        life: None,
        live_life: None,
        judgement: last.judgement.clone(),
        gk: last.gk.clone(),
        up: average(|draw| &draw.up),
        luck: Arc::new(average(|draw| &draw.luck)),
        factor_commands: draws
            .iter()
            .map(|draw| draw.factor_commands)
            .max()
            .unwrap_or(0),
        factor_peak: draws
            .iter()
            .map(|draw| draw.factor_peak)
            .fold(0.0, f64::max),
        rush_changes: draws.iter().map(|draw| draw.rush_changes).sum(),
        rush_trace: None,
        seeds: draws.len(),
        draws,
        nominal: None,
    })
}
pub(crate) struct RushSupportPlan {
    pub(crate) deck: Vec<Performer>,
    pub(crate) rows: Vec<(i32, i32)>,
}
impl RushSupportPlan {
    pub(crate) fn new(master: &Master, chart: &Chart, deck: &[Performer]) -> Option<Self> {
        if !chart.luck
            || chart.setup.missions.iter().any(|&mission| mission != 2)
            || chart.accuracy.great != 0.0
            || chart.accuracy.miss_every != 0
        {
            return None;
        }
        let mut stripped: Vec<_> = deck.iter().map(Performer::gekiso_only).collect();
        let mut rows = Vec::new();
        let mut removed = false;
        for (slot, actor) in deck.iter().enumerate() {
            if actor.gekisou_skill.is_none()
                && actor.mission_only.is_none_or(|mission| mission == 0)
            {
                continue;
            }
            if let Some((id, level)) = actor.gekisou_skill {
                let skill = master.gekiso_skills.get(&id)?;
                if (skill.mission_type == 2 || skill.mission_type == 4)
                    && !skill
                        .effects
                        .iter()
                        .filter(|row| row.level == level)
                        .all(|row| lottery_row(master, row))
                {
                    return None;
                }
            }
            let mut supports = Vec::new();
            for &(id, level) in &actor.gekisou_support_skills {
                let skill = master.gekiso_support_skills.get(&id)?;
                if skill.mission_type != 2 && skill.mission_type != 4 {
                    supports.push((id, level));
                    continue;
                }
                let mut effects: Vec<_> = skill
                    .effects
                    .iter()
                    .filter(|row| row.level == level)
                    .collect();
                effects.sort_by_key(|row| row.id);
                effects.sort_by_key(|row| {
                    row.id
                        .wrapping_mul(100)
                        .wrapping_add(50)
                        .wrapping_add(slot as i32)
                });
                if effects.windows(2).any(|pair| {
                    pair[0]
                        .id
                        .wrapping_mul(100)
                        .wrapping_add(50)
                        .wrapping_add(slot as i32)
                        == pair[1]
                            .id
                            .wrapping_mul(100)
                            .wrapping_add(50)
                            .wrapping_add(slot as i32)
                }) {
                    return None;
                }
                let compiled = (skill.mission_type == 2)
                    .then(|| {
                        effects
                            .iter()
                            .map(|row| score_support_row(master, row, actor))
                            .collect::<Option<Vec<_>>>()
                    })
                    .flatten();
                if let Some(coefficients) = compiled {
                    removed = true;
                    rows.extend(
                        coefficients
                            .into_iter()
                            .flatten()
                            .map(|mill| (slot as i32 * 100 + 2, mill)),
                    );
                } else {
                    if !effects.iter().all(|row| lottery_row(master, row)) {
                        return None;
                    }
                    supports.push((id, level));
                }
            }
            stripped[slot].gekisou_support_skills = supports;
        }
        removed.then_some(Self {
            deck: stripped,
            rows,
        })
    }
    pub(crate) fn apply(&self, master: &Master, chart: &Chart, base: &Context) -> Option<Context> {
        let params = chart.params();
        let mut calculator = Calculator::new(
            &master.live,
            params.power,
            params.level,
            params.converted,
            params.assist,
        );
        calculator.factors_only = true;
        let mut score = Incremental::new(calculator, params.music_length);
        self.apply_with_score(chart, base, &mut score)
    }

    fn apply_with_score(&self, chart: &Chart, base: &Context, score: &mut Incremental<'_>) -> Option<Context> {
        if !base.draws.is_empty() {
            let draws = base.draws.iter()
                .map(|draw| self.apply_with_score(chart, draw, score).map(Arc::new))
                .collect::<Option<Vec<_>>>()?;
            let mut result = base.clone();
            result.up = (0..chart.notes.len())
                .map(|i| draws.iter().map(|draw| draw.up[i]).sum::<f64>() / draws.len() as f64)
                .collect();
            result.factor_commands = draws
                .iter()
                .map(|draw| draw.factor_commands)
                .max()
                .unwrap_or(0);
            result.factor_peak = draws
                .iter()
                .map(|draw| draw.factor_peak)
                .fold(0.0, f64::max);
            result.draws = draws;
            return Some(result);
        }
        if base.factor_commands != 0 {
            return None;
        }
        let trace = base.rush_trace.as_ref()?;
        score.reset_factor_observations();
        let combo = core::Combo::default();
        for command in trace {
            match command {
                ReplayCommand::Note(note) => {
                    score.add_note(note.time, note.life, note.id, note.op, note.score_type)
                }
                ReplayCommand::Factor(factor) => score.add_factor(factor.clone()),
                ReplayCommand::Calculate(time) => {
                    score.calculate(*time, &combo, None).ok()?;
                }
                ReplayCommand::Rush(time, delta) => {
                    if *time < 0 || core::frame(*time) as usize >= score.max_frame {
                        return None;
                    }
                    for &(owner, mill) in &self.rows {
                        score.add_factor(FactorCommand {
                            time: *time,
                            owner,
                            note: mill.wrapping_mul(*delta),
                            ..FactorCommand::default()
                        });
                    }
                }
                ReplayCommand::Input(_) | ReplayCommand::Ordinary(_, _) | ReplayCommand::Rank(_, _, _) => {}
                ReplayCommand::ComboHistory(_) | ReplayCommand::IdleFrames(_) => return None,
            }
        }
        let mut result = Context {
            life: base.life.clone(),
            live_life: base.live_life.clone(),
            judgement: base.judgement.clone(),
            gk: base.gk.clone(),
            up: base.up.clone(),
            luck: base.luck.clone(),
            factor_commands: base.factor_commands,
            factor_peak: base.factor_peak,
            rush_changes: base.rush_changes,
            seeds: base.seeds,
            draws: Vec::new(),
            nominal: base.nominal.clone(),
            rush_trace: None,
        };
        for (id, observation) in &score.calculator.observations {
            let i = chart.score_note_index(*id)?;
            result.up[i] = base.luck[i] * observation.note;
        }
        result.factor_commands = 0;
        result.factor_peak = 0.0;
        let mut prefix = 1.0;
        for (_, _, mill) in score.note_factor_commands_with_owner() {
            result.factor_commands += 1;
            prefix += f(f(mill as f64) / 100000.0);
            result.factor_peak = result.factor_peak.max(prefix.abs());
        }
        result.rush_trace = None;
        Some(result)
    }
}
fn lottery_row(master: &Master, row: &crate::master::SkillEffect) -> bool {
    (11000..=11005).contains(&row.kind)
        && row.cumulative_id == 0
        && [
            row.trigger_group,
            row.condition_group,
            row.release_group,
            row.reset_group,
        ]
        .iter()
        .all(|group| {
            *group == 0
                || master.condition_sets.get(group).is_some_and(|sets| {
                    sets.iter().flatten().all(|id| {
                        master.conditions.get(id).is_some_and(|condition| {
                            [
                                0, 1000, 1010, 1020, 1030, 1040, 2000, 2001, 2002, 2003, 3000,
                                3001, 4000, 4001, 4002, 4007, 4008, 4009, 4010, 4011, 4012, 5000,
                                5020, 5021, 7000, 7001, 7002, 7003, 7004, 7005, 7006, 7007, 7010,
                                7011, 7013, 7020, 7021,
                            ]
                            .contains(&condition.kind)
                        })
                    })
                })
        })
}
fn score_support_row(
    master: &Master,
    row: &crate::master::SkillEffect,
    actor: &Performer,
) -> Option<Option<i32>> {
    if row.kind != 2000
        || row.trigger_type != 2
        || row.seconds != 0.0
        || row.value < 0
        || row.execute_limit != 0
        || row.reset_group != 0
        || row.release_group != 0
        || row.cumulative_id != 0
        || row.limit_count != 0
        || row.max_value != 0
        || !row.targets.is_empty()
    {
        return None;
    }
    let sets = master.condition_sets.get(&row.trigger_group)?;
    if sets.len() != 1 || sets[0].len() != 1 {
        return None;
    }
    let trigger = master.conditions.get(&sets[0][0])?;
    if trigger.kind != 7021
        || !trigger.positive
        || !trigger.values.is_empty()
        || !trigger.targets.is_empty()
    {
        return None;
    }
    let mut active = row.condition_group == 0;
    if row.condition_group != 0 {
        let sets = master.condition_sets.get(&row.condition_group)?;
        if sets.is_empty() || sets.iter().any(Vec::is_empty) {
            return None;
        }
        for set in sets {
            let mut all = true;
            for id in set {
                let condition = master.conditions.get(id)?;
                if condition.kind != 5000 || !condition.values.is_empty() {
                    return None;
                }
                let mut matches = false;
                for target in &condition.targets {
                    matches |= performer_matches(actor, master.targets.get(target)?);
                }
                all &= matches == condition.positive;
            }
            active |= all;
        }
    }
    Some(active.then(|| note_factor_mill(f(f(row.value as f64) / 10000.0))))
}
fn compact_replay(commands: Vec<ReplayCommand>) -> Vec<ReplayCommand> {
    let mut compact = Vec::with_capacity(commands.len() / 4);
    for command in commands {
        if let ReplayCommand::Calculate(time) = command {
            if compact.len() >= 2 {
                let n = compact.len();
                if let (ReplayCommand::Calculate(a), ReplayCommand::Calculate(b)) =
                    (&compact[n - 2], &compact[n - 1])
                {
                    if (*a <= *b && *b <= time) || (*a >= *b && *b >= time) {
                        compact[n - 1] = ReplayCommand::Calculate(time);
                        continue;
                    }
                }
            }
            compact.push(ReplayCommand::Calculate(time));
        } else {
            compact.push(command);
        }
    }
    compact.shrink_to_fit();
    compact
}
pub(crate) fn converter_context(master: &Master, view: &Master, chart: &Chart, deck: &[Performer]) -> Result<Option<Context>, String> {
    if deck.is_empty() || deck.iter().any(|actor| actor.gekisou_skill.is_some())
        || !chart.setup.missions.iter().all(|&mission| mission == 3)
        || chart.play.frames.iter().flat_map(|frame| &frame.judged)
            .any(|note| (1..=6).contains(&note.judgement) && master.live.damage[note.judgement as usize] != 0.0)
        || master.live.damage[6] != 0.0 { return Ok(None); }
    let condition = |group: i32, kinds: &[i32]| group == 0 || master.condition_sets.get(&group).is_some_and(|sets|
        sets.iter().flatten().all(|id| kinds.contains(&master.conditions[id].kind)));
    let end = chart.play.frames.last().map_or(0, |frame| frame.time_ms);
    for actor in deck {
        for &(id, level) in &actor.gekisou_support_skills {
            for row in &view.gekiso_support_skills[&id].effects {
                if row.level != level { continue; }
                if row.cumulative_id != 0 || row.trigger_type != 1
                    || crate::num::window_ms(row.seconds, 0.0) <= end
                    || !condition(row.condition_group, &[0, 2000, 2001, 5000])
                    || ![row.trigger_group, row.release_group, row.reset_group].iter()
                        .all(|&group| condition(group, &[0, 1030, 7010, 7013, 7020])) { return Ok(None); }
            }
        }
    }
    let reduced: Vec<_> = deck.iter().map(Performer::gekiso_only).collect();
    let mut model = Model::with_prepared_notes(
        view, &reduced, chart.prepared_notes(), &[], chart.params(), Some(&chart.setup), (0, false, None),
    )?;
    chart.fixed_life(&mut model);
    let whole = uses_full_replay(master, chart, &[0]);
    let key = (view.live.after_ms as i32, whole);
    let scheduled = {
        let mut cache = chart.factored.lock().unwrap();
        if let Some((_, frames)) = cache.converter_frames.as_ref().filter(|(stored, _)| *stored == key) {
            Arc::clone(frames)
        } else {
            let span = if whole { 0..chart.play.frames.len() } else { chart.span.0..chart.span.1 };
            let frames: Arc<[_]> = model.converter_frames(&chart.play, &chart.setup.fevers, span)?.into();
            cache.converter_frames = Some((key, Arc::clone(&frames)));
            frames
        }
    };
    let generation = crate::cancellation_generation();
    let mut judgement = chart.judgements.clone();
    for phase in scheduled.iter() {
        if generation != crate::cancellation_generation() { return Err("cancelled".into()); }
        model.converter_frame(&chart.play.frames[phase.index], phase)?;
        for &(id, value, _) in model.converted_inputs() {
            if let Some(index) = chart.score_note_index(id) {
                judgement[index] = if (1..=6).contains(&value) { value as usize } else { 7 };
            }
        }
    }
    let n = chart.notes.len();
    Ok(Some(Context { life: whole.then(|| Arc::new(vec![master.live.life_base as i32; n])),
        live_life: whole.then(|| Arc::new(vec![master.live.life_base as i32; chart.full.events.len()])),
        judgement: Arc::new(judgement), gk: Arc::new(vec![1.0; n]), up: vec![1.0; n], luck: Arc::new(vec![1.0; n]), factor_commands: 0,
        factor_peak: 0.0, rush_changes: 0, rush_trace: None, seeds: 1, draws: Vec::new(), nominal: None }))
}

fn advance_context(model: &mut Model<'_>, chart: &Chart, from: usize, end: usize) -> Result<(), String> {
    let sparse = model.sparse_inputs();
    let next = sparse.then(|| chart.sparse_inputs());
    let generation = crate::cancellation_generation();
    let (mut k, mut until, mut quiet, mut visited) = (from, 0, 0, 0usize);
    while k < end {
        if visited & 63 == 0 && generation != crate::cancellation_generation() {
            return Err("cancelled".into());
        }
        visited += 1;
        if k < until {
            let next = until.min(end);
            model.idle_frames(&chart.play.frames[k..next])?;
            k = next;
            continue;
        }
        let frame = &chart.play.frames[k];
        model.frame(frame.time_ms, &frame.judged, chart.play.dt[k])?;
        quiet = if sparse && model.inputs_settled() { quiet + 1 } else { 0 };
        if quiet >= 2 {
            until = chart.idle_until(model, k, next.unwrap()[k + 1]);
        }
        k += 1;
    }
    Ok(())
}

fn context_fixed_observed<'a>(
    master: &'a Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
    observe_rush: bool,
    trace_rush: bool,
    template: Option<(&Model<'a>, usize)>,
) -> Result<(Context, Vec<bool>), String> {
    let n = chart.notes.len();
    let mut rush_support = vec![false; if observe_rush { n } else { 0 }];
    let mut judgement = chart.judgements.clone();
    let mut gk = vec![1.0; n];
    let mut up = vec![0.0; n];
    let mut luck = vec![0.0; n];
    let runs = if chart.luck {
        seeds.to_vec()
    } else {
        vec![seeds.first().copied().unwrap_or(0)]
    };
    let reduced: Vec<_> = deck.iter().map(Performer::gekiso_only).collect();
    let mut factor_commands = 0;
    let whole=uses_full_replay(master,chart,seeds)||template.is_some_and(|(model, _)|model.live_life.is_some());
    let (start, end) = if whole { (0, chart.play.frames.len()) } else { chart.span };
    let mut life=whole.then(||vec![master.live.life_base as i32;n]);
    let mut live_life=whole.then(||vec![master.live.life_base as i32;chart.full.events.len()]);
    let mut factor_peak = 0.0_f64;
    let mut rush_changes = 0;
    let mut rush_trace = None;
    let make_model = |seed| -> Result<Model<'a>, String> {
        let mut model = Model::with_prepared_notes(
            master,
            &reduced,
            chart.prepared_notes(),
            &chart.full.events,
            chart.params(),
            Some(&chart.setup),
            (seed, false, None),
        )?;
        if observe_rush {
            model.observe_rush_support()?;
        }
        if trace_rush {
            model.observe_luck_rush_support()?;
            model.score.score.replay = Some(Vec::new());
        }
        chart.fixed_life(&mut model);
        if chart.setup.missions.iter().all(|&mission| mission == 2) {
            model.prepare_lottery_record();
        }
        Ok(model)
    };
    let initial = if template.is_none() && runs.len() > 1 {
        Some(make_model(runs[0])?)
    } else {
        None
    };
    let template = template.or_else(|| initial.as_ref().map(|model| (model, start)));
    for &seed in &runs {
        let (mut model, from) = if let Some((template, from)) = template {
            let mut model = template.clone();
            model.random = Random::new(seed);
            (model, from)
        } else {
            (make_model(seed)?, start)
        };
        model.score.score.calculator.factors_only = true;
        if from == start {
            model.live_life = whole.then(Vec::new);
        }
        advance_context(&mut model, chart, from, end)?;
        if let Some(lives)=&mut live_life {
            for (event,&(_,at)) in chart.full.events.iter().enumerate() {
                if let Some(&(_,life))=model.live_life.as_ref().unwrap().iter().find(|&&(time,_)|time==at){lives[event]=life;}
            }
        }
        if observe_rush {
            model.rush_support_commands.sort_by_key(|&(time, _)| time);
            let mut active = 0;
            let states: Vec<_> = model
                .rush_support_commands
                .iter()
                .map(|&(time, delta)| {
                    active += delta;
                    (time, active)
                })
                .collect();
            for (i, note) in chart.notes.iter().enumerate() {
                let at = states.partition_point(|&(time, _)| time <= note.time_ms);
                rush_support[i] |= at > 0 && states[at - 1].1 > 0;
            }
        }
        if trace_rush || model.score.score.factored_record {
            rush_trace = model.score.score.replay.take().map(compact_replay);
        }
        rush_changes += model.score.score.rush_factor_changes();
        let commands = model.score.score.note_factor_commands();
        factor_commands = factor_commands.max(commands.len());
        let mut prefix = 1.0;
        for &(_, mill) in &commands {
            prefix += f(f(mill as f64) / 100000.0);
            factor_peak = factor_peak.max(prefix.abs());
        }
        let mut note_up = vec![1.0; n];
        let mut note_luck = vec![1.0; n];
        for (id, o) in &model.score.score.calculator.observations {
            if let Some(i) = chart.score_note_index(*id) {
                judgement[i] = (7 - o.score_type) as usize;
                if let Some(life)=&mut life {life[i]=o.life;}
                gk[i] = o.gk;
                note_up[i] = o.note;
                note_luck[i] = o.luck;
            }
        }
        for i in 0..n {
            up[i] += note_luck[i] * note_up[i];
            luck[i] += note_luck[i];
        }
    }
    for i in 0..n {
        up[i] /= runs.len() as f64;
        luck[i] /= runs.len() as f64;
    }
    Ok((
        Context {
            life:life.map(Arc::new),
            live_life:live_life.map(Arc::new),
            judgement: Arc::new(judgement),
            gk: Arc::new(gk),
            up,
            luck: Arc::new(luck),
            factor_commands,
            factor_peak,
            rush_changes,
            rush_trace,
            seeds: runs.len(),
            draws: Vec::new(),
            nominal: None,
        },
        rush_support,
    ))
}
fn expected(master: &Master, chart: &mut Chart, deck: &[Performer]) -> Result<Context, String> {
    let n = chart.notes.len();
    let mut judgement = chart.judgements.clone();
    let mut gk = vec![1.0; n];
    let mut note_up = vec![1.0; n];
    let reduced: Vec<_> = deck.iter().map(Performer::gekiso_only).collect();
    let mut model = Model::with_prepared_notes(
        master,
        &reduced,
        chart.prepared_notes(),
        &chart.full.events,
        chart.params(),
        Some(&chart.setup),
        (0, true, None),
    )?;
    model.score.score.calculator.factors_only = true;
    chart.fixed_life(&mut model);
    let sparse = model.sparse_inputs();
    let next = sparse.then(|| chart.sparse_inputs());
    let simulated = &chart.play.frames[chart.span.0..chart.span.1];
    let (mut until, mut quiet) = (0, 0);
    let mut offset = 0;
    while offset < simulated.len() {
        let k = chart.span.0 + offset;
        if k < until {
            let end = (until - chart.span.0).min(simulated.len());
            model.idle_frames(&simulated[offset..end])?;
            offset = end;
            continue;
        }
        let frame = &simulated[offset];
        model.frame(frame.time_ms, &frame.judged, chart.play.dt[k])?;
        quiet = if sparse && model.inputs_settled() { quiet + 1 } else { 0 };
        if quiet >= 2 {
            until = chart.idle_until(&model, k, next.unwrap()[k + 1]);
        }
        offset += 1;
    }
    for (id, o) in &model.score.score.calculator.observations {
        if let Some(i) = chart.score_note_index(*id) {
            judgement[i] = (7 - o.score_type) as usize;
            gk[i] = o.gk;
            note_up[i] = o.note;
        }
    }
    let record = model.record.take().unwrap();
    let (rush, misses) = readers(master, &reduced, chart.music_type)?;
    let ranges = chart
        .setup
        .missions
        .iter()
        .enumerate()
        .take(chart.full.fevers.len().min(3))
        .filter(|(_, m)| **m == 2)
        .map(|(i, _)| i)
        .collect();
    let mut signature = Vec::new();
    for a in &record.actions {
        signature.extend([
            a.frame as u64,
            a.range as u64,
            a.kind as u64,
            a.value as u64,
            a.limit as u64,
            a.chance.to_bits(),
        ]);
    }
    signature.push(u64::MAX);
    for m in &misses {
        signature.extend([m.value as u64, m.chance.to_bits()]);
    }
    signature.push(u64::MAX);
    for note in &record.notes {
        signature.extend([
            note.frame as u64,
            note.judgement as u64,
            note.speed.to_bits(),
            note.buff as u64,
        ]);
    }
    signature.push(u64::MAX);
    let mut stream_key = Vec::with_capacity(record.frames.len() * 6);
    for frame in &record.frames {
        stream_key.push(frame.states.len() as u64);
        stream_key.extend(frame.states.iter().map(|&s| s as u64));
        stream_key.push(frame.updates.len() as u64);
        stream_key.extend(frame.updates.iter().map(|&i| i as u64));
        stream_key.push(frame.playing as u64);
    }
    let (stream_id, stream) = if let Some((id, stream)) = chart.frame_streams.get(&stream_key) {
        (*id, Arc::clone(stream))
    } else {
        let stream = Arc::new(frame_stream(&record, simulated));
        if chart.frame_streams.len() >= 16 {
            chart.frame_streams.clear();
        }
        let id = chart.next_stream;
        chart.next_stream += 1;
        chart
            .frame_streams
            .insert(stream_key, (id, Arc::clone(&stream)));
        (id, stream)
    };
    signature.push(stream_id);
    let recorded = if let Some(record) = chart.curves.get(&signature) {
        Arc::clone(record)
    } else {
        let input = lottery_input(master, &record, stream, ranges, &misses);
        let curve = luck::run(&input)?;
        // Frame streams are shared; each entry keeps its notes and curve. A Luck
        // search over every card builds a few hundred.
        let bytes = input.retained_bytes()
            + signature.capacity() * 8
            + curve.curve.len() * 96
            + curve.residues.capacity() * 8
            + std::mem::size_of::<Recorded>();
        let record = Arc::new(Recorded { input, curve });
        const CACHE_BYTES: usize = 32 * 1024 * 1024;
        if bytes <= CACHE_BYTES {
            if chart.curve_bytes + bytes > CACHE_BYTES {
                chart.curves.clear();
                chart.curve_bytes = 0;
            }
            chart.curve_bytes += bytes;
            chart.curves.insert(signature, Arc::clone(&record));
        }
        record
    };
    let bonus = (100 + master.live.gekiso.rush_percent).min(200) as f64 / 100.0 - 1.0;
    let mut up = vec![0.0; n];
    let mut luck = vec![0.0; n];
    let mut probabilities: [Vec<f64>; 4] = std::array::from_fn(|_| vec![0.0; n]);
    for i in 0..n {
        let [pr, ps, both] = recorded
            .curve
            .curve
            .get(&chart.notes[i].id)
            .copied()
            .unwrap_or([0.0; 3]);
        luck[i] = 1.0 + bonus * pr;
        up[i] = note_up[i] * luck[i] + rush * (ps + bonus * both);
        probabilities[0][i] = (1.0 - pr - ps + both).max(0.0);
        probabilities[1][i] = (pr - both).max(0.0);
        probabilities[2][i] = (ps - both).max(0.0);
        probabilities[3][i] = both.max(0.0);
    }
    Ok(Context {
        life: None,
        live_life: None,
        judgement: Arc::new(judgement),
        gk: Arc::new(gk),
        up,
        luck: Arc::new(luck),
        seeds: 0,
        factor_commands: 0,
        factor_peak: 0.0,
        rush_changes: 0,
        rush_trace: None,
        draws: Vec::new(),
        nominal: Some(Nominal {
            probabilities,
            note_up,
            rush_up: rush,
            rush_factor: f(1.0 + bonus),
            recorded,
            linear_scores: Arc::new(OnceLock::new()),
        }),
    })
}
pub fn rush_only_factor(master: &Master, performer: &Performer) -> Result<Option<f64>, String> {
    rush_factor_for_music(master, performer, 0)
}
pub(crate) fn rush_factor_for_music(
    master: &Master,
    performer: &Performer,
    music_type: i32,
) -> Result<Option<f64>, String> {
    for &(id, level) in &performer.gekisou_support_skills {
        let Some(skill) = master.gekiso_support_skills.get(&id) else {
            continue;
        };
        if skill.mission_type != 2 && skill.mission_type != 4 {
            return Ok(None);
        }
        if skill
            .effects
            .iter()
            .any(|r| r.level == level && r.kind != 2000)
        {
            return Ok(None);
        }
    }
    let mut performer = performer.clone();
    if performer.mission_only.is_none_or(|m| m == 0) {
        performer.mission_only = Some(1);
    }
    let (rush, misses) = readers(master, &[performer], music_type)?;
    Ok(if misses.is_empty() { Some(rush) } else { None })
}
pub fn settle_slack(chart: &Chart) -> usize {
    chart
        .range_percent
        .iter()
        .enumerate()
        .filter(|(i, _)| chart.setup.missions[*i] == 2)
        .count()
}
fn rank_remainder(
    chart: &Chart,
    input: &mut luck::Input,
    range: usize,
    outcomes: &[f64],
    cache: &mut HashMap<Vec<i32>, Vec<f64>>,
    index: &HashMap<i32, usize>,
) -> Result<f64, String> {
    let percent = chart.range_percent[range];
    let (mut divisor, mut numerator) = (100, percent);
    while numerator != 0 {
        let next = divisor % numerator;
        divisor = numerator;
        numerator = next;
    }
    let modulus = (100 / divisor) as usize;
    if modulus == 1 { return Ok(0.0); }
    let first = input.frames.iter().position(|frame| frame.states[range] == 3)
        .ok_or("luck range without start")?;
    let last = input.frames.iter().enumerate().skip(first + 1)
        .find(|(_, frame)| frame.states[range] == 8).map(|(i, _)| i)
        .unwrap_or(input.frames.len() - 1);
    let observed: HashSet<_> = input.frames[first..=last].iter()
        .flat_map(|frame| frame.judged.iter().map(|note| note.id)).collect();
    let normalized = chart.notes.iter().enumerate().filter(|(i, _)| chart.range_of[*i] == range as i32)
        .all(|(i, _)| outcomes[4 * i..4 * i + 4].iter().all(|&score| score >= 0.0));
    let mut initial = 0;
    let mut signature = vec![range as i32, i32::from(normalized)];
    for (i, note) in chart.notes.iter().enumerate() {
        if chart.range_of[i] != range as i32 { continue; }
        if normalized || !observed.contains(&note.id) {
            initial = (initial + outcomes[4 * i] as usize) % modulus;
        }
        if normalized {
            if observed.contains(&note.id) {
                for mask in 1..4 {
                    signature.push(((outcomes[4 * i + mask] as i32) - (outcomes[4 * i] as i32)).rem_euclid(modulus as i32));
                }
            }
        } else {
            for mask in 0..4 { signature.push((outcomes[4 * i + mask] as i32) % modulus as i32); }
        }
    }
    if !cache.contains_key(&signature) {
        input.ranges.clear();
        input.ranges.push(range);
        input.modulus = modulus;
        input.initial = if normalized { 0 } else { initial };
        for frame in Arc::make_mut(&mut input.frames) {
            for note in &mut frame.judged {
                note.scores = if let Some(&i) = index.get(&note.id)
                    .filter(|&&i| chart.range_of[i] == range as i32) {
                    std::array::from_fn(|mask| if normalized {
                        ((outcomes[4 * i + mask] as i32) - (outcomes[4 * i] as i32)).rem_euclid(modulus as i32)
                    } else { outcomes[4 * i + mask] as i32 })
                } else { [0; 4] };
            }
        }
        cache.insert(signature.clone(), luck::run(input)?.residues);
    }
    let residues = &cache[&signature];
    let shift = if normalized { initial } else { 0 };
    let mut value = 0.0;
    // Translate the deterministic score after the distribution; visit actual
    // residues in their original order to retain binary64 settlement.
    for residue in 0..modulus {
        value += residues[(residue + modulus - shift) % modulus]
            * ((residue as i32 * percent) % 100) as f64 / 100.0;
    }
    Ok(value)
}

struct Active {
    end: i32,
    channel: usize,
    delta: i32,
}
struct Factors {
    channel: [f64; 7],
    active: Vec<Active>,
    factor: f64,
    convert_end: Option<i32>,
    convert_judgements: Vec<usize>,
    convert_left: f64,
    next_expiry: i64,
}
impl Factors {
    fn expire(&mut self, time: i64) {
        if time < self.next_expiry {
            return;
        }
        for i in (0..self.active.len()).rev() {
            if self.active[i].end as i64 <= time {
                let active = self.active.remove(i);
                let diff = f(active.delta as f64 / 100000.0);
                if active.channel == 0 {
                    self.factor = f(self.factor - diff);
                } else {
                    self.channel[active.channel] = f(self.channel[active.channel] - diff);
                }
            }
        }
        if self.convert_end.is_some_and(|end| end as i64 <= time) {
            self.convert_end = None;
        }
        self.next_expiry = self
            .active
            .iter()
            .map(|active| active.end)
            .chain(self.convert_end)
            .min()
            .map_or(i64::MAX, i64::from);
    }
}
type ScoreRuns = Vec<(usize, usize, usize)>;
pub(crate) struct NoteScorePlan {
    plan: Arc<live::OrderPlan>,
    states: Vec<[f64; 2]>,
    segments: Vec<(usize, ScoreRuns)>,
    regions: Vec<(usize, usize, usize)>,
}
impl NoteScorePlan {
    pub(crate) fn new(chart: &Chart, slots: &[Slot]) -> Option<Self> {
        if slots.iter().any(|slot| {
            slot.convert.is_some()
                || !slot.cumulative.is_empty()
                || slot
                    .effects
                    .iter()
                    .any(|effect| effect.gate.kind != 0 || effect.delta < 0)
        }) {
            return None;
        }
        let n = chart.notes.len();
        let plan = live::plan(slots);
        let event_times: Vec<_> = chart.full.events.iter().map(|event| event.1).collect();
        let mut firing: Vec<_> = (0..event_times.len().min(5)).collect();
        firing.sort_by_key(|&index| (event_times[index], index));
        let mut keys = HashMap::default();
        let mut states = Vec::new();
        let mut segments = Vec::new();
        for &index in &plan.representatives {
            let order = &live::orders()[index];
            let mut factors = Factors {
                channel: [0.0; 7],
                active: Vec::new(),
                factor: f(0.0),
                convert_end: None,
                convert_judgements: Vec::new(),
                convert_left: 0.0,
                next_expiry: i64::MAX,
            };
            let (mut cursor, mut at) = (0, 0);
            let mut runs = Vec::new();
            while at < n {
                let time = chart.times[at] as i64;
                while cursor < firing.len() && event_times[firing[cursor]] as i64 <= time {
                    let event = firing[cursor];
                    let start = event_times[event];
                    factors.expire(start as i64);
                    let slot = &slots[order[event]];
                    for effect in &slot.effects {
                        let end = start + crate::num::window_ms(effect.seconds, slot.extension_ms);
                        let diff = f(effect.delta as f64 / 100000.0);
                        let channels = if effect.kind == 2000 {
                            vec![0]
                        } else {
                            effect.judgements.clone()
                        };
                        for channel in channels {
                            if channel == 0 {
                                factors.factor = f(factors.factor + diff);
                            } else {
                                factors.channel[channel] = f(factors.channel[channel] + diff);
                            }
                            factors.active.push(Active {
                                end,
                                channel,
                                delta: effect.delta,
                            });
                            factors.next_expiry = factors.next_expiry.min(end as i64);
                        }
                    }
                    cursor += 1;
                }
                factors.expire(time);
                let values = [
                    f(factors.factor + factors.channel[5]),
                    f(factors.factor + factors.channel[6]),
                ];
                let next = states.len();
                let state = *keys.entry(values.map(f64::to_bits)).or_insert_with(|| {
                    states.push(values);
                    next
                });
                // Expire at the next actual note, preserving reverse removal order.
                let boundary = firing
                    .get(cursor)
                    .map(|&event| event_times[event])
                    .into_iter()
                    .chain(factors.active.iter().map(|active| active.end))
                    .min();
                let end = boundary
                    .map_or(n, |time| chart.times.partition_point(|&note| note < time))
                    .max(at + 1);
                runs.push((at, end, state));
                at = end;
            }
            segments.push((index, runs));
        }
        if states.len() >= plan.representatives.len() {
            return None;
        }
        let mut regions = Vec::new();
        let mut at = 0;
        while at < n {
            let range = chart.range_of[at];
            let mut end = at + 1;
            while end < n && chart.range_of[end] == range {
                end += 1;
            }
            if range >= 0 {
                regions.push((at, end, range as usize));
            }
            at = end;
        }
        Some(Self {
            plan,
            states,
            segments,
            regions,
        })
    }
    pub(crate) fn score(
        &self,
        master: &Master,
        chart: &Chart,
        ctx: &Context,
        power: i32,
    ) -> Result<Option<Scores>, String> {
        if ctx.seeds != 1
            || ctx.nominal.is_some()
            || !ctx.draws.is_empty()
            || master.live.life_base <= 0.0
            || ctx
                .judgement
                .iter()
                .any(|&j| ![5, 6].contains(&j) || master.live.damage[j] != 0.0)
            || ctx
                .luck
                .iter()
                .any(|&value| !value.is_finite() || value <= 0.0)
        {
            return Ok(None);
        }
        let n = chart.notes.len();
        let generation = crate::cancellation_generation();
        let t = f(f(master.live.adjustment * power as f64) * chart.difficulty_factor);
        let combo = chart.combo(master, &ctx.judgement);
        let base: Vec<_> = (0..n)
            .map(|i| {
                let a = f(chart.note_frac[i] * t);
                let combo = f(ctx.gk[i] * combo[i]);
                f(f(chart.judge_frac[ctx.judgement[i]] * a) * combo)
            })
            .collect();
        let count = chart.full.converted as f64;
        let mut prefixes = Vec::new();
        for state in &self.states {
            let mut prefix = Vec::with_capacity(n + 1);
            let mut sum = 0.0;
            prefix.push(0.0);
            for i in 0..n {
                let live = state[ctx.judgement[i] - 5];
                let up = f(f(ctx.up[i] / ctx.luck[i]) + live);
                let value = f(f(f(ctx.luck[i]) * f(base[i] * up)) / count).floor();
                sum += value;
                if !value.is_finite() || value < 0.0 || sum > 9007199254740991.0 {
                    return Ok(None);
                }
                prefix.push(sum);
            }
            prefixes.push(prefix);
        }
        let mut scores = vec![0.0; 120];
        for (index, runs) in &self.segments {
            if generation != crate::cancellation_generation() {
                return Err("cancelled".into());
            }
            let mut score = 0.0;
            let mut range_score = vec![0.0; chart.range_percent.len()];
            for &(start, end, state) in runs {
                let prefix = &prefixes[state];
                score += prefix[end] - prefix[start];
                if score > 9007199254740991.0 {
                    return Ok(None);
                }
                for &(left, right, range) in &self.regions {
                    let (left, right) = (left.max(start), right.min(end));
                    if left < right {
                        range_score[range] += prefix[right] - prefix[left];
                    }
                }
            }
            for (range, value) in range_score.into_iter().enumerate() {
                score += (value * chart.range_percent[range] as f64 / 100.0).floor();
                if !score.is_finite() || score.abs() > 9007199254740991.0 {
                    return Ok(None);
                }
            }
            if score > 9007199254740991.0 {
                return Ok(None);
            }
            scores[*index] = score;
        }
        for (index, &source) in self.plan.sources.iter().enumerate() {
            scores[index] = scores[source];
        }
        Ok(Some(live::summarize(power, scores)))
    }
}
pub fn score_orders(
    master: &Master,
    chart: &Chart,
    ctx: &Context,
    power: i32,
    slots: &[Slot],
    settle: bool,
) -> Result<Scores, String> {
    score_orders_selected(master, chart, ctx, power, slots, settle, None, None, None)
}

pub(crate) fn nominal_mean_upper(
    master: &Master,
    chart: &Chart,
    ctx: &Context,
    power: i32,
    slots: &[Slot],
) -> Result<Option<f64>, String> {
    if ctx.nominal.is_none() || power <= 0 || chart.range_percent.iter().any(|&value| value < 0) {
        return Ok(None);
    }
    if let Some(upper) = nominal_linear_ceiling(master, chart, ctx, power, slots) {
        #[cfg(debug_assertions)]
        {
            let ordered = score_orders_selected(master, chart, ctx, power, slots, false, None, None, None)?;
            debug_assert!(ordered.mean <= upper, "nominal ordered score {} exceeds {upper}", ordered.mean);
        }
        return Ok(Some(upper));
    }
    let mut nonnegative = true;
    let scores = score_orders_selected(master, chart, ctx, power, slots, false, None, None, Some(&mut nonnegative))?;
    Ok((nonnegative && scores.mean.is_finite()).then_some(scores.mean))
}

fn nominal_grades(rows: &[usize]) -> Option<[bool; 7]> {
    let mut grades = [false; 7];
    for &grade in rows { *grades.get_mut(grade)? = true; }
    Some(grades)
}

struct NominalLinear {
    notes: Arc<OnceLock<PreparedNotes>>,
    live: Arc<crate::master::LiveTables>,
    fevers: Vec<(i32, i32)>,
    rank: Vec<i32>,
    converted: i32,
    difficulty: f64,
    base: f64,
    rush: f64,
    minimum_up: f64,
    prefix: [Vec<[f64; 2]>; 7],
}
impl NominalLinear {
    fn matches(&self, master: &Master, chart: &Chart) -> bool {
        Arc::ptr_eq(&self.notes, &chart.prepared_notes) && Arc::ptr_eq(&self.live, &master.live)
            && self.fevers == chart.setup.fevers && self.rank == chart.range_percent
            && self.converted == chart.full.converted && self.difficulty == chart.difficulty_factor
    }

    fn new(master: &Master, chart: &Chart, ctx: &Context, nominal: &Nominal) -> Option<Self> {
        let grades = nominal_grades(&ctx.judgement)?;
        let rounding = (1.0 + f32::EPSILON as f64).powi(20).next_up();
        let count = chart.full.converted as f64;
        if !(master.live.adjustment.is_finite() && master.live.adjustment > 0.0
            && chart.difficulty_factor.is_finite() && chart.difficulty_factor > 0.0 && count >= 1.0)
        { return None; }
        let combo = chart.combo(master, &ctx.judgement);
        let mut base = 0.0_f64;
        let mut rush = 0.0_f64;
        let mut minimum_up = f64::INFINITY;
        let mut prefix: [Vec<[f64; 2]>; 7] = std::array::from_fn(|grade| {
            let mut values = Vec::new();
            if grade == 0 || grades[grade] {
                values.reserve_exact(chart.notes.len() + 1);
                values.push([0.0; 2]);
            }
            values
        });
        for (i, &grade) in ctx.judgement.iter().enumerate() {
            let range = chart.range_of[i];
            let rank = if range < 0 { 1.0 }
                else { (1.0 + chart.range_percent[range as usize] as f64 / 100.0).next_up() };
            let terms = [chart.note_frac[i], chart.judge_frac[grade], f(ctx.gk[i] * combo[i]), rank,
                master.live.adjustment, chart.difficulty_factor, rounding];
            if terms.iter().any(|&term| !term.is_finite() || term < 0.0) { return None; }
            let scale = (terms.into_iter().fold(1.0_f64, |value, term| (value * term).next_up()) / count).next_up();
            let mut coefficient = 0.0_f64;
            for (mask, probabilities) in nominal.probabilities.iter().enumerate() {
                let probability = probabilities[i];
                let factor = if mask & 1 == 0 { 1.0 } else { nominal.rush_factor };
                let up = f(nominal.note_up[i] + if mask & 2 == 0 { 0.0 } else { nominal.rush_up });
                if !probability.is_finite() || probability < 0.0 || !factor.is_finite() || factor < 0.0
                    || !up.is_finite() || up < 0.0
                { return None; }
                let weight = ((scale * probability).next_up() * factor).next_up();
                coefficient = (coefficient + weight).next_up();
                base = (base + (weight * up).next_up()).next_up();
                if nominal.rush_up == 0.0 && mask & 2 != 0 {
                    rush = (rush + weight).next_up();
                }
                minimum_up = minimum_up.min(up);
            }
            for (channel, weights) in prefix.iter_mut().enumerate() {
                if let Some(&[below, above]) = weights.last() {
                    weights.push(if channel == 0 || channel == grade {
                        [(below + coefficient).next_down(), (above + coefficient).next_up()]
                    } else { [below, above] });
                }
            }
        }
        Some(Self { notes: Arc::clone(&chart.prepared_notes), live: Arc::clone(&master.live),
            fevers: chart.setup.fevers.clone(), rank: chart.range_percent.clone(), converted: chart.full.converted,
            difficulty: chart.difficulty_factor, base, rush, minimum_up, prefix })
    }
}

pub(crate) fn nominal_assignment_rows(
    master: &Master,
    chart: &Chart,
    ctx: &Context,
    width: usize,
    slots: [Vec<(usize, u32, &Slot, f64)>; 5],
) -> Option<(f64, Vec<f64>)> {
    let nominal = ctx.nominal.as_ref()?;
    if nominal.rush_up != 0.0 || !ctx.draws.is_empty()
        || master.live.life_base <= 0.0 || !(0.0..=1.0).contains(&master.live.life_onus)
        || chart.range_percent.iter().any(|&percent| percent < 0)
        || ctx.judgement.iter().any(|&grade| !matches!(grade, 5 | 6) || master.live.damage[grade] != 0.0)
    { return None; }
    let fixed_life = slots.iter().flatten().all(|(_, _, slot, _)| slot.recovery == 0);
    let has_cumulative = slots.iter().flatten().any(|(_, _, slot, _)| !slot.cumulative.is_empty());
    let grades = nominal_grades(&ctx.judgement)?;
    let linear = nominal.linear_scores.get_or_init(|| NominalLinear::new(master, chart, ctx, nominal)).as_ref()?;
    if !linear.matches(master, chart) { return None; }
    let mut rows = vec![0.0; 5 * width];
    let mut actions = 0usize;
    let mut magnitude = 0.0_f64;
    let mut ordinary_rows = HashMap::default();
    for (index, choices) in slots.into_iter().enumerate() {
        let mut max_actions = 0;
        let mut max_magnitude = 0.0_f64;
        for (column, role, slot, rush) in choices {
            if slot.recovery < 0 || !rush.is_finite() || rush < 0.0
                || !slot.extension_ms.is_finite() || slot.extension_ms < 0.0
                || slot.convert.as_ref().is_some_and(|effect| effect.judgements.iter().any(|&grade|
                    grades.get(grade).copied() == Some(true)
                        && (grade != 5 || has_cumulative && grade != effect.judgement)))
            { return None; }
            let (ordinary, count, absolute) = match ordinary_rows.entry(role) {
                std::collections::hash_map::Entry::Occupied(row) => *row.get(),
                std::collections::hash_map::Entry::Vacant(row) => {
                    *row.insert(linear.slot_upper(master, chart, ctx, slot, fixed_life)?)
                }
            };
            // Each option has at most eight Rush rows. The extra rounding
            // covers both its local sum and accumulation across the five slots.
            let rush = ((rush * linear.rush).next_up() * (1.0 + 32.0 * f32::EPSILON as f64)).next_up();
            rows[index * width + column] = (ordinary + rush).next_up();
            max_actions = max_actions.max(count);
            max_magnitude = max_magnitude.max(absolute);
        }
        actions += max_actions;
        magnitude = (magnitude + max_magnitude).next_up();
    }
    let base = linear.with_ordinary_error(actions, magnitude)?;
    let rounding = nominal_average_rounding(chart);
    rows.iter_mut().for_each(|value| *value = (*value * rounding).next_up());
    Some(((base * rounding).next_up(), rows))
}

fn nominal_linear_ceiling(master: &Master, chart: &Chart, ctx: &Context, power: i32, slots: &[Slot]) -> Option<f64> {
    let nominal = ctx.nominal.as_ref()?;
    let power_factor = f(f(master.live.adjustment * power as f64) * chart.difficulty_factor);
    if !power_factor.is_finite() || power_factor <= 0.0 { return None; }
    let fixed_life = slots.iter().all(|slot| slot.recovery == 0);
    let has_cumulative = slots.iter().any(|slot| !slot.cumulative.is_empty());
    let grades = nominal_grades(&ctx.judgement)?;
    let changes_grade = |slot: &Slot| slot.convert.as_ref().is_some_and(|effect| {
        let target = if has_cumulative { effect.judgement } else { 5 };
        effect.judgements.iter().any(|&grade| grade != target && grades.get(grade).copied() == Some(true))
    });
    if slots.len() != 5 || master.live.life_base <= 0.0 || !ctx.draws.is_empty()
        || !(0.0..=1.0).contains(&master.live.life_onus)
        || ctx.judgement.iter().any(|&grade| master.live.damage[grade] != 0.0)
        || slots.iter().any(|slot| slot.recovery < 0 || changes_grade(slot)
            || !slot.extension_ms.is_finite() || slot.extension_ms < 0.0
            || slot.effects.iter().any(|effect| !matches!(effect.kind, 2000 | 2004)
                || effect.delta < 0 || !effect.seconds.is_finite()))
    { return None; }
    let linear = nominal.linear_scores.get_or_init(|| NominalLinear::new(master, chart, ctx, nominal)).as_ref()?;
    if !linear.matches(master, chart) { return None; }
    let (mut score, mut actions, mut magnitude) = (0.0_f64, 0usize, 0.0_f64);
    for slot in slots {
        let (coefficient, count, absolute) = linear.slot_upper(master, chart, ctx, slot, fixed_life)?;
        score = (score + coefficient).next_up();
        actions += count;
        magnitude = (magnitude + absolute).next_up();
    }
    let score = (score + linear.with_ordinary_error(actions, magnitude)?).next_up();
    let score = ((score * power as f64).next_up() * nominal_average_rounding(chart)).next_up();
    (score.is_finite() && score < i32::MAX as f64).then_some(score)
}

fn nominal_average_rounding(chart: &Chart) -> f64 {
    (1.0 + (chart.notes.len() + 120) as f64 * 8.0 * f64::EPSILON).next_up()
}

impl NominalLinear {
    fn with_ordinary_error(&self, actions: usize, magnitude: f64) -> Option<f64> {
        let gamma = (actions as f64 * 2.0_f64.powi(-24)).next_up();
        if gamma >= 0.02 { return None; }
        let error = ((magnitude * gamma).next_up() / (1.0 - gamma)).next_up();
        if self.minimum_up < error { return None; }
        Some((self.base + (error * self.prefix[0].last()?[1]).next_up()).next_up())
    }

    fn slot_upper(&self, master: &Master, chart: &Chart, ctx: &Context, slot: &Slot, fixed_life: bool) -> Option<(f64, usize, f64)> {
        let mut actions = 0;
        let mut magnitude = 0.0_f64;
        let mut score = 0.0_f64;
        let mut paired = vec![false; slot.effects.len()];
        for (index, effect) in slot.effects.iter().enumerate() {
            if !matches!(effect.kind, 2000 | 2004) || effect.delta < 0 || !effect.seconds.is_finite() {
                return None;
            }
            if paired[index] || fixed_life && effect.gate.blocks(master.live.life_base) { continue; }
            let mut mill = effect.delta;
            if !fixed_life && effect.gate.kind == 1 {
                if let Some((other, alternate)) = slot.effects.iter().enumerate().skip(index + 1)
                    .find(|&(other, alternate)| !paired[other] && alternate.gate.kind == 1
                        && alternate.gate.value == effect.gate.value
                        && alternate.gate.positive != effect.gate.positive
                        && alternate.kind == effect.kind && alternate.seconds == effect.seconds
                        && alternate.judgements == effect.judgements)
                {
                    paired[other] = true;
                    mill = mill.max(alternate.delta);
                }
            }
            let duration = crate::num::window_ms(effect.seconds, slot.extension_ms);
            let delta = f(mill as f64 / 100000.0);
            let channels = if effect.kind == 2000 { &[0][..] } else { effect.judgements.as_slice() };
            if duration < 0 || delta > 1000.0 || channels.iter().any(|&channel| channel >= 7) { return None; }
            actions += 2 * channels.len();
            magnitude = (magnitude + 2.0 * delta * channels.len() as f64).next_up();
            // Each actor occupies each of the five events in one fifth of the orders.
            for &(_, from) in chart.full.events.iter().take(5) {
                let start = chart.times.partition_point(|&time| time < from);
                let expires = from.checked_add(duration)?;
                let end = chart.times.partition_point(|&time| time < expires);
                for &channel in channels {
                    let prefix = &self.prefix[channel];
                    if !prefix.is_empty() {
                        let weight = (prefix[end][1] - prefix[start][0]).next_up();
                        score = (score + (weight * (delta / 5.0).next_up()).next_up()).next_up();
                    }
                }
            }
        }
        if !slot.cumulative.is_empty() {
            for effect in &slot.cumulative {
                if effect.unit <= 0 || effect.cap < 0 || effect.value < 0 || !effect.seconds.is_finite() {
                    return None;
                }
                let steps = ((chart.notes.len() as i32) / effect.unit).min(effect.cap);
                if effect.value.checked_mul(steps)? > 1_000_000 { return None; }
            }
            let last = *self.prefix[0].last()?;
            let (mut max_actions, mut max_magnitude) = (0usize, 0.0_f64);
            for &(_, start) in chart.full.events.iter().take(5) {
                let commands = live::nominal_slot_commands(&chart.times, start, slot, &ctx.judgement);
                let mut absolute = 0.0_f64;
                for command in &commands {
                    let delta = f(command.delta as f64 / 100000.0);
                    absolute = (absolute + delta.abs()).next_up();
                    if delta == 0.0 { continue; }
                    let first = chart.times.partition_point(|&note| note < command.time);
                    let weight = if delta > 0.0 { (last[1] - self.prefix[0][first][0]).next_up() }
                        else { (last[0] - self.prefix[0][first][1]).next_down().max(0.0) };
                    score = (score + (weight * (delta / 5.0).next_up()).next_up()).next_up();
                }
                max_actions = max_actions.max(commands.len());
                max_magnitude = max_magnitude.max(absolute);
            }
            actions += max_actions;
            magnitude = (magnitude + max_magnitude).next_up();
        }
        Some((score.max(0.0), actions, magnitude))
    }
}

#[allow(clippy::too_many_arguments)]
fn score_orders_selected(
    master: &Master,
    chart: &Chart,
    ctx: &Context,
    power: i32,
    slots: &[Slot],
    settle: bool,
    selected: Option<&[usize]>,
    mut range_observer:Option<&mut [[f64;3];120]>,
    mut nonnegative: Option<&mut bool>,
) -> Result<Scores, String> {
    if !ctx.draws.is_empty() {
        let plan = selected
            .is_none()
            .then(|| NoteScorePlan::new(chart, slots))
            .flatten();
        let mut scores = vec![0.0; 120];
        for draw in &ctx.draws {
            let planned = plan
                .as_ref()
                .map(|plan| plan.score(master, chart, draw, power))
                .transpose()?
                .flatten();
            let result = if let Some(scores) = planned {
                scores
            } else {
                score_orders_selected(master, chart, draw, power, slots, settle, selected, None, None)?
            };
            for (order, &value) in result.scores.iter().enumerate() {
                scores[order] += value / ctx.seeds as f64;
            }
        }
        return Ok(live::summarize(power, scores));
    }
    if ctx.seeds != 1 && ctx.nominal.is_none() {
        return Err(
            "Gekisou expectation requires outcome probabilities or individual draws".into(),
        );
    }
    let generation = crate::cancellation_generation();
    // Full single-seed plays can reuse the sparse note states used for multiple draws.
    if range_observer.is_none() && chart.luck
        && selected.is_none()
        && ctx.seeds == 1
        && ctx.nominal.is_none()
        && master.live.life_base > 0.0
    {
        if let Some(plan) = NoteScorePlan::new(chart, slots) {
            if generation != crate::cancellation_generation() {
                return Err("cancelled".into());
            }
            if let Some(scores) = plan.score(master, chart, ctx, power)? {
                if generation != crate::cancellation_generation() {
                    return Err("cancelled".into());
                }
                return Ok(scores);
            }
        }
    }
    let n = chart.notes.len();
    let t = f(f(master.live.adjustment * power as f64) * chart.difficulty_factor);
    let count = chart.full.converted as f64;
    let onus = master.live.life_onus;
    let damage = &master.live.damage;
    let event_times: Vec<_> = chart.full.events.iter().map(|e| e.1).collect();
    let mut firing: Vec<_> = (0..event_times.len().min(5)).collect();
    firing.sort_by_key(|&i| (event_times[i], i));
    let note_a: Vec<_> = chart.note_frac.iter().map(|&frac| f(frac * t)).collect();
    let normal_combo = chart.combo(master, &ctx.judgement);
    let combo: Vec<_> = ctx
        .gk
        .iter()
        .zip(normal_combo.iter())
        .map(|(&g, &c)| f(g * c))
        .collect();
    let settle_nominal = settle && ctx.nominal.is_some() && chart.range_percent.iter()
        .zip(&chart.setup.missions).any(|(&percent, &mission)| mission == 2 && percent % 100 != 0);
    let mut outcomes = vec![0.0; if settle_nominal { n * 4 } else { 0 }];
    let mut remainders = HashMap::default();
    let ranges = chart.range_percent.len();
    let mut scores = vec![0.0; 120];
    let mut range_score = vec![0.0; ranges];
    let plan = live::plan(slots);
    let mut settlement = ctx.nominal.as_ref().filter(|_| settle_nominal)
        .map(|nominal| nominal.recorded.input.clone());
    let note_index: HashMap<_, _> = if settlement.is_some() {
        chart.notes.iter().enumerate().map(|(i, note)| (note.id, i)).collect()
    } else { HashMap::default() };
    let native_life=range_observer.is_some()&&ctx.life.is_some();
    let needs_life = !native_life && (ctx.judgement.iter().any(|&j| damage[j] != 0.0)
        || slots
            .iter()
            .flat_map(|s| &s.effects)
            .any(|e| e.gate.kind != 0));
    let mut life_cache = HashMap::<[i32; 5], (Vec<i32>, Vec<i32>)>::default();
    let ordinary = slots.iter().any(|slot| !slot.cumulative.is_empty()).then(|| live::Input {
        clock: live::FrameClock::default(), times: chart.times.clone(), note_frac: chart.note_frac.clone(),
        ap_combo: normal_combo.to_vec(), combo_table: master.live.combo.get(&0).cloned().unwrap_or_default(),
        judge_frac: chart.judge_frac, converted_count: chart.full.converted as usize,
        difficulty_factor: chart.difficulty_factor, adjustment: master.live.adjustment,
        skill_times: event_times.clone(), life_base: master.live.life_base, life_onus: master.live.life_onus,
        damage: *damage, power, slots: slots.to_vec(), judgements: Some(ctx.judgement.to_vec()), assist: 1.0, luck_percent: 100.0,
    });
    for &order_index in &plan.representatives {
        if selected.is_some_and(|orders| !orders.iter().any(|&order|plan.sources[order]==order_index)) {
            continue;
        }
        if generation != crate::cancellation_generation() {
            return Err("cancelled".into());
        }
        let order = &live::orders()[order_index];
        let recoveries = order.map(|slot| slots.get(slot).map_or(0, |s| s.recovery));
        let lives = if needs_life {
            Some(&*life_cache.entry(recoveries).or_insert_with(|| {
                let mut life = Life::new(master.live.life_base as i32, *damage, chart.music_length);
                let mut note = vec![0; n];
                let mut gate = vec![0; event_times.len()];
                let (mut i, mut event) = (0, 0);
                while i < n || event < firing.len() {
                    let frame = (if i < n {
                        core::frame(chart.times[i])
                    } else {
                        i32::MAX
                    })
                    .min(if event < firing.len() {
                        core::frame(event_times[firing[event]])
                    } else {
                        i32::MAX
                    });
                    while i < n && core::frame(chart.times[i]) == frame {
                        life.note_damage(chart.times[i], ctx.judgement[i]);
                        note[i] = life.at(chart.times[i]);
                        i += 1;
                    }
                    let start = event;
                    while event < firing.len() && core::frame(event_times[firing[event]]) == frame {
                        let key = firing[event];
                        life.recovery(event_times[key], slots[order[key]].recovery, true);
                        event += 1;
                    }
                    for &key in &firing[start..event] {
                        gate[key] = life.at(live::frame_time(event_times[key]));
                    }
                }
                (note, gate)
            }))
        } else {
            None
        };
        let mut factors = Factors {
            channel: [0.0; 7],
            active: Vec::new(),
            factor: if native_life {f(1.0)}else{f(0.0)},
            convert_end: None,
            convert_judgements: Vec::new(),
            convert_left: 0.0,
            next_expiry: i64::MAX,
        };
        let mut converted = ordinary.as_ref().map_or_else(|| ctx.judgement.to_vec(), |input|
            live::converted_judgements(input, order, &ctx.judgement));
        let mut cumulative = ordinary.as_ref().map_or_else(Vec::new, |input|
            live::cumulative_note_commands(input, order, &converted)).into_iter().peekable();
        let mut prepared = 0;
        let mut cursor = 0;
        let mut score = 0.0;
        range_score.fill(0.0);
        for i in 0..=n {
            let time = if i < n {
                chart.times[i] as i64
            } else {
                1 << 53
            };
            while cursor < firing.len() && event_times[firing[cursor]] as i64 <= time {
                let event = firing[cursor];
                let start = event_times[event];
                while cumulative.peek().is_some_and(|command| command.time <= start) {
                    let command = cumulative.next().unwrap();
                    factors.factor = f(factors.factor + f(command.delta as f64 / 100000.0));
                }
                factors.expire(start as i64);
                if let Some(slot) = slots.get(order[event]) {
                    for effect in &slot.effects {
                        if effect
                            .gate
                            .blocks(if native_life {ctx.live_life.as_ref().map_or(master.live.life_base,|values|values[event] as f64)}else{lives.map_or(master.live.life_base, |l| l.1[event] as f64)})
                        {
                            continue;
                        }
                        let end = start + crate::num::window_ms(effect.seconds, slot.extension_ms);
                        let diff = f(effect.delta as f64 / 100000.0);
                        let channels = if effect.kind == 2000 {
                            vec![0]
                        } else {
                            effect.judgements.clone()
                        };
                        for channel in channels {
                            if channel == 0 {
                                factors.factor = f(factors.factor + diff);
                            } else {
                                factors.channel[channel] = f(factors.channel[channel] + diff);
                            }
                            factors.active.push(Active {
                                end,
                                channel,
                                delta: effect.delta,
                            });
                            factors.next_expiry = factors.next_expiry.min(end as i64);
                        }
                    }
                    if let Some(convert) = &slot.convert {
                        factors.convert_end = Some(
                            start
                                + crate::num::window_ms(
                                    slot.effects.first().map(|e| e.seconds).unwrap_or(5.0),
                                    slot.extension_ms,
                                ),
                        );
                        factors.next_expiry = factors
                            .next_expiry
                            .min(factors.convert_end.unwrap() as i64);
                        factors.convert_judgements = convert.judgements.clone();
                        factors.convert_left = convert.limit.unwrap_or(f64::INFINITY);
                    }
                }
                cursor += 1;
            }
            if i == n {
                break;
            }
            factors.expire(time);
            while cumulative.peek().is_some_and(|command| command.time as i64 <= time) {
                let command = cumulative.next().unwrap();
                factors.factor = f(factors.factor + f(command.delta as f64 / 100000.0));
            }
            if prepared <= i {
                let mut end = i + 1;
                while end < n && chart.times[end] as i64 == time {
                    end += 1;
                }
                for judgement in &mut converted[i..end] {
                    if ordinary.is_none() && factors.convert_end.is_some()
                        && factors.convert_left > 0.0
                        && factors.convert_judgements.contains(judgement)
                    {
                        *judgement = 5;
                        factors.convert_left -= 1.0;
                    }
                }
                prepared = end;
            }
            let judgement = converted[i];
            let c = f(f(chart.judge_frac[judgement] * note_a[i]) * combo[i]);
            let live = f(factors.factor + factors.channel[judgement]);
            let mut x = 0.0;
            if let Some(nominal) = &ctx.nominal {
                for mask in 0..4 {
                    let up = f(f(
                        nominal.note_up[i] + if mask & 2 != 0 { nominal.rush_up } else { 0.0 }
                    ) + live);
                    let mut value = f(f(f(if mask & 1 != 0 {
                        nominal.rush_factor
                    } else {
                        1.0
                    }) * f(c * up))
                        / count)
                    .floor();
                    if if native_life {ctx.life.as_ref().unwrap()[i]}else{lives.map_or(master.live.life_base as i32, |l| l.0[i])} <= 0 {
                        value = f(onus * value).floor();
                    }
                    if let Some(valid) = &mut nonnegative { **valid &= value >= 0.0 && value.is_finite(); }
                    if settle_nominal { outcomes[4 * i + mask] = value; }
                    x += nominal.probabilities[mask][i] * value;
                }
            } else {
                let up = if native_life {live}else{f(f(ctx.up[i] / ctx.luck[i]) + live)};
                x = f(f(f(ctx.luck[i]) * f(c * up)) / count).floor();
                if if native_life {ctx.life.as_ref().unwrap()[i]}else{lives.map_or(master.live.life_base as i32, |l| l.0[i])} <= 0 {
                    x = f(onus * x).floor();
                }
            }
            score += x;
            let range = chart.range_of[i];
            if range >= 0 {
                range_score[range as usize] += x;
            }
        }
        for (range, &value) in range_score.iter().enumerate() {
            if ctx.nominal.is_some() && chart.setup.missions[range] == 2 {
                let remainder = if settle_nominal && chart.range_percent[range] % 100 != 0 {
                    rank_remainder(
                        chart,
                        settlement.as_mut().unwrap(),
                        range,
                        &outcomes,
                        &mut remainders,
                        &note_index,
                    )?
                } else {
                    0.0
                };
                score += value * chart.range_percent[range] as f64 / 100.0 - remainder;
            } else {
                score += (value * chart.range_percent[range] as f64 / 100.0).floor();
            }
        }
        scores[order_index] = score;
        if let Some(observer)=&mut range_observer {observer[order_index]=std::array::from_fn(|i|range_score.get(i).copied().unwrap_or(0.0));}
    }
    for (index, &source) in plan.sources.iter().enumerate() {
        scores[index] = scores[source];
        if let Some(observer)=&mut range_observer {observer[index]=observer[source];}
    }
    Ok(live::summarize(power, scores))
}

/// Damage-bearing fixed-seed plays need per-order LIFE and skill replay.
/// Zero-seed Luck expectations retain their separate probability model.
pub fn uses_full_replay(master: &Master, chart: &Chart, seeds: &[i32]) -> bool {
    (!chart.luck || !seeds.is_empty())
        && (master.live.life_base <= 0.0
            || chart
                .judgements
                .iter()
                .any(|&j| master.live.damage[j] > 0.0))
}

/// Complete replay scores and mean range scores over the same orders and seeds.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayedScores {
    #[serde(flatten)]
    pub scores: Scores,
    pub range_scores: [f64; 3],
    #[serde(skip)]
    pub(crate) base_and_bonus: Option<[f64; 2]>,
}

/// The fixed placement award is rounded per order, so it cannot be recovered
/// from average section scores. Retain both means while the orders are here.
fn deterministic_score_parts(
    master: &Master,
    chart: &Chart,
    rows: impl Iterator<Item = ReplayValue>,
) -> Option<[f64; 2]> {
    if chart.luck || chart.range_percent.len() != 3
        || !crate::rewards::deterministic_ranges(master, chart)
            .is_some_and(|ranges| ranges.windows(2).all(|pair| pair[0].1 < pair[1].0))
    {
        return None;
    }
    let mut totals = [0.0; 2];
    let mut count = 0;
    for (score, ranges) in rows {
        let mut base = score as i32;
        for (raw, &percent) in ranges.into_iter().zip(&chart.range_percent) {
            let bonus = crate::num::i32((i64::from(raw as i32) * i64::from(percent)) as f64 / 100.0);
            base = base.wrapping_sub(bonus);
            totals[1] += f64::from(bonus);
        }
        totals[0] += f64::from(base);
        count += 1;
    }
    (count == 120).then(|| totals.map(|value| value / f64::from(count)))
}

pub(crate) fn replay_order(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    power: i32,
    order_index: usize,
) -> Result<(f64, [f64; 3]), String> {
    replay_order_mode(master, chart, deck, power, order_index, (0, false)).map(|value| (value.score, value.ranges))
}
pub(crate) struct ReplayedOrder {
    pub valid:bool,
    pub cleared: bool,
    pub ranks:[i32;3],
    pub score: f64,
    pub base_score:f64,
    pub ranges: [f64; 3],
    pub combos: [i32; 3],
    pub perfects:[i32;3],
    pub missions: [i32; 3],
    pub combo_frames: Vec<i32>,
}
pub(crate) fn replay_order_mode(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    power: i32,
    order_index: usize,
    mode: (i32, bool),
) -> Result<ReplayedOrder, String> {
    replay_order_scene(master,chart,deck,power,order_index,mode,None)
}
pub(crate) fn replay_order_scene(master:&Master,chart:&Chart,deck:&[Performer],power:i32,order_index:usize,
    mode:(i32,bool),scene:Option<&sections::ReplayScene<'_>>)->Result<ReplayedOrder,String> {
    replay_order_until(master, chart, deck, power, order_index, mode, (scene, f64::INFINITY))
        .map(|value| value.expect("unlimited replay"))
}

fn order_model<'a>(
    master: &'a Master,
    chart: &Chart,
    deck: &[Performer],
    power: i32,
    order_index: usize,
    seed: i32,
) -> Result<Model<'a>, String> {
    let order = live::orders().get(order_index)
        .ok_or_else(|| format!("ordinary skill order {order_index} out of range"))?;
    let events = chart
        .full
        .events
        .iter()
        .map(|&(event, time)| {
            order
                .get(event)
                .copied()
                .map(|member| (member, time))
                .ok_or_else(|| format!("ordinary skill event {event} out of range"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut params = chart.params();
    params.power = power;
    params.music_type = chart.music_type;
    let mut model = Model::with_prepared_notes(
        master,
        deck,
        chart.prepared_notes(),
        &events,
        params,
        Some(&chart.setup),
        (seed, false, None),
    )?;
    chart.fixed_life(&mut model);
    Ok(model)
}

pub(crate) fn replay_order_until(master:&Master,chart:&Chart,deck:&[Performer],power:i32,order_index:usize,
    mode:(i32,bool), limit:(Option<&sections::ReplayScene<'_>>,f64))->Result<Option<ReplayedOrder>,String> {
    let (scene, deadline) = limit;
    let (seed, trace_combo) = mode;
    let mut model = order_model(master, chart, deck, power, order_index, seed)?;
    let mut displaced=HashMap::default();
    if let Some(scene)=scene {
        model.just_window=scene.window.cloned();
        if let Some(opponents)=scene.opponents {model.gk.as_mut().unwrap().section_opponents=Some(Arc::new(opponents.clone()));}
        if let Some(inputs)=scene.deliveries {
            for (note,&grade) in chart.notes.iter().zip(&chart.judgements) {
                if grade!=6 {continue;}
                let original=chart.play.frames.partition_point(|frame|frame.time_ms<note.time_ms);
                let Some(&target)=inputs.get(&note.id).filter(|&&target|target!=chart.play.frames[original].time_ms) else{continue;};
                if !chart.setup.fevers.iter().zip(&chart.setup.missions).any(|(&(start,end),&mission)|mission==3 && start<=target && target<end) {
                    return Ok(Some(ReplayedOrder {valid:false,cleared:false,ranks:[1;3],score:0.0,base_score:0.0,ranges:[0.0;3],combos:[0;3],perfects:[0;3],missions:[0;3],combo_frames:Vec::new()}));
                }
                let delivered=chart.play.frames.partition_point(|frame|frame.time_ms<target);
                let before=if delivered==0 {0}else{chart.play.frames[delivered-1].time_ms+1};
                displaced.insert(note.id,(note.judgement_type,note.time_ms,before,chart.play.frames[delivered].time_ms));
            }
        }
        if !displaced.is_empty() && model.just_window.is_none() {model.just_window=Some(crate::just_window::Trace::new(master));}
    }
    let generation = crate::cancellation_generation();
    let mut combo_frames = Vec::new();
    for (k, frame) in chart.play.frames.iter().enumerate() {
        if generation != crate::cancellation_generation() {
            return Err("cancelled".into());
        }
        if k & 63 == 0 && crate::clock::deadline_expired(deadline) {
            return Ok(None);
        }
        let count = if trace_combo { model.gk.as_ref().map_or(0, |g| g.controller.combo_bonus_count()) } else { 0 };
        let reachable=|model:&Model<'_>|frame.judged.iter().filter_map(|note|displaced.get(&note.note_id)).all(|&(kind,note,first,last)|
            model.just_window.as_ref().and_then(|trace|trace.current.get(&kind)).is_some_and(|&(before,after)|first.max(note-before)<=last.min(note+after)));
        if !displaced.is_empty() && !reachable(&model) {return Ok(Some(ReplayedOrder {valid:false,cleared:false,ranks:[1;3],score:0.0,base_score:0.0,ranges:[0.0;3],combos:[0;3],perfects:[0;3],missions:[0;3],combo_frames:Vec::new()}));}
        if scene.is_some_and(|scene|scene.window.is_some()) {if let Some(trace)=&mut model.just_window {trace.record_probe(k);}}
        model.frame(frame.time_ms, &frame.judged, chart.play.dt[k])?;
        if !displaced.is_empty() && !reachable(&model) {return Ok(Some(ReplayedOrder {valid:false,cleared:false,ranks:[1;3],score:0.0,base_score:0.0,ranges:[0.0;3],combos:[0;3],perfects:[0;3],missions:[0;3],combo_frames:Vec::new()}));}
        if let Some(g) = model.gk.as_ref().filter(|_| trace_combo) {
            combo_frames.extend(g.controller.combo_bonus_times(count).map(|time| live::FrameClock::default().frame_time(time)));
        }
    }
    let mut ranges = [0.0; 3];
    let mut combos = [0; 3];
    let mut perfects=[0;3];
    let mut missions = [0; 3];
    let mut ranks=[1;3];
    if let Some(g) = &model.gk {
        for (score, state) in ranges.iter_mut().zip(&g.controller.states) {
            *score = state.score() as f64;
        }
        for (combo, state) in combos.iter_mut().zip(&g.controller.states) { *combo = state.max_combo; }
        for (perfect,state) in perfects.iter_mut().zip(&g.controller.states) {*perfect=state.perfect;}
        for ((value, state), &mission) in missions.iter_mut().zip(&g.controller.states).zip(&chart.setup.missions) {
            *value = match mission { 1 => state.max_combo, 2 => state.luck.total_bonus, 3 => state.just, _ => 0 };
        }
        for bonus in &g.rank_bonus {if bonus.range<3 {ranks[bonus.range]=bonus.rank;}}
    }
    let valid=scene.and_then(|scene|scene.minimum).is_none_or(|policy|model.just_window.as_ref().and_then(|trace|trace.window(policy)).is_none_or(|window|window.meets_target));
    let bonus=model.gk.as_ref().map_or(0,|g|g.rank_bonus.iter().fold(0_i32,|sum,row|sum.wrapping_add(row.bonus)));
    Ok(Some(ReplayedOrder { valid, cleared: model.life.current > 0, ranks, score: model.score.score.score as f64,base_score:model.score.score.score.wrapping_sub(bonus) as f64, ranges, combos,perfects, missions, combo_frames }))
}
type ReplayValue = (f64, [f64; 3]);
type ReplayObserver<'a> = dyn Fn(f64, usize, f64) -> bool + Sync + 'a;
type ReplayDetail<'a> = dyn Fn(&Model<'_>, &[usize]) + Sync + 'a;
struct ReplayTree<'a,const SECTIONS:bool,const COUNTS:bool=false> {
    chart: &'a Chart,
    events: &'a [Vec<(usize, i32)>],
    chronological: Vec<usize>,
    generation: u64,
    deadline: f64,
    observe: Option<&'a ReplayObserver<'a>>,
    upper: &'a [f64],
    multiplicities: &'a [usize],
    stopped: AtomicBool,
    detail: Option<&'a ReplayDetail<'a>>,
}
struct OrderSplit {
    at: usize,
    frame: usize,
    end: usize,
}
struct ReplayBranch {
    representative: usize,
    from: usize,
    until: usize,
    next: ReplayBranchEnd,
}
enum ReplayBranchEnd {
    Orders(Vec<usize>),
    Split(Vec<ReplayBranch>),
}

impl<const SECTIONS:bool,const COUNTS:bool> ReplayTree<'_,SECTIONS,COUNTS> {
    fn advance(&self, model: &mut Model<'_>, from: usize, to: usize) -> Result<bool, String> {
        let sparse = !SECTIONS && !COUNTS && model.sparse_inputs();
        let next = sparse.then(|| self.chart.sparse_inputs());
        let (mut k, mut quiet, mut visited) = (from, 0, 0usize);
        while k < to {
            if self.generation != crate::cancellation_generation() {
                return Err("cancelled".into());
            }
            if visited & 63 == 0 && (self.stopped.load(Ordering::Relaxed)
                || crate::clock::deadline_expired(self.deadline))
            {
                return Ok(false);
            }
            visited += 1;
            let frame = &self.chart.play.frames[k];
            if SECTIONS { if let Some(trace)=&mut model.just_window {trace.record_probe(k);} }
            if COUNTS { model.count_frame(frame.time_ms, &frame.judged, self.chart.play.dt[k])?; }
            else { model.frame(frame.time_ms, &frame.judged, self.chart.play.dt[k])?; }
            quiet = if sparse && model.inputs_settled() { quiet + 1 } else { 0 };
            let until = if quiet >= 2 {
                self.chart.idle_until(model, k, next.unwrap()[k + 1].min(to)).max(k + 1)
            } else { k + 1 };
            if until > k + 1 { model.idle_frame(self.chart.play.frames[until - 1].time_ms)?; }
            k = until;
        }
        Ok(true)
    }
    fn order_split(&self, orders: &[usize], fixed: usize) -> Option<OrderSplit> {
        let representative = &self.events[orders[0]];
        let at = (fixed..self.chronological.len()).find(|&at| {
            let event = self.chronological[at];
            orders.iter().any(|&order| self.events[order][event].0 != representative[event].0)
        })?;
        let time = representative[self.chronological[at]].1;
        let frame = self.chart.play.frames.partition_point(|frame| frame.time_ms < time);
        let time = self.chart.play.frames.get(frame)?.time_ms;
        let end = self.chronological.partition_point(|&event| representative[event].1 <= time);
        Some(OrderSplit { at, frame, end })
    }

    fn order_groups(&self, orders: &[usize], split: &OrderSplit) -> impl Iterator<Item = Vec<usize>> {
        let mut groups = std::collections::BTreeMap::<Vec<usize>, Vec<usize>>::new();
        for &order in orders {
            let key = self.chronological[split.at..split.end]
                .iter()
                .map(|&event| self.events[order][event].0)
                .collect();
            groups.entry(key).or_default().push(order);
        }
        groups.into_values()
    }

    fn prepare_branch(&self, orders: Vec<usize>, from: usize, fixed: usize, prioritize: bool) -> ReplayBranch {
        let representative = orders[0];
        if let Some(split) = self.order_split(&orders, fixed) {
            let mut groups: Vec<_> = self.order_groups(&orders, &split).collect();
            if prioritize {
                // Settle the largest per-order allowances first so their
                // actual scores can reduce the remaining certified bound.
                let allowance = |group: &[usize]| {
                    let total: f64 = group.iter().map(|&order| self.upper[order]).sum();
                    let count: usize = group.iter().map(|&order| self.multiplicities[order]).sum();
                    total / count as f64
                };
                groups.sort_by(|a, b| allowance(b).total_cmp(&allowance(a)));
            }
            let children = groups.into_iter()
                .map(|group| self.prepare_branch(group, split.frame, split.end, prioritize)).collect();
            ReplayBranch { representative, from, until: split.frame, next: ReplayBranchEnd::Split(children) }
        } else {
            ReplayBranch { representative, from, until: self.chart.play.frames.len(), next: ReplayBranchEnd::Orders(orders) }
        }
    }

    fn complete_orders(&self, model: &Model<'_>, orders: &[usize], values: &mut [ReplayValue]) -> bool {
        if let Some(detail) = self.detail { detail(model, orders); }
        let mut ranges = [0.0; 3];
        if let Some(g) = &model.gk {
            for (score, state) in ranges.iter_mut().zip(&g.controller.states) {
                *score = state.score() as f64;
            }
        }
        let score = model.score.score.score as f64;
        if self.observe.is_some_and(|observe| {
            !observe(
                score,
                orders.iter().map(|&order| self.multiplicities[order]).sum(),
                orders.iter().fold(0.0_f64, |sum, &order| (sum + self.upper[order]).next_down()),
            )
        }) {
            self.stopped.store(true, Ordering::Relaxed);
            return false;
        }
        for &order in orders {
            values[order] = (score, ranges);
        }
        true
    }

    fn visit_prepared(&self, model: Model<'_>, branch: &ReplayBranch, values: &mut [ReplayValue]) -> Result<bool, String> {
        self.visit_prepared_from(model, branch, branch.from, values)
    }

    fn visit_prepared_from(&self, mut model: Model<'_>, branch: &ReplayBranch, from: usize, values: &mut [ReplayValue])
        -> Result<bool, String> {
        if self.stopped.load(Ordering::Relaxed) || !self.advance(&mut model, from, branch.until)? {
            return Ok(false);
        }
        match &branch.next {
            ReplayBranchEnd::Orders(orders) => Ok(self.complete_orders(&model, orders, values)),
            ReplayBranchEnd::Split(children) => {
                let (last, others) = children.split_last().unwrap();
                for child in others {
                    let mut copy = model.clone();
                    copy.set_event_members(&self.events[child.representative]);
                    if !self.visit_prepared(copy, child, values)? { return Ok(false); }
                }
                model.set_event_members(&self.events[last.representative]);
                self.visit_prepared(model, last, values)
            }
        }
    }

    fn visit(
        &self,
        mut model: Model<'_>,
        orders: &[usize],
        from: usize,
        fixed: usize,
        values: &mut [ReplayValue],
    ) -> Result<bool, String> {
        if self.stopped.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if self.deadline.is_finite() {
            if self.generation != crate::cancellation_generation() {
                return Err("cancelled".into());
            }
            if crate::clock::deadline_expired(self.deadline) {
                return Ok(false);
            }
        }
        let split = self.order_split(orders, fixed);
        let until = split.as_ref().map_or(self.chart.play.frames.len(), |split| split.frame);
        if !self.advance(&mut model, from, until)? {
            return Ok(false);
        }
        let Some(split) = split else {
            return Ok(self.complete_orders(&model, orders, values));
        };
        let mut groups = self.order_groups(orders, &split).peekable();
        while let Some(orders) = groups.next() {
            if groups.peek().is_none() {
                model.set_event_members(&self.events[orders[0]]);
                return self.visit(model, &orders, until, split.end, values);
            }
            let mut branch = model.clone();
            branch.set_event_members(&self.events[orders[0]]);
            if !self.visit(branch, &orders, until, split.end, values)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
/// Replay complete skill, conversion and LIFE state for each ordinary order
/// and requested lottery seed, retaining each note's original LIFE snapshot.
pub(crate) fn seed_actor(master:&Master,chart:&Chart,actor:&Performer)->bool { factored::seed_actor(master,chart,actor) }

pub(crate) fn sample_ceiling(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
    power: i32,
) -> Result<Option<f64>, String> {
    factored::sample_ceiling(master, chart, deck, seeds, power)
}

pub(crate) fn score_distribution(
    master: &Master, chart: &Chart, deck: &[Performer], seeds: &[i32], power: i32, keep_ranges: bool,
) -> Result<std::collections::BTreeMap<[i32; 4], usize>, String> {
    if let Some(counts) = factored::score_distribution(master, chart, deck, seeds, power, keep_ranges)? {
        return Ok(counts);
    }
    let mut counts = std::collections::BTreeMap::new();
    for row in sections::replay(master, chart, deck, seeds, power, None, None)? {
        let [a, b, c] = if keep_ranges { row.sections.map(|section| section.score) } else { [0; 3] };
        *counts.entry([row.total_score as i32, a, b, c]).or_default() += 1;
    }
    Ok(counts)
}

pub fn replay_orders(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
    power: i32,
) -> Result<ReplayedScores, String> {
    replay_orders_observed(master, chart, deck, seeds, power, None).map(Option::unwrap)
}

/// Completed leaf orders carry their multiplicity in the native 120-order set.
pub(crate) fn replay_orders_with_cutoff(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
    power: i32,
    observe: &(dyn Fn(f64, usize) -> bool + Sync),
) -> Result<Option<ReplayedScores>, String> {
    replay_orders_observed(master, chart, deck, seeds, power, Some(observe))
}

pub(crate) fn replay_random(master:&Master,chart:&Chart,deck:&[Performer])->bool {
    chart.luck || replay_random_skills(master,chart,deck)
}
pub(crate) fn replay_random_skills(master:&Master,chart:&Chart,deck:&[Performer])->bool {
    replay_condition(master,chart,deck,4011)
}
pub(crate) fn replay_condition(master:&Master,chart:&Chart,deck:&[Performer],kind:i32)->bool {
    let random_row = |rows: &[crate::master::SkillEffect], level: i32| {
        rows.iter().filter(|r| r.level == level).any(|row| {
            [
                row.trigger_group,
                row.condition_group,
                row.release_group,
                row.reset_group,
            ]
            .iter()
            .flat_map(|g| master.condition_sets.get(g).into_iter().flatten().flatten())
            .any(|id| master.conditions[id].kind == kind)
        })
    };
    deck.iter().any(|p| {
            p.live_skill.is_some_and(|(id, level)| {
                master
                    .live_skills
                    .get(&id)
                    .is_some_and(|rows| random_row(rows, level))
            }) || p.support_skills.iter().any(|&(id, level)| {
                master
                    .support_skills
                    .get(&id)
                    .is_some_and(|rows| random_row(rows, level))
            }) || p.gekisou_skill.is_some_and(|(id, level)| {
                master
                    .gekiso_skills
                    .get(&id)
                    .filter(|s| {
                        s.mission_type == 4 || chart.setup.missions.contains(&s.mission_type)
                    })
                    .is_some_and(|s| random_row(&s.effects, level))
            }) || p.gekisou_support_skills.iter().any(|&(id, level)| {
                master
                    .gekiso_support_skills
                    .get(&id)
                    .filter(|s| {
                        s.mission_type == 4 || chart.setup.missions.contains(&s.mission_type)
                    })
                    .is_some_and(|s| random_row(&s.effects, level))
            })
        })
}
fn replay_orders_observed(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
    power: i32,
    observe: Option<&(dyn Fn(f64, usize) -> bool + Sync)>,
) -> Result<Option<ReplayedScores>, String> {
    if let Some(scores)=factored::scores(master,chart,deck,seeds,power)? {
        if let Some(observe)=observe {
            for &score in &scores.scores.scores {if !observe(score,1) {return Ok(None);}}
        }
        return Ok(Some(scores));
    }
    replay_orders_original(master,chart,deck,seeds,power,observe)
}
fn replay_orders_original(master:&Master,chart:&Chart,deck:&[Performer],seeds:&[i32],power:i32,observe:Option<&(dyn Fn(f64,usize)->bool+Sync)>)->Result<Option<ReplayedScores>,String> {
    if deck.len() != 5 {
        return Err("a team requires five performers".into());
    }
    if chart.luck && seeds.is_empty() {
        return Err("full Gekisou replay requires explicit lottery seeds".into());
    }
    let random=replay_random(master,chart,deck);
    let runs = if seeds.is_empty() || !random {
        vec![seeds.first().copied().unwrap_or(0)]
    } else {
        seeds.to_vec()
    };
    let orders: Vec<_> = (0..live::orders().len()).collect();
    let notify = |score, count, _| observe.is_none_or(|observe| observe(score, count));
    let observation = observe.map(|_| (&[][..], &notify as &ReplayObserver<'_>));
    let Some(values) = replay_selected_orders(master, chart, deck, &runs, power, &orders, observation)?
    else {
        return Ok(None);
    };
    Ok(Some(ReplayedScores {
        scores: live::summarize(power, values.iter().map(|value| value.0).collect()),
        base_and_bonus: (!random).then(|| deterministic_score_parts(master, chart, values.iter().copied())).flatten(),
        range_scores: std::array::from_fn(|range| {
            values.iter().map(|value| value.1[range]).sum::<f64>() / values.len() as f64
        }),
    }))
}

/// Subtract completed orders from their individual conservative score ceilings.
pub(crate) fn replay_bounded_mean(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    power: i32,
    ceilings: &[f64],
    cutoff: crate::search::Cutoff,
) -> Result<Option<ReplayedScores>, String> {
    replay_bounded_mean_samples(master, chart, deck, &[0], power, ceilings, cutoff)
}

pub(crate) fn replay_bounded_mean_samples(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    seeds: &[i32],
    power: i32,
    ceilings: &[f64],
    cutoff: crate::search::Cutoff,
) -> Result<Option<ReplayedScores>, String> {
    let runs = if chart.luck { seeds } else { &[0][..] };
    let sample_count = runs.len() as f64;
    let remaining = ceilings.iter().fold(0.0_f64, |sum, &value| (sum + value).next_up());
    let initial = ((remaining * sample_count).next_up(), 0.0_f64);
    let state = std::sync::Mutex::new(initial);
    let stopped = AtomicBool::new(false);
    let observe = |score: f64, count: usize, upper: f64| {
        let mut state = state.lock().unwrap();
        state.0 = (state.0 - upper).next_up().max(0.0);
        state.1 = (state.1 + (score * count as f64).next_up()).next_up();
        let upper = ((state.0 + state.1).next_up() / (120.0 * sample_count)).next_up();
        let keep = !(upper < cutoff.key || cutoff.prune_equal && upper == cutoff.key);
        if !keep { stopped.store(true, Ordering::Relaxed); }
        keep
    };
    let observe_order = |order: usize, score: f64| {
        debug_assert!(score <= ceilings[order], "sampled order exceeded its score ceiling");
        observe(score, 1, ceilings[order])
    };
    if let Some(scores) = factored::scores_observed(master, chart, deck, runs, power, Some(&observe_order))? {
        return Ok(Some(scores));
    }
    if stopped.load(Ordering::Relaxed) { return Ok(None); }
    // A projected program can decline a later order group after scoring an
    // earlier group. The whole-model fallback starts with the full allowance.
    *state.lock().unwrap() = initial;
    let orders: Vec<_> = (0..120).collect();
    let Some(values) = replay_selected_orders(master, chart, deck, runs, power, &orders, Some((ceilings, &observe)))?
    else { return Ok(None); };
    Ok(Some(ReplayedScores {
        scores: live::summarize(power, values.iter().map(|value| value.0).collect()),
        range_scores: std::array::from_fn(|range| values.iter().map(|value| value.1[range]).sum::<f64>() / 120.0),
        base_and_bonus: (!replay_random(master, chart, deck))
            .then(|| deterministic_score_parts(master, chart, values.iter().copied())).flatten(),
    }))
}

/// Complete only the requested deterministic orders, in the caller's order.
/// The same native replay tree handles both subsets and full seeded replays.
pub(crate) fn replay_order_subset(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    power: i32,
    orders: &[usize],
) -> Result<Vec<ReplayValue>, String> {
    if deck.len() != 5 {
        return Err("a team requires five performers".into());
    }
    if chart.luck {
        return Err("order completion requires a non-LUCK chart".into());
    }
    replay_selected_orders(master, chart, deck, &[0], power, orders, None).map(Option::unwrap)
}

struct ReplayLayout {
    events: Vec<(usize, i32)>,
    event_orders: Vec<Vec<(usize, i32)>>,
    indices: Vec<usize>,
    chronological: Vec<usize>,
    live_capacity: [usize; 5],
    multiplicities: Vec<usize>,
    branches: Mutex<HashMap<Vec<usize>, Arc<ReplayBranch>>>,
}

fn replay_layout(chart: &Chart, orders: &[usize]) -> Result<ReplayLayout, String> {
    let mut event_orders = Vec::new();
    let mut indices = Vec::with_capacity(orders.len());
    let mut cache = HashMap::default();
    for &order_index in orders {
        let order = live::orders()
            .get(order_index)
            .ok_or_else(|| format!("ordinary skill order {order_index} out of range"))?;
        let events = chart
            .full
            .events
            .iter()
            .map(|&(event, time)| {
                order
                    .get(event)
                    .copied()
                    .map(|member| (member, time))
                    .ok_or_else(|| format!("ordinary skill event {event} out of range"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let index = *cache.entry(events.clone()).or_insert_with(|| {
            let index = event_orders.len();
            event_orders.push(events);
            index
        });
        indices.push(index);
    }
    let mut chronological: Vec<_> = (0..chart.full.events.len()).collect();
    let mut live_capacity = [0; 5];
    for events in &event_orders {
        let mut counts = [0; 5];
        for &(member, _) in events { counts[member] += 1; }
        for (maximum, count) in live_capacity.iter_mut().zip(counts) { *maximum = (*maximum).max(count); }
    }
    chronological.sort_by_key(|&event| (chart.full.events[event].1, event));
    let mut multiplicities = vec![0; event_orders.len()];
    for &index in &indices {
        multiplicities[index] += 1;
    }
    Ok(ReplayLayout { events: chart.full.events.clone(), event_orders, indices, chronological,
        live_capacity, multiplicities, branches: Mutex::new(HashMap::default()) })
}

fn replay_selected_orders(
    master: &Master,
    chart: &Chart,
    deck: &[Performer],
    runs: &[i32],
    power: i32,
    orders: &[usize],
    observation: Option<(&[f64], &ReplayObserver<'_>)>,
) -> Result<Option<Vec<ReplayValue>>, String> {
    if orders.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let generation = crate::cancellation_generation();
    let local;
    let full = orders.len() == live::orders().len() && orders.iter().copied().eq(0..orders.len());
    let layout = if full {
        if chart.replay_layout.get().is_none() {
            let _ = chart.replay_layout.set(replay_layout(chart, orders)?);
        }
        let shared = chart.replay_layout.get().unwrap();
        if shared.events == chart.full.events { shared }
        else { local = replay_layout(chart, orders)?; &local }
    } else {
        local = replay_layout(chart, orders)?;
        &local
    };
    let event_orders = &layout.event_orders;
    let mut upper = vec![0.0_f64; event_orders.len()];
    if let Some((ceilings, _)) = observation {
        for (&index, &value) in layout.indices.iter().zip(ceilings) {
            upper[index] = (upper[index] + value).next_down();
        }
    }
    let tree = ReplayTree::<false> {
        deadline: f64::INFINITY,
        chart,
        events: event_orders,
        chronological: layout.chronological.clone(),
        generation,
        observe: observation.map(|(_, observer)| observer),
        upper: &upper,
        multiplicities: &layout.multiplicities,
        stopped: AtomicBool::new(false),
        detail: None,
    };
    #[cfg(target_arch = "wasm32")]
    let jobs = vec![(0..event_orders.len()).collect::<Vec<_>>()];
    #[cfg(not(target_arch = "wasm32"))]
    let jobs = {
        let mut jobs = std::collections::BTreeMap::<usize, Vec<usize>>::new();
        for (order, events) in event_orders.iter().enumerate() {
            let member = tree
                .chronological
                .first()
                .map_or(0, |&event| events[event].0);
            jobs.entry(member).or_default().push(order);
        }
        let groups: Vec<_> = jobs.into_values().collect();
        let count = crate::parallel::workers(groups.len());
        let mut jobs = vec![Vec::new(); count];
        for (index, group) in groups.into_iter().enumerate() {
            jobs[index % count].extend(group);
        }
        jobs
    };
    let lottery_prefix = (runs.len() >= 8).then(|| chart.lottery_prefix_frame()).flatten();
    let batches = crate::parallel::map(&jobs, |orders| -> Result<_, String> {
        let mut totals = vec![(0.0, [0.0; 3]); event_orders.len()];
        let prepared = (full || runs.len() > 1).then(|| {
            if observation.is_some_and(|(ceilings, _)| !ceilings.is_empty()) {
                return Arc::new(tree.prepare_branch(orders.clone(), 0, 0, true));
            }
            let mut branches = layout.branches.lock().unwrap();
            if let Some(plan) = branches.get(orders) { return Arc::clone(plan); }
            let plan = Arc::new(tree.prepare_branch(orders.clone(), 0, 0, false));
            branches.insert(orders.clone(), Arc::clone(&plan));
            plan
        });
        let mut values = vec![(0.0, [0.0; 3]); event_orders.len()];
        let mut params = chart.params();
        params.power = power;
        let mut template = Model::with_prepared_notes(
            master,
            deck,
            chart.prepared_notes(),
            &event_orders[orders[0]],
            params,
            Some(&chart.setup),
            (runs[0], false, Some(&layout.live_capacity)),
        )?;
        chart.fixed_life(&mut template);
        let mut memo = None;
        template.score.score.calculator.share_note_memo(&mut memo, chart.full.notes.len());
        let mut template = Some(template);
        let checkpoint = lottery_prefix.zip(prepared.as_ref())
            .map(|(frame, plan)| frame.min(plan.until)).filter(|&frame| frame >= 120);
        let mut shared_prefix: Option<(Model<'_>, usize)> = None;
        for (index, &seed) in runs.iter().enumerate() {
            let (mut model, mut from) = if let Some((prefix, frame)) = &shared_prefix {
                (prefix.clone(), *frame)
            } else if index + 1 == runs.len() {
                (template.take().unwrap(), 0)
            } else {
                (template.as_ref().unwrap().clone(), 0)
            };
            model.random = Random::new(seed);
            if index == 0 {
                if let Some(frame) = checkpoint {
                    if !tree.advance(&mut model, 0, frame)? { return Ok(None); }
                    from = frame;
                    if model.random.draws == 0 {
                        shared_prefix = Some((model.clone(), frame));
                    }
                }
            }
            let complete = if let Some(plan) = &prepared {
                tree.visit_prepared_from(model, plan, from, &mut values)?
            } else {
                tree.visit(model, orders, 0, 0, &mut values)?
            };
            if !complete {
                return Ok(None);
            }
            for &order in orders {
                totals[order].0 += values[order].0;
                for (total, value) in totals[order].1.iter_mut().zip(values[order].1) {
                    *total += value;
                }
            }
        }
        Ok(Some(
            orders
                .iter()
                .map(|&order| {
                    let (score, ranges) = totals[order];
                    (
                        order,
                        (
                            score / runs.len() as f64,
                            ranges.map(|v| v / runs.len() as f64),
                        ),
                    )
                })
                .collect::<Vec<_>>(),
        ))
    })?;
    let mut replays = vec![(0.0, [0.0; 3]); event_orders.len()];
    for batch in batches {
        let Some(batch) = batch else {
            return Ok(None);
        };
        for (order, value) in batch {
            replays[order] = value;
        }
    }
    Ok(Some(layout.indices.iter().map(|&i| replays[i]).collect()))
}

pub(crate) fn settle_extreme(
    master: &Master,
    chart: &Chart,
    ctx: &Context,
    power: i32,
    slots: &[Slot],
    upper: &Scores,
    maximum: bool,
) -> Result<f64, String> {
    let plan = live::plan(slots);
    let mut choices = plan.representatives.clone();
    choices.sort_unstable_by(|&a, &b| {
        if maximum {
            upper.scores[b].total_cmp(&upper.scores[a])
        } else {
            upper.scores[a].total_cmp(&upper.scores[b])
        }
    });
    let mut best = if maximum {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    };
    let remainder = settle_slack(chart) as f64;
    for order in choices {
        if maximum && upper.scores[order] < best
            || !maximum && upper.scores[order] - remainder > best
        {
            break;
        }
        let exact = score_orders_selected(master, chart, ctx, power, slots, true, Some(&[order]), None, None)?;
        best = if maximum {
            best.max(exact.scores[order])
        } else {
            best.min(exact.scores[order])
        };
    }
    Ok(best)
}
