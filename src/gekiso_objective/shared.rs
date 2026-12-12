//! A single physical formation optimized over a complete set of Gekiso charts.
use super::*;

const SETTLEMENT_DEADLINE: &str = "shared-score-deadline";
const EXACT_POWER_COMPONENT: f64 = (1u64 << 52) as f64;

pub(crate) struct SharedInput<'a> {
    pub env: Environment<'a>,
    pub charts: &'a mut [Chart],
    pub music: &'a [Music],
    pub seeds: Vec<i32>,
    pub k: usize,
    pub deadline: f64,
    pub initial: Vec<Team>,
    pub shard: Option<(usize, usize)>,
    pub min_combo_bonus: i32,
    pub cooperative_floor: bool,
    pub seeded: bool,
    pub defer_warm_start: bool,
    pub floor: f64,
    pub on_candidate: Option<CandidateListener<'a>>,
    pub sections: Option<&'a sections::Plan>,
    pub section_reference: bool,
    pub proof: Option<&'a mut SharedProof>,
}

#[derive(Default)]
pub(crate) struct SharedProof {
    started: bool,
    completed_levels: HashSet<i32>,
    level: Option<i32>,
    traversal: search::Proof,
    hits: Vec<Hit>,
    replay: std::cell::RefCell<ReplayProgress>,
    bounds: Vec<ChartBounds>,
}

#[derive(Clone, Default)]
struct ChartBounds {
    preparation: Option<Arc<crate::rewards::BoundPreparation>>,
    luck: Option<Option<Arc<crate::rewards::LuckEnvelope>>>,
}

#[derive(Default)]
struct ReplayProgress {
    team: Option<Team>,
    scores: Vec<Option<Exact>>,
}

struct SongObjective<'k, 'a> {
    adapter: Adapter<'k, 'a>,
    replay_bound: Option<crate::rewards::DeterministicBound>,
    repair_windows: Option<repair_windows::Prepared<'a>>,
    break_bound: Option<(replay_health::BreakDomain, crate::rewards::DeterministicBound)>,
    music: &'a Music,
    bases: Arc<Vec<power::SlotBase>>,
    snap_power: Arc<Vec<f64>>,
    exact_snapshot_power: bool,
    weights: Vec<f64>,
    power_cap: f64,
    power_domain: usize,
    power_gap: Option<f64>,
    base: f64,
    roster_bonus: f64,
    slots: Arc<Vec<Vec<f64>>>,
    exact_prepared_power: bool,
    power_source: usize,
    member_power: Arc<Vec<f64>>,
    member_skill: Vec<f64>,
    free_power: Arc<Vec<[f64; 5]>>,
    free_skill: Vec<[f64; 5]>,
    power_choices: Arc<Vec<Vec<(i32, f64)>>>,
    skill_choices: Vec<Vec<(i32, f64)>>,
}

impl SongObjective<'_, '_> {
    fn cached_leaf_upper(&self, members: &[usize], assigned: &[i32]) -> Option<f64> {
        let kernel = &self.adapter.kernel;
        let cached = if kernel.chart.luck {
            !kernel.nominal_mean_coefficients.is_empty() || !kernel.nominal_mean_cache.is_empty()
        } else {
            !kernel.shared_mean_coefficients.is_empty()
        };
        if !cached || !self.exact_prepared_power {
            return None;
        }
        let power: i64 = assigned.iter().enumerate().map(|(slot, &snap)| {
            let column = if snap < 0 { kernel.snaps.len() } else { snap as usize };
            self.slots[slot][column] as i64
        }).sum();
        kernel.cached_formation_mean(members, assigned, power)
    }
}

struct PowerBasis {
    bases: Arc<Vec<power::SlotBase>>,
    snaps: Arc<Vec<f64>>,
    exact: bool,
    variable_caps: Vec<f64>,
}

struct PowerSeed {
    bonuses: Vec<i32>,
    weights: Vec<f64>,
    width: usize,
    scale: f64,
}
impl PowerSeed {
    fn new(bonuses: Vec<i32>) -> Self {
        Self { bonuses, weights: Vec::new(), width: 0, scale: 0.0 }
    }

    fn weight(&self, member: usize, snap: i32) -> f64 {
        if self.weights.is_empty() { return 0.0; }
        let column = if snap < 0 { self.width - 1 } else { snap as usize };
        self.weights[member * self.width + column]
    }

}
struct WindowBudget {
    required: f64,
    values: [Vec<f64>; 5],
    choices: [[Vec<(i32, f64)>; 2]; 5],
}
struct PlainScoreBound {
    coefficient: f64,
    offset: f64,
    terms: Vec<[f64; 2]>,
    offers: [[Vec<(i32, f64)>; 2]; 5],
}
impl PlainScoreBound {
    fn new(width: usize) -> Self {
        Self {
            coefficient: 0.0,
            offset: 0.0,
            terms: vec![[0.0; 2]; 5 * width],
            offers: std::array::from_fn(|_| [Vec::new(), Vec::new()]),
        }
    }

    fn add_chart(&mut self, constant: f64, rows: &[f64], difference: f64, allowance: f64, count: f64) {
        self.coefficient = (self.coefficient + (constant / count).next_up()).next_up();
        self.offset = ((self.offset + (difference * constant).next_up()).next_up()
            + (allowance / count).next_up()).next_up();
        for (term, &row) in self.terms.iter_mut().zip(rows) {
            term[0] = (term[0] + (row / count).next_up()).next_up();
            term[1] = (term[1] + (difference * row).next_up()).next_up();
        }
    }

    fn prepare(&mut self, options: &[Vec<i32>]) {
        let width = self.terms.len() / 5;
        self.offers = std::array::from_fn(|slot| std::array::from_fn(|term| {
            Combined::best_offers(&options[slot], |snap| self.terms[slot * width + (snap + 1) as usize][term])
        }));
    }

    fn upper(&self, power: f64, assigned: &[i32], from: usize) -> f64 {
        let width = self.terms.len() / 5;
        let (mut coefficient, mut offset) = (self.coefficient, self.offset);
        for (slot, offers) in self.offers.iter().enumerate() {
            let [weight, extra] = if slot < from {
                self.terms[slot * width + (assigned[slot] + 1) as usize]
            } else {
                let used = &assigned[..from];
                [
                    Combined::first_available(&offers[0], used),
                    Combined::first_available(&offers[1], used),
                ]
            };
            coefficient = (coefficient + weight).next_up();
            offset = (offset + extra).next_up();
        }
        ((power * coefficient).next_up() + offset).next_up()
    }
}

#[derive(Clone, Copy)]
struct TailOffer {
    snap: i32,
    values: [f64; 3],
}

fn tail_frontier(offers: &[TailOffer]) -> Option<Vec<TailOffer>> {
    let mut identities = HashSet::default();
    if offers.iter().any(|offer| !identities.insert(offer.snap)
        || offer.values.iter().any(|v| !v.is_finite() || *v < 0.0))
    {
        return None;
    }
    Some(offers.iter().copied().enumerate().filter(|&(i, offer)| {
        // At most four other slots can take a snapshot from this row.
        // Order ties so dominance is a strict partial order.
        offers.iter().enumerate().filter(|&(j, other)| {
            (j < i || other.values != offer.values)
                && other.values.iter().zip(offer.values).all(|(&a, b)| a >= b)
        }).take(5).count() < 5
    }).map(|(_, offer)| offer).collect())
}

struct SharedPowerBound {
    songs: Vec<usize>,
    bound: crate::rewards::FixedRegionBound,
    base_power: f64,
    coefficient: f64,
    profiles: Vec<[f64; 5]>,
    profile_choices: [Vec<(i32, f64)>; 5],
    offset: f64,
    offsets: [Vec<f64>; 5],
    offset_choices: [Vec<(i32, f64)>; 5],
    prices_offsets: bool,
    prices: Vec<SharedPrice>,
    plain_score: Option<PlainScoreBound>,
    tail: [Option<Vec<TailOffer>>; 2],
}
pub(super) struct SharedPrice {
    base: f64,
    fixed: Vec<[f64; 5]>,
    offers: [Vec<(i32, f64)>; 5],
    charges: Vec<(i32, f64)>,
    assignment: [i32; 5],
}
impl SharedPrice {
    pub(super) fn for_options(base_power: f64, base: f64, width: usize, profiles: &[[f64; 5]],
                   powers: &[f64], options: &[Vec<i32>]) -> Vec<Self> {
        if options.iter().filter(|choices| choices.len() > 1).count() < 2 {
            return Vec::new();
        }
        if !base.is_finite() || base < 0.0
            || profiles.iter().any(|row| !row[0].is_finite() || row[0] < 0.0)
        {
            return Vec::new();
        }
        let physical = width - 1;
        let power = |slot: usize, snap: i32| powers[slot * width
            + if snap < 0 { physical } else { snap as usize }];
        let weight = |slot: usize, snap: i32| profiles[slot * width + (snap + 1) as usize][0];
        let (mut power_cap, mut weight_cap) = (base_power, base);
        for (slot, choices) in options.iter().enumerate() {
            power_cap += choices.iter().map(|&snap| power(slot, snap)).fold(0.0_f64, f64::max);
            weight_cap += choices.iter().map(|&snap| weight(slot, snap)).fold(0.0_f64, f64::max);
        }
        let ratio = (weight_cap / power_cap).sqrt();
        if !ratio.is_finite() || ratio <= 0.0 { return Vec::new(); }
        let columns = physical + 5;
        let mut matching = crate::assignment::Scratch::default();
        let mut matrix = vec![vec![-1e100; columns]; 5];
        [1.0, 0.95, 1.05].into_iter().filter_map(|scale| {
            let lambda = ratio * scale;
            let mut fixed = vec![[0.0; 5]; width];
            let column = |slot: usize, snap: i32| {
                if snap < 0 { physical + slot } else { snap as usize }
            };
            for (slot, (row, choices)) in matrix.iter_mut().zip(options).enumerate() {
                row.fill(-1e100);
                for &snap in choices {
                    let value = ((lambda * power(slot, snap)).next_up()
                        + (weight(slot, snap) / lambda).next_up()).next_up();
                    fixed[(snap + 1) as usize][slot] = value;
                    row[column(slot, snap)] = value;
                }
            }
            let mut selected = [0; 5];
            if matching.maximum(&matrix, columns, Some(&mut selected)) < -1e50 { return None; }
            let assignment = selected.map(|column| if column < physical { column as i32 } else { -1 });
            // A column price is a charge shared by all slots using that
            // physical snapshot. Any nonnegative prices give a valid ceiling.
            let charges = matching.column_prices(columns);
            let offers = std::array::from_fn(|slot| {
                let mut row: Vec<_> = options[slot].iter().map(|&snap| {
                    let charge = if snap < 0 { 0.0 } else { charges[snap as usize] };
                    (snap, (fixed[(snap + 1) as usize][slot] - charge).next_up())
                }).collect();
                row.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
                row.truncate(5);
                row
            });
            let mut charges = charges.into_iter().take(physical).enumerate()
                .filter(|&(_, value)| value > 0.0)
                .map(|(snap, value)| (snap as i32, value)).collect::<Vec<_>>();
            charges.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            let base = ((lambda * base_power).next_up() + (base / lambda).next_up()).next_up();
            Some(Self { base, fixed, offers, charges, assignment })
        }).collect()
    }

    pub(super) fn upper(&self, assigned: &[i32], from: usize) -> f64 {
        let used = &assigned[..from];
        let mut sum = self.charges.iter()
            .filter(|&(snap, _)| !used.contains(snap))
            .take(5 - from).fold(self.base, |sum, &(_, value)| (sum + value).next_up());
        for (slot, row) in self.offers.iter().enumerate() {
            let value = if slot < from {
                self.fixed[(assigned[slot] + 1) as usize][slot]
            } else {
                let Some(&(_, value)) = row.iter().find(|(snap, _)| *snap < 0 || !used.contains(snap))
                    else { return f64::NEG_INFINITY; };
                value
            };
            sum = (sum + value).next_up();
        }
        if sum.is_nan() { return f64::INFINITY; }
        let sum = sum.max(0.0);
        ((sum * sum).next_up() / 4.0).next_up()
    }
}
enum ChartSettlement {
    Upper(f64),
    Exact(Exact),
    Deferred,
    Pruned(f64),
}
struct FormationBounds {
    members: [usize; 5],
    snapshots: [i32; 5],
    scores: Vec<f64>,
    refined: bool,
}
impl Objective for PowerSeed {
    fn skill(&mut self, member: usize, snap: i32) -> (f64, f64) {
        (0.0, self.weight(member, snap))
    }
    fn member_bonus(&self, member: usize) -> f64 {
        self.bonuses[member] as f64
    }
    fn linear_assignment(&self) -> Option<(f64, f64, f64)> {
        Some((1.0, self.scale, 0.0))
    }
    fn bound(&mut self, t: Totals) -> f64 {
        if self.scale == 0.0 { t.power } else { (t.power + (self.scale * t.skill).next_up()).next_up() }
    }
    fn interval(&mut self, _team: &Team, t: Totals) -> (f64, f64) {
        (t.power, t.power)
    }
    fn exact(&mut self, team: &Team, power: f64, _slots: &[f64]) -> Result<Exact, String> {
        let skill = team.members.iter().zip(&team.snaps).map(|(&member, &snap)| self.weight(member, snap)).sum::<f64>();
        Ok(Exact {
            key: power + self.scale * skill,
            detail: Value::Null,
        })
    }
}

#[derive(Default)]
struct PrefixCeilings {
    snapshots: Option<[i32; 5]>,
    scores: Vec<f64>,
    mean: f64,
}

struct Combined<'k, 'a> {
    songs: Vec<SongObjective<'k, 'a>>,
    player: &'a Player,
    same_levels: bool,
    same_power: bool,
    team_filter: bool,
    min_combo: i32,
    roster: Vec<usize>,
    affine: Option<AffineMean>,
    power_groups: Vec<(usize, AffineMean)>,
    section_reference: bool,
    fixed_pairs: bool,
    warm_seed: bool,
    joint_seed_pending: bool,
    cooperative_floor: bool,
    completed: Vec<Team>,
    replay: Option<&'k std::cell::RefCell<ReplayProgress>>,
    floor: f64,
    k: usize,
    last_bounds: Vec<f64>,
    last_totals: Vec<Totals>,
    last_prefix: Option<(usize, [i32; 5])>,
    prefix_ceilings: [PrefixCeilings; 5],
    formation_bounds: Option<FormationBounds>,
    position_bounds: Option<(f64, FormationBounds)>,
    seen_position_scores: Option<HashMap<[Vec<u32>; 5], f64>>,
    replay_programs: Option<(HashSet<i32>, HashMap<ReplayShape, u32>)>,
    settlement_gaps: Vec<Option<f64>>,
    refinement_order: Vec<usize>,
    joint: Option<Vec<SharedPowerBound>>,
    joint_last_prefix: Option<(usize, [i32; 5], f64)>,
    joint_uncovered: Vec<usize>,
    joint_options: Vec<Vec<i32>>,
    joint_domain: Vec<[bool; 5]>,
    joint_fixed_luck: bool,
    joint_repair_grade: Option<[u8; 2]>,
    window_rows: [Option<(f64, Vec<f64>)>; 6],
    window_bounds: [Option<crate::rewards::WindowScoreView>; 6],
    window_score_cache: crate::rewards::WindowScoreCache,
    window_attempted: [bool; 6],
    window_converters: Option<Vec<bool>>,
    conversion_mask: Option<Vec<bool>>,
    open_converters: [bool; 5],
    final_snapshot_upper: Option<([i32; 4], f64)>,
    window_options: [bool; 5],
    window_budgets: Vec<WindowBudget>,
    dominance_profiles: Option<(Vec<u32>, HashMap<Vec<u32>, u32>)>,
    roster_programs: HashMap<(usize, i32), u32>,
    roster_program_ids: HashMap<Vec<u32>, u32>,
    dominance_power: Vec<usize>,
    shape_charts: Vec<usize>,
    ordered_snapshot_programs: bool,
    window_snapshot_programs: bool,
}

struct AffineMean {
    base: f64,
    gap: f64,
    absolute: f64,
    weights: Vec<f64>,
}

impl AffineMean {
    fn song_terms(song: &SongObjective<'_, '_>) -> Option<(f64, f64, f64)> {
        let converted = song.adapter.kernel.chart.full.converted as f64;
        let (base, scale, residual) = if let Some(bound) = song.adapter.deterministic.as_ref().or(song.replay_bound.as_ref()) {
            (bound.base, (1.0 / converted).next_up(), 0.0)
        } else if let Some(coefficient) = song.adapter.coarse_coefficient {
            (coefficient, 1.0, 0.0)
        } else {
            let data = song.adapter.data.as_ref()?;
            (data.weights.base, ((1.0 + RELATIVE) / converted).next_up(),
                (song.adapter.kernel.chart.notes.len() + 4) as f64)
        };
        (converted >= 1.0 && base.is_finite() && scale.is_finite())
            .then_some(((base.max(0.0) * scale).next_up(), scale, residual))
    }

    fn upper(&self, totals: Totals) -> f64 {
        let base = (totals.power * self.base).next_up();
        let variable = ((totals.power + self.gap).next_up() * totals.skill).next_up();
        let sum = ((base + variable).next_up() + self.absolute).next_up();
        (sum * (1.0 + 3e-12)).next_up()
    }
}

impl<'k, 'a> Combined<'k, 'a> {
    fn new(
        adapters: Vec<Adapter<'k, 'a>>,
        player: &'a Player,
        music: &'a [Music],
        same_levels: bool,
        min_combo: i32,
        warm_seed: bool,
        prefer_joint_seed: bool,
        cooperative_floor: bool,
        open_candidate: bool,
    ) -> Self {
        let master = adapters[0].kernel.master;
        let reference_type = music[0].music_type;
        let music_dependent_leader = master.leader_skills.values().flatten().any(|row| {
            master.condition_sets.get(&row.condition_group).into_iter().flatten().flatten()
                .any(|id| master.conditions.get(id).is_some_and(|condition| condition.kind == 4012))
        });
        let mut reference = None;
        let mut bases_by_music = HashMap::default();
        let profiles: Vec<_> = adapters[0].kernel.members.iter().map(|member| power::leader_profile(master, member)).collect();
        let mut power_bases = Vec::<PowerBasis>::new();
        let mut power_domains: HashMap<(usize, Vec<i64>), (usize, f64)> = HashMap::default();
        let single_chart = adapters.len() == 1;
        let defer_assignment_prices = adapters.len() >= 16;
        // The common grades are no repair, section-only repair and an opening
        // repair. Cache additional variants on shorter song lists.
        let repair_variants = (32 / adapters.len().max(1)).clamp(3, 6);
        let mut songs: Vec<_> = adapters
            .into_iter()
            .zip(music)
            .map(|(mut adapter, music)| {
                let master = adapter.kernel.master;
                let members = adapter.kernel.members;
                let snaps = adapter.kernel.snaps;
                let width = snaps.len() + 1;
                let bases = Arc::clone(bases_by_music.entry(music.slot_base_key(player)).or_insert_with(|| {
                    Arc::new(members.iter().map(|member| power::slot_base(master, player, member, Some(music), 0)).collect::<Vec<_>>())
                }));
                let first = reference.get_or_insert_with(|| Arc::clone(&bases));
                let power_gap = if (!music_dependent_leader || music.music_type == reference_type)
                    && bases.iter().zip(first.iter()).all(|(a, b)| a.common == b.common)
                {
                    let mut characters = HashMap::default();
                    for ((a, b), member) in bases.iter().zip(first.iter()).zip(members) {
                        let gap = a.fixed_points.saturating_sub(b.fixed_points).max(0);
                        characters.entry(member.card.character_id).and_modify(|value: &mut i64| {
                            *value = (*value).max(gap);
                        }).or_insert(gap);
                    }
                    let mut gaps: Vec<_> = characters.into_values().collect();
                    gaps.sort_unstable_by(|a, b| b.cmp(a));
                    Some(gaps.into_iter().take(5).fold(0.0_f64, |sum, gap| (sum + gap as f64).next_up()))
                } else { None };
                let basis = power_bases.iter().position(|table| {
                    table.bases.iter().zip(bases.iter()).all(|(a, b)| a.common == b.common)
                }).unwrap_or_else(|| {
                    let points: Vec<_> = members.iter().zip(bases.iter()).flat_map(|(member, base)| {
                        snaps.iter().map(Some).chain(std::iter::once(None))
                            .map(move |snap| power::snap_points(master, base, member, snap, 0) as f64)
                    }).collect();
                    let variable_caps = members.iter().zip(bases.iter()).zip(points.chunks_exact(width))
                        .map(|((member, base), points)| {
                            let leader = profiles.iter().map(|profile| {
                                power::leader_points(base, &power::leader_percent_bound(master, profile, member))
                            }).max().unwrap_or(0);
                            leader as f64 + points.iter().copied().fold(0.0, f64::max)
                        }).collect();
                    let index = power_bases.len();
                    let exact = points.iter().all(|value| value.abs() <= EXACT_POWER_COMPONENT);
                    power_bases.push(PowerBasis {
                        bases: Arc::clone(&bases), snaps: Arc::new(points), exact, variable_caps,
                    });
                    index
                });
                let common = &power_bases[basis];
                let snap_power = Arc::clone(&common.snaps);
                let fixed: Vec<_> = bases.iter().map(|base| base.fixed_points).collect();
                let next = power_domains.len();
                let (power_domain, power_cap) = *power_domains.entry((basis, fixed)).or_insert_with_key(|(_, fixed)| {
                    let mut caps: Vec<_> = fixed.iter().zip(&common.variable_caps)
                        .map(|(&base, variable)| (base as f64 + variable).next_up()).collect();
                    caps.sort_unstable_by(|a, b| b.total_cmp(a));
                    let cap = caps.into_iter().take(5).fold(0.0_f64, |sum, value| (sum + value).next_up());
                    (next, cap)
                });
                let mut break_bound = None;
                let mut repair_windows = None;
                let replay_bound = if adapter.deterministic.is_none() && !crate::clock::preparation_expired()
                    && !adapter.kernel.chart.luck
                    && (adapter.kernel.chart.accuracy.great > 0.0 || adapter.kernel.chart.accuracy.miss_every > 0)
                {
                    let kernel = &adapter.kernel;
                    let inputs = replay_ceiling_inputs(master, kernel.chart, members, snaps);
                    let streak_cap = inputs.streaks.as_ref().map(|streaks| streaks.envelope(streaks.by_limit.len() - 1));
                    let full = replay_bound(
                        master, &inputs.relaxed, kernel.chart, members, snaps, &inputs.combo,
                        inputs.limits.dead_after, inputs.opening_grades.as_deref(), &mut None, None, streak_cap,
                    ).ok().flatten();
                    if open_candidate && full.is_some() {
                        repair_windows = repair_windows::Prepared::new(master, &inputs.relaxed, kernel.chart, members, snaps, repair_variants)
                            .map(repair_windows::Prepared::for_joint_candidate);
                    }
                    if let Some(rules) = inputs.limits.health.as_ref().filter(|_| full.is_some()
                        && replay_breaks_are_damaging(master, kernel.chart)
                        && (inputs.combo_budget > 0 || inputs.limits.grades[1] > 0.0 || inputs.limits.grades[2] > 0.0))
                    {
                        let combo = replay_combo_ceiling(master, kernel.chart, 0, None);
                        if let Ok(Some(mut bound)) = replay_bound(master, &inputs.relaxed, kernel.chart, members, snaps,
                            &combo, inputs.limits.dead_after, Some(&kernel.chart.judgements), &mut None, None, streak_cap)
                        {
                            bound.snapshot_power(Arc::clone(&snap_power));
                            break_bound = Some((replay_health::BreakDomain::new(rules), bound));
                        }
                    }
                    full
                } else { None };
                let mut replay_bound = replay_bound;
                if let Some(bound) = &mut replay_bound { bound.snapshot_power(Arc::clone(&snap_power)); }
                let weights = if let Some(bound) = adapter.deterministic.as_ref().or(replay_bound.as_ref()) {
                    bound.mean_weights()
                } else {
                    (0..members.len()).flat_map(|m| (0..width).map(move |j| (m, j))).map(|(m, j)| {
                        adapter.upper_skill(m, if j == width - 1 { -1 } else { j as i32 })
                    }).collect()
                };
                // The shared ceiling may rule out an entire domain without
                // needing each chart's separate snapshot frontiers.
                adapter.defer_assignment_prices = defer_assignment_prices && adapter.kernel.just_window.is_none();
                adapter.prepare_power(Arc::clone(&snap_power), width);
                if single_chart {
                    if let Some(bound) = &mut adapter.deterministic { bound.retain_single_chart_prices(); }
                }
                adapter.prepare_dominance(power_cap);
                SongObjective {
                    adapter,
                    replay_bound,
                    repair_windows,
                    break_bound,
                    music,
                    bases,
                    snap_power,
                    exact_snapshot_power: common.exact,
                    weights,
                    power_cap,
                    power_domain,
                    power_gap,
                    base: 0.0,
                    roster_bonus: 0.0,
                    slots: Arc::new(Vec::new()),
                    exact_prepared_power: false,
                    power_source: 0,
                    member_power: Arc::new(Vec::new()),
                    member_skill: Vec::new(),
                    free_power: Arc::new(Vec::new()),
                    free_skill: Vec::new(),
                    power_choices: Arc::new(Vec::new()),
                    skill_choices: Vec::new(),
                }
            })
            .collect();
        let equal_power = songs.iter().all(|song| {
            song.music.music_type == songs[0].music.music_type
                && song
                    .bases
                    .iter()
                    .zip(songs[0].bases.iter())
                    .all(|(a, b)| a.common == b.common && a.fixed_points == b.fixed_points)
        });
        let affine = (|| {
            let mut base = 0.0_f64;
            let mut absolute = 0.0_f64;
            let mut gap = 0.0_f64;
            let mut weights = vec![0.0_f64; songs[0].weights.len()];
            for song in &songs {
                let song_gap = if equal_power { 0.0 } else { song.power_gap? };
                gap = gap.max(song_gap);
                let (fixed, scale, residual) = AffineMean::song_terms(song)?;
                base = (base + fixed).next_up();
                absolute = ((absolute + residual).next_up() + (fixed * song_gap).next_up()).next_up();
                for (weight, &row) in weights.iter_mut().zip(&song.weights) {
                    if !row.is_finite() {
                        return None;
                    }
                    *weight = (*weight + (row.max(0.0) * scale).next_up()).next_up();
                }
            }
            let count = songs.len() as f64;
            for weight in &mut weights { *weight = (*weight / count).next_up(); }
            Some(AffineMean {
                base: (base / count).next_up(), gap, absolute: (absolute / count).next_up(), weights,
            })
        })();
        let power_groups = if !equal_power && songs.len() >= 8 {
            let mut indices = HashMap::default();
            let mut groups = Vec::<(usize, Vec<usize>)>::new();
            for (index, song) in songs.iter().enumerate() {
                let next = groups.len();
                let group = *indices.entry((song.power_domain, song.music.music_type)).or_insert(next);
                if group == next { groups.push((index, Vec::new())); }
                groups[group].1.push(index);
            }
            if groups.len() * 3 <= songs.len() {
                groups.into_iter().map(|(first, indices)| {
                    let mut profile = AffineMean { base: 0.0, gap: 0.0, absolute: 0.0, weights: vec![0.0; songs[first].weights.len()] };
                    for index in indices {
                        let song = &songs[index];
                        let (base, scale, residual) = AffineMean::song_terms(song)?;
                        profile.base = (profile.base + base).next_up();
                        profile.absolute = (profile.absolute + residual).next_up();
                        for (value, &row) in profile.weights.iter_mut().zip(&song.weights) {
                            if !row.is_finite() { return None; }
                            *value = (*value + (row.max(0.0) * scale).next_up()).next_up();
                        }
                    }
                    Some((first, profile))
                }).collect::<Option<Vec<_>>>().unwrap_or_default()
            } else { Vec::new() }
        } else { Vec::new() };
        let window_converters = if equal_power && songs.iter().any(|song| song.adapter.kernel.has_team_filter()) {
            (|| {
                let mut mask = vec![false; songs[0].adapter.kernel.members.len() * (songs[0].adapter.kernel.snaps.len() + 1)];
                for song in &songs {
                    for (target, &value) in mask.iter_mut().zip(song.adapter.deterministic.as_ref()?.conversion_mask()) { *target |= value; }
                }
                Some(mask)
            })()
        } else { None };
        let entries = songs[0].snap_power.len();
        let dominance_profiles = (songs.len() > 1
            && entries.saturating_mul(songs.len()) <= 1_048_576)
            .then(|| (vec![u32::MAX; entries], HashMap::default()));
        let mut powers = HashSet::default();
        let dominance_power: Vec<_> = songs.iter().enumerate()
            .filter_map(|(index, song)| powers.insert(Arc::as_ptr(&song.snap_power)).then_some(index))
            .collect();
        let ordered_snapshot_programs = dominance_power.len() == 1 && songs.iter().all(|song| {
            let skill = song.weights.iter().copied().fold(0.0, f64::max) * 5.0;
            song.adapter.deterministic.as_ref().is_some_and(|bound| {
                song.adapter.kernel.healthy && bound.score(Totals {
                    power: song.power_cap, skill, ..Totals::default()
                }) < i32::MAX as f64
            })
        });
        let mut shape_scopes = HashMap::default();
        let share_actors = songs.len() >= 16;
        let shape_charts = songs.iter_mut().enumerate().filter_map(|(index, song)| {
            let kernel = &mut song.adapter.kernel;
            let mut missions = kernel.chart.setup.missions.clone();
            missions.sort_unstable();
            missions.dedup();
            // Shape IDs encode skill programs, not note weights. Charts sharing
            // these inputs have the same partition of member/snapshot pairs.
            let scope = (
                Arc::as_ptr(&kernel.slots),
                Arc::as_ptr(&kernel.support),
                missions,
                kernel.owner_local,
                kernel.chart.luck,
                kernel.healthy,
                kernel.seeds.is_empty(),
                kernel.just_grades_fixed,
                kernel.just_context.is_some(),
                kernel.just_window.is_some(),
                song.adapter.deterministic.as_ref()
                    .filter(|_| kernel.healthy && kernel.owner_local && kernel.just_context.is_some())
                    .map(|bound| bound.just_ceiling()),
            );
            let (source, actors) = shape_scopes.entry(scope).or_insert_with(|| {
                let actors = (share_actors && kernel.owner_local).then(|| {
                    Arc::new(std::sync::Mutex::new(HashMap::default()))
                });
                (index, actors)
            });
            kernel.shared_bound_actors = actors.clone();
            (*source == index).then_some(index)
        }).collect();
        let conversion_mask = if ordered_snapshot_programs && songs.len() >= 16 {
            let mut mask = vec![false; entries];
            for song in &songs {
                for (any, &converts) in mask.iter_mut().zip(song.adapter.deterministic.as_ref().unwrap().conversion_mask()) {
                    *any |= converts;
                }
            }
            mask.iter().any(|&converts| converts).then_some(mask)
        } else {
            None
        };
        let settlement_gaps = vec![None; songs.len()];
        let mut refinement_order: Vec<_> = (0..songs.len()).collect();
        // LUCK regions have the largest difference between their broad
        // ceilings and their resolved replay, so try those refinements first.
        refinement_order.sort_by_key(|&index| !songs[index].adapter.kernel.chart.luck);
        let joint_seed_pending = warm_seed && prefer_joint_seed && ordered_snapshot_programs;
        let team_filter = songs.iter().any(|song| song.adapter.has_team_filter());
        let window_snapshot_programs = team_filter && ordered_snapshot_programs
            && songs.iter().all(|song| song.adapter.kernel.just_window.as_ref()
                .filter(|window| window.active())
                .is_none_or(crate::just_window::Prepared::supports_sustained_matching));
        Self {
            songs,
            player,
            same_levels,
            same_power: equal_power,
            team_filter,
            min_combo,
            roster: Vec::new(),
            affine,
            power_groups,
            section_reference: false,
            fixed_pairs: false,
            warm_seed,
            joint_seed_pending,
            cooperative_floor,
            completed: Vec::new(),
            floor: f64::NEG_INFINITY,
            k: 1,
            last_bounds: Vec::new(),
            last_totals: Vec::new(),
            last_prefix: None,
            prefix_ceilings: std::array::from_fn(|_| PrefixCeilings::default()),
            replay: None,
            formation_bounds: None,
            position_bounds: None,
            seen_position_scores: None,
            replay_programs: None,
            settlement_gaps,
            refinement_order,
            joint: None,
            joint_last_prefix: None,
            joint_uncovered: Vec::new(),
            joint_options: Vec::new(),
            joint_domain: Vec::new(),
            joint_fixed_luck: false,
            joint_repair_grade: None,
            window_rows: std::array::from_fn(|_| None),
            window_bounds: std::array::from_fn(|_| None),
            window_score_cache: crate::rewards::WindowScoreCache::default(),
            window_attempted: [false; 6],
            window_converters,
            conversion_mask,
            open_converters: [true; 5],
            final_snapshot_upper: None,
            window_options: [false; 5],
            window_budgets: Vec::new(),
            dominance_profiles,
            roster_programs: HashMap::default(),
            roster_program_ids: HashMap::default(),
            dominance_power,
            shape_charts,
            ordered_snapshot_programs,
            window_snapshot_programs,
        }
    }

    fn snapshot_program(&mut self, member: usize, snap: i32) -> Option<(u32, usize)> {
        let (ids, profiles) = self.dominance_profiles.as_mut()?;
        let width = self.songs[0].adapter.kernel.snaps.len() + 1;
        let column = if snap < 0 { width - 1 } else { snap as usize };
        let slot = member * width + column;
        if ids[slot] == u32::MAX {
            let key = self.shape_charts.iter().map(|&index| {
                self.songs[index].adapter.shape_id(member, snap)
            }).collect();
            let id = profiles.len() as u32;
            ids[slot] = *profiles.entry(key).or_insert(id);
        }
        Some((ids[slot], slot))
    }

    fn settle(
        &mut self,
        team: &Team,
        cutoff: Option<search::Cutoff>,
        interruptible: bool,
    ) -> Result<search::Evaluation, String> {
        if !self.eligible(&team.members) {
            return Ok(search::Evaluation::Exact(Exact {
                key: f64::NEG_INFINITY,
                detail: Value::Null,
            }));
        }
        let kernel = &self.songs[0].adapter.kernel;
        let members = || team.members.iter().map(|&member| &kernel.members[member]);
        let snaps = || team.snaps.iter().map(|&snap| (snap >= 0).then(|| &kernel.snaps[snap as usize]));
        let formation = std::cell::OnceCell::new();
        let owned = || formation.get_or_init(|| (
            members().cloned().collect::<Vec<_>>(),
            snaps().map(|snap| snap.cloned()).collect::<Vec<_>>(),
        ));
        #[derive(Clone, Copy)]
        struct SettledPower {
            total: i64,
            slots: [i64; 5],
        }

        let prepared_roster = self.roster == team.members;
        let width = kernel.snaps.len() + 1;
        let mut power_domains = HashMap::default();
        let song_count = if self.same_power { 1 } else { self.songs.len() };
        let mut powers: Vec<SettledPower> = Vec::with_capacity(song_count);
        for (index, song) in self.songs.iter().take(song_count).enumerate() {
            let power = if prepared_roster && song.exact_prepared_power {
                if song.power_source < index {
                    powers[song.power_source]
                } else {
                    let slots = std::array::from_fn(|slot| {
                        let snap = team.snaps[slot];
                        song.slots[slot][if snap < 0 { width - 1 } else { snap as usize }] as i64
                    });
                    let total = slots.iter().sum();
                    #[cfg(debug_assertions)]
                    {
                        let (members, snaps) = owned();
                        let original = power::team_power(
                            song.adapter.kernel.master, self.player, members, snaps, 0, Some(song.music), &[],
                        )?;
                        debug_assert_eq!(slots.as_slice(), original.slots.as_slice(), "prepared slot power");
                        debug_assert_eq!(total, original.total, "prepared total power");
                    }
                    SettledPower { total, slots }
                }
            } else {
                let key = (song.power_domain, song.music.music_type);
                if let Some(&power) = power_domains.get(&key) {
                    power
                } else {
                    let (members, snaps) = owned();
                    let original = power::team_power(
                        song.adapter.kernel.master, self.player, members, snaps, 0, Some(song.music), &[],
                    )?;
                    let power = SettledPower {
                        total: original.total,
                        slots: std::array::from_fn(|slot| original.slots[slot]),
                    };
                    power_domains.insert(key, power);
                    power
                }
            };
            powers.push(power);
        }
        let cutoff = cutoff.filter(|c| c.key.is_finite());
        let cached = self.formation_bounds.take().filter(|known| {
            cutoff.is_some() && team.members == known.members && team.snaps == known.snapshots
        });
        let reused = cached.is_some();
        let refined = cached.as_ref().is_some_and(|known| known.refined);
        let mut bounds = cached.map_or_else(|| vec![f64::INFINITY; self.songs.len()], |known| known.scores);
        let counters = (cutoff.is_some() && !refined && self.songs.iter().any(|song| !song.adapter.kernel.chart.luck))
            .then(|| crate::support_aliases::JustCounters::for_formation(
                kernel.master,
                members(),
                snaps().flatten(),
            ));
        if cutoff.is_some() && !reused {
            for (index, song) in self.songs.iter_mut().enumerate() {
                let power = powers[if self.same_power { 0 } else { index }].total as f64;
                let width = song.adapter.kernel.snaps.len() + 1;
                let skill = team.members.iter().zip(&team.snaps).fold(0.0_f64, |sum, (&member, &snap)| {
                    let column = if snap < 0 { width - 1 } else { snap as usize };
                    (sum + song.weights[member * width + column]).next_up()
                });
                let bonus = team.members.iter().map(|&member| song.adapter.kernel.bonuses[member] as f64).sum();
                bounds[index] = song.adapter.bound(Totals { power, skill, bonus, ..Totals::default() });
            }
        }
        let mut order: Vec<_> = (0..self.songs.len()).collect();
        let expected_reduction = |index: usize| {
            let drop = bounds[index] * self.settlement_gaps[index].unwrap_or(0.25);
            if self.section_reference && self.songs.len() >= 8 {
                drop / (250 + self.songs[index].adapter.kernel.chart.notes.len()) as f64
            } else {
                drop
            }
        };
        order.sort_by(|&a, &b| expected_reduction(b).total_cmp(&expected_reduction(a)));
        let count = bounds.len();
        // Keep each exact score or conservative ceiling at its original chart index.
        // The proof and the final objective then perform the same binary64 additions.
        let remaining = std::cell::RefCell::new(bounds.clone());
        let scoped_replay = self.songs.iter().any(|song| song.repair_windows.is_some());
        let bounded_settlement = (self.section_reference && count >= 8 || scoped_replay) && cutoff.is_some()
            && self.songs.iter().all(|song| {
                let kernel = &song.adapter.kernel;
                !kernel.chart.luck && kernel.seeds.is_empty()
            });
        let chart_cutoff = |index: usize| -> Option<(search::Cutoff, f64)> {
            let remaining = remaining.borrow();
            if remaining.iter().any(|&value| !(value >= 0.0)) { return None; }
            let others = remaining.iter().enumerate()
                .filter(|&(at, _)| at != index)
                .fold(0.0_f64, |sum, (_, value)| (sum + value).next_up());
            let allowance = ((cutoff?.key * count as f64).next_down()
                / (1.0 + 4.0 * count as f64 * f64::EPSILON)).next_down();
            let key = (allowance - others).next_down();
            (key.is_finite() && key > 0.0).then_some((search::Cutoff { key, prune_equal: false }, others))
        };
        let mut details = vec![Value::Null; self.songs.len()];
        let mut scores = vec![0.0; self.songs.len()];
        let mut pending = Vec::new();
        let mut replay = self.replay.map(|replay| replay.borrow_mut());
        if let Some(replay) = &mut replay {
            if replay.team.as_ref().is_none_or(|old| old.members != team.members || old.snaps != team.snaps) {
                replay.team = Some(team.clone());
                replay.scores.clear();
                replay.scores.resize(self.songs.len(), None);
            }
        }
        let restored = replay.as_ref().map(|replay| replay.scores.clone());
        let exact_song = |song: &mut SongObjective<'_, '_>, power: i64| -> Result<Exact, String> {
            let mut score = song.adapter.kernel.exact(team, power as i32, true)?;
            song.adapter.kernel.decorate_window(team, power as i32, &mut score.detail)?;
            Ok(score)
        };
        let score_song = |song: &mut SongObjective<'_, '_>, power: i64, ceiling: Option<f64>,
                          local_cutoff: Option<(search::Cutoff, f64)>| -> Result<ChartSettlement, String> {
            if interruptible && crate::clock::preparation_expired_at(crate::clock::milliseconds()) {
                return Err(SETTLEMENT_DEADLINE.into());
            }
            if ceiling.is_none() && cutoff.is_some() {
                if let Some(upper) = counters.as_ref().and_then(|counters|
                    song.adapter.kernel.shared_mean_upper(team, power as f64, counters))
                {
                    return Ok(ChartSettlement::Upper(upper));
                }
                if let Some(upper) = song.adapter.kernel.nominal_mean_upper(team, power as i32)? {
                    return Ok(ChartSettlement::Upper(upper));
                }
                if bounded_settlement { return Ok(ChartSettlement::Deferred); }
            }
            if let Some((target, others)) = local_cutoff {
                let kernel = &mut song.adapter.kernel;
                let ceilings = song.repair_windows.as_mut().and_then(|windows| {
                    windows.order_ceilings(kernel.chart, &team.members, &team.snaps, power as f64)
                });
                let value = if let Some(ceilings) = ceilings.filter(|values| {
                    values.iter().all(|&upper| upper.is_finite() && upper <= 2.5 * target.key)
                        && !gekiso::replay_random_skills(kernel.master, kernel.chart, &kernel.original_deck(team))
                }) {
                    kernel.bounded_mean_from(team, power as i32, target, &ceilings)
                } else {
                    kernel.bounded_mean_evaluate(team, power as i32, target)
                };
                match value {
                    Ok(Some(search::Evaluation::Pruned(upper))) => {
                        let total = ((others + upper).next_up() * (1.0 + count as f64 * f64::EPSILON)).next_up();
                        let upper = (total / count as f64).next_up();
                        if cutoff.is_some_and(|cutoff| upper < cutoff.key) {
                            return Ok(ChartSettlement::Pruned(upper));
                        }
                    }
                    Ok(Some(search::Evaluation::Exact(exact))) => return Ok(ChartSettlement::Exact(exact)),
                    Ok(None) => {}
                    Err(error) if interruptible && error == "cancelled" => return Err(SETTLEMENT_DEADLINE.into()),
                    Err(error) => return Err(error),
                }
            }
            let exact = match exact_song(song, power) {
                Err(error) if interruptible && error == "cancelled" => return Err(SETTLEMENT_DEADLINE.into()),
                result => result?,
            };
            debug_assert!(ceiling.is_none_or(|upper| exact.key <= upper), "nominal average exceeds its unrounded upper bound");
            Ok(ChartSettlement::Exact(exact))
        };
        let same_power = self.same_power;
        let gaps = &mut self.settlement_gaps;
        let mut accept = |index: usize, result: ChartSettlement, pending: &mut Vec<(usize, f64)>| {
            let value = match result {
                ChartSettlement::Deferred => {
                    pending.push((index, bounds[index]));
                    return None;
                }
                ChartSettlement::Pruned(upper) => return Some(upper),
                ChartSettlement::Upper(upper) => {
                    pending.push((index, upper));
                    bounds[index].min(upper)
                }
                ChartSettlement::Exact(score) => {
                    debug_assert!(score.key <= bounds[index], "shared song {} score {} exceeds {}", index, score.key, bounds[index]);
                    if let Some(replay) = &mut replay {
                        replay.scores[index] = Some(score.clone());
                    }
                    scores[index] = score.key;
                    details[index] = score.detail;
                    score.key
                }
            };
            let bound = bounds[index];
            if bound.is_finite() && bound > 0.0 && value >= 0.0 {
                let gap = (1.0 - value / bound).clamp(0.0, 1.0);
                gaps[index] = Some(gaps[index].map_or(gap, |old| 0.75 * old + 0.25 * gap));
            }
            if let Some(cutoff) = cutoff {
                let mut remaining = remaining.borrow_mut();
                remaining[index] = value;
                let upper = remaining.iter().sum::<f64>() / count as f64;
                if upper < cutoff.key || cutoff.prune_equal && upper == cutoff.key {
                    return Some(upper);
                }
            }
            None
        };
        let mut first_pass = Vec::with_capacity(order.len());
        for index in order {
            if let Some(score) = restored.as_ref().and_then(|scores| scores[index].clone()) {
                if let Some(upper) = accept(index, ChartSettlement::Exact(score), &mut pending) {
                    return Ok(search::Evaluation::Pruned(upper));
                }
                continue;
            }
            let cached = cutoff.and_then(|_| {
                let power = powers[if same_power { 0 } else { index }].total;
                self.songs[index].adapter.kernel.cached_formation_mean(&team.members, &team.snaps, power)
            });
            if let Some(upper) = cached {
                if let Some(upper) = accept(index, ChartSettlement::Upper(upper), &mut pending) {
                    return Ok(search::Evaluation::Pruned(upper));
                }
            } else {
                first_pass.push((index, None));
            }
        }
        let mut visit = |songs: &mut [SongObjective<'_, '_>], order: &[(usize, Option<f64>)],
                         pending: &mut Vec<(usize, f64)>| -> Result<Option<f64>, String> {
            let power = |index| powers[if same_power { 0 } else { index }].total;
            #[cfg(not(target_arch = "wasm32"))]
            let workers = crate::parallel::workers(order.len());
            #[cfg(not(target_arch = "wasm32"))]
            if order.len() >= 8 && workers > 1 {
                let mut songs: Vec<_> = songs.iter_mut().map(Some).collect();
                let tasks: Vec<_> = order.iter().map(|&(index, ceiling)| {
                    let local = if bounded_settlement && ceiling.is_some() { chart_cutoff(index) } else { None };
                    (index, ceiling, local, std::sync::Mutex::new(songs[index].take().unwrap()))
                }).collect();
                let mut stopped = None;
                crate::parallel::visit_in_order(&tasks, workers, |&(index, ceiling, local, ref song)| {
                    let score = crate::parallel::serial(|| score_song(&mut **song.lock().unwrap(), power(index), ceiling, local));
                    (index, score)
                }, |(index, score)| {
                    stopped = accept(index, score?, pending);
                    Ok::<_, String>(stopped.is_none())
                })?;
                return Ok(stopped);
            }
            for &(index, ceiling) in order {
                let local_cutoff = if bounded_settlement && ceiling.is_some() { chart_cutoff(index) } else { None };
                let score = score_song(&mut songs[index], power(index), ceiling, local_cutoff)?;
                if let Some(upper) = accept(index, score, pending) {
                    return Ok(Some(upper));
                }
            }
            Ok(None)
        };
        if let Some(upper) = visit(&mut self.songs, &first_pass, &mut pending)? {
            return Ok(search::Evaluation::Pruned(upper));
        }
        if !pending.is_empty() {
            let order: Vec<_> = std::mem::take(&mut pending).into_iter()
                .map(|(index, upper)| (index, Some(upper))).collect();
            if let Some(upper) = visit(&mut self.songs, &order, &mut pending)? {
                return Ok(search::Evaluation::Pruned(upper));
            }
        }
        let window = crate::just_window::aggregate(details.iter().map(|detail| &detail["justWindow"]));
        let songs: Vec<_> = details.into_iter().enumerate().map(|(index, detail)| {
            let power = &powers[if same_power { 0 } else { index }];
            json!({"detail":detail,"power":power.total,"slotPowers":power.slots})
        }).collect();
        let mut detail = json!({"songs":songs});
        if let Some(window) = window { detail["justWindow"] = window; }
        Ok(search::Evaluation::Exact(Exact {
            key: scores.iter().sum::<f64>() / scores.len() as f64,
            detail,
        }))
    }

    fn eligible(&self, members: &[usize]) -> bool {
        self.min_combo <= 1 || self.songs
            .iter()
            .all(|song| song.adapter.kernel.meets_combo(members, self.min_combo))
    }

    fn replay_positions(&self) -> bool {
        !self.fixed_pairs && self.songs.iter().all(|song| {
            let k = &song.adapter.kernel;
            k.just_window.is_none() && physical_replay(k.chart, k.criterion, &k.seeds)
        })
    }

    fn deferred_just_positions(&self) -> bool {
        self.ordered_snapshot_programs
            && self.songs.iter().all(|song| {
                let k = &song.adapter.kernel;
                k.owner_local && k.healthy && k.steady_life && k.seeds.is_empty()
                    && k.just_context.is_some() && !k.chart.luck
                    && k.chart.setup.missions.as_slice() == [3, 3, 3]
                    && k.chart.accuracy.great == 0.0
                    && k.chart.accuracy.miss_every == 0
            })
    }

    fn grouped_leaf_upper(&self, team: &Team) -> Option<f64> {
        if self.power_groups.is_empty() { return None; }
        let score = self.power_groups.iter().fold(0.0_f64, |sum, (first, profile)| {
            let song = &self.songs[*first];
            let width = song.adapter.kernel.snaps.len() + 1;
            let mut totals = Totals::default();
            for (slot, (&member, &snap)) in team.members.iter().zip(&team.snaps).enumerate() {
                let column = if snap < 0 { width - 1 } else { snap as usize };
                totals.power = (totals.power + song.slots[slot][column]).next_up();
                totals.skill = (totals.skill + profile.weights[member * width + column]).next_up();
            }
            (sum + profile.upper(totals)).next_up()
        });
        Some((score / self.songs.len() as f64).next_up())
    }

    fn joint_prefix_upper(&mut self, members: &[usize], assigned: &[i32], from: usize, reference_power: f64) -> Option<f64> {
        let groups = self.joint.as_ref()?;
        if self.joint_uncovered.len() * 4 > self.songs.len() { return None; }
        if let Some((len, previous, upper)) = self.joint_last_prefix {
            if len == from && previous[..from] == assigned[..from] { return Some(upper); }
        }
        let first = &self.songs[0];
        let power_cap = (reference_power - first.base).next_up();
        let width = first.adapter.kernel.snaps.len() + 1;
        let plain = self.conversion_mask.as_ref().is_some_and(|mask| {
            members.iter().enumerate().all(|(slot, &member)| {
                if slot < from { !mask[member * width + (assigned[slot] + 1) as usize] }
                else { !self.open_converters[slot] }
            })
        });
        let mut sum = 0.0_f64;
        for group in groups {
            let song = &self.songs[group.songs[0]];
            let actual = Self::assignment_power(song, assigned, from);
            let snapshot_power = (actual - song.base).next_up();
            let snapshot_power = if Arc::ptr_eq(&song.snap_power, &first.snap_power) {
                snapshot_power.min(power_cap)
            } else {
                snapshot_power
            };
            let power = (snapshot_power + group.base_power).next_up();
            let offset = group.offsets.iter().enumerate().fold(group.offset, |sum, (slot, row)| {
                let value = if slot < from { row[(assigned[slot] + 1) as usize] } else { Self::first_available(&group.offset_choices[slot], &assigned[..from]).max(0.0) };
                (sum + value).next_up()
            });
            let coefficient = (0..5).fold(group.coefficient, |sum, slot| {
                let value = if slot < from { group.profiles[(assigned[slot] + 1) as usize][slot] }
                    else { Self::first_available(&group.profile_choices[slot], &assigned[..from]).max(0.0) };
                (sum + value).next_up()
            });
            let mut upper = ((power * coefficient).next_up() + offset).next_up();
            if plain {
                if let Some(bound) = &group.plain_score {
                    upper = upper.min(bound.upper(power, assigned, from));
                }
            }
            if from < 5 {
                let priced_offset = if group.prices_offsets { group.offset } else { offset };
                for price in &group.prices {
                    upper = upper.min((price.upper(assigned, from) + priced_offset).next_up());
                }
            }
            sum = (sum + (upper * group.songs.len() as f64).next_up()).next_up();
        }
        for &index in &self.joint_uncovered {
            let song = &mut self.songs[index];
            let totals = Self::totals(song, members, assigned, from);
            sum = (sum + song.adapter.bound(totals)).next_up();
        }
        let count = self.songs.len() as f64;
        let upper = ((sum * (1.0 + count * f64::EPSILON)).next_up() / count).next_up();
        let mut prefix = [-1; 5];
        prefix[..from].copy_from_slice(&assigned[..from]);
        self.joint_last_prefix = Some((from, prefix, upper));
        Some(upper)
    }

    fn window_upper(&mut self, assigned: &[i32], from: usize) -> Option<f64> {
        let mask = self.window_converters.as_ref()?;
        if self.window_budgets.is_empty() { return None; }
        let width = self.songs[0].adapter.kernel.snaps.len() + 1;
        let mut count = (0..5).filter(|&slot| if slot < from {
            mask[self.roster[slot] * width + (assigned[slot] + 1) as usize]
        } else { self.window_options[slot] }).count();
        let fixed = (0..from).filter(|&slot| mask[self.roster[slot] * width + (assigned[slot] + 1) as usize]).count();
        for budget in &self.window_budgets {
            let mut possible = [f64::NEG_INFINITY; 6];
            possible[fixed] = (0..from).fold(0.0_f64, |sum, slot|
                (sum + budget.values[slot][(assigned[slot] + 1) as usize]).next_up());
            for choices in budget.choices.iter().skip(from) {
                let best: [f64; 2] = std::array::from_fn(|kind| choices[kind].iter()
                    .find(|(snap, _)| *snap < 0 || !assigned[..from].contains(snap))
                    .map_or(f64::NEG_INFINITY, |(_, value)| *value));
                possible = std::array::from_fn(|number| {
                    let same = (possible[number] + best[0]).next_up();
                    if number == 0 { same } else { same.max((possible[number - 1] + best[1]).next_up()) }
                });
            }
            let Some(maximum) = (fixed..=count).rev().find(|&number| possible[number] >= budget.required) else {
                return Some(f64::NEG_INFINITY);
            };
            count = maximum;
        }
        if !self.window_attempted[count] {
            self.window_attempted[count] = true;
            if self.window_rows[count].is_none() {
                let songs = self.songs.len() as f64;
                let mut base = 0.0_f64;
                let mut rows = vec![0.0_f64; mask.len()];
                for song in &self.songs {
                    let (constant, coefficients) = song.adapter.deterministic.as_ref()?.normalized_window_rows(count)?;
                    base = (base + (constant / songs).next_up()).next_up();
                    for (row, coefficient) in rows.iter_mut().zip(coefficients) { *row = (*row + (coefficient / songs).next_up()).next_up(); }
                }
                self.window_rows[count] = Some((base, rows));
            }
            let (base, coefficients) = self.window_rows[count].as_ref().unwrap();
            let song = self.songs.iter().find(|song| song.adapter.kernel.has_team_filter())?;
            self.window_bounds[count] = self.window_score_cache.prepare(
                song.adapter.kernel.just_window.as_ref().unwrap(), &self.roster, &self.joint_options,
                self.songs[0].base, crate::rewards::WindowScoreInput { base: *base, converted: 1.0, width,
                    snapshot_power: &self.songs[0].snap_power, all_coefficients: coefficients }, count);
        }
        self.window_bounds[count].as_ref().map(|bound| bound.upper(assigned, from))
    }

    fn assignment_power(song: &SongObjective<'_, '_>, assigned: &[i32], from: usize) -> f64 {
        let width = song.adapter.kernel.snaps.len() + 1;
        (0..5).fold(0.0_f64, |sum, slot| {
            let value = if slot < from {
                let snap = assigned[slot];
                song.slots[slot][if snap < 0 { width - 1 } else { snap as usize }]
            } else {
                Self::first_available(&song.power_choices[slot], &assigned[..from])
            };
            (sum + value).next_up()
        })
    }

    fn best_offers(options: &[i32], value: impl Fn(i32) -> f64) -> Vec<(i32, f64)> {
        crate::assignment::snapshot_offers(options, value, |a, b| b.1.total_cmp(&a.1))
    }

    fn first_available(choices: &[(i32, f64)], used: &[i32]) -> f64 {
        crate::assignment::available_snapshot_offer(choices, used).unwrap_or(f64::NEG_INFINITY)
    }

    fn totals_with_power(song: &SongObjective<'_, '_>, members: &[usize], assigned: &[i32],
                         from: usize, power: f64) -> Totals {
        let width = song.adapter.kernel.snaps.len() + 1;
        let skill = members.iter().enumerate().fold(0.0_f64, |sum, (slot, &member)| {
            let value = if slot < from {
                let snap = assigned[slot];
                song.weights[member * width + if snap < 0 { width - 1 } else { snap as usize }]
            } else {
                Self::first_available(&song.skill_choices[slot], &assigned[..from])
            };
            (sum + value).next_up()
        });
        Totals { power, skill, bonus: song.roster_bonus, ..Totals::default() }
    }

    fn totals(song: &SongObjective<'_, '_>, members: &[usize], assigned: &[i32], from: usize) -> Totals {
        Self::totals_with_power(song, members, assigned, from, Self::assignment_power(song, assigned, from))
    }

    fn fixed_luck_assignments(&self, members: &[usize], options: &[Vec<i32>]) -> bool {
        let Some(song) = self.songs.iter().find(|song| song.adapter.kernel.fixed_luck_chart()) else { return false; };
        let kernel = &song.adapter.kernel;
        members.iter().zip(options).all(|(&member, choices)| kernel.luck_reference(member, choices).is_some())
    }

    fn prepare_joint(&mut self, build_combo: bool) {
        if self.joint.is_some() { return; }
        if crate::clock::preparation_expired() {
            self.joint_uncovered = (0..self.songs.len()).collect();
            self.joint = Some(Vec::new());
            return;
        }
        self.joint_repair_grade = self.songs.iter().find_map(|song| song.repair_windows.as_ref())
            .map(|windows| windows.domain_grade(&self.roster, &self.joint_options));
        let width = self.songs[0].adapter.kernel.snaps.len() + 1;
        let mut by_power = HashMap::default();
        let mut domains: Vec<Vec<usize>> = Vec::new();
        for (index, song) in self.songs.iter().enumerate() {
            if song.adapter.combo_bound.is_none() && song.adapter.deterministic.is_none() && song.replay_bound.is_none() {
                continue;
            }
            let next = domains.len();
            let group = *by_power.entry(Arc::as_ptr(&song.snap_power)).or_insert(next);
            if group == next { domains.push(Vec::new()); }
            domains[group].push(index);
        }
        let mut groups = Vec::new();
        for domain in domains.into_iter().filter(|domain| domain.len() > 1) {
            let rows = domain.into_iter().filter_map(|index| {
                let song = &mut self.songs[index];
                if let Some(windows) = &mut song.repair_windows {
                    if let Some((base, rows)) = windows.mean_rows(song.adapter.kernel.chart, &self.roster) {
                        return Some((index, base, rows, 0.0, None));
                    }
                }
                let precise = !crate::clock::deadline_expired(crate::clock::preparation_deadline() - 60.0);
                if precise {
                    if let Some((constant, profiles, allowance)) = song.adapter.kernel
                        .just_assignment_rows(&self.roster, &self.joint_options, &song.snap_power)
                    {
                        return Some((index, constant, profiles, allowance, None));
                    }
                    if let Some((constant, profiles)) = song.adapter.kernel
                        .luck_assignment_rows(&self.roster, &self.joint_options, song.power_cap)
                    {
                        return Some((index, constant, profiles, 0.0, None));
                    }
                    if build_combo && !song.adapter.combo_attempted
                        && (song.adapter.kernel.mixed_combo_safe
                            || song.adapter.kernel.fixed_luck_chart()
                            || song.adapter.kernel.chart.setup.missions.iter().all(|&mission| mission == 1))
                    {
                        // Lock the known roster's COMBO trajectory before
                        // merging the per-chart ceilings across the whole pool.
                        let _ = song.adapter.scripted_combo_bound(&self.roster, &[-1; 5], 0,
                            Totals { power: song.power_cap, ..Totals::default() }, f64::INFINITY);
                    }
                }
                let assemble = |bound: &crate::rewards::DeterministicBound| {
                    let (constant, profiles) = bound.shared_assignment_mean_rows(&self.roster)?;
                    let plain = self.conversion_mask.as_ref()
                        .filter(|_| bound.conversion_mask().iter().any(|&converts| converts))
                        .and_then(|_| bound.shared_mean_rows_for(&self.roster, 0));
                    Some((index, constant, profiles, 0.0, plain))
                };
                song.adapter.combo_bound.as_ref().and_then(|shared| {
                    assemble(&shared.lock().unwrap_or_else(|error| error.into_inner()))
                }).or_else(|| assemble(song.adapter.deterministic.as_ref().or(song.replay_bound.as_ref())?))
            }).collect::<Vec<_>>();
            if rows.len() < 2 { continue; }
            let count = rows.len() as f64;
            let base_power = rows.iter().map(|(index, ..)| self.songs[*index].base)
                .fold(f64::INFINITY, f64::min);
            if !base_power.is_finite() || base_power < 0.0 { continue; }
            let mut indices = Vec::with_capacity(rows.len());
            let mut base = 0.0_f64;
            let mut combined = vec![[0.0_f64; 5]; width * 5];
            let mut offset = 0.0_f64;
            let mut offsets: [Vec<f64>; 5] = std::array::from_fn(|_| vec![0.0; width]);
            let mut plain_score = rows.iter().any(|(_, _, _, _, plain)| plain.is_some())
                .then(|| PlainScoreBound::new(width));
            for (index, constant, profiles, allowance, without_converters) in rows {
                indices.push(index);
                base = (base + (constant / count).next_up()).next_up();
                // Only the member base varies with the song. Its
                // excess over the shared base prices a separate linear term.
                let difference = ((self.songs[index].base - base_power).next_up() / count).next_up();
                if let Some(plain) = &mut plain_score {
                    let (constant, terms) = without_converters.as_ref()
                        .map_or((constant, profiles.as_slice()), |(base, rows)| (*base, rows.as_slice()));
                    plain.add_chart(constant, terms, difference, allowance, count);
                }
                offset = (offset + (difference * constant).next_up()).next_up();
                offset = (offset + (allowance / count).next_up()).next_up();
                for (slot, (row, profile)) in combined.iter_mut().zip(profiles).enumerate() {
                    let value = (row[0] + (profile / count).next_up()).next_up();
                    row.fill(value);
                    let entry = &mut offsets[slot / width][slot % width];
                    *entry = (*entry + (difference * profile).next_up()).next_up();
                }
            }
            if let Some(plain) = &mut plain_score { plain.prepare(&self.joint_options); }
            let profiles: Vec<[f64; 5]> = (0..width).map(|column|
                std::array::from_fn(|slot| combined[slot * width + column][0])).collect();
            let profile_choices = std::array::from_fn(|slot| {
                Self::best_offers(&self.joint_options[slot], |snap| profiles[(snap + 1) as usize][slot])
            });
            let song = &self.songs[indices[0]];
            let powers = Arc::new(self.roster.iter().flat_map(|&member|
                song.snap_power[member * width..(member + 1) * width].iter().copied()).collect::<Vec<_>>());
            let minimum_power = self.joint_options.iter().enumerate().fold(base_power, |sum, (slot, choices)| {
                let minimum = choices.iter().map(|&snap| powers[slot * width
                    + if snap < 0 { width - 1 } else { snap as usize }]).fold(f64::INFINITY, f64::min);
                (sum + minimum).next_down()
            });
            let prices_offsets = minimum_power.is_finite() && minimum_power > 0.0;
            if prices_offsets {
                // P >= minimum_power, so P * (coefficient + offset / minimum_power)
                // bounds P * coefficient + offset while pricing the same snapshot for both.
                for (index, row) in combined.iter_mut().enumerate() {
                    let coefficient = (row[0] + (offsets[index / width][index % width] / minimum_power).next_up()).next_up();
                    row.fill(coefficient);
                }
            }
            let prices = SharedPrice::for_options(base_power, base, width, &combined, &powers, &self.joint_options);
            let component = Arc::new(crate::rewards::FixedComponent { base, converted: 1.0, width, rows: combined });
            let Some(rows) = crate::rewards::FixedRegionRows::new(&[component], Arc::new(AtomicUsize::new(0)), 0) else { continue; };
            let tail_is_monotone = song.exact_prepared_power
                && powers.iter().all(|&power| power.is_finite() && power >= 0.0);
            if let Some(bound) = crate::rewards::FixedRegionBound::new(Arc::new(rows), &[0, 1, 2, 3, 4], powers) {
                let offset_choices = std::array::from_fn(|slot| {
                    Self::best_offers(&self.joint_options[slot], |snap| offsets[slot][(snap + 1) as usize])
                });
                let tail = std::array::from_fn(|offset| {
                    let slot = 3 + offset;
                    if !tail_is_monotone { return None; }
                    let offers: Vec<_> = self.joint_options[slot].iter().map(|&snap| {
                        let physical = if snap < 0 { width - 1 } else { snap as usize };
                        let index = (snap + 1) as usize;
                        TailOffer { snap, values: [song.slots[slot][physical], profiles[index][slot], offsets[slot][index]] }
                    }).collect();
                    tail_frontier(&offers)
                });
                groups.push(SharedPowerBound { songs: indices, bound, base_power, coefficient: base,
                    profiles, profile_choices, offset, offsets, offset_choices, prices_offsets, prices, plain_score, tail });
            }
        }
        let mut covered = vec![false; self.songs.len()];
        for group in &groups {
            for &song in &group.songs { covered[song] = true; }
        }
        self.joint_uncovered = covered.into_iter().enumerate()
            .filter_map(|(index, covered)| (!covered).then_some(index)).collect();
        if !groups.is_empty() {
            self.joint_fixed_luck = self.fixed_luck_assignments(&self.roster, &self.joint_options);
            self.joint_domain.resize(width, [false; 5]);
            self.joint_domain.fill([false; 5]);
            for (slot, choices) in self.joint_options.iter().enumerate() {
                for &snap in choices {
                    self.joint_domain[(snap + 1) as usize][slot] = true;
                }
            }
        }
        self.joint = Some(groups);
    }

    fn joint_bound(&mut self, assigned: &[i32], from: usize, totals: Totals, cutoff: f64, upper: f64) -> Option<f64> {
        if self.songs.len() < 2 { return None; }
        let single_domain = self.same_power && self.songs.iter().all(|song| song.adapter.combo_bound.is_some());
        let wide_root = from == 0 && self.ordered_snapshot_programs && self.songs.len() >= 16;
        if !single_domain && (!cutoff.is_finite() || cutoff <= 0.0 || !wide_root && upper > cutoff * 1.05) {
            return None;
        }
        self.prepare_joint(false);
        let groups = self.joint.as_mut()?;
        if groups.is_empty() { return None; }
        let mut bounds = self.last_bounds.clone();
        let count = self.songs.len() as f64;
        let mut total = f64::INFINITY;
        for group in groups {
            let group_size = group.songs.len() as f64;
            let first = group.songs[0];
            let song = &self.songs[first];
            let outside = bounds.iter().enumerate().filter(|(index, _)| group.songs.binary_search(index).is_err())
                .fold(0.0_f64, |sum, (_, value)| (sum + value).next_up());
            let offset = if group.prices_offsets { group.offset } else {
                (0..5).fold(group.offset, |sum, slot| {
                    let value = if slot < from { group.offsets[slot][(assigned[slot] + 1) as usize] }
                        else { Self::first_available(&group.offset_choices[slot], &assigned[..from]).max(0.0) };
                    (sum + value).next_up()
                })
            };
            let target = ((((cutoff * count).next_down() - outside).next_down() / group_size).next_down() - offset)
                .next_down().max(0.0);
            let mut domain = if self.same_power {
                totals
            } else {
                Self::totals(song, &self.roster, assigned, from)
            };
            domain.power = ((domain.power - song.base).next_up() + group.base_power).next_up();
            group.bound.prepare_prefix(&self.joint_options, assigned, from);
            let priced = group.bound.physical_score_ceiling(group.base_power, domain, Criterion::Mean, None, target);
            let cap = (group_size * (priced + offset).next_up()).next_up();
            let separate = group.songs.iter().fold(0.0_f64, |sum, &i| (sum + bounds[i]).next_up());
            if cap < separate {
                for &index in &group.songs { bounds[index] = 0.0; }
                bounds[first] = cap;
            }
            total = (bounds.iter().fold(0.0_f64, |sum, value| (sum + value).next_up()) / count).next_up();
            if total < cutoff { break; }
        }
        Some(total)
    }

    fn filter_final_snapshots(&mut self, members: &[usize], prefix: &[i32], limit: f64, choices: &mut Vec<i32>) {
        self.final_snapshot_upper = None;
        if self.songs.len() != 1 && self.songs.len() < 16 || self.songs.iter().any(|song| {
            !song.exact_prepared_power || !song.adapter.kernel.seeds.is_empty()
                || song.adapter.deterministic.is_none()
        }) {
            return;
        }
        let last_column = self.songs[0].adapter.kernel.snaps.len();
        let column = |snap: i32| if snap < 0 { last_column } else { snap as usize };
        let ancestor = self.inherited_ceiling(members, prefix, 4);
        let mut sums = vec![0.0_f64; choices.len()];
        let mut powers = vec![0.0; choices.len()];
        let mut bounds = vec![f64::INFINITY; choices.len()];
        for (index, song) in self.songs.iter().enumerate() {
            if index % 16 == 0 && crate::clock::preparation_expired() {
                return;
            }
            let fixed = prefix[..4].iter().enumerate().fold(0.0_f64, |sum, (slot, &snap)|
                (sum + song.slots[slot][column(snap)]).next_up());
            for (power, &snap) in powers.iter_mut().zip(choices.iter()) {
                *power = (fixed + song.slots[4][column(snap)]).next_up();
            }
            bounds.fill(ancestor.map_or(f64::INFINITY, |value| value.scores[index]));
            song.adapter.deterministic.as_ref().unwrap()
                .final_snapshot_mean_bounds(members, prefix, choices, &powers, &mut bounds);
            if let Some(scoped) = &song.adapter.combo_bound {
                scoped.lock().unwrap_or_else(|e| e.into_inner())
                    .final_snapshot_mean_bounds(members, prefix, choices, &powers, &mut bounds);
            }
            for (sum, &bound) in sums.iter_mut().zip(&bounds) {
                *sum = (*sum + bound).next_up();
            }
        }
        let count = self.songs.len() as f64;
        let mut rows = sums.into_iter().map(|sum| (sum / count).next_up());
        let mut maximum = limit.next_down();
        choices.retain(|_| {
            let upper = rows.next().unwrap();
            maximum = if upper.is_nan() { f64::INFINITY } else { maximum.max(upper) };
            !(upper < limit)
        });
        self.final_snapshot_upper = Some((prefix[..4].try_into().unwrap(), maximum));
    }

    fn inherited_ceiling(&self, members: &[usize], assigned: &[i32], from: usize) -> Option<&PrefixCeilings> {
        if self.roster != members { return None; }
        self.prefix_ceilings.iter().enumerate().take(from).rev().find_map(|(depth, record)| {
            record.snapshots.filter(|prefix| prefix[..depth] == assigned[..depth]).map(|_| record)
        })
    }

    fn upper(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        refined: bool,
        limit: f64,
        reference_power: f64,
    ) -> f64 {
        if !self.eligible(members) {
            return f64::NEG_INFINITY;
        }
        let mut totals = std::mem::take(&mut self.last_totals);
        let mut bounds = std::mem::take(&mut self.last_bounds);
        let same_prefix = self.roster == members && bounds.len() == self.songs.len()
            && self.last_prefix.is_some_and(|(length, prefix)| {
                length == from && prefix[..from] == assigned[..from]
            });
        if !same_prefix {
            let first = &self.songs[0];
            let snapshot_cap = (reference_power - first.base).next_up();
            totals.clear();
            for (index, song) in self.songs.iter().enumerate() {
                let power = if song.power_source == index {
                    Self::assignment_power(song, assigned, from)
                } else {
                    totals[song.power_source].power
                };
                // Matching on the reference chart also bounds any chart whose
                // snapshot points differ only by its fixed member base.
                let power = if Arc::ptr_eq(&first.snap_power, &song.snap_power) {
                    power.min((snapshot_cap + song.base).next_up())
                } else {
                    power
                };
                totals.push(Self::totals_with_power(song, members, assigned, from, power));
            }
            bounds.clear();
            bounds.extend(self
                .songs
                .iter_mut()
                .zip(&totals)
                .map(|(song, &t)| {
                    let mut upper = song.adapter.bound(t).min(
                        song.adapter.cheap_assignment_bound(members, t, assigned, from),
                    );
                    if let Some(bound) = &mut song.replay_bound {
                        let bound = match &mut song.break_bound {
                            Some((domain, intact)) if domain.preserves(members, assigned, from) => intact,
                            _ => bound,
                        };
                        upper = upper.min(bound.score_ceiling(members, assigned, from, t.power, Criterion::Mean));
                    }
                    if let Some(windows) = &mut song.repair_windows {
                        if let Some(score) = windows.upper(song.adapter.kernel.chart, members, assigned, from, t.power, Criterion::Mean, None) {
                            upper = upper.min(score);
                        }
                    }
                    upper
                })
                );
        }
        if !same_prefix {
            // A per-chart ceiling covers every extension of that assignment prefix.
            if let Some(ancestor) = self.inherited_ceiling(members, assigned, from) {
                for (upper, &previous) in bounds.iter_mut().zip(&ancestor.scores) {
                    *upper = upper.min(previous);
                }
            }
        }
        let count = bounds.len() as f64;
        let sum_bounds = |values: &[f64]| values.iter().fold(0.0_f64, |sum, value| (sum + value).next_up());
        let mut sum = sum_bounds(&bounds);
        if refined && (sum / count).next_up() >= limit {
            let mut team = None;
            let deadline = crate::clock::preparation_deadline();
            'refine: for expensive in [false, true] {
                if !expensive && from == 5 { continue; }
                for (position, &index) in self.refinement_order.iter().enumerate() {
                    let song = &mut self.songs[index];
                    let fast_leaf = from == 5 && song.adapter.deterministic.is_some()
                        && song.adapter.kernel.seeds.is_empty() && song.adapter.assignment.is_none()
                        && song.adapter.combo_attempted;
                    // A prepared leaf in this path only reads existing score tables.
                    if (!fast_leaf || position % 8 == 0) && crate::clock::deadline_expired(deadline) {
                        break 'refine;
                    }
                    let previous = bounds[index];
                    let known = (from == 5).then(|| song.cached_leaf_upper(members, assigned)).flatten();
                    if let Some(upper) = known {
                        bounds[index] = previous.min(upper);
                    } else {
                        let others = if sum.is_finite() && previous.is_finite() {
                            (sum - previous).next_up()
                        } else { bounds.iter().enumerate().filter(|(i, _)| *i != index)
                            .fold(0.0_f64, |sum, (_, value)| (sum + value).next_up()) };
                        let target = if limit.is_finite() { (limit * count - others).max(0.0) } else { 0.0 };
                        // For sampled LUCK a chart may return no ceiling if it alone must close
                        // the entire gap. Request a proportional improvement from each chart.
                        // Only the combined certified ceilings below can exclude the assignment.
                        let target = if song.adapter.kernel.chart.luck && !song.adapter.kernel.seeds.is_empty()
                            && limit > 0.0 && limit.is_finite() && sum.is_finite() && sum > 0.0
                        {
                            target.max(previous * ((limit / sum) * count))
                        } else {
                            target
                        };
                        let t = totals[index];
                        let adapter = &mut song.adapter;
                        let reuses_direct_bound = expensive && (from > 0 || !adapter.fixed_box)
                            && adapter.deterministic.is_some() && adapter.kernel.seeds.is_empty();
                        let value = if reuses_direct_bound {
                            // The initial pass already included the direct deterministic ceiling.
                            adapter.refine_cutoff = target;
                            // The first pass already priced this chart with the same totals.
                            Some(adapter.refine_deterministic_order_bound(members, t, assigned, from, target, previous, false))
                        } else if expensive {
                            adapter.assignment_order_bound(members, t, assigned, from, target)
                        } else {
                            adapter.shared_joint_upper(members, assigned, from, t, target)
                        };
                        if let Some(upper) = value { bounds[index] = bounds[index].min(upper); }
                        if expensive && (from == 0 || !reuses_direct_bound || adapter.assignment.is_some())
                            && !crate::clock::deadline_expired(deadline)
                        {
                            if let Some(upper) = adapter.assignment_bound(members, t, assigned, from) {
                                bounds[index] = bounds[index].min(upper);
                            }
                            // Only the combined certified ceilings can exclude this team. For the
                            // three-LUCK score reference, keep this chart's existing ceiling if
                            // it already meets its target instead of starting another seeded replay.
                            let meets_reference_target = self.section_reference
                                && !adapter.kernel.seeds.is_empty()
                                && adapter.kernel.chart.setup.missions == [2, 2, 2]
                                && bounds[index] < target;
                            if from == 5 && !reuses_direct_bound && !meets_reference_target {
                                let team = team.get_or_insert_with(|| Team {
                                    members: members.to_vec(), snaps: assigned.to_vec(),
                                });
                                if let Some(upper) = adapter.leaf_bound(team, t) { bounds[index] = bounds[index].min(upper); }
                            }
                        }
                    }
                    sum = if sum.is_finite() && previous.is_finite() && bounds[index].is_finite() {
                        ((sum - previous).next_up() + bounds[index]).next_up()
                    } else { sum_bounds(&bounds) };
                    if (sum / count).next_up() < limit { break; }
                }
                if (sum / count).next_up() < limit { break; }
            }
        }
        let upper = (sum / count).next_up();
        let mut prefix = [-1; 5];
        prefix[..from].copy_from_slice(&assigned[..from]);
        if refined && self.roster == members && from < self.prefix_ceilings.len() {
            let record = &mut self.prefix_ceilings[from];
            record.snapshots = Some(prefix);
            record.scores.clone_from(&bounds);
            record.mean = upper;
        }
        self.last_prefix = (self.roster == members).then_some((from, prefix));
        self.last_bounds = bounds;
        self.last_totals = totals;
        upper
    }
}

fn replay_slot(kernel: &Kernel<'_>, member: usize, snap: i32, conversions: &HashSet<i32>) -> ReplayShape {
    let mut actor = Performer::from_member(kernel.master, &kernel.members[member],
        (snap >= 0).then(|| &kernel.snaps[snap as usize]));
    actor.gekisou_support_skills.retain(|&(id, _)| kernel.master.gekiso_support_skills
        .get(&id).is_some_and(|skill| matches!(skill.mission_type, 3 | 4)));
    let duration_only = actor.support_skills.iter().all(|&(id, level)| {
        kernel.master.support_skills.get(&id).is_some_and(|rows| {
            rows.iter().filter(|r| r.level == level).all(|r| {
                r.kind == 15000 && r.release_group == 0 && r.reset_group == 0
                    && kernel.master.condition_sets.get(&r.trigger_group).is_some_and(|sets| {
                        sets.iter().flatten().all(|id| matches!(kernel.master.conditions[id].kind, 4010 | 5020))
                    })
            })
        })
    });
    let mut shape = replay_program(kernel.master, actor, conversions, false, None);
    // Only compare actors inside the very same roster. Once both support
    // programs have resolved all static predicates, an unconditional live
    // score and an inactive mission cannot inspect character identity.
    if duration_only && shape.actor.support_skills.is_empty() && shape.actor.gekisou_support_skills.is_empty()
        && shape.actor.gekisou_skill.is_some_and(|(id, _)|
            kernel.master.gekiso_skills.get(&id).is_some_and(|s| !matches!(s.mission_type, 3 | 4)))
        && shape.actor.live_skill.is_some_and(|(id, level)|
            kernel.master.live_skills.get(&id).is_some_and(|rows| rows.iter().filter(|r| r.level == level)
                .all(|r| r.kind == 2000 && r.trigger_group == 0 && r.condition_group == 0
                    && r.release_group == 0 && r.reset_group == 0 && r.cumulative_id == 0)))
    {
        shape.actor.character_id = 0;
        shape.actor.tag_ids.clear();
        shape.actor.card_type = 0;
    }
    shape
}

impl Objective for Combined<'_, '_> {
    fn retain_budget_bound(&self) -> bool { false }

    fn filter_member_dominates(&self, better: usize, worse: usize) -> bool { !self.team_filter || self.songs.iter().all(|song| song.adapter.filter_member_dominates(better, worse)) }
    fn filter_permutation_invariant(&self) -> bool { !self.team_filter || self.songs.iter().all(|song| song.adapter.filter_permutation_invariant()) }

    fn filter_snap_dominates(&self, member: usize, better: i32, worse: i32) -> bool {
        !self.team_filter || self.songs.iter().all(|song| song.adapter.filter_snap_dominates(member, better, worse))
    }
    fn has_team_filter(&self) -> bool { self.team_filter }
    fn team_filter_impossible(&self) -> bool { self.songs.iter().any(|song| song.adapter.team_filter_impossible()) }
    fn feasible_assignment_domain(&self, members: &[usize], options: &[Vec<i32>]) -> bool {
        self.songs.iter().all(|song| song.adapter.kernel.just_window.as_ref()
            .is_none_or(|window| window.possible(members, &[], 0, options)))
    }
    fn feasible_assignment(&self, members: &[usize], assigned: &[i32], from: usize, options: &[Vec<i32>]) -> bool {
        self.songs.iter().all(|song| song.adapter.feasible_assignment(members, assigned, from, options))
    }
    fn feasible_team(&mut self, team: &Team, _power: f64) -> Result<bool, String> {
        if !self.eligible(&team.members) { return Ok(false); }
        let prepared = self.roster == team.members;
        let mut shared = None;
        let mut formation = None;
        for song in &mut self.songs {
            if !song.adapter.has_team_filter() { continue; }
            let kernel = &song.adapter.kernel;
            let power = if let Some(power) = shared {
                power
            } else if prepared && song.exact_prepared_power {
                team.snaps.iter().enumerate().map(|(slot, &snap)| {
                    let column = if snap < 0 { kernel.snaps.len() } else { snap as usize };
                    song.slots[slot][column] as i64
                }).sum()
            } else {
                let (members, snaps) = formation.get_or_insert_with(|| (
                    team.members.iter().map(|&index| kernel.members[index].clone()).collect::<Vec<_>>(),
                    team.snaps.iter().map(|&index| (index >= 0).then(|| kernel.snaps[index as usize].clone())).collect::<Vec<_>>(),
                ));
                power::team_power(kernel.master, self.player, members, snaps, 0, Some(song.music), &[])?.total
            };
            if self.same_power { shared = Some(power); }
            if !song.adapter.feasible_team(team, power as f64)? { return Ok(false); }
        }
        Ok(true)
    }
    fn observe_hits(&mut self, hits: &[Hit]) {
        if let Some(hit) = hits.get(self.k - 1) {
            self.floor = self.floor.max(hit.key);
        }
    }
    fn assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        if !self.section_reference || self.replay_positions() {
            if let Some(groups) = self.songs.iter().find_map(|song| song.repair_windows.as_ref()).and_then(|windows| windows.groups(members, options, false)) {
                return Some(groups);
            }
        }
        if self.window_snapshot_programs && self.section_reference {
            if let [song] = self.songs.as_slice() {
                if let Some(window) = song.adapter.kernel.just_window.as_ref().filter(|window| window.partial()) {
                    let mut split = false;
                    let domains = options.iter().zip(members).map(|(choices, &member)| {
                        let mut groups = std::collections::BTreeMap::<u32, Vec<i32>>::new();
                        for &snap in choices {
                            groups.entry(window.sustained_bonus(member, snap)).or_default().push(snap);
                        }
                        split |= groups.len() > 1;
                        groups.into_values().rev().collect()
                    }).collect();
                    if split { return Some(domains); }
                }
            }
        }
        if !self.ordered_snapshot_programs || self.songs.len() < 16 { return None; }
        let kernel = &self.songs.iter().find(|song| song.adapter.kernel.fixed_luck_chart())?.adapter.kernel;
        let mut split = false;
        let domains = options.iter().zip(members).map(|(choices, &member)| {
            let (plain, changing): (Vec<_>, Vec<_>) = choices.iter().copied()
                .partition(|&snap| kernel.plain_luck_support(member, snap));
            split |= !plain.is_empty() && !changing.is_empty();
            [plain, changing].into_iter().filter(|row| !row.is_empty()).collect()
        }).collect();
        split.then_some(domains)
    }
    fn partial_assignment_domains(&self) -> bool { false }
    fn refine_assignment_domains(&mut self, members: &[usize], options: &[Vec<i32>]) -> Option<Vec<Vec<Vec<i32>>>> {
        if !self.section_reference || self.replay_positions() {
            if let Some(groups) = self.songs.iter().find_map(|song| song.repair_windows.as_ref()).and_then(|windows| windows.groups(members, options, true)) {
                return Some(groups);
            }
        }
        if !self.ordered_snapshot_programs || self.songs.len() < 16 { return None; }
        if let Some(mask) = &self.conversion_mask {
            let width = self.songs[0].adapter.kernel.snaps.len() + 1;
            let converts = |slot: usize, snap: i32| mask[members[slot] * width + (snap + 1) as usize];
            if options.iter().fold(1usize, |size, row| size.saturating_mul(row.len())) >= 256
                && options.iter().enumerate().all(|(slot, row)| row.iter().any(|&snap| !converts(slot, snap)))
            {
                if let Some(slot) = options.iter().enumerate().position(|(slot, row)| row.iter().any(|&snap| converts(slot, snap))) {
                    let domains = options.iter().enumerate().map(|(index, row)| {
                        if index != slot { return vec![row.clone()]; }
                        let (plain, changing): (Vec<_>, Vec<_>) = row.iter().copied().partition(|&snap| !converts(slot, snap));
                        if converts(slot, row[0]) { vec![changing, plain] } else { vec![plain, changing] }
                    }).collect();
                    return Some(domains);
                }
            }
        }
        let kernel = &self.songs.iter().find(|song| song.adapter.kernel.fixed_luck_chart())?.adapter.kernel;
        let mut unresolved = options.iter().zip(members).enumerate().filter_map(|(index, (choices, &member))|
            kernel.luck_reference(member, choices).is_none().then_some(index));
        let slot = unresolved.next()?;
        let member = members[slot];
        if unresolved.next().is_some() || kernel.gk_members[member].gekisou_skill.is_none() { return None; }
        let mut programs = Vec::new();
        let mut groups: Vec<Vec<i32>> = Vec::new();
        for &snap in &options[slot] {
            let program = (!kernel.plain_luck_support(member, snap)).then(|| kernel.luck_support_program(member, snap));
            if let Some(index) = programs.iter().position(|other| *other == program) {
                groups[index].push(snap);
            } else {
                if groups.len() == 8 { return None; }
                programs.push(program);
                groups.push(vec![snap]);
            }
        }
        if groups.len() <= 1 { return None; }
        Some(options.iter().enumerate().map(|(index, row)| {
            if index == slot { groups.clone() } else { vec![row.clone()] }
        }).collect())
    }
    fn live_floor(&self) -> bool {
        self.cooperative_floor
    }
    fn live_floor_exclusive(&self) -> bool {
        // A score from another shard cannot decide the identity of a tied result.
        !self.has_team_filter()
    }
    fn physical_positions(&self) -> bool {
        self.section_reference || self.fixed_pairs || self.replay_positions()
            || self.songs.iter().all(|song| {
                let k = &song.adapter.kernel;
                physical_just(k.chart, k.criterion, &k.seeds)
            })
    }
    fn defer_positions(&self) -> bool { self.deferred_just_positions() || self.replay_positions() }
    fn canonical_leader(&self) -> bool {
        !self.physical_positions() && self.songs
            .iter()
            .all(|song| song.adapter.canonical_leader())
    }
    fn assignment_proposal(&mut self) -> Option<[i32; 5]> {
        if !self.joint_seed_pending {
            return None;
        }
        let group = self.joint.as_ref()?.iter().max_by_key(|group| group.songs.len())?;
        let assignment = group.prices.first()?.assignment;
        // The matching uses a score ceiling. The search settles the
        // proposed formation normally before it can raise the incumbent.
        self.joint_seed_pending = false;
        Some(assignment)
    }
    fn seed_objective(&self) -> Option<Box<dyn Objective>> {
        if !self.warm_seed {
            return None;
        }
        let mut seed = PowerSeed::new(if self.same_levels {
                self.songs[0].adapter.kernel.bonuses.clone()
            } else {
                vec![0; self.songs[0].adapter.kernel.members.len()]
            });
        if let Some(affine) = self.affine.as_ref().filter(|affine| affine.base > 0.0) {
            seed.scale = self.songs[0].power_cap / affine.base;
            seed.width = self.songs[0].adapter.kernel.snaps.len() + 1;
            seed.weights.clone_from(&affine.weights);
        }
        Some(Box::new(seed))
    }
    fn seed_ready(&self, detail: &Value) -> bool {
        detail["songs"].is_array()
    }
    fn skill(&mut self, member: usize, snap: i32) -> (f64, f64) {
        if let Some(affine) = &self.affine {
            let width = self.songs[0].adapter.kernel.snaps.len() + 1;
            let column = if snap < 0 { width - 1 } else { snap as usize };
            return (0.0, affine.weights[member * width + column]);
        }
        (
            0.0,
            self.songs
                .iter()
                .map(|s| {
                    let width = s.adapter.kernel.snaps.len() + 1;
                    s.weights[member * width + if snap < 0 { width - 1 } else { snap as usize }]
                })
                .fold(0.0, f64::max),
        )
    }
    fn member_bonus(&self, member: usize) -> f64 {
        if self.same_levels {
            self.songs[0].adapter.kernel.bonuses[member] as f64
        } else {
            0.0
        }
    }
    fn conditional_snap_dominance(&self) -> bool {
        true
    }
    fn snap_dominance(&mut self, member: usize, snap: i32) -> Vec<f64> {
        if let Some((shape, slot)) = self.snapshot_program(member, snap) {
            let shape = shape as f64;
            // Each old [shape, -shape] pair required equality. A single
            // interned tuple and one power per shared table give the same test.
            return [shape, -shape].into_iter().chain(self.dominance_power.iter()
                .map(|&song| self.songs[song].snap_power[slot])).collect();
        }
        self.songs
            .iter_mut()
            .flat_map(|song| {
                let mut shape = song.adapter.snap_dominance(member, snap);
                let width = song.adapter.kernel.snaps.len() + 1;
                shape.push(
                    song.snap_power
                        [member * width + if snap < 0 { width - 1 } else { snap as usize }],
                );
                shape
            })
            .collect()
    }
    fn filter_preserves_snapshot_programs(&self) -> bool {
        self.window_snapshot_programs
    }
    fn snap_program_class(&mut self, member: usize, snap: i32) -> Option<(u32, u8)> {
        if !self.ordered_snapshot_programs { return None; }
        if let Some(&id) = self.roster_programs.get(&(member, snap)) { return Some((id, 0)); }
        let mut key = self.shape_charts.iter().map(|&index| {
            self.songs[index].adapter.kernel.nominal_roster_shape_id(member, snap, &self.roster)
        }).collect::<Vec<_>>();
        if self.window_snapshot_programs {
            // Keeping the sustained bonus in the class preserves note and time coverage
            // while the matching selects the strongest legal physical snapshots.
            key.extend(self.songs.iter().filter_map(|song| {
                song.adapter.kernel.just_window.as_ref().filter(|window| window.active())
                    .map(|window| window.sustained_bonus(member, snap))
            }));
        }
        let next = self.roster_program_ids.len() as u32;
        let id = *self.roster_program_ids.entry(key).or_insert(next);
        self.roster_programs.insert((member, snap), id);
        Some((id, 0))
    }
    fn numeric_snap_dominance(&mut self, member: usize, better: i32, worse: i32, _delta: f64) -> bool {
        if !self.ordered_snapshot_programs || !self.songs.iter().any(|song| song.adapter.kernel.just_context.is_some()) {
            return false;
        }
        for song in &mut self.songs {
            let width = song.adapter.kernel.snaps.len() + 1;
            let column = |snap: i32| if snap < 0 { width - 1 } else { snap as usize };
            let delta = song.snap_power[member * width + column(better)]
                - song.snap_power[member * width + column(worse)];
            if delta < 0.0 || !song.adapter.exchange_snap_equivalent(member, better, worse)
                && !song.adapter.numeric_snap_dominance(member, better, worse, delta)
            {
                return false;
            }
        }
        true
    }
    fn exchange_snap_equivalent(&mut self, member: usize, a: i32, b: i32) -> bool {
        self.snap_dominance(member, a) == self.snap_dominance(member, b)
    }
    fn bound(&mut self, t: Totals) -> f64 {
        if let Some(affine) = &self.affine {
            return affine.upper(t);
        }
        let count = self.songs.len() as f64;
        (self.songs.iter_mut().fold(0.0_f64, |sum, s| {
            (sum + s.adapter.bound(Totals {
                power: s.power_gap.map_or(s.power_cap, |gap| s.power_cap.min((t.power + gap).next_up())),
                ..t
            }))
            .next_up()
        }) / count)
            .next_up()
    }
    fn prepare_members(&mut self, characters: &[Vec<usize>]) {
        fn suffix(characters: &[Vec<usize>], values: &[f64]) -> Vec<[f64; 5]> {
            let mut rows = vec![[f64::NEG_INFINITY; 5]; characters.len() + 1];
            rows[characters.len()][0] = 0.0;
            for index in (0..characters.len()).rev() {
                let peak = characters[index].iter().map(|&member| values[member])
                    .fold(f64::NEG_INFINITY, f64::max);
                let next = rows[index + 1];
                rows[index] = std::array::from_fn(|count| {
                    if count == 0 { return 0.0; }
                    if peak == f64::NEG_INFINITY || next[count - 1] == f64::NEG_INFINITY {
                        return next[count];
                    }
                    next[count].max((next[count - 1] + peak).next_up())
                });
            }
            rows
        }
        let mut domains = HashMap::default();
        for song in &mut self.songs {
            song.adapter.prepare_members(characters);
            if !self.same_power || self.affine.is_none() {
                song.free_power = Arc::clone(domains.entry(Arc::as_ptr(&song.member_power))
                    .or_insert_with(|| Arc::new(suffix(characters, &song.member_power))));
                song.free_skill = suffix(characters, &song.member_skill);
            }
        }
    }
    fn product_base(&self) -> Option<f64> {
        self.affine.as_ref().filter(|affine| affine.gap == 0.0).map(|affine| affine.base)
    }
    fn joint_targets(&mut self, limit: f64) -> Option<Vec<search::JointTarget>> {
        let affine = self.affine.as_ref().filter(|affine| affine.gap == 0.0)?;
        if !limit.is_finite() || limit <= affine.absolute {
            return None;
        }
        Some(vec![search::JointTarget {
            bonus: 0.0,
            product: ((limit.next_down() - affine.absolute).next_down() / (1.0 + 3e-12)).next_down(),
        }])
    }
    fn prepare_member_domains_at(&mut self, leader: usize, _power: &[f64], options: &[Vec<i32>]) {
        let first = &self.songs[0].adapter.kernel;
        let profile = power::leader_profile(first.master, &first.members[leader]);
        let mut domains = HashMap::default();
        for song in &mut self.songs {
            let k = &song.adapter.kernel;
            let width = k.snaps.len() + 1;
            let (base, member_power) = domains.entry(song.power_domain).or_insert_with(|| {
                let base: Vec<_> = k.members.iter().enumerate().map(|(m, member)| {
                    (song.bases[m].fixed_points
                        + power::leader_points(
                            &song.bases[m],
                            &power::leader_percent_bound(k.master, &profile, member),
                        )) as f64
                }).collect();
                let totals: Vec<_> = options.iter().enumerate().map(|(member, choices)| {
                    let best = choices.iter().map(|&snap| song.snap_power[member * width + if snap < 0 { width - 1 } else { snap as usize }])
                        .fold(f64::NEG_INFINITY, f64::max);
                    (base[member] + best).next_up()
                }).collect();
                (base, Arc::new(totals))
            });
            song.adapter.prepare_member_domains_at(leader, base, options);
            song.member_power = Arc::clone(member_power);
            song.member_skill = options.iter().enumerate().map(|(member, choices)| choices.iter()
                .map(|&snap| song.weights[member * width + if snap < 0 { width - 1 } else { snap as usize }])
                .fold(f64::NEG_INFINITY, f64::max)).collect();
        }
    }
    fn early_member_bound(&mut self, members: &[usize], from: usize, limit: f64) -> Option<f64> {
        let [song] = self.songs.as_mut_slice() else { return None; };
        if !limit.is_finite() { return None; }
        if let Some(window) = &song.adapter.window_roster {
            let upper = window.upper(members, from, limit);
            if upper < limit { return Some(upper); }
            return Some(song.adapter.early_member_bound(members, from, limit).map_or(upper, |bound| upper.min(bound)));
        }
        song.adapter.early_member_bound(members, from, limit)
    }
    fn member_bound_at(
        &mut self,
        members: &[usize],
        t: Totals,
        left: usize,
        from: usize,
        limit: f64,
    ) -> Option<f64> {
        if self.same_power && self.affine.is_some() {
            return Some(self.bound(t));
        }
        let totals: Vec<_> = self.songs.iter().map(|song| Totals {
            power: members.iter().fold(song.free_power[from][left], |sum, &member| (sum + song.member_power[member]).next_up())
                .min(song.power_gap.map_or(song.power_cap, |gap| song.power_cap.min((t.power + gap).next_up()))),
            skill: members.iter().fold(song.free_skill[from][left], |sum, &member| (sum + song.member_skill[member]).next_up()),
            ..t
        }).collect();
        let mut bounds: Vec<_> = self.songs.iter_mut().zip(&totals).map(|(song, &t)| song.adapter.bound(t)).collect();
        let count = bounds.len() as f64;
        let sum = |bounds: &[f64]| bounds.iter().fold(0.0_f64, |sum, value| (sum + value).next_up());
        let mut upper = sum(&bounds);
        for nominal in [false, true] {
            if (upper / count).next_up() < limit { break; }
            for (index, song) in self.songs.iter_mut().enumerate().filter(|(_, song)| song.adapter.kernel.chart.luck == nominal) {
                let old = bounds[index];
                let others = if upper.is_finite() && old.is_finite() { (upper - old).next_up() }
                    else { bounds.iter().enumerate().filter(|(at, _)| *at != index).fold(0.0_f64, |sum, (_, value)| (sum + value).next_up()) };
                let target = if limit.is_finite() { (limit * count - others).max(0.0) } else { 0.0 };
                if let Some(value) = song.adapter.member_bound_at(members, totals[index], left, from, target) { bounds[index] = bounds[index].min(value); }
                upper = if upper.is_finite() && old.is_finite() && bounds[index].is_finite() { ((upper - old).next_up() + bounds[index]).next_up() }
                    else { sum(&bounds) };
                if (upper / count).next_up() < limit { break; }
            }
        }
        Some((upper / count).next_up())
    }
    fn prepare_assignment(&mut self, members: &[usize], options: &[Vec<i32>]) {
        self.position_bounds = None;
        self.final_snapshot_upper = None;
        if let Some(mask) = &self.conversion_mask {
            let width = self.songs[0].adapter.kernel.snaps.len() + 1;
            self.open_converters = std::array::from_fn(|slot| {
                options[slot].iter().any(|&snap| mask[members[slot] * width + (snap + 1) as usize])
            });
        }
        self.last_prefix = None;
        for ceiling in &mut self.prefix_ceilings { ceiling.snapshots = None; }
        // These per-chart envelopes cover every child of their original
        // snapshot domain. Price the remaining physical choices in the child.
        let retains_joint = self.roster == members && !self.joint_domain.is_empty()
            && options.iter().enumerate().all(|(slot, choices)| {
                choices.iter().all(|&snap| self.joint_domain[(snap + 1) as usize][slot])
            });
        let new_luck_envelope = retains_joint && !self.joint_fixed_luck
            && self.joint_options != options && self.fixed_luck_assignments(members, options);
        let changed_repair = retains_joint && self.joint_options != options && self.joint_repair_grade.is_some()
            && self.songs.iter().find_map(|song| song.repair_windows.as_ref()).map(|windows| windows.domain_grade(members, options)) != self.joint_repair_grade;
        if !retains_joint || new_luck_envelope || changed_repair {
            self.joint = None;
            self.joint_domain.clear();
            self.joint_fixed_luck = false;
        } else if self.joint_options != options {
            for group in self.joint.iter_mut().flatten() {
                group.profile_choices = std::array::from_fn(|slot| {
                    Self::best_offers(&options[slot], |snap| group.profiles[(snap + 1) as usize][slot])
                });
                group.offset_choices = std::array::from_fn(|slot| {
                    Self::best_offers(&options[slot], |snap| group.offsets[slot][(snap + 1) as usize])
                });
                if let Some(plain) = &mut group.plain_score { plain.prepare(options); }
            }
        }
        self.joint_last_prefix = None;
        self.window_bounds = std::array::from_fn(|_| None);
        self.window_attempted = [false; 6];
        self.window_budgets.clear();
        if let Some(mask) = &self.window_converters {
            let width = self.songs[0].adapter.kernel.snaps.len() + 1;
            self.window_options = std::array::from_fn(|slot| options[slot].iter().any(|&snap|
                mask[members[slot] * width + (snap + 1) as usize]));
            if let Some(window) = self.songs.iter().find_map(|song| song.adapter.kernel.just_window.as_ref()) {
                for (required, values) in window.domain_pricing_constraints(members, options).unwrap_or_default() {
                    let rows: [Vec<f64>; 5] = std::array::from_fn(|slot| (0..width).map(|col|
                        values[members[slot] * width + if col == 0 { width - 1 } else { col - 1 }]).collect());
                    let choices = std::array::from_fn(|slot| std::array::from_fn(|kind| {
                        let mut row: Vec<_> = options[slot].iter().filter(|&&snap|
                            usize::from(mask[members[slot] * width + (snap + 1) as usize]) == kind)
                            .map(|&snap| (snap, rows[slot][(snap + 1) as usize])).collect();
                        row.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                        row.truncate(6);
                        row
                    }));
                    self.window_budgets.push(WindowBudget { required, values: rows, choices });
                }
            }
        }
        self.joint_options.resize_with(options.len(), Vec::new);
        for (stored, current) in self.joint_options.iter_mut().zip(options) {
            stored.clone_from(current);
        }
        let roster_changed = self.roster != members;
        if roster_changed {
            if let Some(seen) = &mut self.seen_position_scores { seen.clear(); }
            self.roster_programs.clear();
            self.roster_program_ids.clear();
            self.roster = members.to_vec();
        }
        let master = self.songs[0].adapter.kernel.master;
        let roster = roster_changed.then(|| {
            let roster = members.iter().map(|&m| self.songs[0].adapter.kernel.members[m].clone()).collect::<Vec<_>>();
            let profile = power::leader_profile(master, &roster[0]);
            (roster, profile)
        });
        let mut power_tables = HashMap::default();
        let mut leader_percents = HashMap::default();
        for index in 0..self.songs.len() {
            let previous = if let Some((roster, profile)) = &roster {
                let previous = if self.same_power && index > 0 {
                    Some(0)
                } else {
                    let song = &mut self.songs[index];
                    let kernel = &song.adapter.kernel;
                    let percents = leader_percents.entry(song.music.music_type)
                        .or_insert_with(|| power::leader_percents(master, profile, roster, 0, Some(song.music)));
                    let width = kernel.snaps.len() + 1;
                    let base: [f64; 5] = std::array::from_fn(|i| {
                        let m = members[i];
                        (song.bases[m].fixed_points + power::leader_points(&song.bases[m], &percents[i])) as f64
                    });
                    let key = (Arc::as_ptr(&song.snap_power), base.map(f64::to_bits));
                    if let Some(&known) = power_tables.get(&key) {
                        Some(known)
                    } else {
                        power_tables.insert(key, index);
                        song.base = base.iter().sum();
                        // The two integer components fit in binary64 and
                        // their sum has at most 53 significant bits.
                        song.exact_prepared_power = song.exact_snapshot_power
                            && base.iter().all(|value| value.abs() <= EXACT_POWER_COMPONENT);
                        song.slots = Arc::new(members.iter().enumerate().map(|(slot, &m)| {
                            (0..width).map(|j| base[slot] + song.snap_power[m * width + j]).collect()
                        }).collect());
                        None
                    }
                };
                self.songs[index].power_source = previous.unwrap_or(index);
                if let Some(known) = previous {
                    self.songs[index].slots = Arc::clone(&self.songs[known].slots);
                    self.songs[index].base = self.songs[known].base;
                    self.songs[index].exact_prepared_power = self.songs[known].exact_prepared_power;
                }
                previous
            } else {
                let known = self.songs[index].power_source;
                (known != index).then_some(known)
            };
            if let Some(known) = previous {
                self.songs[index].power_choices = Arc::clone(&self.songs[known].power_choices);
            }
            let song = &mut self.songs[index];
            if roster_changed {
                song.roster_bonus = members.iter().map(|&member| song.adapter.kernel.bonuses[member] as f64).sum();
            }
            let width = song.adapter.kernel.snaps.len() + 1;
            let best_five = |slot: usize, values: &[f64]| Self::best_offers(&options[slot], |snap| {
                values[if snap < 0 { width - 1 } else { snap as usize }]
            });
            if previous.is_none() {
                song.power_choices = Arc::new((0..5).map(|slot| best_five(slot, &song.slots[slot])).collect());
            }
            song.skill_choices = members
                .iter()
                .enumerate()
                .map(|(slot, &member)| {
                    best_five(slot, &song.weights[member * width..(member + 1) * width])
                })
                .collect();
            song.adapter.prepare_assignment_power(song.base);
            song.adapter.prepare_assignment(members, options);
            if let Some(bound) = &mut song.replay_bound {
                bound.prepare_fixed_score_assignment(members, options);
            }
            if let Some(windows) = &mut song.repair_windows { windows.prepare(members, options); }
            if let Some((domain, bound)) = &mut song.break_bound {
                domain.prepare(members, options);
                bound.prepare_fixed_score_assignment(members, options);
            }
        }
    }
    fn cheap_assignment_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
    ) -> f64 {
        if let Some(affine) = &self.affine {
            let upper = affine.upper(t);
            let upper = if upper >= self.floor {
                self.joint_prefix_upper(members, assigned, from, t.power).map_or(upper, |grouped| upper.min(grouped))
            } else { upper };
            if upper < self.floor || self.same_power && self.songs.iter().all(|song| song.replay_bound.is_none()) {
                return upper;
            }
            return upper.min(self.upper(members, assigned, from, false, f64::INFINITY, t.power));
        }
        self.upper(members, assigned, from, false, f64::INFINITY, t.power)
    }
    fn assignment_options(
        &mut self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        limit: f64,
    ) -> Option<Vec<i32>> {
        if !(2..=4).contains(&from) || self.roster != members || !limit.is_finite() || limit <= 0.0
            || self.joint_options[from].len() < 4
        {
            return None;
        }
        if from == 4 && self.songs.len() == 1 {
            let mut choices: Vec<_> = self.joint_options[from].iter().copied()
                .filter(|&snap| snap < 0 || !assigned[..from].contains(&snap)).collect();
            self.filter_final_snapshots(members, assigned, limit, &mut choices);
            return self.final_snapshot_upper.map(|_| choices);
        }
        if !self.joint_uncovered.is_empty() { return None; }
        let [group] = self.joint.as_deref()? else { return None; };
        let [penultimate, last] = group.tail.each_ref().map(Option::as_deref);
        if from < 4 && last.is_none() { return None; }
        if from == 2 && !penultimate.zip(last).is_some_and(|(a, b)| a.len() * b.len() <= 192) {
            return None;
        }
        let song = &self.songs[group.songs[0]];
        let width = song.adapter.kernel.snaps.len() + 1;
        let values = |slot: usize, snap: i32| {
            let physical = if snap < 0 { width - 1 } else { snap as usize };
            let index = (snap + 1) as usize;
            [song.slots[slot][physical], group.profiles[index][slot], group.offsets[slot][index]]
        };
        let extend = |prefix: [f64; 3], values: [f64; 3]|
            std::array::from_fn(|i| (prefix[i] + values[i]).next_up());
        let prefix = assigned[..from].iter().enumerate()
            .fold([0.0, group.coefficient, group.offset], |prefix, (slot, &snap)| extend(prefix, values(slot, snap)));
        let count = self.songs.len() as f64;
        let can_beat = |[power, coefficient, offset]: [f64; 3]| {
            let power = ((power - song.base).next_up() + group.base_power).next_up();
            let score = ((power * coefficient).next_up() + offset).next_up();
            let upper = (((score * count).next_up() * (1.0 + count * f64::EPSILON)).next_up() / count).next_up();
            !(upper < limit)
        };
        let available = |snap: i32| snap < 0 || !assigned[..from].contains(&snap);
        if from == 4 && last.is_some_and(|tail| !tail.iter().any(|row| {
            available(row.snap) && can_beat(extend(prefix, row.values))
        })) {
            return Some(Vec::new());
        }
        let mut choices: Vec<i32> = self.joint_options[from].iter().copied().filter(|&snap| {
            if !available(snap) { return false; }
            let prefix = extend(prefix, values(from, snap));
            if from == 4 { return can_beat(prefix); }
            let last_can_beat = |prefix, other| last.unwrap().iter().any(|row| {
                available(row.snap) && (row.snap < 0 || row.snap != snap && row.snap != other)
                    && can_beat(extend(prefix, row.values))
            });
            if from == 3 { return last_can_beat(prefix, -1); }
            penultimate.unwrap().iter().any(|row| {
                available(row.snap) && (row.snap < 0 || row.snap != snap)
                    && last_can_beat(extend(prefix, row.values), row.snap)
            })
        }).collect();
        if from == 4 && choices.len() > 1 {
            self.filter_final_snapshots(members, assigned, limit, &mut choices);
        }
        Some(choices)
    }

    fn assignment_order_bound(
        &mut self,
        members: &[usize],
        t: Totals,
        assigned: &[i32],
        from: usize,
        limit: f64,
    ) -> Option<f64> {
        let mut coarse = self.bound(t);
        if from == 4 && self.roster == members {
            if let Some((prefix, upper)) = self.final_snapshot_upper {
                if prefix == assigned[..4] {
                    // The tail scan covered every candidate excluded by the
                    // earlier cutoff or priced with the same last snapshot.
                    return Some(coarse.min(upper));
                }
            }
        }
        if let Some(record) = self.inherited_ceiling(members, assigned, from) { coarse = coarse.min(record.mean); }
        if coarse < limit || crate::clock::preparation_expired() { return Some(coarse); }
        let shared_replay = self.same_power && self.songs.iter().any(|song| song.replay_bound.is_some())
            && self.songs.iter().all(|song| song.replay_bound.is_some() || song.adapter.deterministic.is_some());
        if self.joint.is_none() && from == 0 && (self.ordered_snapshot_programs && self.songs.len() >= 16
            || shared_replay && self.songs.len() > 1) && limit.is_finite() && limit > 0.0
            && self.joint_options.iter().fold(1usize, |count, row| count.saturating_mul(row.len())) >= 256
        {
            self.prepare_joint(true);
        }
        let grouped = self.joint_prefix_upper(members, assigned, from, t.power);
        if let Some(upper) = grouped {
            coarse = coarse.min(upper);
            if coarse < limit { return Some(coarse); }
        }
        let window = self.window_upper(assigned, from);
        if let Some(upper) = window.filter(|&upper| upper < limit) { return Some(coarse.min(upper)); }
        if from <= 1 && grouped.is_some() && limit.is_finite() && limit > 0.0 && coarse > limit * 1.2 {
            // A wide prefix far above the cutoff benefits from fixing a
            // snapshot before solving separate per-chart refinements.
            return Some(window.map_or(coarse, |upper| coarse.min(upper)));
        }
        let upper = coarse.min(self.upper(members, assigned, from, true, limit, t.power));
        let upper = window.map_or(upper, |window| upper.min(window));
        Some(if upper < limit || crate::clock::preparation_expired() {
            upper
        } else {
            self.joint_bound(assigned, from, t, limit, upper).map_or(upper, |joint| upper.min(joint))
        })
    }
    fn same_position_program(&self, a: &Team, b: &Team) -> bool {
        let Some((conversions, _)) = &self.replay_programs else { return false; };
        let kernel = &self.songs[0].adapter.kernel;
        let signature = |team: &Team| {
            let mut profiles = std::array::from_fn::<_, 5, _>(|i|
                replay_slot(kernel, team.members[i], team.snaps[i], conversions));
            profiles[1..].sort_unstable();
            profiles
        };
        signature(a) == signature(b)
    }
    fn position_just_counts(&self, members: &[usize], snaps: &[i32]) -> Option<Vec<[i32; 3]>> {
        self.songs.iter().map(|song|song.repair_windows.as_ref()?.just_counts(members,snaps)).collect()
    }
    fn position_ceilings(&self) -> Vec<f64> {
        self.position_bounds.as_ref().map_or_else(Vec::new, |(_, bounds)| bounds.scores.clone())
    }
    fn use_position_ceilings(&mut self, team: &Team, ceilings: &[f64]) {
        self.formation_bounds = (ceilings.len() == self.songs.len()).then(|| FormationBounds {
            members: team.members.as_slice().try_into().unwrap(),
            snapshots: team.snaps.as_slice().try_into().unwrap(),
            scores: ceilings.to_vec(),
            refined: true,
        });
    }
    fn position_bound(&mut self, members: &[usize], snaps: &[i32], t: Totals) -> f64 {
        self.position_bounds = None;
        let replay = self.replay_positions();
        if (!replay && !self.deferred_just_positions()) || self.roster != members { return f64::INFINITY; }
        let initial = self.cheap_assignment_bound(members, t, snaps, 5);
        if initial < self.floor { return initial; }
        let mut upper = self.upper(members, snaps, 5, false, self.floor, t.power).min(initial);
        if upper < self.floor { return upper; }
        let team = Team { members: members.to_vec(), snaps: snaps.to_vec() };
        let mut complete = true;
        let mut scores = std::mem::take(&mut self.last_bounds);
        self.last_prefix = None;
        for (index, song) in self.songs.iter_mut().enumerate() {
            if replay { break; }
            let kernel = &mut song.adapter.kernel;
            let width = kernel.snaps.len();
            let power = snaps.iter().enumerate().map(|(index, &snap)| {
                song.slots[index][if snap < 0 { width } else { snap as usize }]
            }).sum::<f64>();
            let Some(bound) = kernel.position_mean_upper(&team, power) else { complete = false; continue; };
            scores[index] = scores[index].min(bound);
            upper = upper.min((scores.iter().fold(0.0_f64, |sum, value| (sum + value).next_up())
                / scores.len() as f64).next_up());
            if upper < self.floor { return upper; }
        }
        if self.seen_position_scores.is_some() && complete {
            // Same leader, same members and the same physical programs up to
            // a permutation. Every layout at a lower power is covered by a
            // previously settled layout with exactly the same binary32 stream.
            let mut key: [Vec<u32>; 5] = std::array::from_fn(|slot| {
                let kernel = &self.songs[0].adapter.kernel;
                if let Some((conversions, programs)) = &mut self.replay_programs {
                    let shape = replay_slot(kernel, members[slot], snaps[slot], conversions);
                    let id = programs.len() as u32;
                    return vec![*programs.entry(shape).or_insert(id)];
                }
                let card = &kernel.members[members[slot]];
                let mut row = vec![card.card.live_skill_id as u32, card.growth.live_skill_level as u32,
                    card.card.gekiso_skill_id as u32, card.growth.gekiso_skill_level as u32];
                row.extend(self.shape_charts.iter().map(|&index| {
                    self.songs[index].adapter.kernel.bound_shape_id(members[slot], snaps[slot])
                }));
                row
            });
            key[1..].sort_unstable();
            let seen = self.seen_position_scores.as_mut().unwrap();
            if seen.get(&key).is_some_and(|&old| old >= t.power) { return f64::NEG_INFINITY; }
            if seen.len() >= 512 { seen.clear(); }
            seen.insert(key, t.power);
        }
        self.position_bounds = Some((upper, FormationBounds {
            members: members.try_into().unwrap(),
            snapshots: snaps.try_into().unwrap(),
            scores,
            refined: true,
        }));
        upper
    }
    fn interval(&mut self, team: &Team, _t: Totals) -> (f64, f64) {
        self.formation_bounds = None;
        if self
            .completed
            .iter()
            .any(|known| known.members == team.members && known.snaps == team.snaps)
        {
            return (f64::NEG_INFINITY, f64::NEG_INFINITY);
        }
        if let Some((upper, bounds)) = &self.position_bounds {
            self.formation_bounds = Some(FormationBounds {
                members: team.members.as_slice().try_into().unwrap(),
                snapshots: team.snaps.as_slice().try_into().unwrap(),
                scores: bounds.scores.clone(),
                refined: bounds.refined,
            });
            return (0.0, *upper);
        }
        if self.roster != team.members {
            return (0.0, f64::INFINITY);
        }
        let floor = if self.cooperative_floor {
            self.floor.max(crate::search_floor())
        } else {
            self.floor
        };
        if let Some(upper) = self.joint_prefix_upper(&team.members, &team.snaps, 5, f64::INFINITY).filter(|&upper| upper < floor) {
            return (0.0, upper);
        }
        if let Some(upper) = self.grouped_leaf_upper(team).filter(|&upper| upper < floor) {
            return (0.0, upper);
        }
        let coarse = self.upper(&team.members, &team.snaps, 5, true, floor, f64::INFINITY);
        if coarse <= floor {
            return (0.0, coarse);
        }
        let members_key = team.members.as_slice().try_into().unwrap();
        let snapshots_key = team.snaps.as_slice().try_into().unwrap();
        let mut bounds = std::mem::take(&mut self.last_bounds);
        if self.songs.iter().any(|song| song.adapter.kernel.chart.luck) {
            self.formation_bounds = Some(FormationBounds {
                members: members_key, snapshots: snapshots_key, scores: bounds, refined: false,
            });
            return (0.0, coarse);
        }
        let kernel = &self.songs[0].adapter.kernel;
        let counters = crate::support_aliases::JustCounters::for_formation(
            kernel.master,
            team.members.iter().map(|&member| &kernel.members[member]),
            team.snaps.iter().filter(|&&snap| snap >= 0).map(|&snap| &kernel.snaps[snap as usize]),
        );
        let mut upper = coarse;
        for (index, song) in self.songs.iter_mut().enumerate() {
            let width = song.adapter.kernel.snaps.len() + 1;
            let power = team
                .snaps
                .iter()
                .enumerate()
                .map(|(slot, &snap)| {
                    song.slots[slot][if snap < 0 { width - 1 } else { snap as usize }]
                })
                .sum::<f64>();
            let Some(value) = song
                .adapter
                .kernel
                .shared_mean_upper(team, power, &counters)
            else {
                self.formation_bounds = Some(FormationBounds {
                    members: members_key, snapshots: snapshots_key, scores: bounds, refined: false,
                });
                return (0.0, upper);
            };
            bounds[index] = bounds[index].min(value);
            upper = (bounds
                .iter()
                .fold(0.0_f64, |sum, value| (sum + value).next_up())
                / bounds.len() as f64)
                .next_up();
            if upper <= floor {
                return (0.0, upper);
            }
        }
        self.formation_bounds = Some(FormationBounds {
            members: members_key, snapshots: snapshots_key, scores: bounds, refined: true,
        });
        (0.0, upper)
    }
    fn exact(&mut self, team: &Team, _power: f64, _slots: &[f64]) -> Result<Exact, String> {
        match self.settle(team, None, false)? {
            search::Evaluation::Exact(value) => Ok(value),
            search::Evaluation::Pruned(_) => unreachable!(),
        }
    }
    fn try_exact(&mut self, team: &Team, _power: f64, _slots: &[f64]) -> Result<Option<Exact>, String> {
        match self.settle(team, None, true) {
            Ok(search::Evaluation::Exact(value)) => Ok(Some(value)),
            Ok(search::Evaluation::Pruned(_)) => unreachable!(),
            Err(error) if error == SETTLEMENT_DEADLINE => Ok(None),
            Err(error) => Err(error),
        }
    }
    fn evaluate(
        &mut self,
        team: &Team,
        _power: f64,
        _slots: &[f64],
        cutoff: search::Cutoff,
    ) -> Result<search::Evaluation, String> {
        self.settle(team, Some(cutoff), false)
    }
    fn try_evaluate(&mut self, team: &Team, _power: f64, _slots: &[f64], cutoff: search::Cutoff)
        -> Result<Option<search::Evaluation>, String> {
        match self.settle(team, Some(cutoff), true) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error == SETTLEMENT_DEADLINE => Ok(None),
            Err(error) => Err(error),
        }
    }
}

// Use the same proof for a single chart and for a section reference. The
// regular single-chart interface expects the original per-song score detail.
pub(super) fn single_just(mut input: Input<'_>) -> Result<search::Output, String> {
    fn unpack(mut hit: Hit) -> Hit {
        hit.detail = hit.detail["songs"][0]["detail"].take();
        hit
    }
    let music = std::slice::from_ref(input.env.music.unwrap());
    let mut callback = input.on_candidate.take();
    let mut publish = |hits: &[Hit]| {
        if let Some(send) = callback.as_mut() {
            let songs: Vec<_> = hits.iter().cloned().map(unpack).collect();
            send(&songs);
        }
    };
    let mut result = search_shared(SharedInput {
        env: input.env, charts: std::slice::from_mut(input.chart), music, seeds: input.seeds,
        k: input.k, deadline: input.deadline, initial: input.initial, shard: input.shard,
        min_combo_bonus: input.min_combo_bonus, cooperative_floor: input.cooperative_floor,
        seeded: false, defer_warm_start: false, floor: input.floor, on_candidate: Some(&mut publish),
        sections: None, section_reference: true, proof: None,
    })?;
    result.hits = result.hits.into_iter().map(unpack).collect();
    Ok(result)
}

fn wrap_single_score(mut hit: Hit) -> Hit {
    let detail = std::mem::take(&mut hit.detail);
    let window = crate::just_window::aggregate(std::iter::once(&detail["justWindow"]));
    hit.detail = json!({"songs":[{"detail":detail,"power":hit.power,"slotPowers":hit.slot_powers}]});
    if let Some(window) = window { hit.detail["justWindow"] = window; }
    hit
}

fn initial_hit(env: &Environment<'_>, charts: &mut [Chart], music: &[Music], seeds: &[i32], team: &Team, minimum: i32, deadline: f64) -> Result<Option<Hit>, String> {
    if !search::valid_seed(env.members, env.snaps, &env.constraints, team) { return Ok(None); }
    let members: Vec<_> = team.members.iter().map(|&index| env.members[index].clone()).collect();
    let mut selected = Vec::new();
    let snaps: Vec<_> = team.snaps.iter().map(|&index| {
        if index < 0 { None } else {
            selected.push(env.snaps[index as usize].clone());
            Some(env.snaps[index as usize].clone())
        }
    }).collect();
    let local = Team { members: (0..5).collect(), snaps: team.snaps.iter().scan(0, |next, &index| {
        Some(if index < 0 { -1 } else { let value = *next; *next += 1; value })
    }).collect() };
    let (master, player, policy, generation) = (env.master, env.player, env.window_policy, env.generation);
    let (min_bonus, max_bonus) = (env.constraints.min_bonus, env.constraints.max_bonus);
    let mut powers_by_music = HashMap::default();
    let mut chart_powers = Vec::with_capacity(music.len());
    for music in music {
        let key = music.slot_base_key(player);
        if let Some(power) = powers_by_music.get(&key) {
            chart_powers.push(Arc::clone(power));
        } else {
            if (env.now)() >= deadline { return Ok(None); }
            let power = Arc::new(power::team_power(master, player, &members, &snaps, 0, Some(music), &[])?);
            powers_by_music.insert(key, Arc::clone(&power));
            chart_powers.push(power);
        }
    }
    let score_chart = |chart: &mut Chart, power: &power::TeamPower| -> Result<Option<Exact>, String> {
        if generation != crate::cancellation_generation() { return Ok(None); }
        let mut kernel = Kernel::new(master, &members, &selected, chart, seeds.to_vec(), Criterion::Mean);
        let bonus: f64 = kernel.bonuses.iter().map(|&value| value as f64).sum();
        if min_bonus.is_some_and(|minimum| bonus < minimum)
            || max_bonus.is_some_and(|maximum| bonus > maximum)
            || !kernel.meets_combo(&local.members, minimum.max(1)) { return Ok(None); }
        kernel.just_window = policy.map(|policy| crate::just_window::Prepared::new(master, kernel.chart, &members, &selected, policy, seeds)).transpose()?;
        if !kernel.feasible_team(&local, power.total as f64)? { return Ok(None); }
        let mut score = kernel.exact(&local, power.total as i32, true)?;
        kernel.decorate_window(&local, power.total as i32, &mut score.detail)?;
        Ok(Some(score))
    };
    let mut details = Vec::with_capacity(charts.len());
    let mut total = 0.0;
    let mut powers = 0.0;
    let mut slot_powers = vec![0.0; 5];
    let mut collect = |score: Exact, power: &power::TeamPower| {
        total += score.key;
        powers += power.total as f64;
        for (sum, value) in slot_powers.iter_mut().zip(&power.slots) { *sum += *value as f64; }
        details.push(json!({"detail":score.detail,"power":power.total,"slotPowers":power.slots}));
    };
    #[cfg(not(target_arch = "wasm32"))]
    let parallel = (16..=512).contains(&charts.len())
        && crate::parallel::workers(charts.len()) > 1;
    #[cfg(target_arch = "wasm32")]
    let parallel = false;
    if parallel {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let remaining = (deadline - (env.now)()).max(0.0);
            let access = std::time::Instant::now();
            let items: Vec<_> = charts.iter_mut().zip(&chart_powers).map(|(chart, power)| {
                (std::sync::Mutex::new(chart), power)
            }).collect();
            let scores = crate::parallel::map(&items, |(chart, power)| {
                if access.elapsed().as_secs_f64() * 1000.0 >= remaining {
                    Ok::<_, String>(Ok(None))
                } else {
                    Ok(crate::parallel::serial(|| score_chart(&mut **chart.lock().unwrap(), power)))
                }
            })?;
            for (result, power) in scores.into_iter().zip(&chart_powers) {
                let Some(result) = result? else { return Ok(None); };
                collect(result, power);
            }
            if (env.now)() >= deadline { return Ok(None); }
        }
    } else {
        for (chart, power) in charts.iter_mut().zip(&chart_powers) {
            if (env.now)() >= deadline { return Ok(None); }
            let Some(result) = score_chart(chart, power)? else { return Ok(None); };
            collect(result, power);
        }
    }
    let count = charts.len() as f64;
    for value in &mut slot_powers { *value /= count; }
    let mut detail = json!({"songs":details});
    if let Some(window) = crate::just_window::aggregate(details.iter().map(|part| &part["detail"]["justWindow"])) { detail["justWindow"] = window; }
    Ok(Some(Hit { team: team.clone(), power: powers/count, slot_powers, key: total/count, detail, totals: Totals::default() }))
}

fn locked_just_positions_equivalent(env: &Environment<'_>, charts: &[Chart], team: &Team) -> bool {
    if env.window_policy.is_some() || !search::valid_seed(env.members, env.snaps, &env.constraints, team) {
        return false;
    }
    let deck: Vec<_> = team.members.iter().zip(&team.snaps).map(|(&member, &snap)| {
        Performer::from_member(env.master, &env.members[member], (snap >= 0).then(|| &env.snaps[snap as usize]))
    }).collect();
    charts.iter().all(|chart| gekiso::locked_just_positions_equivalent(env.master, chart, &deck))
}

pub(crate) fn search_shared(input: SharedInput<'_>) -> Result<search::Output, String> {
    let SharedInput {
        env,
        charts,
        music,
        seeds,
        k,
        deadline,
        mut initial,
        shard,
        min_combo_bonus,
        cooperative_floor,
        seeded,
        defer_warm_start,
        floor,
        mut on_candidate,
        sections,
        section_reference,
        mut proof,
    } = input;
    let started = (env.now)();
    let resumed = proof.as_ref().is_some_and(|proof| proof.started);
    if let Some(proof) = &mut proof {
        proof.started = true;
    }
    let weighted_scout = charts.len() >= 48 && k == 1 && initial.is_empty() && env.window_policy.is_none()
        && env.constraints.leader.is_none() && env.constraints.bindings.is_empty()
        && env.constraints.required_members.is_empty();
    let fixed_pairs = locked_roster(&env.constraints).is_some();
    let locked = fixed_pairs && shard.is_none() && k == 1;
    if let Some(hit) = sections
        .filter(|plan| locked && plan.opponents.iter().all(Option::is_none) && plan.minimum_window.is_none())
        .and_then(|plan| plan.reference_hit.as_ref())
        .filter(|hit| locked_just_positions_equivalent(&env, charts, &hit.team))
        .filter(|_| (env.now)() < deadline && env.generation == crate::cancellation_generation())
    {
        if let Some(callback) = on_candidate.as_deref_mut() {
            callback(std::slice::from_ref(hit));
        }
        return Ok(search::Output { hits: vec![hit.clone()], proven: true, bound: None,
            stats: search::Stats { elapsed_ms: (env.now)() - started, ..Default::default() } });
    }
    let mut early = None;
    if !resumed && !seeded && !defer_warm_start && !weighted_scout && sections.is_none() {
        let mut sole_formation = false;
        if initial.is_empty() && k == 1 && charts.len() >= 2 && env.window_policy.is_some()
            && !locked
            && seeds.is_empty() && charts.iter().all(|chart| chart.accuracy.great == 0.0
                && chart.accuracy.miss_every == 0 && chart.setup.missions.iter().all(|&mission| mission == 3)) {
            let scout = search_levels(Input {
                env: Environment { master: env.master, player: env.player, members: env.members,
                    snaps: env.snaps, music: Some(&music[0]), constraints: env.constraints.clone(),
                    now: env.now, generation: env.generation, window_policy: env.window_policy },
                chart: &mut charts[0], seeds: Vec::new(), criterion: Criterion::Mean, k: 1,
                deadline: deadline.min(started + 800.0), initial: Vec::new(), seed_only: false,
                seed_variant: None, defer_scores: false,
                cooperative_floor: false, min_combo_bonus, seeded: false, shard: None,
                floor: f64::NEG_INFINITY, on_candidate: None, progress: None,
            }, None, &[], None, false)?;
            if let Some(hit) = scout.hits.first() { initial.push(hit.team.clone()); }
        }
        let custom_score_seed = !charts[0].luck && (charts[0].accuracy.great > 0.0
            || charts[0].accuracy.miss_every > 0);
        if (section_reference || custom_score_seed) && initial.is_empty() && seeds.is_empty()
            && (!gekiso::uses_full_replay(env.master, &charts[0], &seeds) || custom_score_seed)
            && !locked && deadline - started >= 80.0
        {
            // This pass supplies only a legal starting formation. The full
            // physical search below certifies it together with all other decks.
            let scout_budget = if custom_score_seed { 950.0 }
                else if section_reference && env.window_policy.is_some() { 600.0 }
                else { 260.0 };
            let scout = crate::progress::with_callback(None, || search_levels(Input {
                env: Environment {
                    master: env.master, player: env.player, members: env.members, snaps: env.snaps,
                    music: Some(&music[0]), constraints: env.constraints.clone(), now: env.now,
                    generation: env.generation, window_policy: env.window_policy,
                },
                chart: &mut charts[0],
                seeds: Vec::new(),
                criterion: Criterion::Mean,
                k: 1,
                min_combo_bonus,
                deadline: started + ((deadline - started) * 0.25).min(scout_budget),
                initial: Vec::new(),
                seed_only: false,
                seed_variant: None,
                defer_scores: false,
                cooperative_floor: false,
                seeded: false,
                shard: None,
                floor: f64::NEG_INFINITY,
                on_candidate: None,
                progress: None,
            }, None, &[], None, false))?;
            // The physical-position proof evaluates this formation again.
            if let Some(hit) = scout.hits.into_iter().next() {
                initial.push(hit.team.clone());
                if charts.len() == 1 && hit.detail["scores"]["mean"].as_f64() == Some(hit.key)
                    && hit.detail["scores"]["scores"].as_array().is_some_and(|orders| orders.len() == 120)
                    && env.window_policy.is_none_or(|_| hit.detail["justWindow"]["meetsTarget"] == true)
                {
                    early = Some(wrap_single_score(hit));
                }
            }
        }
        if initial.is_empty() {
            let mut objective = PowerSeed::new(combo_bonuses(env.master, env.members, &charts[0].setup.missions));
            let mut trial = env.constraints.clone();
            if !locked && charts.len()>8 && charts.iter().all(|chart|!chart.luck&&chart.setup.missions.iter().all(|&mission|mission==3))
                && trial.required_snaps.is_empty() && trial.bindings.values().all(|&snap|snap<0) {
                let eligible: Vec<_> = env.members.iter().map(|member| gekiso::seed_actor(env.master,&charts[0],&Performer::from_member(env.master,member,None))).collect();
                if trial.required_members.iter().chain(trial.bindings.keys()).all(|&index|eligible[index])
                    && trial.leader.is_none_or(|index|index<0||eligible[index as usize]) {
                    trial.no_snaps=true;
                    trial.excluded_members.extend(eligible.iter().enumerate().filter_map(|(index,&yes)|(!yes).then_some(index)));
                }
            }
            let warm = crate::progress::with_callback(None, || env.run(&mut objective, Run { constraints: trial, k: 1,
                deadline: deadline.min(started + 40.0), seeds: Vec::new(), shard: None, floor: f64::NEG_INFINITY }, None, None))?;
            if let Some(hit) = warm.hits.first() {
                sole_formation = locked && warm.proven
                    && locked_just_positions_equivalent(&env, charts, &hit.team);
                initial.push(hit.team.clone());
            }
        }
        if let Some(team) = initial.first().filter(|_| proof.is_none() || seeds.is_empty()) {
            if early.is_none() {
                early = initial_hit(&env, charts, music, &seeds, team, min_combo_bonus, deadline)?;
            }
            if let (Some(hit), Some(callback)) = (&early, on_candidate.as_deref_mut()) { callback(std::slice::from_ref(hit)); }
            if sole_formation && early.is_some() && (env.now)() < deadline && env.generation == crate::cancellation_generation() {
                return Ok(search::Output { hits: early.into_iter().collect(), proven: true, bound: None,
                    stats: search::Stats { elapsed_ms: (env.now)() - started, ..Default::default() } });
            }
        }
    }
    let mut hits = proof.as_ref().map_or_else(Vec::new, |proof| proof.hits.clone());
    if let Some(hit) = early { offer(&mut hits, env.members, hit); }
    if let Some(plan) = sections {
        for hit in plan.incumbents.borrow().iter().chain(plan.reference_hit.iter()) {
            offer(&mut hits, env.members, hit.clone());
        }
    }
    if (env.now)() >= deadline {
        if let Some(proof) = proof {
            proof.hits = ranked(&hits, k);
        }
        return Ok(search::Output { hits: ranked(&hits, k), proven: false, bound: None, stats: search::Stats { elapsed_ms: (env.now)()-started, ..Default::default() } });
    }
    // Search bounds use zero awards. The order replay must split the actual
    // per-order awards back out before testing the base-score requirement.
    let section_charts = sections.map(|plan| charts.iter().zip(&plan.rank_percentages)
        .map(|(chart, percentages)| {
            let mut replay = chart.converted_judgements(&chart.judgements).unwrap();
            replay.range_percent.clone_from(percentages);
            replay
        }).collect::<Vec<_>>());
    let mut windows = Vec::with_capacity(charts.len());
    for chart in charts.iter() {
        let window = env.window_policy.map(|minimum| crate::just_window::Prepared::new(env.master, chart, env.members, env.snaps, minimum, &seeds)).transpose()?;
        if window.as_ref().is_some_and(|window| window.impossible_with(&env.constraints)) {
            return Ok(search::Output { hits: Vec::new(), proven: true, bound: None, stats: search::Stats::default() });
        }
        windows.push(window);
    }
    let mut preparation = KernelPreparation::new(env.master, env.members, env.snaps);
    let mut kernels: Vec<_> = charts
        .iter_mut()
        .zip(windows)
        .map(|(chart, window)| {
            let mut kernel = Kernel::with_preparation(
                env.master,
                env.members,
                env.snaps,
                chart,
                seeds.clone(),
                Criterion::Mean,
                &mut preparation,
            );
            kernel.just_window = window;
            kernel
        })
        .collect();
    if let Some(proof) = &mut proof {
        proof.bounds.resize(kernels.len(), ChartBounds::default());
        for (kernel, bounds) in kernels.iter_mut().zip(&proof.bounds) {
            kernel.bound_preparation = bounds.preparation.clone();
            kernel.global_fixed_luck = bounds.luck.clone();
        }
    }
    let same_levels = kernels
        .iter()
        .all(|kernel| kernel.bonuses == kernels[0].bonuses);
    let maximum = kernels[0].maximum_level;
    let mut levels = if same_levels {
        reachable_levels(&env, &kernels[0].bonuses, 0, maximum)
    } else {
        vec![0]
    };
    let level_shard = same_levels && levels.len() > 1 && shard.is_some_and(|(_, count)| count > 1);
    let owned_levels: Option<std::collections::BTreeSet<_>> = level_shard.then(|| {
        let (index, count) = shard.unwrap();
        levels
            .iter()
            .enumerate()
            .filter(|(position, _)| position % count == index)
            .map(|(_, &level)| level)
            .collect()
    });
    let supplied = initial.len();
    initial.retain(|team| search::valid_seed(env.members, env.snaps, &env.constraints, team));
    if seeded
        && (initial.len() != supplied
            || initial.iter().any(|team| {
                let bonus = if same_levels {
                    team.members
                        .iter()
                        .map(|&member| kernels[0].bonuses[member] as f64)
                        .sum()
                } else {
                    0.0
                };
                env.constraints
                    .min_bonus
                    .is_some_and(|minimum| bonus < minimum)
                    || env
                        .constraints
                        .max_bonus
                        .is_some_and(|maximum| bonus > maximum)
                    || kernels
                        .iter()
                        .any(|kernel| !kernel.meets_combo(&team.members, min_combo_bonus.max(1)))
            }))
    {
        return Err("shared-seed-invalid".into());
    }
    if same_levels {
        if let Some(team) = initial.first() {
            let preferred = team
                .members
                .iter()
                .map(|&m| kernels[0].bonuses[m])
                .sum::<i32>();
            levels.sort_by_key(|&level| (level != preferred, std::cmp::Reverse(level)));
        }
    }
    if let Some(callback)=on_candidate.as_deref_mut().filter(|_|!hits.is_empty()) {callback(&ranked(&hits,k));}
    let mut stats = search::Stats::default();
    if !resumed && !seeded && !defer_warm_start && !weighted_scout
        && (initial.is_empty() || levels.len() > 1 && kernels.iter().any(|kernel| kernel.chart.luck))
    {
        let mut objective = PowerSeed::new(kernels[0].bonuses.clone());
        let warm = crate::progress::with_callback(None, || env.run(
            &mut objective,
            Run {
                constraints: env.constraints.clone(),
                k: 1,
                deadline,
                seeds: Vec::new(),
                shard: None,
                floor: f64::NEG_INFINITY,
            },
            None,
            None,
        ))?;
        stats.add(&warm.stats);
        if let Some(hit) = warm.hits.first() {
            initial.push(hit.team.clone());
            let preferred: i32 = hit
                .team
                .members
                .iter()
                .map(|&m| kernels[0].bonuses[m])
                .sum();
            levels.sort_by_key(|&level| (level != preferred, std::cmp::Reverse(level)));
        }
    }
    if let Some(owned) = owned_levels {
        levels.retain(|level| owned.contains(level));
    }
    if let Some(proof) = &mut proof {
        levels.retain(|level| !proof.completed_levels.contains(level));
        levels.sort_by_key(|level| Some(*level) != proof.level);
    }
    let mut proven = true;
    let mut bound: Option<f64> = None;
    for level in levels {
        if (env.now)() >= deadline || env.generation != crate::cancellation_generation() {
            proven = false;
            break;
        }
        let prepare = |kernel, now: &dyn Fn() -> f64| {
            prepare_shared_adapter(kernel, level, same_levels, deadline, now)
        };
        #[cfg(not(target_arch = "wasm32"))]
        let parallel = kernels.len() >= 16 && crate::parallel::workers(kernels.len()) > 1;
        #[cfg(target_arch = "wasm32")]
        let parallel = false;
        let adapters: Vec<_> = if parallel {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let started = (env.now)();
                let instant = std::time::Instant::now();
                let now = || started + instant.elapsed().as_secs_f64() * 1000.0;
                let tasks: Vec<_> = kernels.iter_mut().map(|kernel| std::sync::Mutex::new(Some(kernel))).collect();
                crate::parallel::map(&tasks, |task| {
                    let kernel = task.lock().unwrap().take().unwrap();
                    Ok::<_, String>(crate::parallel::serial(|| prepare(kernel, &now)))
                })?
            }
            #[cfg(target_arch = "wasm32")]
            unreachable!()
        } else {
            kernels.iter_mut().map(|kernel| prepare(kernel, env.now)).collect()
        };
        if let Some(proof) = &mut proof {
            for (cached, adapter) in proof.bounds.iter_mut().zip(&adapters) {
                if let Some(adapter) = adapter {
                    cached.preparation = adapter.kernel.bound_preparation.clone();
                    cached.luck = adapter.kernel.global_fixed_luck.clone();
                }
            }
        }
        let Some(adapters) = adapters.into_iter().collect::<Option<Vec<_>>>().filter(|_| (env.now)() < deadline) else {
            proven=false;
            break;
        };
        let current = ranked(&hits, k);
        let constraints = if same_levels {
            level_constraints(&env.constraints, level, maximum)
        } else {
            env.constraints.clone()
        };
        let seeds = if seeded { Vec::new() } else { initial.iter().filter(|team| !current.iter()
            .any(|hit| hit.team.members == team.members && hit.team.snaps == team.snaps)).cloned().collect() };
        let mut accept = |candidates: &[Hit]| {
            for hit in candidates.iter().filter(|hit| hit.key.is_finite()) {
                offer(&mut hits, env.members, hit.clone());
            }
            if let Some(callback) = on_candidate.as_deref_mut() {
                callback(&ranked(&hits, k));
            }
        };
        let run = Run {
            constraints,
            k,
            deadline,
            seeds,
            shard: if level_shard { None } else { shard },
            floor: if current.len() >= k {
                current[k - 1].key.max(floor)
            } else {
                floor
            },
        };
        let (traversal, replay) = proof.as_deref_mut().map_or((None, None), |proof| {
            if proof.level != Some(level) {
                proof.level = Some(level);
                proof.traversal = search::Proof::default();
            }
            (Some(&mut proof.traversal), sections.is_none().then_some(&proof.replay))
        });
        let mut objective = Combined::new(
            adapters,
            env.player,
            music,
            same_levels,
            min_combo_bonus.max(1),
            !resumed && !seeded && !defer_warm_start && current.len() < k,
            weighted_scout && deadline == f64::INFINITY && !env.constraints.no_snaps && env.snaps.len() >= 10,
            cooperative_floor,
            !fixed_pairs,
        );
        objective.k = k;
        objective.section_reference = section_reference;
        if k == 1 && (section_reference || sections.is_none()) && !objective.team_filter && env.constraints.skill_roles.is_none()
            && objective.deferred_just_positions()
        {
            objective.seen_position_scores = Some(HashMap::default());
        }
        objective.fixed_pairs = fixed_pairs;
        if k == 1 && sections.is_none() && objective.replay_positions() && !objective.team_filter
            && env.constraints.skill_roles.is_none() && objective.dominance_power.len() == 1
            && objective.songs.iter().all(|song| {
                let skill = song.weights.iter().copied().fold(0.0, f64::max) * 5.0;
                song.replay_bound.as_ref().is_some_and(|bound| bound.score(Totals {
                    power: song.power_cap, skill, ..Totals::default()
                }) < i32::MAX as f64)
            })
        {
            objective.seen_position_scores = Some(HashMap::default());
            objective.replay_programs = Some((conversion_masks(env.master).into_keys().collect(), HashMap::default()));
        }
        objective.floor = sections.map_or_else(
            || current.get(k - 1).map_or(floor, |hit| hit.key.max(floor)),
            sections::Plan::pruning_floor,
        );
        if seeded {
            objective.completed = initial.clone();
        } else if sections.is_none() && k == 1 {
            // The retained incumbent has already replayed every requested chart
            // and skill order with this physical formation.
            objective.completed.extend(current.iter()
                .filter(|hit| hit.key.is_finite())
                .map(|hit| hit.team.clone()));
        }
        objective.replay = replay;
        let out = if let Some(plan) = sections {
            let floor_rank = current.get(k - 1).map(|hit| [
                hit.key,
                hit.detail["sectionTie"][0].as_f64().unwrap_or(0.0),
                hit.detail["sectionTie"][1].as_f64().unwrap_or(0.0),
            ]);
            // Each fixed rank award belongs to a disjoint time range. Earlier
            // awards cancel in the next end-minus-start score. Thus the total
            // is bounded by the base times the largest rank multiplier.
            let ranks = &plan.full_master.live.gekiso.ranks;
            let percent = ranks.iter().map(|row| row[3]).max().unwrap_or(0);
            let award = (1.0 + f64::from(percent) / 100.0).next_up();
            let matching = objective.ordered_snapshot_programs && ranks.iter().all(|row| row[3] >= 0)
                && objective.songs.iter().all(|song| {
                    let kernel = &song.adapter.kernel;
                    if !kernel.chart.setup.fevers.windows(2).all(|ranges| ranges[0].1 < ranges[1].0) { return false; }
                    let bound = song.adapter.deterministic.as_ref().unwrap();
                    let skill = (0..kernel.members.len()).flat_map(|member| (-1..kernel.snaps.len() as i32)
                        .map(move |snap| bound.weight(member, snap, false))).fold(0.0_f64, f64::max);
                    let cap = bound.score(Totals { power: song.power_cap, skill: (5.0 * skill).next_up(), ..Totals::default() });
                    ((cap + kernel.chart.notes.len() as f64 + 1.0).next_up() * award).next_up() < i32::MAX as f64
                });
            let mut target = sections::Wrapper::new(&mut objective, &env, section_charts.as_ref().unwrap(), music, plan, floor_rank, matching);
            env.run_proof(&mut target, run, None, Some(&mut accept), traversal)?
        } else {
            env.run_proof(&mut objective, run, None, Some(&mut accept), traversal)?
        };
        stats.add(&out.stats);
        if !out.proven {
            proven = false;
            bound = Some(
                bound
                    .unwrap_or(f64::NEG_INFINITY)
                    .max(out.bound.unwrap_or(f64::INFINITY)),
            );
        }
        for hit in out.hits.into_iter().filter(|hit| hit.key.is_finite()) {
            offer(&mut hits, env.members, hit);
        }
        if let Some(proof) = &mut proof {
            if out.proven {
                proof.completed_levels.insert(level);
                proof.level = None;
                proof.traversal = search::Proof::default();
            } else {
                // Only one level is in flight. Resume its unfinished traversal first.
                break;
            }
        }
        if let Some(callback) = on_candidate.as_deref_mut() {
            callback(&ranked(&hits, k));
        }
    }
    stats.elapsed_ms = (env.now)() - started;
    if !proven {
        bound = Some(f64::INFINITY);
    }
    if let Some(proof) = proof {
        proof.hits = ranked(&hits, k);
    }
    Ok(search::Output {
        hits: ranked(&hits, k),
        proven,
        bound,
        stats,
    })
}

fn prepare_shared_adapter<'k, 'a>(
    kernel: &'k mut Kernel<'a>,
    level: i32,
    same_levels: bool,
    deadline: f64,
    now: &dyn Fn() -> f64,
) -> Option<Adapter<'k, 'a>> {
    if now() >= deadline { return None; }
    let level = if same_levels { level } else { kernel.maximum_level };
    Adapter::new(kernel, level, false, false, deadline, now)
}

impl Kernel<'_> {
    fn just_assignment_rows(&mut self, members: &[usize], options: &[Vec<i32>], power: &[f64])
        -> Option<(f64, Vec<f64>, f64)> {
        if !self.just_grades_fixed || !self.owner_local || self.just_window.is_some() || !self.seeds.is_empty()
        { return None; }
        let mut grades = [false; 7];
        for &grade in &self.chart.judgements { *grades.get_mut(grade)? = true; }
        for (&member, choices) in members.iter().zip(options) {
            for &snap in choices {
                if self.slot(member, snap).convert.as_ref().is_some_and(|conversion| {
                    conversion.judgements.iter().any(|&grade| grades.get(grade).copied() == Some(true))
                }) { return None; }
                // JUST converters cannot change any of this chart's raw grades.
                // Keep the normalized actor for its remaining score program.
                self.prepare_bound_actor(member, snap);
            }
        }
        let slots = &self.slots;
        let actors = &self.bound_actors;
        let width = self.snaps.len() + 1;
        let rows = std::array::from_fn(|slot| options[slot].iter().map(|&snap| {
            let start = members[slot] * width;
            let column = (snap + 1) as usize;
            let index = start + column;
            let physical = if snap < 0 { width - 1 } else { snap as usize };
            (column, crate::just_bound::Choice {
                actor: actors[index].as_deref().unwrap(), slot: &slots[index], index, power: power[start + physical],
            })
        }).collect());
        self.just_bounds.assignment_mean_rows(self.master, self.chart, &rows, width).ok().flatten()
    }

    pub(super) fn fixed_luck_chart(&self) -> bool {
        self.healthy && self.owner_local && self.chart.luck && self.seeds.is_empty()
            && self.chart.setup.missions.iter().all(|&mission| mission == 2)
    }

    fn plain_luck_support(&self, member: usize, snap: i32) -> bool {
        let Some(actor) = self.support_ref(member, snap) else { return true; };
        let mut count = 0;
        actor.gekisou_support_skills.iter().all(|&(id, level)| {
            let skill = &self.master.gekiso_support_skills[&id];
            if !matches!(skill.mission_type, 2 | 4) { return true; }
            skill.effects.iter().filter(|row| row.level == level).all(|row| {
                count += 1;
                count <= 8 && nominal_rush_row(self.master, row)
            })
        })
    }

    fn luck_support_program(&self, member: usize, snap: i32) -> (i32, &[(i32, i32)]) {
        let actor = self.support_ref(member, snap).unwrap_or(&self.gk_members[member]);
        (actor.band_id, &actor.gekisou_support_skills)
    }

    fn luck_reference(&self, member: usize, options: &[i32]) -> Option<i32> {
        let &first = options.first()?;
        if options.iter().all(|&snap| self.plain_luck_support(member, snap)) {
            return Some(-1);
        }
        let actor = &self.gk_members[member];
        let active = actor.mission_only.is_some_and(|mission| mission != 0)
            || actor.gekisou_skill.is_some_and(|(id, _)| matches!(self.master.gekiso_skills[&id].mission_type, 2 | 4));
        let program = self.luck_support_program(member, first);
        (active && options.iter().all(|&snap| self.luck_support_program(member, snap) == program)).then_some(first)
    }

    fn luck_assignment_rows(&mut self, members: &[usize], options: &[Vec<i32>], cap: f64) -> Option<(f64, Vec<f64>)> {
        if !self.fixed_luck_chart() { return None; }
        let mut choices: [Vec<_>; 5] = std::array::from_fn(|slot| Vec::with_capacity(options[slot].len()));
        let mut reference = [-1; 5];
        for (index, (&member, options)) in members.iter().zip(options).enumerate() {
            reference[index] = self.luck_reference(member, options)?;
        }
        let roster: Vec<_> = members.iter().zip(reference).map(|(&member, snap)| self.actor_of(member, snap)).collect();
        if !self.lottery_order_is_stable(&roster, &reference) { return None; }
        for (index, &member) in members.iter().enumerate() {
            for &snap in &options[index] {
                let equipped = self.actor_of(member, snap);
                if !self.member_conditions_match(&roster[index], &equipped) { return None; }
                // The score reader observes the normalized skill and owner.
                let rush = if reference[index] >= 0 || equipped.gekisou_support_skills.is_empty() {
                    0.0
                } else {
                    let (mut normalized, _) = self.deck_key(&[equipped], 0);
                    normalized.pop().map_or(Some(0.0), |mut actor| {
                        actor.gekisou_support_skills.retain(|&(id, _)| matches!(self.master.gekiso_support_skills[&id].mission_type, 2 | 4));
                        self.rush_factor(&actor)
                    })?
                };
                choices[index].push(((snap + 1) as usize, snap, rush));
            }
        }
        let context = self.context_of(&roster, None, 0);
        let slots = std::array::from_fn(|index| choices[index].iter().map(|&(column, snap, rush)| {
            let member = members[index];
            let role = self.ordinary_roles[self.slot_index(member, snap)];
            (column, role, self.slot(member, snap), rush)
        }).collect());
        let width = self.snaps.len() + 1;
        let (base, rows) = gekiso::nominal_assignment_rows(self.master, self.chart, &context, width, slots)?;
        let coefficient = (0..5).fold(base, |sum, index| {
            let max = rows[index * width..(index + 1) * width].iter().copied().fold(0.0, f64::max);
            (sum + max).next_up()
        });
        ((coefficient * cap).next_up() < i32::MAX as f64).then_some((base, rows))
    }

    fn cached_formation_mean(&self, members: &[usize], assigned: &[i32], power: i64) -> Option<f64> {
        if self.chart.luck {
            self.cached_nominal_mean(members, assigned, power as i32)
        } else {
            self.cached_shared_mean(members, assigned, power as f64)
        }
    }

    fn cached_nominal_mean(&self, members: &[usize], snaps: &[i32], power: i32) -> Option<f64> {
        if !self.chart.luck || !self.owner_local || !self.healthy || !self.seeds.is_empty()
            || self.nominal_mean_members.as_slice() != members
            || self.nominal_mean_coefficients.is_empty() && self.nominal_mean_cache.is_empty()
        {
            return None;
        }
        let mut shapes = [0; 5];
        for (slot, (&member, &snap)) in members.iter().zip(snaps).enumerate() {
            let index = self.slot_index(member, snap);
            let shape = if self.nominal_uses_bound_shape(member, members) {
                self.bound_shape_ids[index]
            } else { self.shape_ids[index] };
            if shape == u32::MAX { return None; }
            shapes[slot] = shape;
        }
        self.nominal_mean_cached_score(shapes, power).flatten()
    }

    fn nominal_mean_cached_score(&self, shapes: [u32; 5], power: i32) -> Option<Option<f64>> {
        self.nominal_mean_coefficients.get(&shapes)
            .and_then(|&coefficient| self.nominal_coefficient_upper(power, coefficient))
            .map(Some)
            .or_else(|| self.nominal_mean_cache.get(&(shapes, power)).copied())
    }

    fn nominal_mean_upper(&mut self, team: &Team, power: i32) -> Result<Option<f64>, String> {
        if !self.chart.luck || !self.seeds.is_empty() {
            return Ok(None);
        }
        if !self.owner_local || !self.healthy {
            return self.nominal_formation_upper(team, power, None);
        }
        if self.nominal_mean_members.as_slice() != team.members {
            self.nominal_mean_members.copy_from_slice(&team.members);
            self.nominal_mean_cache.clear();
            self.nominal_mean_coefficients.clear();
        }
        let shapes = std::array::from_fn(|slot| {
            self.nominal_roster_shape_id(team.members[slot], team.snaps[slot], &team.members)
        });
        if let Some(score) = self.nominal_mean_cached_score(shapes, power) {
            return Ok(score);
        }
        let score = self.nominal_formation_upper(team, power, Some(shapes))?;
        if self.nominal_mean_cache.len() >= 256 { self.nominal_mean_cache.clear(); }
        self.nominal_mean_cache.insert((shapes, power), score);
        Ok(score)
    }

    fn nominal_coefficient_upper(&self, power: i32, coefficient: f64) -> Option<f64> {
        let upper = ((power as f64 * coefficient).next_up() * (1.0 + RELATIVE)
            + (self.chart.notes.len() + 4) as f64).next_up();
        (power > 0 && upper < i32::MAX as f64).then_some(upper)
    }

    fn nominal_formation_upper(&mut self, team: &Team, power: i32, shapes: Option<[u32; 5]>) -> Result<Option<f64>, String> {
        let deck = self.original_deck(team);
        let context = self.seeded_context_raw(&deck, false)?;
        let slots: Vec<_> = team.members.iter().zip(&team.snaps)
            .map(|(&member, &snap)| self.slot(member, snap).clone()).collect();
        if self.healthy && self.steady_life && power > 0
            && self.chart.range_percent.iter().all(|&percent| percent >= 0)
            && context.judgement.iter().all(|&grade| grade == 5 || grade == 6)
            && context.gk.iter().chain(context.luck.iter()).chain(&context.up)
                .chain(&self.chart.note_frac).chain(&self.chart.judge_frac)
                .chain([&self.master.live.adjustment, &self.chart.difficulty_factor])
                .all(|&value| value.is_finite() && value >= 0.0)
            && context.nominal.as_ref().is_some_and(|nominal| {
                (0..self.chart.notes.len()).all(|index| {
                    let mass = nominal.probabilities.iter().map(|row| row[index]).sum::<f64>();
                    (1.0 - 1e-10..=1.0 + 1e-10).contains(&mass)
                })
            })
            && slots.iter().all(|slot| slot.convert.is_none() && slot.cumulative.is_empty()
                && slot.effects.iter().all(|effect| effect.delta >= 0))
        {
            let weights = note_weights(self.master, self.chart, &context);
            let slots: Vec<_> = slots.iter().cloned().map(Arc::new).collect();
            if let Some(coefficient) = crate::rewards::mean_score_coefficient(self.master, self.chart, &weights, &slots) {
                if let Some(shapes) = shapes {
                    if self.nominal_mean_coefficients.len() >= 1024 { self.nominal_mean_coefficients.clear(); }
                    self.nominal_mean_coefficients.insert(shapes, coefficient);
                }
                if let Some(upper) = self.nominal_coefficient_upper(power, coefficient) { return Ok(Some(upper)); }
            }
        }
        gekiso::nominal_mean_upper(self.master, self.chart, &context, power, &slots)
    }

    fn meets_combo(&self, members: &[usize], minimum: i32) -> bool {
        !self
            .chart
            .setup
            .missions
            .iter()
            .any(|mission| *mission == 1 || *mission == 4)
            || 1 + members
                .iter()
                .map(|&member| self.opening_bonuses[member])
                .sum::<i32>()
                >= minimum
    }
    fn shared_coefficient_upper(&self, power: f64, coefficient: f64) -> f64 {
        ((power * coefficient).next_up() * (1.0 + 3e-12) + (self.chart.notes.len() + 4) as f64).next_up()
    }

    fn cached_shared_mean(&self, members: &[usize], snaps: &[i32], power: f64) -> Option<f64> {
        if !self.healthy || !self.steady_life || !self.owner_local || self.chart.luck
            || !self.seeds.is_empty() || self.shared_mean_coefficients.is_empty()
        {
            return None;
        }
        let shapes = std::array::from_fn(|slot| {
            self.shape_ids[self.slot_index(members[slot], snaps[slot])]
        });
        self.shared_mean_coefficients.get(&shapes).map(|&coefficient| {
            self.shared_coefficient_upper(power, coefficient)
        })
    }

    fn position_mean_upper(&mut self, team: &Team, power: f64) -> Option<f64> {
        let mut converters = 0;
        for (&member, &snap) in team.members.iter().zip(&team.snaps) {
            self.prepare_bound_actor(member, snap);
            converters += usize::from(self.bound_converters[self.slot_index(member, snap)]);
        }
        // A single converter has no competing owner. With more, use the
        // assignment envelope across every possible conversion order.
        if converters > 1 { return None; }
        // The compiled base includes GK command accumulation error. Each
        // ordinary skill occupies each event exactly 24 times in the mean.
        let compiled = self.deterministic_upper(team)?;
        let slots: Vec<_> = team.members.iter().zip(&team.snaps)
            .map(|(&m, &s)| Arc::new(self.slot(m, s).clone())).collect();
        compiled.position_mean(self.master, self.chart, &slots, power, false)
    }
    fn shared_mean_upper(
        &mut self,
        team: &Team,
        power: f64,
        counters: &crate::support_aliases::JustCounters,
    ) -> Option<f64> {
        if !self.steady_life || !self.owner_local || self.chart.luck || !self.seeds.is_empty() { return None; }
        if !self.healthy && (!self.chart.setup.missions.iter().all(|&mission| mission == 1)
            || team.members.iter().zip(&team.snaps).any(|(&member, &snap)| self.slot(member, snap).convert.is_some())
            || self.has_converter(team)) { return None; }
        let key = std::array::from_fn(|slot| self.shape_id(team.members[slot], team.snaps[slot]));
        if let Some(&coefficient) = self.shared_mean_coefficients.get(&key) {
            return Some(self.shared_coefficient_upper(power, coefficient));
        }
        let mut deck = self.deck_of(team);
        for actor in &mut deck {
            counters.normalize(actor);
        }
        let weights = self.weights_of(&deck, None, 0);
        let slots: Vec<_> = team
            .members
            .iter()
            .enumerate()
            .map(|(i, &m)| Arc::new(self.slot(m, team.snaps[i]).clone()))
            .collect();
        let mean = crate::rewards::mean_score_coefficient(self.master, self.chart, &weights, &slots)?;
        if self.shared_mean_coefficients.len() >= 4096 { self.shared_mean_coefficients.clear(); }
        self.shared_mean_coefficients.insert(key, mean);
        Some(self.shared_coefficient_upper(power, mean))
    }
}
