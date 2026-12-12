//! Pair-aware skill-role limits, prepared only for constrained searches.
use crate::{
    full::conditions::{performer_matches, Performer},
    master::{Master, SkillEffect},
    power::{Member, Snap},
};
use serde_json::Value;
#[derive(Clone)]
pub struct Limits {
    pub masks: Vec<Vec<u8>>,
    pub bounds: Vec<(u8, u8, u8)>,
}
const NO_WITNESS: i32 = i32::MIN;

pub(crate) struct Domain {
    bounds: Vec<RoleWitnesses>,
}

struct RoleWitnesses {
    bit: u8,
    minimum: u8,
    maximum: u8,
    choices: [[[i32; 5]; 2]; 5],
}

impl Domain {
    pub(crate) fn feasible(&self, limits: &Limits, members: &[usize], assigned: &[i32]) -> bool {
        self.bounds.iter().all(|role| {
            let fixed = members.iter().zip(assigned)
                .filter(|&(member, snap)| limits.mask(*member, *snap) & role.bit != 0).count();
            let mut low = fixed;
            let mut high = fixed;
            let available = |row: &[i32; 5]| row.iter().take_while(|&&snap| snap != NO_WITNESS)
                .any(|&snap| snap < 0 || !assigned.contains(&snap));
            for choices in &role.choices[assigned.len()..] {
                let present = available(&choices[1]);
                let absent = available(&choices[0]);
                if !present && !absent { return false; }
                low += usize::from(!absent);
                high += usize::from(present);
            }
            low <= role.maximum as usize && high >= role.minimum as usize
        })
    }
}

fn possible(master: &Master, group: i32, actor: &Performer) -> bool {
    group == 0
        || master.condition_sets.get(&group).is_some_and(|sets| {
            sets.iter().any(|set| {
                set.iter().all(|id| {
                    master.conditions.get(id).is_none_or(|condition| {
                        condition.kind != 5000
                            || condition.targets.iter().any(|id| {
                                master
                                    .targets
                                    .get(id)
                                    .is_some_and(|target| performer_matches(actor, target))
                            }) == condition.positive
                    })
                })
            })
        })
}
fn roles(
    master: &Master,
    rows: &[SkillEffect],
    level: i32,
    actor: &Performer,
    missions: &[i32],
) -> u8 {
    rows.iter()
        .filter(|row| {
            row.level == level
                && possible(master, row.condition_group, actor)
                && possible(master, row.trigger_group, actor)
        })
        .filter(|row| {
            let mission = match row.kind {
                11000..=11005 => 2,
                12000..=12006 => 1,
                13000..=13005 | 4004 => 3,
                _ => 0,
            };
            mission == 0 || missions.contains(&mission)
        })
        .fold(0, |mask, row| {
            mask | match row.kind {
                11000..=11005 | 12000 | 12002 | 12003 | 13000 | 13002 | 13003 | 13004 => 1,
                4004 => 2,
                12006 | 13005 => 4,
                2000 | 2001 | 2004 => 8,
                _ => 0,
            }
        })
}
impl Limits {
    pub fn prepare(
        master: &Master,
        input: &Value,
        members: &[Member],
        snaps: &[Snap],
        selected_missions: &Value,
    ) -> Option<Self> {
        let mut bounds = Vec::new();
        for (kind, offset) in [("member", 0), ("snap", 4)] {
            for (role, bit) in [("count", 0), ("window", 1), ("conversion", 2), ("score", 3)] {
                let range = &input[kind][role];
                let min = range[0].as_u64().unwrap_or(0).min(6) as u8;
                let max = range[1].as_u64().unwrap_or(5).min(5) as u8;
                if min > 0 || max < 5 {
                    bounds.push((1 << (bit + offset), min, max));
                }
            }
        }
        if bounds.is_empty() {
            return None;
        }
        let missions = if selected_missions.is_array() {
            crate::master::integers(selected_missions)
        } else {
            vec![1, 2, 3]
        };
        let active = bounds.iter().fold(0, |mask, &(bit, _, _)| mask | bit);
        let masks = members
            .iter()
            .map(|member| {
                (0..=snaps.len())
                    .map(|index| {
                        let snap = snaps.get(index);
                        let actor = Performer::from_member(master, member, snap);
                        let member_roles = actor
                            .gekisou_skill
                            .and_then(|(id, level)| {
                                master.gekiso_skills.get(&id).map(|skill| {
                                    if skill.mission_type == 4
                                        || missions.contains(&skill.mission_type)
                                    {
                                        roles(master, &skill.effects, level, &actor, &missions)
                                    } else {
                                        0
                                    }
                                })
                            })
                            .unwrap_or(0);
                        let snap_roles =
                            actor
                                .gekisou_support_skills
                                .iter()
                                .fold(0, |mask, &(id, level)| {
                                    mask | master.gekiso_support_skills.get(&id).map_or(
                                        0,
                                        |skill| {
                                            if skill.mission_type == 4
                                                || missions.contains(&skill.mission_type)
                                            {
                                                roles(
                                                    master,
                                                    &skill.effects,
                                                    level,
                                                    &actor,
                                                    &missions,
                                                )
                                            } else {
                                                0
                                            }
                                        },
                                    )
                                });
                        (member_roles | (snap_roles << 4)) & active
                    })
                    .collect()
            })
            .collect();
        Some(Self { masks, bounds })
    }
    pub fn mask(&self, member: usize, snap: i32) -> u8 {
        let row = &self.masks[member];
        row[if snap < 0 {
            row.len() - 1
        } else {
            snap as usize
        }]
    }
    /// Remove choices that cannot meet a lower or upper role count, even if
    /// every other slot can independently use its best remaining witness.
    pub(crate) fn restrict(&self, members: &[usize], options: &mut [Vec<i32>]) -> bool {
        loop {
            let envelopes: [(u8, u8); 5] = std::array::from_fn(|i| {
                options[i].iter().map(|&snap| self.mask(members[i], snap))
                    .fold((u8::MAX, 0), |(all, any), mask| (all & mask, any | mask))
            });
            let (mut require, mut forbid) = ([0; 5], [0; 5]);
            for &(bit, min, max) in &self.bounds {
                let low = envelopes.iter().filter(|&&(all, _)| all & bit != 0).count() as u8;
                let high = envelopes.iter().filter(|&&(_, any)| any & bit != 0).count() as u8;
                if low > max || high < min { return false; }
                for (i, &(all, any)) in envelopes.iter().enumerate() {
                    if (all ^ any) & bit == 0 { continue; }
                    if low == max { forbid[i] |= bit; }
                    if high == min { require[i] |= bit; }
                }
            }
            let mut changed = false;
            for (i, choices) in options.iter_mut().enumerate() {
                if choices.is_empty() { return false; }
                if require[i] | forbid[i] == 0 { continue; }
                let previous = choices.len();
                choices.retain(|&snap| {
                    let mask = self.mask(members[i], snap);
                    mask & (require[i] | forbid[i]) == require[i]
                });
                if choices.is_empty() { return false; }
                changed |= choices.len() != previous;
            }
            if !changed { return true; }
        }
    }
    pub(crate) fn prepare_domain(&self, members: &[usize], options: &[Vec<i32>]) -> Domain {
        let bounds = self.bounds.iter().map(|&(bit, minimum, maximum)| {
            let choices = std::array::from_fn(|slot| {
                let mut witnesses = [[NO_WITNESS; 5]; 2];
                let mut count = [0; 2];
                for &snap in &options[slot] {
                    let kind = usize::from(self.mask(members[slot], snap) & bit != 0);
                    if count[kind] < 5 && !witnesses[kind][..count[kind]].contains(&snap) {
                        witnesses[kind][count[kind]] = snap;
                        count[kind] += 1;
                    }
                    if count == [5; 2] { break; }
                }
                // The assigned prefix occupies at most four other snapshots.
                witnesses
            });
            RoleWitnesses { bit, minimum, maximum, choices }
        }).collect();
        Domain { bounds }
    }

    pub fn feasible(
        &self,
        members: &[usize],
        assigned: &[i32],
        from: usize,
        options: &[Vec<i32>],
    ) -> bool {
        let (mut guaranteed, mut possible) = ([0u8; 5], [0u8; 5]);
        for (slot, &member) in members.iter().enumerate() {
            if slot < from {
                guaranteed[slot] = self.mask(member, assigned[slot]);
                possible[slot] = guaranteed[slot];
            } else {
                guaranteed[slot] = u8::MAX;
                let mut any = false;
                for &snap in &options[slot] {
                    if snap >= 0 && assigned[..from].contains(&snap) {
                        continue;
                    }
                    let mask = self.mask(member, snap);
                    guaranteed[slot] &= mask;
                    possible[slot] |= mask;
                    any = true;
                }
                if !any {
                    return false;
                }
            }
        }
        self.bounds.iter().all(|&(bit, minimum, maximum)| {
            let low = guaranteed.iter().filter(|&&mask| mask & bit != 0).count();
            let high = possible.iter().filter(|&&mask| mask & bit != 0).count();
            low <= maximum as usize && high >= minimum as usize
        })
    }
    pub fn accepts(&self, members: &[usize], snaps: &[i32]) -> bool {
        self.feasible(members, snaps, 5, &[])
    }
}
