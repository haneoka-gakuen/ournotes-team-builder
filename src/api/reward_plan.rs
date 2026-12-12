//! Resolve the CP conversion once before distributing a reward search.
use super::Engine;
use crate::{
    master, progress,
    reward_plan::{Fraction, Metric, Plan, Term},
};
use serde_json::{json, Value};

impl Engine {
    pub(super) fn resolve_reward_plan(
        &mut self,
        input: &Value,
        started: f64,
        now: &dyn Fn() -> f64,
    ) -> Result<Value, String> {
        let request = &input["request"];
        let mut plan = Plan::parse(&request["goal"]["rewardPlan"])?;
        let mut challenge = None;
        let mut alternatives = Vec::new();
        if let Some(auto) = plan.auto_cp.take() {
            let mut calibration = input.clone();
            let cal = &mut calibration["request"];
            for key in [
                "resolveRewardPlan",
                "aggregation",
                "shard",
                "floors",
                "cutoff",
                "rewardCutoff",
                "rewardPhase",
                "completed",
                "seeds",
                "seedOnly",
                "seeded",
            ] {
                cal.as_object_mut().unwrap().remove(key);
            }
            cal["k"] = json!(1);
            cal["goal"]["songs"] = json!(auto.songs);
            cal["goal"]["route"] = json!("challenge");
            cal["goal"].as_object_mut().unwrap().remove("skipRank");
            cal["goal"]["consumption"] = json!(auto.consumption);
            cal["goal"]["ranking"] = json!("primary");
            cal["goal"]["gekiso"] = Value::Null;
            cal["goal"]["cpExchange"] = Value::Null;
            let mut challenge_plan = plan.clone();
            challenge_plan.levels.truncate(1);
            cal["goal"]["rewardPlan"] = json!(challenge_plan);
            let response =
                progress::with_callback(None, || self.run_inner(&calibration, started, now))?;
            let challenge_rows = master::rows(&response["results"]);
            let complete = !challenge_rows.is_empty() && challenge_rows.iter().all(|row| row["proven"] == true);
            if !complete || response["overall"][0].is_null() {
                let songs = master::rows(&request["goal"]["songs"]);
                let songs = if songs.is_empty() || request["aggregation"] == "mean" { vec![&Value::Null] } else { songs };
                return Ok(json!({
                    "results": songs.iter().map(|song| json!({
                        "song": song, "hits": [], "proven": complete, "bound": null, "stats": crate::search::Stats::default(),
                    })).collect::<Vec<_>>(),
                    "overall": [], "unknownCards": response["unknownCards"], "elapsedMs": now()-started,
                    "stopReason": if complete { json!("complete") } else { response["stopReason"].clone() }
                }));
            }
            let best = Fraction::from_json(&response["overall"][0]["rewardRanking"][0])
                .ok_or("reward-plan-calibration")?;
            if best.value() < 0.0 {
                return Err("reward-plan-rate".into());
            }
            let weight = best
                .divided(auto.consumption as u32)
                .rounded()
                .filter(|&value| value <= 9_007_199_254_740_991)
                .ok_or("reward-plan-rate")?;
            if weight > 0 {
                plan.levels[0].push(Term {
                    metric: Metric::ChallengePoints,
                    weight,
                });
            }
            challenge = Some(response["overall"][0].clone());
            alternatives = master::rows(&response["results"]).into_iter()
                .filter_map(|row| master::rows(&row["hits"]).first().map(|hit| (*hit).clone()))
                .collect();
        }
        if request["resolveRewardPlan"] == true {
            let mut response = json!({"results":[],"overall":[],"unknownCards":[],"elapsedMs":now()-started,"resolvedRewardPlan":plan});
            if let Some(challenge) = challenge {
                response["cpChallenge"] = challenge;
                response["cpChallengeAlternatives"] = json!(alternatives);
            }
            return Ok(response);
        }
        let mut resolved = input.clone();
        resolved["request"]["goal"]["rewardPlan"] = json!(plan);
        let mut response = self.run_inner(&resolved, started, now)?;
        response["resolvedRewardPlan"] = json!(plan);
        if let Some(challenge) = challenge {
            response["cpChallenge"] = challenge;
            response["cpChallengeAlternatives"] = json!(alternatives);
        }
        Ok(response)
    }
}
