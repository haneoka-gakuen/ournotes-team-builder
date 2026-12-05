# Cumulative judgement timing

## Request options

For a fixed Free LIVE formation, `evaluateAll` accepts a positive 32-bit integer `request.opponentPower`. Its separate `opponent` result uses this displayed power for each note, with the formation’s skills and the specified play. It returns the nominal `min` and `max`, the timing optimum `timingMax` and `orderCount`. The regular formation result retains its calculated power. Unsupported skills omit the comparison. Challenge, event and GEKISO evaluations reject this option.

Score requests can set `goal.play.cumulativeTiming` to `"best"` or `"worst"` with `criterion: "max"`; evaluation reads `request.play.cumulativeTiming`. Each of the 120 skill orders gets its own timing optimum and the best order sets the team's score. Without the option, scoring is nominal.

`play.frameRate` is 30, 60, 90 or 120 (default 60). The release document supplies `liveTools.judgementAreaOffsets`. AP numeric dominance requires identical cumulative and conversion programs, pointwise ordinary-skill dominance and a power difference covering the full floating-point error budget. Selected optima pass whole-frame input replay. Timing bounds cover the earliest possible counter climb and latest possible expiry over every origin.

A `timeline` request with an ordinary `timing` context returns `worst` and `optimal` next to the nominal `score`. Its guide's `best` equals `optimal`, and `planIsOptimal` identifies the complete optimum's verified input witness. Steps address notes by `noteIndices` in the judged-note stream and carry actual `inputTimesMs`, `inputKinds` (hit, hold, release, flick or miss) and the distinct `deliveryTimesMs`. They may be early or late by different amounts. Timeline bounds cover only the selected skill order; full evaluation returns all 120.

## COMBO and cumulative input guide

A timeline request whose `timing` evaluation context contains `gekiso` returns `guide`: `frameRate`, optional `score`/`best`, and chronological `actions`. Actions contain their kind (`combo-opening`, `combo-chord`, `combo-ending`, `skill`), event or range, canonical judged-note indices, nominal note times, and delivery times. `included` marks opening splits already used by normal Gekiso scoring. Their COMBO difference is measured against simultaneous delivery and is not added again to the plan score.

The Gekiso replay clock is 60 Hz. Opening splits, positive COMBO-bonus activation frames, range-ending independent inputs and cumulative early-input candidates share one selected delivery schedule. The whole-frame input selector checks every accepted change. Complete replay compares both total score and each range's mission count (maximum COMBO, JUST count or LUCK bonus); an added step cannot reduce either. Each step's score and COMBO gains are marginal to the preceding accepted changes. Explicit LUCK samples replay the complete requested seed sequence. Automatic LUCK omits score deltas, retains existing opening splits and limits new inputs to cumulative early steps at or after activation.

For song 100001 EXPERT, member 74's LIFE-gated COMBO skill makes a 7.578-second opening chord split gain 3 Gekiso COMBO. With snapshot 76 on that member, the 8.842-second and 9.473-second cumulative inputs can coexist with the split. A maximum-growth five-member replay gains a further 13,384 total score from those two early inputs. A lineup with member 53's 25-COMBO trigger can instead gain 5 COMBO and 33,401 score by splitting the 9.789-second chord. Other lineups on the same chart can have no opening or ending benefit; the guide follows the selected lineup and order.

## Original-client paths

The ordinary cumulative scorer separates judgement delivery from the score ledger. `play.frameRate` selects 30, 60, 90 or 120 evenly spaced updates per second, with 60 as the default. Nominal scoring uses music time 0 for the first update. Timeline requests retain the winning origin and verified schedule during the same complete best-score proof, then reconstruct and replay its concrete input program. Equivalent input times are moved toward chart time while preserving the selector's complete observable input class. `planBaseScore` and `frameOriginMs` identify that plan's baseline and render origin; `score` remains the origin-zero nominal score. Concrete input reconstruction runs only for timeline requests, and ordinary searches retain no extra plan. Best/worst scoring covers every distinct render-grid origin: 100 integer-millisecond grids at 30 or 90 Hz, 50 at 60 Hz and 25 at 120 Hz. Integer timestamp observations repeat after `1000 / gcd(1000, Hz)` whole-millisecond translations, which also cover the fractional origins between those translations. Each order retains its own extremum across that complete set. Relaxed per-origin input bounds prune origins before whole-frame replay; geometry, phase-independent ordinary commands and integer score prefixes are shared.

The original `FrameRateHelper.ToFrameRateValue` (`0x6653030`) maps the four setting modes to these rates. `LiveManager.OnUpdate` (`0x5ad24c4`) forwards `AppTimeManager.GetGameDeltaTime` into the live entry point on each update; the music clock supplies judgement time.

## Score ledger

The original 1.1.0 Android ARM64 client records note score commands at the note's `MusicScorePosition.TimeMs`. `LiveScoreController.AddNoteScore` (`0x55b1030`) creates that command through `LiveNoteScoreCommand.Create` (`0x55abcf8`).

`LiveScoreCalculator.ExecuteCommand` (`0x55af92c`) merges factor and score commands by their timestamps. Factors precede equal-time scores. It asks `IComboGetter.GetTimingCombo` for the combo at the score command's timestamp before calculating that note. Earlier ledger buckets can be undone and recomputed when commands arrive later.

`ScoreCalculationUtility.GetFrame` (`0x55ac854`) returns `ceil(f32(timeMs) / 40)`. Those buckets index the ledger and its recomputation; command ordering inside each bucket still uses the timestamps.

## Cumulative activation and expiry

`LiveSkillExecuteTrigger.Update` (`0x55e8ac4`) preserves the member skill event's timestamp. The snapshot condition `SameMemberLiveSkillActivated` observes that member activation during the render update, so its own `ExecuteTimeMs` is the delivery frame. `SkillEffectUpdater.UpdateStay` (`0x55eb374`) starts the snapshot counter in that frame; its duration ends relative to that actual activation.

`NoteCumulativeScoreUpApplier.Update` (`0x55d6720`) handles three states:

| State | Factor command time |
| --- | --- |
| Execute frame, 2 | `ExecuteTimeMs` |
| Executing, 3 | Current `SkillFrameResult.TimeMs` |
| End frame, 4 | `FinishTimeMs`; removes the existing factor |

For ordinary expiry, `SkillEffectUpdater.UpdateExecuting` (`0x55eb68c`) detects `durationMs + extendedMs < elapsedMs` and records `FinishTimeMs = ExecuteTimeMs + ceil(durationMs + extendedMs)`. At exact equality, the executing state can still update the counter; the next update removes its factor at the recorded finish timestamp.

Direct execution of the original function with `ExecuteTimeMs = 1001` and a five-second duration leaves state 3 at time 6001. An update at 6016 changes it to state 4 with `FinishTimeMs = 6001`.

## Reachable schedules in the engine

Flick reservations are the input state carried between updates. The engine caches independent flick intervals and checks other judgement frames separately. Spatial candidates include exterior cells beyond widened hit areas. Input words share their observable selection state and complete finite input languages. Frames without flick judgements factor flick reservations from Enter inputs. Every retained outcome is checked by the whole-frame selector.

Timing search shares immutable frame domains and propagates watched conflicts. AP origins with identical score-ledger positions and ordinary-command interleavings share their exact relaxed score vectors; input feasibility remains separate for every origin. Saturated counters stop producing new increments, and input tie resolution only reevaluates notes that can still affect a counter. Whole-frame replay indexes eligible notes by delivery interval instead of rescanning the whole component at every update. Late Perfect flicks that require a saved input first check the preceding update. Failed flick components also check two-update windows for smaller certified conflicts. A single-counter AP fallback advances legal frame states together with the original binary32 factor ledger. A relaxed-window optimum requires a full input certificate; a complete frame search retains its actual touches for replay. Legacy fixed-step helpers use `guideAvailable: false` for an unavailable early-input plan. Ordinary timeline requests return a complete optimal witness or fail the request.

## Artifact identity

These addresses refer to original `libil2cpp.so` SHA-256 `119a19de9dfae037e75b4443769247ac38df4f1e60e61031363aa1227be48d4e`. The native execution checks restore the original client's readonly constants as well as its executable instructions.

## WASM host clock

`env.haneoka_now_ms` stays synchronous. Hosts may opt into cooperative polling with `haneoka_cooperative_clock(1)`; a null pointer passed to `env.haneoka_progress` then requests a yield. Other progress pointers remain JSON strings. Hosts that never enable this export keep the existing imports and synchronous behavior. The browser wraps progress in JSPI and uses `WebAssembly.promising` for calls because even ordinary searches publish progress; the high-frequency clock import itself needs no JSPI wrapper.
