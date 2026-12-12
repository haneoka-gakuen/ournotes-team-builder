//! Split deterministic scoring where neither a pending write nor a future
//! rewind crosses a score frame. All orders with identical incoming binary32
//! factors and identical ordinary commands share one evaluation of that span.
use super::*;
use crate::full::score::{CachedCombos, Factors};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Cut {
    at: usize,
    frame: usize,
    notes: usize,
    input: usize,
    life: [i32; 4],
    score_frame: i32,
}

impl ScoreTree<'_, '_> {
    fn cuts(&self, orders: &[usize], maximum: usize) -> Option<(Vec<Cut>, HashSet<i32>)> {
        let tape = self.trace;
        let ordinary = self.ordinary.as_ref()?;
        let mut changes = Vec::new();
        let mut independent = HashSet::default();
        for &order in orders {
            for (frame, c) in ordinary[order].as_ref()?.iter() {
                changes.push((*frame, core::frame(c.time).min(maximum as i32 - 1)));
                independent.insert(c.time);
            }
        }
        changes.sort_unstable();
        changes.dedup();
        if changes.is_empty() {
            return None;
        }
        // Only keep boundaries after a full calculation (6 or 7) that has
        // reached every preceding write. A later read or write to that frame
        // or any earlier frame invalidates the boundary, including section
        // awards that rewind to their opening frame.
        let mut cut = Cut {
            score_frame: -1,
            life: [tape.base; 4],
            ..Cut::default()
        };
        let mut far = -1;
        let mut cuts = vec![cut];
        let mut candidates = Vec::<(Cut, usize)>::new();
        let mut pos = 0;
        let mut at = 0;
        let mut snapshots = 0;
        let mut ranked = [false; 3];
        let write = |time: i32, far: &mut i32, candidates: &mut Vec<(Cut, usize)>| {
            let frame = core::frame(time).min(maximum as i32 - 1);
            *far = (*far).max(frame);
            while candidates
                .last()
                .is_some_and(|(c, _)| c.score_frame >= frame)
            {
                candidates.pop();
            }
            frame
        };
        while at < tape.bytes.len() {
            let op = tape.bytes[at];
            at += 1;
            match op {
                0 => {
                    cut.input += 1;
                    at += self.chart.play.frames[cut.frame].judged.len();
                }
                1 => {
                    write(tape.notes[cut.notes].time, &mut far, &mut candidates);
                    cut.notes += 1;
                    at += 9;
                }
                2 => {
                    let time = tape.i32(&mut at);
                    independent.remove(&time);
                    write(time, &mut far, &mut candidates);
                    at += 24;
                }
                3 | 5 | 6 | 9 => {
                    let time = if op == 5 || op == 6 {
                        self.chart.play.frames[cut.frame - usize::from(op == 6)].time_ms
                    } else {
                        tape.i32(&mut at)
                    };
                    cut.score_frame = write(time, &mut far, &mut candidates);
                    if op == 9 {
                        snapshots += 1;
                    } else {
                        snapshots = 0;
                    }
                }
                4 => {
                    let range = tape.bytes[at] as usize;
                    if snapshots != 2 || std::mem::replace(ranked.get_mut(range)?, true) {
                        return None;
                    }
                    snapshots = 0;
                    at += 1;
                    write(tape.i32(&mut at), &mut far, &mut candidates);
                    at += 4;
                }
                7 | 16..=31 => {
                    let idle = op == 7;
                    let begin = cut.frame;
                    if idle {
                        cut.frame +=
                            u16::from_le_bytes(tape.bytes[at..at + 2].try_into().unwrap()) as usize;
                        at += 2;
                        write(
                            self.chart.play.frames[begin].time_ms,
                            &mut far,
                            &mut candidates,
                        );
                    } else {
                        for (field, life) in cut.life.iter_mut().enumerate() {
                            if op & (1 << field) != 0 {
                                *life = tape.i32(&mut at);
                            }
                        }
                        cut.frame += 1;
                    }
                    while let Some(&(frame, score)) =
                        changes.get(pos).filter(|&&(frame, _)| frame < cut.frame)
                    {
                        if frame < begin {
                            return None;
                        }
                        while candidates
                            .last()
                            .is_some_and(|(c, _)| c.score_frame >= score)
                        {
                            candidates.pop();
                        }
                        far = far.max(score);
                        pos += 1;
                    }
                    if idle {
                        cut.score_frame = write(
                            self.chart.play.frames[cut.frame - 1].time_ms,
                            &mut far,
                            &mut candidates,
                        );
                    }
                    snapshots = 0;
                }
                _ => return None,
            }
            if matches!(op, 6 | 7) && cut.score_frame == far {
                cut.at = at;
                candidates.push((cut, pos));
            }
        }
        for group in candidates.chunk_by(|a, b| a.1 == b.1) {
            // Keep the long part of an activation separate from either
            // boundary. It usually has no further skill writes.
            let first = group[0].0;
            let last = group.last()?.0;
            if first.frame.saturating_sub(cuts.last()?.frame) > 8
                && last.frame.saturating_sub(first.frame) > 40
            {
                cuts.push(first);
            }
            if last.frame.saturating_sub(cuts.last()?.frame) > 8 {
                cuts.push(last);
            }
        }
        if cuts.last()?.at != tape.bytes.len() {
            cut.at = at;
            cuts.push(cut);
        }
        (cuts.len() >= 4).then_some((cuts, independent))
    }
}
type Outputs = HashMap<([u64; 6], i32), (Factors, i32, [f64; 3])>;
type Commands = HashMap<Vec<(usize, FactorCommand)>, Outputs>;
struct Block {
    start: Cut,
    bytes: Vec<u8>,
    outputs: Commands,
}
pub(super) struct Replays {
    combos: Arc<CachedCombos>,
    combo_barriers: Vec<usize>,
    live: Arc<crate::master::LiveTables>,
    power: i32,
    blocks: Vec<Block>,
}
impl<'a> ScoreTree<'a, '_> {
    pub(super) fn segmented(
        &self,
        master: &Master,
        state: &mut ScoreState<'a>,
        orders: &[usize],
        values: &mut [ReplayValue],
    ) -> Result<Option<bool>, String> {
        if !self.reuse_ordinary
            || !self.defer_score
            || orders.len() < 12
            || self.chart.luck
            || self.trace.notes.is_empty()
            || !self
                .chart
                .play
                .frames
                .windows(2)
                .all(|p| p[0].time_ms <= p[1].time_ms)
        {
            return Ok(None);
        }
        let Some((cuts, independent)) = self.cuts(orders, state.score.max_frame) else {
            return Ok(None);
        };
        let power = state.score.calculator.power;
        if cuts.len() > 40
            || self.trace.bytes.len() > 131072
            || self.trace.combos.values.len() > 8192
        {
            return Ok(None);
        }
        // A chart's last power domain is enough for the different physical
        // positions of one line-up. No lock is held during score callbacks.
        let saved = self.chart.factored.lock().unwrap().segments.take();
        let mut replay = saved
            // A later input can change an earlier combo. These flush points
            // belong to the whole trace, outside the individual block bytes.
            .filter(|r| {
                Arc::ptr_eq(&r.live, &master.live)
                    && r.power == power
                    && r.combo_barriers == self.trace.combo_barriers
                    && *r.combos == *self.trace.combos
            })
            .unwrap_or_else(|| Replays {
                live: Arc::clone(&master.live),
                combos: Arc::clone(&self.trace.combos),
                combo_barriers: self.trace.combo_barriers.clone(),
                power,
                blocks: Vec::new(),
            });
        let blocks = &mut replay.blocks;
        blocks.truncate(cuts.len() - 1);
        let mut bytes = 0usize;
        for (i, window) in cuts.windows(2).enumerate() {
            let [start, end] = [window[0], window[1]];
            let trace = &self.trace.bytes[start.at..end.at];
            if blocks
                .get(i)
                .is_none_or(|b| b.start != start || b.bytes != trace)
            {
                let block = Block {
                    start,
                    bytes: trace.to_vec(),
                    outputs: Commands::default(),
                };
                if i == blocks.len() {
                    blocks.push(block);
                } else {
                    blocks[i] = block;
                }
            }
            for (commands, states) in &blocks[i].outputs {
                bytes += commands.len() * 32 + states.len() * 128 + 128;
            }
        }
        let mut normalized = Vec::new();
        for &order in orders {
            if self.generation != crate::cancellation_generation() {
                return Err("cancelled".into());
            }
            let tape = self.ordinary.as_ref().unwrap()[order].as_ref().unwrap();
            let mut f = Factors::default();
            let mut from = 0;
            for (block, end) in blocks.iter_mut().zip(&cuts[1..]) {
                let start = block.start;
                let through = from + tape[from..].partition_point(|(frame, _)| *frame < end.frame);
                let commands = &tape[from..through];
                from = through;
                // Owner only breaks same-time ties. A cut cannot split
                // commands in one score frame, even when backdated.
                let commands = if !commands.is_empty() && commands.len() <= 32 {
                    normalized.clear();
                    normalized.extend_from_slice(commands);
                    for (_, cmd) in &mut normalized {
                        if independent.contains(&cmd.time)
                            && commands
                                .iter()
                                .filter(|(_, other)| other.time == cmd.time)
                                .count()
                                == 1
                        {
                            cmd.owner = 0;
                        }
                    }
                    normalized.as_slice()
                } else {
                    commands
                };
                let key = (
                    [f.note, f.combo, f.just, f.perfect, f.great, f.good].map(f64::to_bits),
                    f.luck,
                );
                let (change, points, ranges) =
                    if let Some(replayed) = block.outputs.get(commands).and_then(|m| m.get(&key)) {
                        replayed.clone()
                    } else {
                        state.frame = start.frame;
                        state.life = start.life;
                        state.previous_life = start.life;
                        state.last = [0; 2];
                        state.ranges = [0.; 3];
                        state
                            .score
                            .restart_segment(f, start.notes, start.input, start.score_frame);
                        self.select_ordinary_tape(state, order);
                        self.advance(state, start.at, end.at)?;
                        Self::flush_score(
                            &mut state.score,
                            &mut state.pending_calculation,
                            &mut state.last,
                        )?;
                        let settled = (
                            state.score.calculator.factors.clone(),
                            state.score.score,
                            state.ranges,
                        );
                        if bytes < 262144 {
                            if let Some(values) = block.outputs.get_mut(commands) {
                                values.insert(key, settled.clone());
                            } else if commands.len() < 128 {
                                let mut values = Outputs::default();
                                values.insert(key, settled.clone());
                                block.outputs.insert(commands.to_vec(), values);
                                bytes += 128 + commands.len() * 32;
                            }
                            bytes += 128;
                        }
                        settled
                    };
                f = change;
                values[order].0 = (values[order].0 as i32).wrapping_add(points) as f64;
                for (v, r) in values[order].1.iter_mut().zip(ranges) {
                    *v += r;
                }
            }
            if self
                .observe
                .is_some_and(|observe| !observe(order, values[order].0))
            {
                self.chart.factored.lock().unwrap().segments = Some(replay);
                return Ok(Some(false));
            }
        }
        self.chart.factored.lock().unwrap().segments = Some(replay);
        Ok(Some(true))
    }
}
