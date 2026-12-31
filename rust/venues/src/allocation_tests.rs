// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The proof that a warm pass of a place allocates nothing, frees nothing and opens no file, and what comes one look of the
//! opener thread later (WardBeckSystems/WBSps.ca-Site-building-tools#64). The looks run between the passes, not counted.

use super::recording_tests::{source_name, Studio, ONE_STUDIO};
use crate::{lock, place, Venue};
use serde_json::json;
use wbs_pass_proof::{watch, Counting, Found};
use wbs_rackio::block_loop::BlockWorker;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Checks `passes` passes, each by itself.
fn check(studio: &mut Studio, passes: usize, when: &str) {
    for pass in 0..passes {
        studio.feed();
        let found = watch(|| {
            studio.mixer.pass();
        });
        assert_eq!(found, Found::NOTHING, "{when}, pass {pass}");
        studio.look();
    }
}

#[test]
fn a_warm_pass_allocates_nothing_and_opens_no_file() {
    let _one = lock(&ONE_STUDIO);
    for venue in [Venue::Hockey, Venue::Audience] {
        let mut studio = Studio::new(venue);
        check(&mut studio, 60, "with an empty place");
        for number in 1..=16 {
            studio.post(json!({"n": number, "flow": source_name(number % 4)}));
        }
        studio.post(json!({"zone": 1, "src": "mix"}));
        studio.post(json!({"zone_add": "wide"}));
        let count = lock(place(venue)).zones.len();
        studio.post(json!({"zone": count, "src": source_name(2), "tb_src": source_name(3), "amb_src": source_name(0), "amb": true, "rms": true, "mono": true}));
        studio.run(20);
        check(&mut studio, 100, "with sixteen positions and each part of a zone");
        studio.set(json!({"n": 3, "x": -1.0, "level_db": -20.0}));
        studio.set(json!({"zone": count, "talk": true, "mono": false}));
        check(&mut studio, 20, "while a position moves and a zone talks");
        studio.set(json!({"n": 5, "flow": source_name(0)}));
        studio.set(json!({"zone": count, "src": source_name(1)}));
        check(&mut studio, 20, "while the sources change");
        for number in 1..=16 {
            studio.post(json!({"n": number, "flow": ""}));
        }
        for number in 1..=count {
            studio.post(json!({"zone": number, "src": "", "tb_src": "", "amb_src": "", "talk": false}));
        }
        studio.run(880);
        check(&mut studio, 20, "at rest");
    }
}

/// A mix that gets another FORMAT goes on at its old width until the opener thread made the new flow, with no gap in it or
/// in the zones.
#[test]
fn another_format_leaves_no_gap() {
    let _one = lock(&ONE_STUDIO);
    let mut studio = Studio::new(Venue::Tennis);
    studio.post(json!({"n": 1, "flow": source_name(0)}));
    studio.run(20);
    let outputs = || {
        let state = lock(place(Venue::Tennis));
        let flows: Vec<_> = state.master.out.iter().chain(state.zones.iter().filter_map(|zone| zone.out.as_ref())).map(|out| (out.write_sequence(), out.channel_count)).collect();
        flows
    };
    studio.set(json!({"master": 1, "format": "2.0"}));
    let before = outputs();
    for _pass in 0..14 {
        studio.feed();
        studio.mixer.pass();
    }
    let after = outputs();
    assert_eq!(after[0].1, 6, "the old width goes on");
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(after.0, before.0 + 12, "a block for each pass with frames");
    }
    studio.look();
    studio.run(2);
    assert_eq!(outputs()[0].1, 2);
}

/// A source that its writer makes again, also with another width, comes back after the next look, and the mix has no gap.
#[test]
fn a_source_that_is_made_again_comes_back() {
    let _one = lock(&ONE_STUDIO);
    let mut studio = Studio::new(Venue::PingPong);
    studio.post(json!({"n": 1, "flow": source_name(0)}));
    studio.post(json!({"n": 2, "flow": source_name(1)}));
    studio.post(json!({"zone": 1, "src": source_name(1)}));
    studio.run(20);
    studio.make_again(1, 4);
    let head = || lock(place(Venue::PingPong)).master.out.as_ref().unwrap().write_head();
    let before = head();
    for _pass in 0..7 {
        studio.feed();
        studio.mixer.pass();
    }
    assert!(studio.mixer.inputs.all[1].reader.is_none());
    assert_eq!(head(), before + 7 * 240);
    for _look in 0..3 {
        studio.look();
        studio.run(1);
    }
    assert!(studio.mixer.inputs.all[1].reader.is_some());
    assert_eq!(crate::status(Venue::PingPong)["zones"][0]["channels"], 4, "the flow of the zone follows its programme");
}

/// The text of a missing source goes when the position gets another one.
#[test]
fn a_problem_ends_with_its_flow() {
    let _one = lock(&ONE_STUDIO);
    let mut studio = Studio::new(Venue::Audience);
    let count = lock(place(Venue::Audience)).zones.len();
    for number in 1..=count {
        studio.post(json!({"zone": number, "src": ""}));
    }
    studio.post(json!({"n": 2, "flow": "not-there"}));
    let error = || crate::status(Venue::Audience)["error"].as_str().unwrap().to_string();
    assert!(error().contains("POSITION 2: not-there not found"), "{}", error());
    studio.post(json!({"n": 2, "flow": ""}));
    assert!(!error().contains("POSITION"), "{}", error());
}
