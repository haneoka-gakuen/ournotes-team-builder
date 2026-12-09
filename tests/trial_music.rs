//! The native scorer must not depend on the browser to send the trial attribute.
use haneoka_team_engine::{master, power};
use serde_json::json;

#[test]
fn trial_music_attribute_is_scoped_to_its_event_and_not_a_ranked_track() {
    let data = master::compile(&json!({
        "songs": {
            "10": {"musicId": 10, "musicType": 3},
            "11": {"musicId": 11, "musicType": 4}
        },
        "challengeMusicTable": {"rows": [
            {"id": 1, "eventId": 7, "liveMusicId": 10, "musicType": 1}
        ]},
        "trialMusic": [
            {"id": 1, "eventId": 8, "liveMusicId": 10, "musicType": 2},
            {"id": 2, "eventId": 8, "liveMusicId": 11, "musicType": 0},
            {"id": 3, "eventId": 9, "liveMusicId": 10, "musicType": 5}
        ]
    }))
    .unwrap();

    assert_eq!(power::music_view(&data, 10, Some(8)).unwrap().music_type, 2);
    assert_eq!(power::music_view(&data, 10, Some(7)).unwrap().music_type, 1);
    assert_eq!(power::music_view(&data, 10, Some(9)).unwrap().music_type, 5);
    assert_eq!(power::music_view(&data, 10, None).unwrap().music_type, 3);
    assert_eq!(power::music_view(&data, 11, Some(8)).unwrap().music_type, 4);
    assert_eq!(data.challenge_music.len(), 1);
    assert_eq!(data.challenge_music[0].event_id, 7);
}
