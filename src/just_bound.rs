//! Independent raw-JUST score programs provide a bound before complete replay.
use crate::{
    full::{conditions::Performer, model::Model},
    gekiso::{self, Context},
    master::Master,
    num::f,
};
use rustc_hash::FxHashMap as HashMap;
use std::sync::Arc;

fn sparse_modifier(master: &Master, chart: &gekiso::Chart, actor: &Performer) -> bool {
    let one = |group: i32, kind: i32| master.condition_sets.get(&group).is_some_and(|sets| sets.len() == 1
        && sets[0].len() == 1 && master.conditions[&sets[0][0]].kind == kind && master.conditions[&sets[0][0]].positive);
    actor.live_skill.is_none() && actor.support_skills.is_empty() && actor.gekisou_skill.is_none()
        && chart.setup.missions.iter().all(|&mission| mission == 3)
        && actor.gekisou_support_skills.iter().all(|&(id, level)| master.gekiso_support_skills[&id].effects.iter()
            .filter(|row| row.level == level).all(|row| row.kind == 2001 && row.trigger_type == 1
                && row.seconds == 0.0 && row.reset_group == 0 && one(row.trigger_group, 7010) && one(row.release_group, 7013)
                && master.cumulative.get(&row.cumulative_id).is_some_and(|counter| matches!(counter.kind, 1000 | 7000 | 7001))
                && (row.condition_group == 0 || master.condition_sets.get(&row.condition_group).is_some_and(|sets|
                    sets.iter().flatten().all(|id| matches!(master.conditions[id].kind, 0 | 2000 | 2001 | 5000))))))
}

pub(crate) fn slot_dominates(a: &crate::live::Slot, b: &crate::live::Slot) -> bool {
    if a.effects
        .iter()
        .chain(&b.effects)
        .any(|e| e.delta < 0 || e.gate.kind != 0)
        || !a.cumulative.is_empty()
        || !b.cumulative.is_empty()
        || a.convert.is_some()
        || b.convert.is_some()
    {
        return false;
    }
    let end = |slot: &crate::live::Slot, effect: &crate::live::Effect|
        crate::num::window_ms(effect.seconds, slot.extension_ms);
    if [a, b].into_iter().any(|slot| slot.effects.iter().any(|effect| end(slot, effect) < 0)) {
        return false;
    }
    // Only an expiry in the proposed replacement can make its lead shrink.
    for time in std::iter::once(0).chain(a.effects.iter().map(|effect| end(a, effect))) {
        let totals = |slot: &crate::live::Slot| {
            let mut values = [0i64; 2];
            for effect in slot.effects.iter().filter(|effect| end(slot, effect) > time) {
                if effect.kind == 2000 || effect.judgements.contains(&5) { values[0] += effect.delta as i64; }
                if effect.kind == 2000 || effect.judgements.contains(&6) { values[1] += effect.delta as i64; }
            }
            values
        };
        if totals(a).into_iter().zip(totals(b)).any(|(new, old)| new < old) {
            return false;
        }
    }
    true
}

struct Effect {
    values: Vec<f64>,
    peak: f64,
    operations: [usize; 3],
    differences: [usize; 3],
    sparse: bool,
    undo: Vec<(i32, usize, usize)>,
    absolute: f64,
    commands: usize,
}
type Program = Arc<Vec<u64>>;
type Conversion = (usize, Arc<Context>);
type ConversionCache = HashMap<Vec<usize>, Conversion>;
type WeightKey = (usize, Vec<usize>);
struct Basis {
    weights: Arc<crate::gekiso_objective::Weights>,
    notes: Vec<f64>,
    lower_base: f64,
}
pub(crate) struct Upper {
    pub(crate) context: Arc<Context>,
    pub(crate) position_base: f64,
    pub(crate) ordinary_error: f64,
    pub(crate) difference_weight: f64,
    pub(crate) adjustment: f64,
    pub(crate) peak: f64,
    pub base: f64,
    pub weights: Arc<crate::gekiso_objective::Weights>,
    pub(crate) id: usize,
    lower_base: f64,
    commands: usize,
    absolute: f64,
}
impl Upper {
    /// Charge each activation for the most exposed score block, regardless
    /// of how non-leaders are seated. The 120 orders put every slot in
    /// each activation exactly 24 times.
    pub(crate) fn position_mean(
        &self, master: &Master, chart: &gekiso::Chart, slots: &[Arc<crate::live::Slot>],
        power: f64, fixed_grades: bool,
    ) -> Option<f64> {
        if !self.position_base.is_finite() { return None; }
        let mut duration = 0;
        let mut maximum = 0.0_f64;
        let mut actions = 0;
        for slot in slots {
            if !slot.cumulative.is_empty() { return None; }
            let mut strength = 0.0_f64;
            for effect in &slot.effects {
                if effect.delta < 0 { return None; }
                if effect.gate.blocks(master.live.life_base)
                    && effect.gate.blocks(2.0 * master.live.life_base) { continue; }
                actions += 1;
                if effect.kind != 2000 { continue; }
                duration = duration.max(crate::num::window_ms(effect.seconds, slot.extension_ms));
                strength = (strength + crate::num::f(effect.delta as f64 / 100000.0)).next_up();
            }
            maximum = maximum.max(strength);
        }
        let events = &chart.full.events;
        let overlap = events.iter().map(|&(_, t)| events.iter().filter(|&&(_, at)| {
            at <= t && t.saturating_sub(at) <= duration.saturating_add(80)
        }).count()).max().unwrap_or(0);
        if actions > 32 { return None; }
        let normal = (maximum * overlap as f64).next_up();
        let peak = (self.peak + normal).next_up();
        // The score block stores a delta from zero. Below magnitude four
        // its binary32 addition has absolute error at most 2^-23. The 1%
        // propagation allowance also keeps the rounded delta in this bin.
        let difference = if peak <= 4.9 { 2.0 } else { peak };
        let base = (self.position_base + self.ordinary_error * normal
            + self.difference_weight * difference
            + self.adjustment * actions as f64 * peak).next_up();
        let mean = crate::rewards::position_mean_coefficient(
            master, chart, &self.weights, slots, base, fixed_grades,
        )?;
        let upper = ((power * mean).next_up() * (1.0 + 3e-12)
            + (chart.notes.len() + 4) as f64).next_up();
        (upper < i32::MAX as f64).then_some(upper)
    }
}
pub(crate) struct Converter {
    pub(crate) program: usize,
    actor: Performer,
}
pub(crate) struct Choice<'a> {
    pub actor: &'a Performer,
    pub slot: &'a crate::live::Slot,
    pub index: usize,
    pub power: f64,
}
pub(crate) struct SourceRow<'a> {
    pub member: usize,
    pub snaps: &'a [i32],
    pub domain: u64,
    pub fixed: bool,
}
pub(crate) struct Assignment<'a> {
    pub actors: &'a [Option<Arc<Performer>>],
    pub slots: &'a [crate::live::Slot],
    pub powers: &'a [f64],
    pub width: usize,
    pub rows: &'a [SourceRow<'a>; 5],
    pub used: &'a [bool],
    pub fixed_power: f64,
    pub criterion: crate::objectives::Criterion,
    pub cutoff: f64,
    pub base: &'a Arc<Upper>,
}
#[derive(Clone, Copy)]
pub(crate) struct Offer {
    pub(crate) snap: i32,
    pub(crate) power: f64,
    pub(crate) weight: f64,
}
pub(crate) fn witnesses(mut points: Vec<Offer>) -> Vec<Offer> {
    points.sort_unstable_by(|a, b| {
        b.power
            .total_cmp(&a.power)
            .then(b.weight.total_cmp(&a.weight))
            .then(a.snap.cmp(&b.snap))
    });
    let mut top = [f64::NEG_INFINITY; 5];
    points.retain(|point| {
        let keep = top[4] < point.weight;
        if point.weight > top[4] {
            let mut at = 4;
            while at > 0 && top[at - 1] < point.weight {
                top[at] = top[at - 1];
                at -= 1;
            }
            top[at] = point.weight;
        }
        keep
    });
    points.shrink_to_fit();
    points
}
struct Group {
    offers: [Vec<Offer>; 6],
    powers: Vec<(i32, f64)>,
    highs: [Vec<(i32, f64)>; 2],
    commands: usize,
    absolute: f64,
    normal_actions: usize,
    normal_absolute: f64,
}
struct Parts {
    converter: Option<(Performer, usize)>,
    modifier: (Performer, usize),
}
struct NumericRow {
    events: [f64; 5],
    gain: f64,
    commands: usize,
    absolute: f64,
    normal_actions: usize,
    normal_absolute: f64,
}
#[derive(Default)]
pub(crate) struct Compiler {
    converter_master: Option<Master>,
    converter_baseline: Option<Arc<Context>>,
    conversions: ConversionCache,
    traces: HashMap<Vec<usize>, (usize, Arc<Context>)>,
    effects: HashMap<(usize, usize), Arc<Effect>>,
    parts: HashMap<Performer, Arc<Parts>>,
    weights: HashMap<WeightKey, Arc<Upper>>,
    bases: HashMap<usize, Arc<Basis>>,
    numeric_rows: HashMap<(usize, usize, usize), Arc<NumericRow>>,
    groups: HashMap<(usize, usize, u64), Arc<Group>>,
    hull_groups: HashMap<(usize, u64), Arc<Group>>,
    hull_bytes: usize,
    matching: crate::assignment::Scratch,
    matrix: Vec<Vec<f64>>,
    normal_ids: HashMap<usize, usize>,
    normal_programs: HashMap<Vec<u64>, usize>,
    modifiers: HashMap<usize, (Performer, usize)>,
    programs: HashMap<Performer, Program>,
    intern: HashMap<Program, Program>,
    bytes: usize,
    row_bytes: usize,
    next: usize,
    indices: HashMap<i32, usize>,
    baseline_gains: HashMap<Program, f64>,
    lower_weights: Vec<f64>,
}
struct SnapUnion {
    options: [Vec<i32>; 5],
    seen: Vec<u8>,
    plain: [bool; 5],
}
impl SnapUnion {
    fn new(snaps: usize) -> Self {
        Self {
            options: std::array::from_fn(|_| Vec::new()),
            seen: vec![0; snaps + 1],
            plain: [false; 5],
        }
    }
    fn add(&mut self, slot: usize, snap: i32) {
        let index = (snap + 1) as usize;
        let bit = 1 << slot;
        if self.seen[index] & bit == 0 {
            self.seen[index] |= bit;
            self.options[slot].push(snap);
        }
    }
    fn extend(&mut self, slot: usize, snap: i32, plain: &[i32]) {
        if snap >= 0 {
            self.add(slot, snap);
        } else if !self.plain[slot] {
            self.plain[slot] = true;
            for &choice in plain {
                self.add(slot, choice);
            }
        }
    }
}

pub(crate) struct CohortShape {
    pub(crate) base: Arc<crate::just_bound::Upper>,
    pub(crate) options: [Vec<i32>; 5],
    pub(crate) plain: [bool; 5],
}
pub(crate) struct PatternSet {
    pub(crate) fine: Vec<CohortShape>,
    pub(crate) coarse: Vec<CohortShape>,
}

pub(crate) struct NumericConverter {
    pub(crate) snap: i32,
    pub(crate) prepared: Arc<crate::just_bound::Converter>,
    pub(crate) order: usize,
}

impl Compiler {
    pub(crate) fn converter_patterns(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        converters: &[Vec<NumericConverter>],
        prefix: [i32; 5],
        from: usize,
        snap_count: usize,
    ) -> Option<(Arc<PatternSet>, usize)> {
        fn expand(
            at: usize,
            choices: &[Vec<i32>; 5],
            snaps: &mut [i32; 5],
            result: &mut Vec<[i32; 5]>,
        ) {
            if at == 5 {
                result.push(*snaps);
                return;
            }
            for &snap in &choices[at] {
                if snap >= 0 && snaps[..at].contains(&snap) {
                    continue;
                }
                snaps[at] = snap;
                expand(at + 1, choices, snaps, result);
            }
        }
        let choices = std::array::from_fn(|slot| {
            converters[slot]
                .iter()
                .map(|choice| choice.snap)
                .chain(std::iter::once(-1))
                .collect()
        });
        let mut completions = Vec::new();
        let mut snaps = prefix;
        expand(from, &choices, &mut snaps, &mut completions);
        let completion_count = completions.len();
        let mut sources = Vec::<Vec<Arc<crate::just_bound::Converter>>>::new();
        let mut masks = Vec::new();
        let mut unions = Vec::new();
        let mut by_program = HashMap::default();
        let mut baseline = 0;
        for snaps in completions {
            let mut selected = [None; 5];
            let mut count = 0;
            let mut mask = 0u8;
            for (slot, &snap) in snaps.iter().enumerate() {
                if let Some(choice) = converters[slot].iter().find(|choice| choice.snap == snap) {
                    selected[count] = Some(choice);
                    count += 1;
                    mask |= 1 << slot;
                }
            }
            selected[..count].sort_unstable_by_key(|choice| choice.unwrap().order);
            let mut programs = [0usize; 5];
            for (at, choice) in selected[..count].iter().enumerate() {
                programs[at] = choice.unwrap().prepared.program;
            }
            let next = sources.len();
            let index = *by_program.entry((programs, mask)).or_insert_with(|| {
                sources.push(
                    selected[..count]
                        .iter()
                        .map(|choice| Arc::clone(&choice.unwrap().prepared))
                        .collect(),
                );
                masks.push(mask);
                unions.push(SnapUnion::new(snap_count));
                next
            });
            if snaps[from..].iter().all(|&snap| snap < 0) {
                baseline = index;
            }
            for (slot, &snap) in snaps.iter().enumerate().skip(from) {
                unions[index].extend(slot, snap, &[]);
            }
        }
        let mut compiled = Vec::with_capacity(sources.len());
        for converters in sources {
            compiled.push(
                self.converter_upper(master, chart, &converters)
                    .ok()
                    .flatten()?,
            );
        }
        let baseline_id = compiled[baseline].id;
        let mut fine = Vec::new();
        let mut merged = Vec::new();
        let mut by_trace = HashMap::default();
        for ((base, mask), union) in compiled.into_iter().zip(masks).zip(unions) {
            let mask = if base.id == baseline_id {
                0
            } else {
                mask & !((1u8 << from) - 1)
            };
            let next = fine.len();
            let index = *by_trace.entry((base.id, mask)).or_insert_with(|| {
                fine.push(CohortShape {
                    base,
                    options: std::array::from_fn(|_| Vec::new()),
                    plain: [false; 5],
                });
                merged.push(SnapUnion::new(snap_count));
                next
            });
            for slot in from..5 {
                for &snap in &union.options[slot] {
                    merged[index].add(slot, snap);
                }
                if union.plain[slot] {
                    merged[index].extend(slot, -1, &[]);
                }
            }
        }
        for (shape, union) in fine.iter_mut().zip(merged) {
            shape.options = union.options;
            shape.plain = union.plain;
        }
        let mut coarse = Vec::new();
        if from < 2 {
            let mut by_trace = HashMap::default();
            let mut unions = Vec::new();
            for shape in &fine {
                let next = coarse.len();
                let index = *by_trace.entry(shape.base.id).or_insert_with(|| {
                    coarse.push(CohortShape {
                        base: Arc::clone(&shape.base),
                        options: std::array::from_fn(|_| Vec::new()),
                        plain: [false; 5],
                    });
                    unions.push(SnapUnion::new(snap_count));
                    next
                });
                for slot in from..5 {
                    for &snap in &shape.options[slot] {
                        unions[index].add(slot, snap);
                    }
                    if shape.plain[slot] {
                        unions[index].extend(slot, -1, &[]);
                    }
                }
            }
            for (shape, union) in coarse.iter_mut().zip(unions) {
                shape.options = union.options;
                shape.plain = union.plain;
            }
        }
        Some((Arc::new(PatternSet { fine, coarse }), completion_count))
    }

    pub(crate) fn baseline_gain_floor(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        better: &Performer,
        worse: &Performer,
    ) -> Result<f64, String> {
        if !self.program(master, worse).is_empty() {
            return Ok(0.0);
        }
        for &(id, level) in &better.gekisou_support_skills {
            for row in master.gekiso_support_skills[&id]
                .effects
                .iter()
                .filter(|r| r.level == level && r.kind != 4004)
            {
                if row.kind != 2001
                    || master.cumulative.get(&row.cumulative_id).is_none_or(|c| {
                        c.kind != 1000
                            || c.targets.is_empty()
                            || c.targets.iter().any(|id| master.targets[id].judgement != 6)
                    })
                {
                    return Ok(0.0);
                }
            }
        }
        let program = self.program(master, better);
        if program.is_empty() || program.first() == Some(&u64::MAX) {
            return Ok(0.0);
        }
        if let Some(&gain) = self.baseline_gains.get(&program) {
            return Ok(gain);
        }
        if self.lower_weights.is_empty() {
            self.lower_weights = chart
                .note_frac
                .iter()
                .enumerate()
                .map(|(i, &fraction)| {
                    let mut weight = master.live.adjustment;
                    for value in [
                        chart.difficulty_factor,
                        fraction,
                        chart.combo_factor[i],
                        chart.judge_frac[5].min(chart.judge_frac[6]),
                    ] {
                        weight = (weight * value).next_down().max(0.0);
                    }
                    (weight / chart.full.converted as f64).next_down().max(0.0)
                })
                .collect();
        }
        let mut model = Model::new(
            master,
            std::slice::from_ref(better),
            &chart.full.notes,
            &chart.full.events,
            chart.params(),
            Some(&chart.setup),
            (0, false),
        )?;
        let counts_only = better.live_skill.is_none() && better.support_skills.is_empty();
        for frame in chart.span.0..chart.span.1 {
            let input = &chart.play.frames[frame];
            if counts_only { model.count_frame(input.time_ms, &input.judged, chart.play.dt[frame])?; }
            else { model.frame(input.time_ms, &input.judged, chart.play.dt[frame])?; }
        }
        let mut commands = model.score.score.note_factor_commands();
        commands.sort_by_key(|c| c.0);
        let (mut at, mut factor, mut gain) = (0, 0.0_f64, 0.0_f64);
        for (i, &time) in chart.times.iter().enumerate() {
            while at < commands.len() && commands[at].0 <= time {
                factor = (factor + f(f(commands[at].1 as f64) / 100000.0)).next_down();
                at += 1;
            }
            let term = (factor.max(0.0) * self.lower_weights[i])
                .next_down()
                .max(0.0);
            gain = (gain + term).next_down().max(0.0);
        }
        self.baseline_gains.insert(program, gain);
        Ok(gain)
    }
    pub(crate) fn score_dominates(
        &mut self,
        master: &Master,
        better: &Performer,
        worse: &Performer,
    ) -> bool {
        let split = |p: &Performer| {
            if p.gekisou_skill.is_some() {
                return None;
            }
            let mut convert = p.clone();
            let mut score = p.clone();
            convert.gekisou_support_skills.clear();
            score.gekisou_support_skills.clear();
            for &(id, level) in &p.gekisou_support_skills {
                let mut sc = false;
                let mut cv = false;
                for row in master.gekiso_support_skills[&id]
                    .effects
                    .iter()
                    .filter(|r| r.level == level)
                {
                    match row.kind {
                        2001 if row.value >= 0 && row.max_value > 0 => sc = true,
                        13005 => cv = true,
                        4004 => {}
                        _ => return None,
                    }
                }
                if sc && cv {
                    return None;
                }
                if sc {
                    score.gekisou_support_skills.push((id, level));
                }
                if cv {
                    convert.gekisou_support_skills.push((id, level));
                }
            }
            Some((convert, score))
        };
        let (Some((ac, ascore)), Some((bc, bscore))) = (split(better), split(worse)) else {
            return false;
        };
        let ac = self.program(master, &ac);
        let bc = self.program(master, &bc);
        if ac.first() == Some(&u64::MAX) || bc.first() == Some(&u64::MAX) || ac != bc {
            return false;
        }
        let a = self.program(master, &ascore);
        let b = self.program(master, &bscore);
        if a.first() == Some(&u64::MAX) || b.first() == Some(&u64::MAX) {
            return false;
        }
        if b.is_empty() {
            return true;
        }
        if a.len() != b.len() {
            return false;
        }
        let mut at = 0;
        while at < b.len() {
            if a[at + 2] != 2001 || b[at + 2] != 2001 {
                return false;
            }
            let end = at + 14 + b[at + 13] as usize;
            if a[at + 6] < b[at + 6] || a[at + 12] < b[at + 12] {
                return false;
            }
            for i in at..end {
                if i != at + 6 && i != at + 12 && a[i] != b[i] {
                    return false;
                }
            }
            at = end;
        }
        true
    }
    fn program(&mut self, master: &Master, p: &Performer) -> Arc<Vec<u64>> {
        if let Some(key) = self.programs.get(p) {
            return Arc::clone(key);
        }
        let mut key = Vec::new();
        let mut row_ids = HashMap::default();
        for &(id, level) in &p.gekisou_support_skills {
            let skill = &master.gekiso_support_skills[&id];
            for row in skill
                .effects
                .iter()
                .filter(|r| r.level == level && r.kind != 4004)
            {
                let static_condition = if row.condition_group == 0 {
                    Some(true)
                } else {
                    master
                        .condition_sets
                        .get(&row.condition_group)
                        .and_then(|sets| {
                            let mut any = false;
                            for set in sets {
                                let mut all = true;
                                for id in set {
                                    let c = &master.conditions[id];
                                    all &= match c.kind {
                                        5000 => {
                                            c.targets.iter().any(|id| {
                                                master.targets.get(id).is_some_and(|t| {
                                                    crate::full::conditions::performer_matches(p, t)
                                                })
                                            }) == c.positive
                                        }
                                        2000 => {
                                            (master.live.life_base > *c.values.first()?)
                                                == c.positive
                                        }
                                        2001 => {
                                            (master.live.life_base >= *c.values.first()?)
                                                == c.positive
                                        }
                                        _ => return None,
                                    };
                                }
                                any |= all;
                            }
                            Some(any)
                        })
                };
                if static_condition == Some(false) {
                    continue;
                }
                let owner_dynamic = [row.trigger_group, row.release_group, row.reset_group]
                    .iter()
                    .flat_map(|g| master.condition_sets.get(g).into_iter().flatten().flatten())
                    .any(|id| {
                        master
                            .conditions
                            .get(id)
                            .is_some_and(|c| [5000, 2000, 2001].contains(&c.kind))
                    });
                if static_condition.is_none() || owner_dynamic {
                    key = serde_json::to_vec(p)
                        .unwrap()
                        .into_iter()
                        .map(|c| c as u64)
                        .collect();
                    key.insert(0, u64::MAX);
                    let key = Arc::new(key);
                    self.programs.insert(p.clone(), Arc::clone(&key));
                    return key;
                }
                let next = row_ids.len() as u64;
                key.push(*row_ids.entry(row.id).or_insert(next));
                key.extend([
                    skill.mission_type as u64,
                    row.kind as u64,
                    row.trigger_type as u64,
                    row.execute_limit as u64,
                    row.reset_group as u64,
                    row.value as u64,
                    row.seconds.to_bits(),
                    row.trigger_group as u64,
                    row.release_group as u64,
                    row.cumulative_id as u64,
                    row.limit_count as u64,
                    row.max_value as u64,
                    row.targets.len() as u64,
                ]);
                key.extend(row.targets.iter().map(|&v| v as u64));
            }
        }
        let key = Arc::new(key);
        let key = Arc::clone(self.intern.entry(Arc::clone(&key)).or_insert(key));
        self.programs.insert(p.clone(), Arc::clone(&key));
        key
    }
    fn parts(&mut self, master: &Master, actor: &Performer) -> Option<Arc<Parts>> {
        if let Some(parts) = self.parts.get(actor) {
            return Some(Arc::clone(parts));
        }
        if actor.gekisou_skill.is_some() {
            return None;
        }
        let mut converter = actor.clone();
        let mut modifier = actor.clone();
        converter.gekisou_support_skills.clear();
        modifier.gekisou_support_skills.clear();
        for &(id, level) in &actor.gekisou_support_skills {
            let skill = &master.gekiso_support_skills[&id];
            let mut score = false;
            let mut convert = false;
            for row in skill.effects.iter().filter(|r| r.level == level) {
                match row.kind {
                    2001 if row.value >= 0 && row.max_value >= 0 => score = true,
                    13005 => convert = true,
                    4004 => {}
                    _ => return None,
                }
            }
            if score && convert {
                return None;
            }
            if score {
                modifier.gekisou_support_skills.push((id, level));
            }
            if convert {
                converter.gekisou_support_skills.push((id, level));
            }
        }
        if !converter.gekisou_support_skills.is_empty() {
            for &(id, level) in &converter.gekisou_support_skills {
                for row in master.gekiso_support_skills[&id]
                    .effects
                    .iter()
                    .filter(|r| r.level == level && r.kind == 13005)
                {
                    if row.cumulative_id != 0
                        || [row.trigger_group, row.release_group, row.reset_group]
                            .iter()
                            .flat_map(|g| {
                                master.condition_sets.get(g).into_iter().flatten().flatten()
                            })
                            .any(|id| {
                                ![0, 1030, 7010, 7013, 7020].contains(&master.conditions[id].kind)
                            })
                    {
                        return None;
                    }
                }
            }
        }

        let converter = if converter.gekisou_support_skills.is_empty() {
            None
        } else {
            let id = Arc::as_ptr(&self.program(master, &converter)) as usize;
            Some((converter, id))
        };
        let id = Arc::as_ptr(&self.program(master, &modifier)) as usize;
        let parts = Arc::new(Parts {
            converter,
            modifier: (modifier, id),
        });
        if self.parts.len() >= 8192 {
            self.parts.clear();
        }
        self.parts.insert(actor.clone(), Arc::clone(&parts));
        Some(parts)
    }
    pub(crate) fn converter(
        &mut self,
        master: &Master,
        actor: &Performer,
    ) -> Option<Arc<Converter>> {
        let parts = self.parts(master, actor)?;
        let (actor, program) = parts.converter.as_ref()?;
        Some(Arc::new(Converter {
            program: *program,
            actor: actor.clone(),
        }))
    }
    pub(crate) fn converter_trace(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        converters: &[Arc<Converter>],
    ) -> Result<Option<Conversion>, String> {
        let programs = converters
            .iter()
            .map(|converter| converter.program)
            .collect::<Vec<_>>();
        self.converter_context(master, chart, &programs, || {
            converters
                .iter()
                .map(|converter| converter.actor.clone())
                .collect()
        })
    }
    pub(crate) fn converter_upper(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        converters: &[Arc<Converter>],
    ) -> Result<Option<Arc<Upper>>, String> {
        let mut programs = [0usize; 5];
        for (at, converter) in converters.iter().enumerate() {
            programs[at] = converter.program;
        }
        let Some((id, context)) =
            self.converter_context(master, chart, &programs[..converters.len()], || {
                converters
                    .iter()
                    .map(|converter| converter.actor.clone())
                    .collect()
            })?
        else {
            return Ok(None);
        };
        self.score_upper(master, chart, id, &context, &[])
    }
    pub(crate) fn upper(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        deck: &[Performer],
    ) -> Result<Option<Arc<Upper>>, String> {
        let mut converters = Vec::new();
        let mut modifiers = Vec::new();
        for actor in deck {
            let Some(parts) = self.parts(master, actor) else {
                return Ok(None);
            };
            if parts.converter.is_some() {
                converters.push(Arc::clone(&parts));
            }
            if !parts.modifier.0.gekisou_support_skills.is_empty() {
                modifiers.push(parts);
            }
        }
        let programs: Vec<_> = converters
            .iter()
            .map(|parts| parts.converter.as_ref().unwrap().1)
            .collect();
        let Some((id, context)) = self.converter_context(master, chart, &programs, || {
            converters
                .iter()
                .map(|parts| parts.converter.as_ref().unwrap().0.clone())
                .collect()
        })?
        else {
            return Ok(None);
        };
        self.score_upper(master, chart, id, &context, &modifiers)
    }
    fn converter_context(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        programs: &[usize],
        deck: impl FnOnce() -> Vec<Performer>,
    ) -> Result<Option<Conversion>, String> {
        if self.bytes > 16 * 1024 * 1024 {
            self.conversions.clear();
            self.traces.clear();
            self.effects.clear();
            self.weights.clear();
            self.bases.clear();
            self.bytes = 0;
        }
        if let Some((id, context)) = self.conversions.get(programs) {
            return Ok(Some((*id, Arc::clone(context))));
        }
        let deck = deck();
        if self.converter_master.is_none() {
            let mut view = master.clone();
            view.gekiso_support_skills = Arc::new(view.gekiso_support_skills.iter().map(|(&id, skill)| {
                let mut skill = skill.clone();
                skill.effects.retain(|row| row.kind == 13005);
                (id, skill)
            }).collect());
            self.converter_master = Some(view);
        }
        let view = self.converter_master.as_ref().unwrap();
        let inert = deck.iter().all(|actor| actor.gekisou_skill.is_none() && actor.gekisou_support_skills.iter()
            .all(|&(id, level)| !view.gekiso_support_skills[&id].effects.iter().any(|row| row.level == level)));
        let fast = if inert {
            if self.converter_baseline.is_none() { self.converter_baseline = Some(Arc::new(gekiso::context_fixed(master, chart, &[], &[0])?)); }
            Some((**self.converter_baseline.as_ref().unwrap()).clone())
        } else { gekiso::converter_context(master, view, chart, &deck)? };
        #[cfg(debug_assertions)]
        if let Some(fast) = &fast {
            let original = gekiso::context_fixed(master, chart, &deck, &[0])?;
            debug_assert_eq!(fast.judgement, original.judgement, "converter counted judgements");
            debug_assert_eq!(fast.life, original.life, "converter counted life");
            debug_assert_eq!(fast.live_life, original.live_life, "converter counted event life");
            debug_assert_eq!(fast.up, original.up, "converter counted factors");
            debug_assert_eq!(fast.gk, original.gk, "converter counted combo");
            debug_assert_eq!(fast.luck, original.luck, "converter counted luck");
        }
        let context = Arc::new(if let Some(fast) = fast { fast } else { gekiso::context_fixed(master, chart, &deck, &[0])? });
        let result = if let Some((id, previous)) = self.traces.get(context.judgement.as_slice()) {
            (*id, Arc::clone(previous))
        } else {
            self.next += 1;
            self.bytes += context.retained_bytes()
                + context.judgement.capacity() * std::mem::size_of::<usize>();
            self.traces
                .insert(context.judgement.to_vec(), (self.next, Arc::clone(&context)));
            (self.next, context)
        };
        self.conversions
            .insert(programs.to_vec(), (result.0, Arc::clone(&result.1)));
        Ok(Some(result))
    }
    fn score_upper(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        id: usize,
        converted: &Arc<Context>,
        modifiers: &[Arc<Parts>],
    ) -> Result<Option<Arc<Upper>>, String> {
        if converted.up.iter().any(|&value| value != 1.0)
            || converted.gk.iter().any(|&value| value != 1.0)
            || converted.luck.iter().any(|&value| value != 1.0)
        {
            return Ok(None);
        }
        if self.bytes > 16 * 1024 * 1024 {
            self.conversions.clear();
            self.traces.clear();
            self.effects.clear();
            self.weights.clear();
            self.bases.clear();
            self.bytes = 0;
        }
        let mut modifier_keys: Vec<_> = modifiers.iter().map(|p| p.modifier.1).collect();
        modifier_keys.sort_unstable();
        let weight_key = (id, modifier_keys);
        if let Some(weights) = self.weights.get(&weight_key) {
            return Ok(Some(Arc::clone(weights)));
        }
        if self.indices.is_empty() {
            self.indices = chart
                .notes
                .iter()
                .enumerate()
                .map(|(i, n)| (n.id, i))
                .collect();
        }
        let mut effects = Vec::new();
        for parts in modifiers {
            let (actor, modifier_id) = &parts.modifier;
            if actor.gekisou_support_skills.is_empty() {
                continue;
            }
            let key = (id, *modifier_id);
            let effect = if let Some(effect) = self.effects.get(&key) {
                Arc::clone(effect)
            } else {
                let mut model = Model::new(
                    master,
                    std::slice::from_ref(actor),
                    &chart.full.notes,
                    &chart.full.events,
                    chart.params(),
                    Some(&chart.setup),
                    (0, false),
                )?;
                let counts_only = actor.live_skill.is_none() && actor.support_skills.is_empty();
                let sparse = sparse_modifier(master, chart, actor);
                model.score.score.replay = Some(Vec::new());
                let mut boundaries = vec![false; chart.play.frames.len()];
                if sparse {
                    for &(start, end) in &chart.setup.fevers { for time in [start, end] {
                        let index = chart.play.frames.partition_point(|frame| frame.time_ms < time);
                        if let Some(value) = boundaries.get_mut(index) { *value = true; }
                    }}
                }
                let mut wake_until = chart.span.0;
                let mut registered = 0;
                let mut operations = [0usize; 3];
                let mut differences = [0usize; 3];
                let mut range = 0;
                let mut undo = Vec::new();
                #[cfg(debug_assertions)]
                let mut original = counts_only.then(|| model.clone());
                for (k, &boundary) in boundaries.iter().enumerate().take(chart.span.1).skip(chart.span.0) {
                    let frame = &chart.play.frames[k];
                    let mut judged = frame.judged.clone();
                    for note in &mut judged {
                        let Some(&i) = self.indices.get(&note.note_id) else {
                            return Ok(None);
                        };
                        note.judgement = converted.judgement[i] as i32;
                    }
                    #[cfg(debug_assertions)]
                    if let Some(original) = &mut original { original.frame(frame.time_ms, &judged, chart.play.dt[k])?; }
                    let transition = sparse && model.gk.as_ref().unwrap().controller.states.iter()
                        .any(|state| matches!(state.state, crate::full::gekisou::START | crate::full::gekisou::END
                            | crate::full::gekisou::DELAY | crate::full::gekisou::COMPLETE));
                    if sparse && judged.is_empty() && !boundary && k > wake_until && !transition { continue; }
                    if counts_only { model.count_frame(frame.time_ms, &judged, chart.play.dt[k])?; }
                    else { model.frame(frame.time_ms, &judged, chart.play.dt[k])?; }
                    if !judged.is_empty() { wake_until = k + 2; }
                    let replay = model.score.score.replay.as_ref().unwrap();
                    for item in &replay[registered..] {
                        let crate::full::score::ReplayCommand::Factor(command) = item else { continue; };
                        if command.note == 0 { continue; }
                        let block = crate::full::core::frame(command.time);
                        // Only calls after registration can replay this command.
                        // A rank calculation rewinds each disjoint section once.
                        let mut rewinds = 1;
                        let latest = block.saturating_mul(40).saturating_add(chart.delivery_radius_ms);
                        let mut previous = frame.time_ms;
                        for next in &chart.play.frames[k+1..] {
                            if previous > latest { break; }
                            let judged = next.judged.iter().any(|n| crate::full::core::frame(n.time_ms) <= block);
                            if judged { rewinds += 1; }
                            let due = |t| t > previous && t <= next.time_ms && crate::full::core::frame(t) <= block;
                            if crate::full::core::frame(next.time_ms) <= block || judged
                                || chart.full.events.iter().any(|&(_, t)| due(t))
                                || chart.setup.fevers.iter().any(|&(start, end)| due(start) || due(end))
                            { rewinds += 1; }
                            previous = next.time_ms;
                        }
                        if sparse && chart.setup.fevers.len() == 3 {
                            if let Some(gk) = &model.gk {
                                while range < 2 && gk.controller.states[range].state == crate::full::gekisou::FINISH
                                    && chart.setup.fevers[range + 1].0 <= command.time { range += 1; }
                            }
                        }
                        operations[range] += 1 + rewinds;
                        differences[range] += rewinds;
                        undo.push((block, range, rewinds));
                    }
                    registered = replay.len();
                }
                let mut commands = model.score.score.note_factor_commands();
                #[cfg(debug_assertions)]
                if let Some(original) = original {
                    debug_assert_eq!(commands, original.score.score.note_factor_commands(), "counted score commands");
                }
                commands.sort_by_key(|c| c.0);
                let absolute = commands.iter().fold(0.0_f64, |sum, c| {
                    (sum + f(f(c.1 as f64) / 100000.0).abs()).next_up()
                });
                // A physical permutation can interleave owners, but cannot reorder
                // commands from one owner with monotone activation times.
                let mut peak = 0.0_f64;
                let (mut lower, mut higher) = (0.0_f64, 0.0_f64);
                let mut minimum = 0.0_f64;
                let mut previous = i32::MIN;
                for item in model.score.score.replay.take().unwrap_or_default() {
                    if let crate::full::score::ReplayCommand::Factor(command) = item {
                        if command.note == 0 { continue; }
                        if command.time < previous { peak = absolute; break; }
                        previous = command.time;
                        let value = f(f(command.note as f64) / 100000.0);
                        lower = (lower + value).next_down();
                        higher = (higher + value).next_up();
                        peak = peak.max(higher);
                        minimum = minimum.min(lower);
                    }
                }
                let (mut at, mut sum) = (0, 0.0_f64);
                let values = chart
                    .times
                    .iter()
                    .map(|&time| {
                        while at < commands.len() && commands[at].0 <= time {
                            sum = (sum + f(f(commands[at].1 as f64) / 100000.0)).next_up();
                            at += 1;
                        }
                        sum
                    })
                    .collect();
                let effect = Arc::new(Effect {
                    peak: (peak - minimum).next_up(),
                    operations,
                    differences,
                    sparse,
                    undo,
                    values,
                    absolute,
                    commands: commands.len(),
                });
                self.bytes += effect.values.len() * 8
                    + effect.undo.capacity() * std::mem::size_of::<(i32, usize, usize)>() + 160;
                self.effects.insert(key, Arc::clone(&effect));
                effect
            };
            effects.push(effect);
        }
        let Some(ranges) = crate::rewards::deterministic_ranges(master, chart) else {
            return Ok(None);
        };
        let operations = crate::rewards::factor_operations(chart, ranges) as f64
            * effects.iter().map(|e| e.commands).sum::<usize>() as f64;
        let nu = (operations * 2.0_f64.powi(-24)).next_up();
        if nu >= 0.25 {
            return Ok(None);
        }
        let absolute = effects
            .iter()
            .fold(0.0_f64, |sum, e| (sum + e.absolute).next_up());
        let error = (4.0 * nu * absolute / (1.0 - nu)).next_up();
        let basis = if let Some(basis) = self.bases.get(&id) {
            Arc::clone(basis)
        } else {
            let weights = Arc::new(crate::gekiso_objective::note_weights(
                master, chart, converted,
            ));
            let combo = chart.combo(master, &converted.judgement);
            let unit = master.live.adjustment * chart.difficulty_factor;
            let mut lower_base = 0.0_f64;
            let mut notes = Vec::with_capacity(chart.notes.len());
            for i in 0..chart.notes.len() {
                let range = chart.range_of[i];
                let range_factor = if range >= 0 {
                    1.0 + chart.range_percent[range as usize] as f64 / 100.0
                } else {
                    1.0
                };
                notes.push(
                    range_factor
                        * unit
                        * chart.note_frac[i]
                        * chart.judge_frac[converted.judgement[i]]
                        * combo[i]
                        * converted.gk[i],
                );
                let mut beta = 1.0_f64;
                for value in [
                    range_factor,
                    master.live.adjustment,
                    chart.difficulty_factor,
                    chart.note_frac[i],
                    chart.judge_frac[converted.judgement[i]],
                    combo[i],
                    converted.gk[i],
                ] {
                    beta = (beta * value).next_down().max(0.0);
                }
                lower_base = (lower_base + beta).next_down().max(0.0);
            }
            self.bytes += 256
                + notes.capacity() * 8
                + weights.general.capacity() * 8
                + weights
                    .judgements
                    .iter()
                    .map(|row| row.capacity() * 8)
                    .sum::<usize>();
            let basis = Arc::new(Basis {
                weights,
                notes,
                lower_base,
            });
            self.bases.insert(id, Arc::clone(&basis));
            basis
        };
        let mut base = 0.0_f64;
        let mut position_base = 0.0_f64;
        let mut ordinary_error = 0.0_f64;
        let mut difference_weight = 0.0_f64;
        let peak = effects.iter().fold(1.0_f64, |sum, effect| (sum + effect.peak).next_up());
        // The simulator undoes a whole 40 ms score block in one subtraction.
        // Its earliest possible rewind covers every later write to that block.
        let mut undos = HashMap::<i32, (usize, usize, usize)>::default();
        for &(block, range, rewinds) in effects.iter().flat_map(|effect| &effect.undo) {
            let saved = undos.entry(block).or_insert((range, rewinds, 0));
            saved.0 = saved.0.min(range);
            saved.1 = saved.1.max(rewinds);
            saved.2 += 1;
        }
        let mut count = 0;
        let mut differences = 0;
        let u = 2.0_f64.powi(-24);
        let residual: [(f64, f64); 3] = std::array::from_fn(|range| {
            count += effects.iter().map(|e| e.operations[range]).sum::<usize>();
            differences += effects.iter().map(|e| e.differences[range]).sum::<usize>();
            count += undos.values().filter_map(|&(at, amount, _)| (at == range).then_some(amount)).sum::<usize>();
            // Bound the full error recurrence, including live-skill expiry writes.
            ((count as f64 * u / 0.99).next_up(), (differences as f64 * u / 0.99).next_up())
        });
        // A live skill may expire in the previous score block. Charge a
        // replay of the busiest block for each such expiry.
        let late = undos.values().map(|&(_, _, writes)| 2 * writes + 1).max().unwrap_or(0);
        let adjustment = (late as f64 * u / 0.99 * basis.weights.general[chart.notes.len()]).next_up();
        if (count + differences + 32 * late) as f64 * u >= 0.009
            || effects.iter().any(|effect| !effect.sparse) {
            position_base = f64::INFINITY;
        }
        let mut at = 0;
        for (i, &beta) in basis.notes.iter().enumerate() {
            let sum = effects
                .iter()
                .fold(1.0_f64, |sum, effect| (sum + effect.values[i]).next_up());
            base += beta * (sum + error).next_up().max(0.0);
            let time = chart.times[i].saturating_add(80).saturating_add(chart.delivery_radius_ms);
            while at < 2 && ranges.get(at + 1).is_some_and(|&(start, _)| start <= time) { at += 1; }
            let (allowance, difference) = if ranges.first().is_some_and(|&(start, _)| time < start) { (0.0, 0.0) } else { residual[at] };
            position_base += beta * (sum + peak * allowance).next_up().max(0.0);
            ordinary_error = (ordinary_error + (beta * allowance).next_up()).next_up();
            difference_weight = (difference_weight + (beta * difference).next_up()).next_up();
        }
        self.bytes += 256 + 32 * (1 + weight_key.1.len());
        let upper = Arc::new(Upper {
            position_base,
            ordinary_error,
            difference_weight,
            adjustment,
            peak,
            context: Arc::clone(converted),
            base,
            weights: Arc::clone(&basis.weights),
            id,
            lower_base: basis.lower_base,
            commands: effects.iter().map(|e| e.commands).sum(),
            absolute,
        });
        self.weights.insert(weight_key, Arc::clone(&upper));
        Ok(Some(upper))
    }
    fn numeric_row(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        base: &Arc<Upper>,
        choice: &Choice<'_>,
    ) -> Result<Option<Arc<NumericRow>>, String> {
        if choice.actor.gekisou_skill.is_some() || choice.slot.effects.iter().any(|e| e.delta < 0) {
            return Ok(None);
        }
        let normal_id = if let Some(&id) = self.normal_ids.get(&choice.index) {
            id
        } else {
            let signature = choice.slot.signature();
            let next = self.normal_programs.len();
            let id = *self.normal_programs.entry(signature).or_insert(next);
            self.normal_ids.insert(choice.index, id);
            id
        };
        if !self.modifiers.contains_key(&choice.index) {
            let mut actor = choice.actor.clone();
            let mut skills = Vec::new();
            for &(id, level) in &actor.gekisou_support_skills {
                let rows: Vec<_> = master.gekiso_support_skills[&id]
                    .effects
                    .iter()
                    .filter(|r| r.level == level)
                    .collect();
                let score = rows.iter().any(|r| r.kind == 2001);
                let convert = rows.iter().any(|r| r.kind == 13005);
                if score && convert || rows.iter().any(|r| ![2001, 13005, 4004].contains(&r.kind)) {
                    return Ok(None);
                }
                if score {
                    skills.push((id, level));
                }
            }
            actor.gekisou_support_skills = skills;
            let id = Arc::as_ptr(&self.program(master, &actor)) as usize;
            self.modifiers.insert(choice.index, (actor, id));
        }
        let (modifier, modifier_id) = self.modifiers[&choice.index].clone();
        let key = (base.id, normal_id, modifier_id);
        if let Some(row) = self.numeric_rows.get(&key) {
            return Ok(Some(Arc::clone(row)));
        }
        let (gain, commands, absolute) = if modifier.gekisou_support_skills.is_empty() {
            (0.0, 0, 0.0)
        } else {
            let Some(parts) = self.parts(master, &modifier) else {
                return Ok(None);
            };
            let Some(single) = self.score_upper(master, chart, base.id, &base.context, &[parts])?
            else {
                return Ok(None);
            };
            let nu = (16.0 * (chart.notes.len() + 1) as f64 * f64::EPSILON).next_up();
            if nu >= 0.25 {
                return Ok(None);
            }
            let high = (single.base * (1.0 / (1.0 - nu)).next_up()).next_up();
            (
                (high - base.lower_base).next_up().max(0.0),
                single.commands,
                single.absolute,
            )
        };
        let mut events = [0.0; 5];
        for effect in &choice.slot.effects {
            if effect.gate.blocks(master.live.life_base)
                && effect.gate.blocks(2.0 * master.live.life_base)
            {
                continue;
            }
            let diff = f(effect.delta as f64 / 100000.0);
            let duration = crate::num::window_ms(effect.seconds, choice.slot.extension_ms);
            for (event, &(_, time)) in chart.full.events.iter().take(5).enumerate() {
                let start = chart.times.partition_point(|&t| t < time);
                let end = chart.times.partition_point(|&t| t < time + duration);
                let weight = if effect.kind == 2000 {
                    base.weights.general[end] - base.weights.general[start]
                } else {
                    effect
                        .judgements
                        .iter()
                        .filter(|&&j| (4..=6).contains(&j))
                        .map(|&j| {
                            base.weights.judgements[j - 4][end]
                                - base.weights.judgements[j - 4][start]
                        })
                        .sum()
                };
                events[event] = (events[event] + (diff * weight).next_up()).next_up();
            }
        }
        for factor in &choice.slot.cumulative {
            let diff = f(factor.at_cap() as f64 / 100000.0);
            let duration = factor.bound_duration_ms();
            for (event, &(_, time)) in chart.full.events.iter().take(5).enumerate() {
                let start = chart.times.partition_point(|&t| t < time);
                let end = chart.times.partition_point(|&t| t < time + duration);
                events[event] = (events[event]
                    + (diff * (base.weights.general[end] - base.weights.general[start])).next_up())
                    .next_up();
            }
        }
        let (normal_actions, normal_absolute) = crate::live::rounding_profile(choice.slot, None);
        let row = Arc::new(NumericRow {
            events,
            gain,
            commands,
            absolute,
            normal_actions,
            normal_absolute,
        });
        self.numeric_rows.insert(key, Arc::clone(&row));
        self.row_bytes += 256;
        Ok(Some(row))
    }
    fn group(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        base: &Arc<Upper>,
        input: &Assignment<'_>,
        row: &SourceRow<'_>,
    ) -> Result<Option<Arc<Group>>, String> {
        let key = (base.id, row.member, row.domain);
        if let Some(group) = self.groups.get(&key) {
            return Ok(Some(Arc::clone(group)));
        }
        let mut group = Group {
            offers: std::array::from_fn(|_| Vec::new()),
            powers: Vec::new(),
            highs: std::array::from_fn(|_| Vec::new()),
            commands: 0,
            absolute: 0.0,
            normal_actions: 0,
            normal_absolute: 0.0,
        };
        for &snap in row.snaps {
            let index = row.member * input.width + (snap + 1) as usize;
            let choice = Choice {
                actor: input.actors[index].as_deref().unwrap(),
                slot: &input.slots[index],
                index,
                power: input.powers[row.member * input.width
                    + if snap < 0 {
                        input.width - 1
                    } else {
                        snap as usize
                    }],
            };
            let Some(profile) = self.numeric_row(master, chart, base, &choice)? else {
                return Ok(None);
            };
            group.commands = group.commands.max(profile.commands);
            group.absolute = group.absolute.max(profile.absolute);
            group.normal_actions = group.normal_actions.max(profile.normal_actions);
            group.normal_absolute = group.normal_absolute.max(profile.normal_absolute);
            group.powers.push((snap, choice.power));
            let mean = (profile
                .events
                .iter()
                .fold(0.0_f64, |sum, &v| (sum + v).next_up())
                / 5.0)
                .next_up();
            group.highs[0].push((snap, (profile.gain + mean).next_up()));
            group.highs[1].push((
                snap,
                (profile.gain + profile.events.iter().copied().fold(0.0, f64::max)).next_up(),
            ));
            for event in 0..5 {
                group.offers[event].push(Offer {
                    snap,
                    power: choice.power,
                    weight: (profile.gain + profile.events[event]).next_up(),
                });
            }
            group.offers[5].push(Offer {
                snap,
                power: choice.power,
                weight: (profile.gain + mean).next_up(),
            });
        }
        group.powers.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        for values in &mut group.highs {
            values.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        }
        group.powers.truncate(5);
        group.powers.shrink_to_fit();
        for values in &mut group.highs {
            values.truncate(5);
            values.shrink_to_fit();
        }
        group.offers = group.offers.map(witnesses);
        let bytes = 512
            + group.offers.iter().map(Vec::capacity).sum::<usize>() * std::mem::size_of::<Offer>()
            + (group.powers.capacity() + group.highs.iter().map(Vec::capacity).sum::<usize>())
                * std::mem::size_of::<(i32, f64)>();
        let group = Arc::new(group);
        self.groups.insert(key, Arc::clone(&group));
        self.row_bytes += bytes;
        Ok(Some(group))
    }
    fn hull_group(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        bases: &[Arc<Upper>],
        input: &Assignment<'_>,
        row: &SourceRow<'_>,
    ) -> Result<Option<Arc<Group>>, String> {
        let key = (row.member, row.domain);
        if let Some(group) = self.hull_groups.get(&key) {
            return Ok(Some(Arc::clone(group)));
        }
        let mut offers: [HashMap<i32, Offer>; 6] = std::array::from_fn(|_| HashMap::default());
        let mut group = Group {
            offers: std::array::from_fn(|_| Vec::new()),
            powers: Vec::new(),
            highs: std::array::from_fn(|_| Vec::new()),
            commands: 0,
            absolute: 0.0,
            normal_actions: 0,
            normal_absolute: 0.0,
        };
        for base in bases {
            let Some(source) = self.group(master, chart, base, input, row)? else {
                return Ok(None);
            };
            if group.powers.is_empty() {
                group.powers = source.powers.clone();
            }
            group.commands = group.commands.max(source.commands);
            group.absolute = group.absolute.max(source.absolute);
            group.normal_actions = group.normal_actions.max(source.normal_actions);
            group.normal_absolute = group.normal_absolute.max(source.normal_absolute);
            for (channel, values) in offers.iter_mut().enumerate() {
                for point in &source.offers[channel] {
                    let target = values.entry(point.snap).or_insert(Offer {
                        snap: point.snap,
                        power: point.power,
                        weight: point.weight,
                    });
                    target.weight = target.weight.max(point.weight);
                }
            }
        }
        for (channel, values) in offers.into_iter().enumerate() {
            group.offers[channel] = witnesses(values.into_values().collect());
        }
        for channel in 0..2 {
            let mut values = HashMap::<i32, f64>::default();
            for event in if channel == 0 { 5..6 } else { 0..5 } {
                for point in &group.offers[event] {
                    let value = values.entry(point.snap).or_insert(f64::NEG_INFINITY);
                    *value = value.max(point.weight);
                }
            }
            group.highs[channel] = values.into_iter().collect();
            group.highs[channel].sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            group.highs[channel].truncate(5);
        }
        let bytes = 512
            + group.offers.iter().map(Vec::capacity).sum::<usize>() * std::mem::size_of::<Offer>()
            + (group.powers.capacity() + group.highs.iter().map(Vec::capacity).sum::<usize>())
                * std::mem::size_of::<(i32, f64)>();
        if self.hull_bytes > 16 * 1024 * 1024 {
            self.hull_groups.clear();
            self.hull_bytes = 0;
        }
        let group = Arc::new(group);
        self.hull_groups.insert(key, Arc::clone(&group));
        self.hull_bytes += bytes;
        Ok(Some(group))
    }
    pub(crate) fn assignment_hull_upper(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        bases: &[Arc<Upper>],
        input: &Assignment<'_>,
    ) -> Result<Option<f64>, String> {
        self.assignment_upper_inner(master, chart, input, Some(bases))
    }
    pub(crate) fn assignment_upper(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        input: &Assignment<'_>,
    ) -> Result<Option<f64>, String> {
        self.assignment_upper_inner(master, chart, input, None)
    }
    pub(crate) fn assignment_mean_rows(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        rows: &[Vec<(usize, Choice<'_>)>; 5],
        width: usize,
    ) -> Result<Option<(f64, Vec<f64>, f64)>, String> {
        self.trim_numeric_rows();
        let Some(base) = self.upper(master, chart, &[])? else { return Ok(None); };
        let mut profiles = vec![0.0; width * 5];
        let mut commands = 0usize;
        let mut absolute = 0.0_f64;
        let mut normal_actions = 0usize;
        let mut normal_absolute = 0.0_f64;
        for (slot, choices) in rows.iter().enumerate() {
            let (mut command_cap, mut absolute_cap, mut action_cap, mut normal_cap) =
                (0usize, 0.0_f64, 0usize, 0.0_f64);
            for (column, choice) in choices {
                let Some(row) = self.numeric_row(master, chart, &base, choice)? else { return Ok(None); };
                let mean = (row.events.iter().fold(0.0_f64, |sum, value| (sum + value).next_up()) / 5.0).next_up();
                profiles[slot * width + column] = (mean + row.gain).next_up();
                command_cap = command_cap.max(row.commands);
                absolute_cap = absolute_cap.max(row.absolute);
                action_cap = action_cap.max(row.normal_actions);
                normal_cap = normal_cap.max(row.normal_absolute);
            }
            commands += command_cap;
            absolute = (absolute + absolute_cap).next_up();
            normal_actions += action_cap;
            normal_absolute = (normal_absolute + normal_cap).next_up();
        }
        let Some((error, rounding)) = score_rounding(
            master, chart, commands, absolute, normal_actions, normal_absolute
        ) else { return Ok(None); };
        let total = base.weights.general[chart.notes.len()];
        let constant = (base.base + (error * total).next_up()).next_up();
        let scale = (rounding / chart.full.converted as f64).next_up();
        let constant = (constant * scale).next_up();
        profiles.iter_mut().for_each(|value| *value = (*value * scale).next_up());
        let allowance = (chart.notes.len() + 4) as f64;
        Ok((constant.is_finite() && constant >= 0.0 && profiles.iter().all(|&row|
            row.is_finite() && row >= 0.0)).then_some((constant, profiles, allowance)))
    }
    fn trim_numeric_rows(&mut self) {
        if self.row_bytes > 16 * 1024 * 1024 {
            self.numeric_rows.clear();
            self.groups.clear();
            self.row_bytes = 0;
        }
    }
    fn assignment_upper_inner(
        &mut self,
        master: &Master,
        chart: &gekiso::Chart,
        input: &Assignment<'_>,
        hull: Option<&[Arc<Upper>]>,
    ) -> Result<Option<f64>, String> {
        use crate::objectives::Criterion;
        self.trim_numeric_rows();
        if input.rows.iter().any(|row| row.snaps.is_empty()) {
            return Ok(Some(f64::NEG_INFINITY));
        }
        let base = input.base;
        let (mut commands, mut absolute, mut normal_actions, mut normal_absolute) =
            (0usize, 0.0_f64, 0usize, 0.0_f64);
        let mut groups = Vec::with_capacity(5);
        let mut power_cap = input.fixed_power;
        let mut variable_cap = 0.0_f64;
        let available = |snap: i32, fixed: bool| fixed || snap < 0 || !input.used[snap as usize];
        for row in input.rows {
            let group = if let Some(bases) = hull {
                self.hull_group(master, chart, bases, input, row)?
            } else {
                self.group(master, chart, base, input, row)?
            };
            let Some(group) = group else {
                return Ok(None);
            };
            let Some(&(_, power)) = group
                .powers
                .iter()
                .find(|&&(snap, _)| available(snap, row.fixed))
            else {
                return Ok(Some(f64::NEG_INFINITY));
            };
            let Some(&(_, high)) = group.highs[(input.criterion != Criterion::Mean) as usize]
                .iter()
                .find(|&&(snap, _)| available(snap, row.fixed))
            else {
                return Ok(Some(f64::NEG_INFINITY));
            };
            commands += group.commands;
            absolute = (absolute + group.absolute).next_up();
            normal_actions += group.normal_actions;
            normal_absolute = (normal_absolute + group.normal_absolute).next_up();
            power_cap = (power_cap + power).next_up();
            variable_cap = (variable_cap + high).next_up();
            groups.push(group);
        }
        let Some((error, rounding)) = score_rounding(master, chart, commands,
            absolute, normal_actions, normal_absolute) else { return Ok(None); };
        let (base_weight, total_weight) = if let Some(bases) = hull {
            bases
                .iter()
                .fold((0.0_f64, 0.0_f64), |(base, weight), upper| {
                    (
                        base.max(upper.base),
                        weight.max(upper.weights.general[chart.notes.len()]),
                    )
                })
        } else {
            (base.base, base.weights.general[chart.notes.len()])
        };
        let constant = (base_weight + (error * total_weight).next_up()).next_up();
        let coefficient = (constant + variable_cap).next_up();
        let lambda = (coefficient / power_cap.max(1.0)).sqrt();
        if !lambda.is_finite() || lambda <= 0.0 {
            return Ok(None);
        }
        let inverse = (1.0 / lambda).next_up();
        let mut offers = [[f64::NEG_INFINITY; 5]; 5];
        for slot in 0..5 {
            let count = if input.criterion == Criterion::Mean {
                1
            } else {
                5
            };
            for (event, target) in offers[slot].iter_mut().enumerate().take(count) {
                let channel = if input.criterion == Criterion::Mean {
                    5
                } else {
                    event
                };
                for point in &groups[slot].offers[channel] {
                    if !available(point.snap, input.rows[slot].fixed) {
                        continue;
                    }
                    let value = ((lambda * point.power).next_up()
                        + (point.weight * inverse).next_up())
                    .next_up();
                    *target = target.max(value);
                }
            }
        }
        let mut previous = [0usize; 32];
        let variable = if input.criterion == Criterion::Mean {
            offers
                .iter()
                .fold(0.0_f64, |sum, row| (sum + row[0]).next_up())
        } else {
            let mut dp = [if input.criterion == Criterion::Min {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            }; 32];
            dp[0] = 0.0;
            for mask in 0usize..31 {
                let slot = mask.count_ones() as usize;
                for (event, &weight) in offers[slot].iter().enumerate() {
                    if mask & (1 << event) == 0 {
                        let next = mask | (1 << event);
                        let value = (dp[mask] + weight).next_up();
                        if input.criterion == Criterion::Min {
                            if value < dp[next] {
                                dp[next] = value;
                                previous[next] = event;
                            }
                        } else {
                            dp[next] = dp[next].max(value);
                        }
                    }
                }
            }
            dp[31]
        };
        let total = (((lambda * input.fixed_power).next_up() + (constant * inverse).next_up())
            .next_up()
            + variable)
            .next_up();
        let score =
            (((total * total).next_up() / 4.0).next_up() / chart.full.converted as f64).next_up();
        let mut upper = (score * rounding).next_up() + (chart.notes.len() + 4) as f64;
        if upper >= input.cutoff {
            let mut order = [0usize; 5];
            if input.criterion == Criterion::Min {
                let mut mask = 31usize;
                for slot in (0..5).rev() {
                    order[slot] = previous[mask];
                    mask ^= 1 << order[slot];
                }
            }
            let columns = input.used.len() + 5;
            let bad = -1e100;
            if self.matrix.is_empty() {
                self.matrix = vec![vec![bad; columns]; 5];
            }
            for row in &mut self.matrix {
                row.fill(bad);
            }
            for slot in 0..5 {
                let channels: &[usize] = match input.criterion {
                    Criterion::Mean => &[5],
                    Criterion::Min => &order[slot..slot + 1],
                    Criterion::Max => &[0, 1, 2, 3, 4],
                };
                for &channel in channels {
                    for point in &groups[slot].offers[channel] {
                        if !available(point.snap, input.rows[slot].fixed) {
                            continue;
                        }
                        let value = ((lambda * point.power).next_up()
                            + (point.weight * inverse).next_up())
                        .next_up();
                        if point.snap < 0 {
                            for cell in &mut self.matrix[slot][input.used.len()..] {
                                *cell = cell.max(value);
                            }
                        } else {
                            let cell = &mut self.matrix[slot][point.snap as usize];
                            *cell = cell.max(value);
                        }
                    }
                }
            }
            let matched = self.matching.maximum_upper(&self.matrix, columns);
            if matched < bad / 2.0 {
                return Ok(Some(f64::NEG_INFINITY));
            }
            let total = (((lambda * input.fixed_power).next_up() + (constant * inverse).next_up())
                .next_up()
                + matched)
                .next_up();
            let bound = (((total * total).next_up() / 4.0).next_up() / chart.full.converted as f64)
                .next_up();
            upper = upper.min((bound * rounding).next_up() + (chart.notes.len() + 4) as f64);
        }
        Ok(Some(upper))
    }
}

fn score_rounding(master: &Master, chart: &gekiso::Chart, commands: usize, absolute: f64,
                  normal_actions: usize, normal_absolute: f64) -> Option<(f64, f64)> {
    let ranges = crate::rewards::deterministic_ranges(master, chart)?;
    let u = 2.0_f64.powi(-24);
    let nu = (crate::rewards::factor_operations(chart, ranges) as f64 * commands as f64 * u).next_up();
    let normal_nu = ((2 * normal_actions + 5) as f64 * u).next_up();
    if nu >= 0.25 || normal_nu >= 0.25 { return None; }
    let gk = (4.0 * nu * absolute / (1.0 - nu)).next_up();
    let normal = (16.0 * normal_nu * normal_absolute / (1.0 - normal_nu)).next_up();
    let rounding = (0..12).fold(1.0_f64, |value, _|
        (value * (1.0 / (1.0 - u)).next_up()).next_up());
    Some(((gk + normal).next_up(), rounding))
}
