// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The blocks of three places in a run that is the same each time, with noise in their positions and zones: each sample of
//! the mix and of each zone, its place and the state, compared with `tests/golden/recorded-blocks.json`
//! (WardBeckSystems/WBSps.ca-Site-building-tools#64).
//!
//! The places: the STUDIO (a room), the STADIUM (heard late) and SPORTS (a picked field: late, with the hall or no room).
//! The test gives the clock (wbs-pass-proof `TestClock`). A meant change of the sound: `WBS_GOLDEN_BLESS=1 cargo test -p
//! wbs-venues recorded`, then commit the file. The whole recording: `WBS_RECORD_FILE=<file>`.

use super::{Mixer, VenueClerk, Watches};
use crate::inputs::{Inputs, PLACES};
use crate::{lock, venue_index, Venue, REV};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use wbs_pass_proof::{Noise, Recording, TestClock};
use wbs_rackio::block_loop::BlockWorker;
use wbs_rackio::opener::Opener;

/// The time between two passes, and its frames at 48 kHz.
const STEP: Duration = Duration::from_millis(5);
const STEP_FRAMES: usize = 240;
/// The width of each source of the test, by its number.
const WIDTHS: [usize; 4] = [1, 2, 6, 2];

/// One test at a time: they share the clock and the sources.
pub(crate) static ONE_STUDIO: Mutex<()> = Mutex::new(());
static RETIRED: AtomicBool = AtomicBool::new(false);

/// Gives the name of source `source_index`.
pub(super) fn source_name(source_index: usize) -> String {
    format!("test-venue-source-{}", source_index + 1)
}

/// One place with its sources, driven by the test.
pub(super) struct Studio {
    pub(super) venue: Venue,
    pub(super) mixer: Mixer<'static>,
    clerk: VenueClerk,
    sources: Vec<Noise>,
    pub(super) recording: Recording,
    pass: usize,
}

impl Studio {
    /// Makes a worker of `venue`, a place that no other test uses at the same time.
    pub(super) fn new(venue: Venue) -> Studio {
        crate::clerk::make_outputs(venue);
        TestClock::start_again();
        let mut sources: Vec<Noise> = WIDTHS.iter().enumerate().map(|(source_index, width)| Noise::new(&source_name(source_index), *width, 0.3)).collect();
        sources.iter_mut().for_each(|source| source.write(STEP_FRAMES)); // their places are the clock's
        let watches = Watches::default();
        let mut studio = Studio {
            venue,
            mixer: Mixer::new(venue, &RETIRED, TestClock::now, Inputs::new(Opener::new(PLACES), watches.clone())),
            clerk: VenueClerk::new(venue, watches),
            sources,
            recording: Recording::new(&format!("wbs-{}-", venue.key())),
            pass: 0,
        };
        studio.recording.follow();
        studio.settle();
        studio
    }

    /// Applies one request, as POST does.
    pub(super) fn set(&mut self, request: Value) {
        let request = request.as_object().expect("an object");
        if request.contains_key("zone") || request.contains_key("zone_add") || request.contains_key("zone_remove") {
            crate::post_zone(self.venue, request).expect("a good request");
        } else {
            crate::post(self.venue, request).expect("a good request");
        }
    }

    /// Applies one request, and lets the worker take it while the clock stands still.
    pub(super) fn post(&mut self, request: Value) {
        self.set(request);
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
        self.mixer.inputs.opener.desk().look(TestClock::now(), &mut self.clerk);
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
            self.recording.follow();
        }
    }

    /// Makes source `source_index` again, with `channels` channels, as its writer does.
    pub(super) fn make_again(&mut self, source_index: usize, channels: usize) {
        let before = std::mem::replace(&mut self.sources[source_index], Noise::new(&source_name(source_index), channels, 0.2));
        before.flow.close();
        self.sources[source_index].write(STEP_FRAMES);
    }

    /// Gives the digest of the outputs until now, and GET /api/<place> as text.
    fn result(&self) -> Value {
        json!({"flows": self.recording.digests(), "status": crate::status(self.venue).to_string()})
    }
}

/// The run of one place. Gives its results.
fn run_place(venue: Venue, results: &mut Map<String, Value>) {
    if venue == Venue::Sports {
        let field = json!({"key": "links", "name": "Links", "half": [600, 300], "near": 10, "late": true});
        crate::pick(venue, &field).expect("a good field");
    }
    let mut studio = Studio::new(venue);
    let mut note = |studio: &Studio, when: &str| results.insert(format!("{} {when}", venue.key()), studio.result());
    studio.run(30); // nothing in the place: silence at the pace of the clock
    studio.post(json!({"n": 1, "flow": source_name(0)}));
    studio.post(json!({"n": 4, "flow": source_name(1), "level_db": -6.0}));
    studio.post(json!({"n": 12, "flow": format!("{}#3", source_name(2)), "x": 0.4, "y": 0.6}));
    studio.post(json!({"n": 13, "flow": "not-there"}));
    // Each kind of zone: the mix, a wide programme, one channel of it with a talkback, and one that follows the crowd.
    studio.post(json!({"zone": 1, "src": "mix", "lim_thld_db": -12.0}));
    if lock(crate::place(venue)).zones.len() + 3 <= crate::zones::MOST_ZONES {
        ["wide", "talk", "crowd"].iter().for_each(|name| studio.post(json!({"zone_add": name})));
    }
    let count = lock(crate::place(venue)).zones.len();
    studio.post(json!({"zone": count - 2, "src": source_name(2), "rms": true, "rms_thld_db": -30.0, "rms_win_s": 1.0}));
    studio.post(json!({"zone": count - 1, "src": format!("{}#2", source_name(2)), "tb_src": source_name(3), "level_db": -3.0}));
    studio.post(json!({"zone": count, "src": source_name(1), "amb": true, "amb_src": source_name(0), "mono": true}));
    studio.run(120);
    note(&studio, "started");

    // Moves, levels and keys, each on its ramp.
    studio.post(json!({"n": 1, "x": 0.9, "y": 0.3}));
    studio.post(json!({"n": 4, "level_db": 6.0}));
    studio.post(json!({"zone": count - 1, "talk": true}));
    studio.run(20);
    studio.post(json!({"n": 12, "on": false}));
    studio.post(json!({"zone": count, "dim": true, "mono": false}));
    studio.post(json!({"zone": count - 2, "mute": true}));
    studio.post(json!({"master": 1, "master_db": -12.0}));
    studio.run(60);
    note(&studio, "moved");

    // Other sources, and another FORMAT.
    studio.post(json!({"zone": count - 1, "talk": false, "src": source_name(1)}));
    studio.post(json!({"n": 13, "flow": ""}));
    studio.post(json!({"n": 4, "flow": source_name(3)}));
    studio.post(json!({"n": 12, "on": true}));
    studio.post(json!({"master": 1, "format": "4.0"}));
    studio.run(80);
    note(&studio, "other formats");

    if venue == Venue::Sports {
        studio.set(json!({"pick": {"key": "barn", "name": "Barn", "half": [36, 20], "room": [0.2, 0.5], "hall": true, "late": true}}));
        studio.run(60);
        studio.set(json!({"pick": {"key": "ring", "name": "Ring", "half": [8, 6], "room": [0.2, 0.5], "late": false}}));
        studio.run(60);
        note(&studio, "picked");
    }

    studio.post(json!({"zone_remove": count - 2}));
    studio.run(20);
    note(&studio, "one zone fewer");
    for number in [1, 4, 12] {
        studio.post(json!({"n": number, "flow": ""}));
    }
    for number in 1..count {
        studio.post(json!({"zone": number, "src": "", "tb_src": "", "amb_src": ""}));
    }
    studio.run(880); // past the tail, into the rest
    note(&studio, "empty");
    if venue == Venue::Sports {
        studio.recording.write_file();
    }
}

#[test]
fn the_recorded_blocks_are_the_same() {
    let _one = lock(&ONE_STUDIO);
    let mut results = Map::new();
    for venue in [Venue::Studio, Venue::Stadium, Venue::Sports] {
        // A worker that no one wakes in this test: the place counts as one that has it.
        crate::RUNNING[venue_index(venue)].store(true, Ordering::Release);
        assert_eq!(REV[venue_index(venue)].load(Ordering::Acquire), 0, "no other test uses this place");
        run_place(venue, &mut results);
    }
    let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/recorded-blocks.json");
    Recording::check(&golden, &Value::Object(results));
}
