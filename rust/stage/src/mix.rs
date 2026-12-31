// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The STAGE's worker thread: it reads the sixteen positions, pans them and writes the three M477 mixes.
//!
//! Why a separate file: the audio path is a different job from the API (Application Programming Interface) and the state (lib.rs). Only lib.rs uses
//! this file (`start` spawns `worker`). The sums of a block are render.rs (`pan_into`, `master_into`).
//!
//! The opener thread (wbs_rackio opener.rs, clerk.rs) opens and closes the inputs and makes the outputs, and each buffer
//! stays from pass to pass, so that a pass opens no file and allocates nothing
//! (WardBeckSystems/WBSps.ca-Site-building-tools#64; allocation_tests.rs is the proof).

use super::{level_gain, lock, master_into, pan_into, ramp_step, stage, POSITIONS, REVISION};
use crate::clerk::StageClerk;
use crate::pan::WIDEST;
use std::time::{Duration, Instant};
use wbs_rackio::block_loop::{self, BlockWorker, Seen};
use wbs_rackio::lead::Lead;
use wbs_rackio::opener::Opener;
use wbs_rackio::pace::{loud64, Pace, MIXER_REST};
use wbs_rackio::{hold_peak, Buffers, HeldReader, HOUSE_RATE, MAXIMUM_BLOCK};

/// The sample rate of the stage, in hertz.
pub(crate) const RATE: u32 = 48000;

/// One position's receiver. The opener has the name of its flow.
struct Input {
    reader: Option<HeldReader>,
    /// The opener thread opens the flow now.
    is_waiting: bool,
    /// The mono block of the pass.
    mono: Buffers<f64>,
    /// The block counts: a flow is open, or about to be.
    has_block: bool,
}

impl Input {
    fn new(reader: Option<HeldReader>) -> Input {
        Input { reader, is_waiting: false, mono: Buffers::new(1), has_block: false }
    }

    /// Gives the number of samples ready to read (at most MAXIMUM_BLOCK), or None with no flow. A flow that opens now
    /// counts as an open one with no samples, so that it stays the clock.
    fn available(&mut self) -> Option<usize> {
        match &mut self.reader {
            Some(reader) => Some(reader.available().unwrap_or(0)),
            None => self.is_waiting.then_some(0),
        }
    }

    /// Reads `frame_count` samples and sums all channels to mono. Why: a position is one point on the stage.
    fn take_mono(&mut self, frame_count: usize) {
        let mono = &mut self.mono.silent(1, frame_count)[0];
        self.has_block = self.is_waiting;
        // Why the check first: a read of a flow that its writer made again would make its old files again.
        let Some(reader) = self.reader.as_mut().filter(|reader| !reader.is_let_go()) else { return };
        self.has_block = true;
        let ready = reader.available().unwrap_or(0).min(frame_count);
        let channels = reader.read(ready, ready);
        let share = 1.0 / channels.len().max(1) as f64;
        for channel in channels {
            for (mixed, sample) in mono.iter_mut().zip(channel) {
                *mixed += f64::from(*sample) * share;
            }
        }
    }

    /// Gives the block of the last `take_mono` (None: no flow).
    fn block(&self) -> Option<&[f64]> {
        self.has_block.then(|| self.mono.first(1)[0].as_slice())
    }
}

/// Gives the frames to mix now (0: wait): an input that gives frames in real time is the clock, else the wall clock
/// (wbs_rackio lead.rs).
///
/// Why: the first open input was the clock. When it was fed by the stage's own output, the mixer waited for itself for good
/// (Ward-Beck-Audio-Tap#52).
fn frames(inputs: &mut [Input], lead: &mut Lead, now: Instant) -> usize {
    let mut available = [None; POSITIONS];
    available.iter_mut().zip(inputs.iter_mut()).for_each(|(frame_count, input)| *frame_count = input.available());
    let was = lead.at();
    let frame_count = lead.frames(&available, MAXIMUM_BLOCK, now);
    if let Some(input_index) = lead.at().filter(|_| lead.at() != was) {
        if let Some(reader) = &mut inputs[input_index].reader {
            reader.keep(frame_count);
        }
    }
    frame_count
}

/// What the stage's worker thread keeps from one pass to the next.
///
/// Why: `pass` (wbs_rackio `BlockWorker`) does one block and comes back, so a test can drive the mix one pass at a time.
struct Mixer {
    seen_revision: Seen,
    inputs: Vec<Input>,
    /// The thread that opens and closes the inputs, and makes the outputs.
    opener: Opener,
    /// The monotonic clock. A test gives its own.
    now: fn() -> Instant,
    lead: Lead,
    /// The pace: 2 milliseconds (5 milliseconds on the wall clock) while sound comes in or goes out, 20 milliseconds
    /// once all was silent for 4 seconds
    /// (Ward-Beck-Audio-Tap#38). Why: with nothing routed the stage mixed silence 200 times a second.
    pace: Pace,
    step: f64,
    /// The mix of one master, before it is written.
    mix: Buffers<f64>,
}

impl Mixer {
    /// Makes the worker with no receiver open yet.
    fn new(now: fn() -> Instant, opener: Opener) -> Mixer {
        Mixer {
            seen_revision: Seen::new(),
            inputs: (0..POSITIONS).map(|_| Input::new(None)).collect(),
            opener,
            now,
            lead: Lead::new(RATE, now()),
            pace: Pace::new(now(), Duration::from_millis(2), MIXER_REST),
            step: ramp_step(RATE),
            mix: Buffers::new(WIDEST),
        }
    }

    /// After a change by the user (a new revision): wants the flows that the positions have now.
    fn follow_settings(&mut self, now: Instant) {
        if !self.seen_revision.changed(&REVISION) {
            return;
        }
        self.pace.wake(now); // a change by the user runs at the short pace at once
        let stage = lock(stage());
        for (place, (input, position)) in self.inputs.iter_mut().zip(&stage.positions).enumerate() {
            if self.opener.source(place) != position.flow {
                if let Some(reader) = input.reader.take() {
                    self.opener.give_back(reader);
                }
                self.opener.want(place, &position.flow, now);
            }
        }
    }

    /// Mixes the three masters from the blocks of the positions, sets the meters and writes the outputs, under one lock:
    /// the opener thread takes an output out under it before it closes it (clerk.rs). A master whose FORMAT changed goes on
    /// at its old width until the new output is there. Gives true when an output has sound.
    fn mix_masters(&mut self) -> bool {
        let Mixer { inputs, mix, step, .. } = self;
        let mut stage = lock(stage());
        let stage = &mut *stage;
        for (position, input) in stage.positions.iter_mut().zip(inputs.iter()) {
            match input.block() {
                Some(block) => {
                    position.peak.resize(1, 0.0);
                    hold_peak(&mut position.peak[0], block.iter().map(|sample| *sample as f32), block.len(), HOUSE_RATE);
                }
                None => position.peak.clear(),
            }
        }
        let frame_count = inputs[0].mono.first(1)[0].len();
        let mut heard = false;
        for (master_index, master) in stage.masters.iter_mut().enumerate() {
            let Some(out) = &master.out else { continue };
            let width = out.channel_count;
            let mix = mix.silent(width, frame_count);
            for (position, input) in stage.positions.iter_mut().zip(inputs.iter()) {
                if let Some(block) = input.block() {
                    pan_into(block, &position.target(width), &mut position.gains[master_index], *step, mix);
                }
            }
            master_into(mix, level_gain(master.master_decibels), &mut master.gain, *step);
            master.peak.resize(width, 0.0);
            for (held_peak, channel) in master.peak.iter_mut().zip(mix.iter()) {
                hold_peak(held_peak, channel.iter().map(|sample| *sample as f32), frame_count, HOUSE_RATE);
            }
            wbs_mxl::write_planar(out, mix);
            heard |= loud64(mix);
        }
        heard
    }

    /// Asks for the outputs that are missing, or that have another width than their FORMAT.
    fn want_outputs(&mut self) {
        if !lock(stage()).masters.iter().all(super::Master::has_its_output) {
            self.opener.ask();
        }
    }
}

impl BlockWorker for Mixer {
    /// Follows the settings, gives back the inputs that are gone and takes those that were opened.
    fn rewire(&mut self) {
        let now = (self.now)();
        self.follow_settings(now);
        self.want_outputs();
        let Mixer { inputs, opener, .. } = self;
        for (place, input) in inputs.iter_mut().enumerate() {
            if let Some(gone) = input.reader.take_if(|reader| reader.is_let_go()) {
                opener.again(place, gone, now);
            }
        }
        opener.meet(|place, reader| inputs[place].reader.replace(reader));
        for (place, input) in inputs.iter_mut().enumerate() {
            input.is_waiting = input.reader.is_none() && opener.is_waiting(place, now);
        }
    }

    /// Mixes the block that is due and writes the masters. Gives the time to wait before the next pass.
    fn mix_block(&mut self) -> Duration {
        let now = (self.now)();
        let frame_count = frames(&mut self.inputs, &mut self.lead, now);
        if frame_count == 0 {
            return if self.pace.resting(now) { MIXER_REST } else { block_loop::WAIT_FOR_A_BLOCK };
        }
        // Before the lock of the stage: a read waits while the Tap sleeps.
        self.inputs.iter_mut().for_each(|input| input.take_mono(frame_count));
        let is_heard = self.inputs.iter().any(|input| loud64(input.mono.first(1)));
        let is_loud = self.mix_masters();
        // On the wall clock (no input runs) a pass each 5 milliseconds is enough.
        // Sound in or out keeps the short pace; at rest one pass each 20 milliseconds.
        let wait = self.pace.after(is_heard || is_loud, (self.now)());
        if wait == MIXER_REST || self.lead.at().is_some() { wait } else { Duration::from_millis(5) }
    }
}

/// Runs the stage for ever on this thread, in the loop that the audio workers share (wbs_rackio `block_loop`): it takes
/// the receivers that were opened, reads each block, pans it, and writes the three mixes.
///
/// Why: the stage is one thread, so that all positions and all masters use the same clock. Gains move on a 10 millisecond
/// ramp, so that a position that the user drags makes no click.
pub(super) fn worker() {
    let opener = Opener::start("stage-open", POSITIONS, StageClerk::default());
    block_loop::run(move || Mixer::new(Instant::now, opener), None);
}

/// The recorded blocks of a run.
#[cfg(test)]
#[path = "recording_tests.rs"]
mod recording_tests;

/// The proof that a warm pass allocates nothing and opens no file, and what comes later.
#[cfg(test)]
#[path = "allocation_tests.rs"]
mod allocation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels_of;
    use std::sync::Arc;
    use wbs_mxl::{engine, MxlFlow};
    use wbs_rackio::Reader;

    /// Does a pass, a look of the opener thread and a pass, until what was wanted is there.
    fn settle(mixer: &mut Mixer, clerk: &mut StageClerk) {
        for _look in 0..2 {
            mixer.pass();
            mixer.opener.desk().look(Instant::now(), clerk);
        }
        mixer.pass();
    }

    /// The first input is fed by the output of the mixer itself: the output runs on, in real time, with and
    /// without another input (Ward-Beck-Audio-Tap#52).
    #[test]
    fn an_input_fed_by_its_own_output_does_not_stop_the_mixer() {
        let folder = std::env::temp_dir().join(format!("wbs-stage-loop-{}", std::process::id()));
        let flow = |id: &str| {
            let made = Arc::new(MxlFlow::new(&folder.to_string_lossy(), "dom", id, id, 48000, 1, 480_000, 256, "rack"));
            made.set_clock_locked(false);
            made.birth();
            made
        };
        let (out, source) = (flow("out"), flow("src"));
        let mut inputs: Vec<Input> = [&out, &source].iter().map(|made| Input::new(HeldReader::new(Reader::Own((*made).clone())))).collect();
        let started = Instant::now();
        let mut lead = Lead::new(48000, started);
        let mut all = 0;
        // 5 seconds in steps of 5 milliseconds; the other input comes after the first second.
        for step in 1..=1000u64 {
            if step > 200 {
                wbs_mxl::write_planar(&source, &[vec![0.5; 240]]);
            }
            let frame_count = frames(&mut inputs, &mut lead, started + Duration::from_millis(5 * step));
            for input in inputs.iter_mut() {
                input.take_mono(frame_count);
            }
            if frame_count > 0 {
                wbs_mxl::write_planar(&out, &[vec![0.0; frame_count]]);
            }
            all += frame_count;
        }
        let _ = std::fs::remove_dir_all(&folder);
        assert!(all.abs_diff(5 * 48000) < 12_000, "{all} frames in 5 s");
    }

    /// One pass of the worker, with no thread: a position with a constant 0.5 comes out on MASTER 1 at its pan, on the
    /// 10 millisecond ramp of the position's gain and of the MASTER LEVEL, sample by sample.
    #[test]
    fn one_pass_pans_a_position_into_a_master_on_the_ramp() {
        let _one = crate::tests::POSITIONS_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The rings of a test are in a folder of its own (wbs_log::test_folder), not in one that two programs share.
        std::env::remove_var("WBS_SHM_BASE");
        let home = engine();
        let source = Arc::new(MxlFlow::new(&home.shared_memory_base_folder(), &home.domain_id(), "stage-pass-input", "stage-pass-input", RATE, 1, 480_000, 256, "rack"));
        source.set_clock_locked(false);
        source.birth();
        wbs_mxl::register_flow(source.clone());
        {
            let mut state = lock(stage());
            state.positions.iter_mut().for_each(|position| position.flow.clear());
            state.positions[0].flow = source.flow_id.clone();
        }
        let mut mixer = Mixer::new(Instant::now, Opener::new(POSITIONS));
        settle(&mut mixer, &mut StageClerk::default()); // opens the receiver and makes the outputs
        // The gains and the clock start from here.
        let target = {
            let mut state = lock(stage());
            state.positions.iter_mut().for_each(|position| position.gains = Default::default());
            state.masters.iter_mut().for_each(|master| master.gain = 0.0);
            let width = channels_of(&state.masters[0].format);
            state.positions[0].target(width)[..width].to_vec()
        };
        // The output gets its ring before the block that the test reads, as a reader's want would give it one.
        let out = lock(stage()).masters[0].out.clone().expect("MASTER 1 has its flow");
        out.set_clock_locked(false);
        out.birth();
        let reader = Reader::open(&out.flow_id).expect("MASTER 1 is registered");
        mixer.lead = Lead::new(RATE, Instant::now());
        std::thread::sleep(Duration::from_millis(40));
        wbs_mxl::write_planar(&source, &[vec![0.5; 480]]);
        mixer.pass();
        let head = reader.head().expect("MASTER 1 was written");
        let written = reader.read((head + reader.ring_length() - 480) % reader.ring_length(), 480);
        assert_eq!(written.len(), target.len());
        assert!(target.iter().any(|gain| *gain > 0.1), "the position is heard");
        for (channel, target_gain) in written.iter().zip(&target) {
            for (sample_index, sample) in channel.iter().enumerate() {
                let ramp = 1.0 - (1.0 - ramp_step(RATE)).powi(sample_index as i32 + 1);
                let expected = 0.5 * target_gain * ramp * ramp;
                assert!((f64::from(*sample) - expected).abs() < 1e-6, "sample {sample_index}: {sample} for {expected}");
            }
        }
    }
}
