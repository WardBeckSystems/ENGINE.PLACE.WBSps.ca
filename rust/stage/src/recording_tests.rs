// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The blocks of the STAGE in a run that is the same each time, with noise in its positions: each sample of the three
//! masters, its place and the state, compared with `tests/golden/recorded-blocks.json`
//! (WardBeckSystems/WBSps.ca-Site-building-tools#64).
//!
//! The test gives the clock (wbs-pass-proof `TestClock`). A meant change of the sound: `WBS_GOLDEN_BLESS=1 cargo test -p
//! wbs-stage recorded`, then commit the file. The whole recording: `WBS_RECORD_FILE=<file>`.

use super::{Mixer, StageClerk};
use crate::{stage, Position, DEFAULT_FORMATS, POSITIONS};
use serde_json::{json, Map, Value};
use std::time::Duration;
use wbs_pass_proof::{Noise, Recording, TestClock};
use wbs_rackio::block_loop::BlockWorker;
use wbs_rackio::lock;
use wbs_rackio::opener::Opener;

/// The time between two passes, and its frames at 48 kHz.
const STEP: Duration = Duration::from_millis(5);
const STEP_FRAMES: usize = 240;
/// The width of each source of the test, by its number.
const WIDTHS: [usize; 4] = [1, 2, 6, 2];

/// Gives the name of source `source_index`.
pub(super) fn source_name(source_index: usize) -> String {
    format!("test-stage-source-{}", source_index + 1)
}

/// The stage with its sources, driven by the test.
pub(super) struct Studio {
    pub(super) mixer: Mixer,
    clerk: StageClerk,
    sources: Vec<Noise>,
    pub(super) recording: Recording,
    pass: usize,
}

impl Studio {
    /// Makes the stage as new.
    pub(super) fn new() -> Studio {
        {
            let mut stage = lock(stage());
            stage.positions = (0..POSITIONS).map(Position::new).collect();
            for (master, format) in stage.masters.iter_mut().zip(DEFAULT_FORMATS) {
                (master.format, master.master_decibels, master.gain) = (format.into(), 0.0, 0.0);
                master.peak.clear();
                if let Some(flow) = master.out.take() {
                    wbs_mxl::unregister_flow(&flow.flow_id);
                    flow.close();
                }
            }
        }
        TestClock::start_again();
        let mut sources: Vec<Noise> = WIDTHS.iter().enumerate().map(|(source_index, width)| Noise::new(&source_name(source_index), *width, 0.3)).collect();
        sources.iter_mut().for_each(|source| source.write(STEP_FRAMES)); // their places are the clock's
        let mut studio = Studio { mixer: Mixer::new(TestClock::now, Opener::new(POSITIONS)), clerk: StageClerk::default(), sources, recording: Recording::new("wbs-stage-mix"), pass: 0 };
        studio.settle();
        studio
    }

    /// Sends one request, and lets the worker take it while the clock stands still.
    pub(super) fn post(&mut self, request: Value) {
        crate::post(request.as_object().expect("an object")).expect("a good request");
        self.settle();
    }

    pub(super) fn settle(&mut self) {
        for _look in 0..3 {
            self.mixer.pass();
            self.look();
            self.recording.follow();
        }
        self.mixer.pass();
        self.recording.take();
    }

    /// Does one look of the opener thread. Why: the test has no thread, so that each run is the same.
    pub(super) fn look(&mut self) {
        self.mixer.opener.desk().look(TestClock::now(), &mut self.clerk);
    }

    /// Moves the clock one step on, and writes each source.
    pub(super) fn feed(&mut self) {
        TestClock::advance(STEP);
        self.pass += 1;
        for (source_index, source) in self.sources.iter_mut().enumerate() {
            // Each source rests one pass in seven, another one each time, and gives its frames on the next.
            match (self.pass + source_index) % 7 {
                0 => {}
                1 => source.write(2 * STEP_FRAMES),
                _ => source.write(STEP_FRAMES),
            }
        }
    }

    /// Does `passes` recorded passes.
    pub(super) fn run(&mut self, passes: usize) {
        for _pass in 0..passes {
            self.feed();
            self.mixer.pass();
            self.look();
            self.recording.take();
        }
    }

    /// Makes source `source_index` again, with `channels` channels, as its writer does.
    pub(super) fn make_again(&mut self, source_index: usize, channels: usize) {
        let before = std::mem::replace(&mut self.sources[source_index], Noise::new(&source_name(source_index), channels, 0.2));
        before.flow.close();
        self.sources[source_index].write(STEP_FRAMES);
    }

    /// Gives the digest of the outputs until now, and GET /api/stage as text.
    fn result(&self) -> Value {
        json!({"flows": self.recording.digests(), "status": crate::status().to_string()})
    }
}

#[test]
fn the_recorded_blocks_are_the_same() {
    let _one = lock(&crate::tests::POSITIONS_LOCK);
    let mut results = Map::new();
    let mut studio = Studio::new();
    studio.run(40); // nothing on the stage: silence at the pace of the clock
    studio.post(json!({"n": 1, "flow": source_name(0)}));
    studio.post(json!({"n": 4, "flow": source_name(1), "level_db": -6.0}));
    studio.post(json!({"n": 12, "flow": source_name(2), "x": 0.4, "y": 0.1}));
    studio.post(json!({"n": 13, "flow": "not-there"}));
    studio.run(150);
    results.insert("three positions".into(), studio.result());

    // Moves, levels and keys, each on its ramp.
    studio.post(json!({"n": 1, "x": 1.0, "y": 0.3}));
    studio.post(json!({"n": 4, "level_db": 6.0}));
    studio.run(20);
    studio.post(json!({"n": 12, "on": false}));
    studio.post(json!({"master": 2, "master_db": -12.0}));
    studio.run(60);
    results.insert("moved".into(), studio.result());

    // Another source on a position, and another FORMAT on a master.
    studio.post(json!({"n": 13, "flow": ""}));
    studio.post(json!({"n": 4, "flow": source_name(3)}));
    studio.post(json!({"n": 12, "on": true}));
    studio.post(json!({"master": 1, "format": "5.1"}));
    studio.post(json!({"master": 2, "format": "2.0"}));
    studio.run(100);
    results.insert("other formats".into(), studio.result());

    for number in [1, 4, 12] {
        studio.post(json!({"n": number, "flow": ""}));
    }
    studio.run(1000); // past the tail, into the rest
    results.insert("empty".into(), studio.result());

    studio.recording.write_file();
    let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/recorded-blocks.json");
    Recording::check(&golden, &Value::Object(results));
}
