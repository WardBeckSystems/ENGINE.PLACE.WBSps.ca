// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The proof that a warm pass of the STAGE allocates nothing, frees nothing and opens no file, and what comes one look of
//! the opener thread later (WardBeckSystems/WBSps.ca-Site-building-tools#64). The looks run between the passes, not
//! counted.

use super::recording_tests::{source_name, Studio};
use crate::{stage, tests::POSITIONS_LOCK};
use serde_json::json;
use wbs_pass_proof::{watch, Counting, Found};
use wbs_rackio::block_loop::BlockWorker;
use wbs_rackio::lock;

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
    let _one = lock(&POSITIONS_LOCK);
    let mut studio = Studio::new();
    check(&mut studio, 100, "with an empty stage");
    for number in 1..=16 {
        studio.post(json!({"n": number, "flow": source_name(number % 4)}));
    }
    studio.run(10);
    check(&mut studio, 100, "with sixteen positions");
    crate::post(json!({"n": 3, "x": -1.0, "level_db": -20.0}).as_object().unwrap()).unwrap();
    check(&mut studio, 20, "while a position moves");
    crate::post(json!({"n": 5, "flow": source_name(0)}).as_object().unwrap()).unwrap();
    check(&mut studio, 20, "while a source changes");
}

/// A master that gets another FORMAT goes on at its old width until the opener thread made the new flow, and the other
/// masters have no gap.
#[test]
fn another_format_leaves_no_gap_in_the_others() {
    let _one = lock(&POSITIONS_LOCK);
    let mut studio = Studio::new();
    studio.post(json!({"n": 1, "flow": source_name(0)}));
    studio.run(20);
    let outputs = || lock(stage()).masters.iter().map(|master| master.out.clone().unwrap()).map(|out| (out.write_sequence(), out.channel_count)).collect::<Vec<_>>();
    crate::post(json!({"master": 1, "format": "5.1"}).as_object().unwrap()).unwrap();
    let before = outputs();
    for _pass in 0..14 {
        studio.feed();
        studio.mixer.pass();
    }
    let after = outputs();
    assert_eq!(after[0].1, 2, "the old width goes on");
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(after.0, before.0 + 12, "a block for each pass with frames");
    }
    studio.look();
    studio.run(2);
    assert_eq!(outputs()[0].1, 6);
}

/// A source that its writer makes again comes back after the next look, and the masters have no gap.
#[test]
fn a_source_that_is_made_again_comes_back() {
    let _one = lock(&POSITIONS_LOCK);
    let mut studio = Studio::new();
    studio.post(json!({"n": 1, "flow": source_name(0)}));
    studio.post(json!({"n": 2, "flow": source_name(1)}));
    studio.run(20);
    studio.make_again(1, 4);
    let head = || lock(stage()).masters[0].out.as_ref().unwrap().write_head();
    let before = head();
    for _pass in 0..7 {
        studio.feed();
        studio.mixer.pass();
    }
    assert!(studio.mixer.inputs[1].reader.is_none());
    assert_eq!(head(), before + 7 * 240);
    studio.look();
    studio.run(2);
    assert!(studio.mixer.inputs[1].reader.is_some());
}

/// The text of a missing source goes when the position gets another one.
#[test]
fn a_problem_ends_with_its_flow() {
    let _one = lock(&POSITIONS_LOCK);
    let mut studio = Studio::new();
    studio.post(json!({"n": 2, "flow": "not-there"}));
    assert_eq!(crate::status()["error"], "POSITION 2: not-there not found");
    studio.post(json!({"n": 2, "flow": ""}));
    assert_eq!(crate::status()["error"], "");
}
