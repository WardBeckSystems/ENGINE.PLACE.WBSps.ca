// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The worker thread of each place: it reads the positions, pans them, adds the room and the delay, writes the
//! place's mix, then writes each zone of the PA (Public Address) (through its limiter, limiter.rs).
//!
//! Why a separate file: the audio path is a different job from the API (Application Programming Interface) and the state (lib.rs). lib.rs uses
//! `worker` (in `wake`) and `split_source` (to check a POST). inputs.rs has the inputs.
//!
//! The opener thread of the place (wbs_rackio opener.rs, clerk.rs) opens and closes the inputs, makes the outputs and looks
//! whether a resting place is in use. Each buffer stays from pass to pass, so that a pass opens no file and allocates
//! nothing (WardBeckSystems/WBSps.ca-Site-building-tools#64; allocation_tests.rs is the proof).

use super::{venue_index, level_gain, lock, place, rest, retire, Position, LEVEL_RANGE, POSITIONS, REV};
use crate::clerk::{VenueClerk, Watches};
use crate::inputs::{frames, place_of, Inputs, PLACES, ZONE_INPUTS};
use crate::limiter::{as_single_precision, slices_of};
use crate::pan::{pan_on, WIDEST};
use crate::zones::MOST_ZONES;
use crate::{delay_seconds, distance_gain, pan, picked, room, zones, Venue};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wbs_rackio::block_loop::{self, BlockWorker};
use wbs_rackio::lead::Lead;
use wbs_rackio::opener::Opener;
use wbs_rackio::{peaks_of_double_samples, Buffers, MAXIMUM_CHANNELS};

/// The sample rate of the places, in hertz.
pub(crate) const RATE: u32 = 48000;
/// The time of the gain ramp, in seconds.
const RAMP_SECONDS: f64 = 0.01;
/// The time in which the delay of a position follows a move, in seconds. Why: a moved position must not click.
const GLIDE_SECONDS: f64 = 0.15;
/// The length of the delay line of a late place, in samples: the far end of the stadium, with a margin.
const LONGEST_DELAY: usize = (RATE as usize) / 4;
/// The length of the delay line of a picked place, in samples: as late as venue.rs LATEST_PICK_SECONDS lets it be.
const LONGEST_PICK_DELAY: usize = (RATE as f64 * crate::venue::LATEST_PICK_SECONDS) as usize + 64;
/// Below this a sample is silence (−100 dBFS).
const QUIET: f64 = 1e-5;
/// How long a place keeps mixing after its last sound or its last change, in seconds: the hall (about 2 s) and the
/// longest delay line (1 s) ring out, and the gain ramps settle.
///
/// Why: fifteen places mixed silence for ever (user, 2026-12-13: "venues are consuming so much cpu"). After the tail
/// a place rests: it writes silence and does no mixing until a sound or a change comes.
const TAIL_SECONDS: f64 = 4.0;
/// The pace of a resting place: one block each 80 milliseconds (under MAXIMUM_BLOCK, 100 milliseconds, so no input skips ahead).
const REST_WAKE: Duration = Duration::from_millis(80);
/// The wait for the next block of a clock whose commits cannot be watched.
const POLL: Duration = Duration::from_millis(5);

/// Tells if a block carries sound. Why: the rest of a place and the skip of a silent position.
pub(crate) fn loud(block: &[f64]) -> bool {
    block.iter().any(|sample| sample.abs() > QUIET)
}

/// Splits a source into the flow id and the channel: `flow#n` gives (flow, Some(n − 1)) for n from 1. Any other
/// text gives (text, None).
///
/// Why: a position can take one channel of a flow. TEST METERS puts one arpeggiator voice on each position (user,
/// 2026-12-10: "the channels all subscribe to the arpegiator").
pub(super) fn split_source(source: &str) -> (&str, Option<usize>) {
    match source.rsplit_once('#') {
        Some((flow, number_text)) => match number_text.parse::<usize>() {
            Ok(number) if number >= 1 => (flow, Some(number - 1)),
            _ => (source, None),
        },
        None => (source, None),
    }
}

/// Runs a zone's M417 over its programme `channels`, keyed by the sensing microphone `key`.
///
/// Why: the M417 (Plugin-Core) works in f32 planar, the zones in f64.
fn ambient(insert: &mut wbs_insert_dsp::InsertSlot, channels: &mut [Vec<f64>], key: &[f64], buffers: &mut Buffers<f32>, key_buffer: &mut Buffers<f32>) {
    let single_key = &mut key_buffer.silent(1, key.len())[0];
    single_key.iter_mut().zip(key).for_each(|(single, sample)| *single = *sample as f32);
    let single_precision = as_single_precision(channels, buffers);
    {
        let (mut slices, channel_count) = slices_of(single_precision);
        insert.dsp.process_keyed(RATE, &mut slices[..channel_count], &[single_key]);
    }
    for (channel, processed_channel) in channels.iter_mut().zip(single_precision.iter()) {
        for (sample, &processed) in channel.iter_mut().zip(processed_channel) {
            *sample = f64::from(processed);
        }
    }
}

/// Gives a position its delay line of `line_length` samples, when it has none of that length. Why: before the first pass,
/// because a pass allocates nothing.
fn make_line(position: &mut Position, line_length: usize) {
    if position.line.len() != line_length {
        position.line = vec![0.0; line_length];
        (position.write_index, position.late) = (0, None);
    }
}

/// Delays one block of a position in place: it writes the block into the delay line and reads it back `late` samples ago.
/// The delay glides to `target`.
///
/// Why: in a late place (the stadium, the open field), far sound comes later. The glide stops clicks when it moves.
fn delayed(position: &mut Position, block: &mut [f64], target: f64, glide: f64) {
    let size = position.line.len();
    if size < 2 {
        return; // The worker makes the line when it starts.
    }
    let mut late = position.late.unwrap_or(target);
    for sample in block {
        position.line[position.write_index] = *sample;
        late += (target - late) * glide;
        let late_now = late.clamp(0.0, (size - 2) as f64);
        let (whole, fraction) = (late_now.floor() as usize, late_now.fract());
        let newer = position.line[(position.write_index + size - whole) % size];
        let older = position.line[(position.write_index + size - whole - 1) % size];
        position.write_index = (position.write_index + 1) % size;
        *sample = newer + (older - newer) * fraction;
    }
    position.late = Some(late);
}

/// What the worker thread of one place keeps from one pass to the next.
///
/// Why: `pass` (wbs_rackio `BlockWorker`) does one block and comes back, so a test can drive the mix one pass at a time.
/// The waits for the next commit of the clock and for the wake of a resting place are inside `mix_block`, because they
/// end on an event and not after a time; the pass then gives a wait of zero.
struct Mixer<'retired> {
    venue: Venue,
    /// Set when the place is no longer in use and its worker ends.
    retired: &'retired AtomicBool,
    /// The revision (REV) that was taken last. Why not wbs_rackio `Seen`: `rest` needs the number itself.
    seen: u64,
    inputs: Inputs,
    /// The flow of each zone from the paging router: its talkback when no other one is picked.
    pages: [String; MOST_ZONES],
    /// The monotonic clock. A test gives its own.
    now: fn() -> Instant,
    clock: Lead,
    step: f64,
    glide: f64,
    hall: bool,
    /// The small room, then the hall.
    rooms: [room::Room; 2],
    /// The length of the delay line of a position.
    line: usize,
    /// The last sound or change, and whether the place rests (TAIL_SECONDS after it).
    sound: Instant,
    resting: bool,
    /// For each position: the samples of sound still in its delay line. Why: a silent position is skipped only when
    /// its line is empty of sound, not for ever once the line was made.
    ring: [usize; POSITIONS],
    buffers: MixBuffers,
}

/// The blocks that the worker keeps from pass to pass.
struct MixBuffers {
    /// The mix of the place.
    mix: Buffers<f64>,
    /// The sum of the room sends, and the two sides of the room.
    send: Buffers<f64>,
    wet: Buffers<f64>,
    /// One position after its delay line.
    source: Buffers<f64>,
    /// One zone.
    zone: Buffers<f64>,
    /// One zone, and its sensing microphone, for the inserts.
    single: Buffers<f32>,
    key: Buffers<f32>,
}

impl MixBuffers {
    /// Gives no buffers at all. Why: the worker lends its buffers to the mix of a block, and this takes their place with
    /// no allocation.
    fn empty() -> MixBuffers {
        MixBuffers { mix: Buffers::new(0), send: Buffers::new(0), wet: Buffers::new(0), source: Buffers::new(0), zone: Buffers::new(0), single: Buffers::new(0), key: Buffers::new(0) }
    }
}

impl<'retired> Mixer<'retired> {
    /// Makes the worker of place `venue` with no input open yet.
    ///
    /// Why the room for the lists of the state: the audio thread never makes them longer.
    fn new(venue: Venue, retired: &'retired AtomicBool, now: fn() -> Instant, inputs: Inputs) -> Mixer<'retired> {
        let line = if picked(venue).is_some() { LONGEST_PICK_DELAY } else { LONGEST_DELAY };
        // A picked place can get a late field later.
        if venue.is_late() || picked(venue).is_some() {
            lock(place(venue)).positions.iter_mut().for_each(|position| make_line(position, line));
        }
        Mixer {
            venue,
            retired,
            seen: u64::MAX,
            inputs,
            pages: std::array::from_fn(zones::page_flow),
            now,
            clock: Lead::new(RATE, now()),
            step: 1.0 - (-1.0 / (RAMP_SECONDS * RATE as f64)).exp(),
            glide: 1.0 - (-1.0 / (GLIDE_SECONDS * RATE as f64)).exp(),
            hall: venue.is_hall(),
            rooms: [room::Room::default(), room::Room::hall()],
            line,
            sound: now(),
            resting: false,
            ring: [0; POSITIONS],
            buffers: MixBuffers {
                mix: Buffers::new(WIDEST),
                send: Buffers::new(1),
                wet: Buffers::new(2),
                source: Buffers::new(1),
                zone: Buffers::new(MAXIMUM_CHANNELS),
                single: Buffers::new(MAXIMUM_CHANNELS),
                key: Buffers::new(1),
            },
        }
    }

    /// After a change (a new revision): wants the sources that the positions and the zones have now.
    fn follow_settings(&mut self, now: Instant) {
        let now_revision = REV[venue_index(self.venue)].load(Ordering::Acquire);
        if now_revision == self.seen {
            return;
        }
        self.seen = now_revision;
        self.sound = now;
        let state = lock(place(self.venue));
        for (position_index, position) in state.positions.iter().enumerate() {
            self.inputs.want(position_index, &position.flow, now);
        }
        for (zone_index, page) in self.pages.iter().enumerate() {
            let sources = state.zones.get(zone_index).map_or([""; ZONE_INPUTS], |zone| [&zone.source, if zone.talkback_source.is_empty() { page } else { &zone.talkback_source }, &zone.sensing_source]);
            for (which, source) in sources.into_iter().enumerate() {
                self.inputs.want(place_of(zone_index, which), source, now);
            }
        }
    }

    /// The position that is the clock now (None: the wall clock; the room and the delay lines still ring out), and its
    /// commit count, taken before the head, so that a commit after this look ends the wait at once.
    fn follow_clock(&self) -> (Option<usize>, u32) {
        let lead = self.clock.at().filter(|lead_index| self.inputs.all[*lead_index].reader.is_some());
        (lead, lead.and_then(|lead_index| self.inputs.all[lead_index].watch.as_ref()).map_or(0, |watch| watch.seen()))
    }

    /// The field of a picked place changed between a room and a hall: a new room.
    fn follow_hall(&mut self) {
        if self.venue.is_hall() != self.hall {
            self.hall = !self.hall;
            self.rooms[usize::from(self.hall)].clear();
        }
    }

    /// With no block to mix: waits for the next commit of the clock (then gives zero), else gives the wall clock's wait.
    fn wait_for_frames(&self, lead: Option<usize>, commit_seen: u32) -> Duration {
        let Some(lead_index) = lead else { return wbs_mxl::WAKE_TIMEOUT };
        match &self.inputs.all[lead_index].watch {
            Some(watch) => {
                watch.wait(commit_seen, wbs_mxl::WAKE_TIMEOUT);
                Duration::ZERO
            }
            None => POLL,
        }
    }

    /// At rest: silence out, no mixing. The outputs keep their clock for the modules that read them. It waits one block
    /// (a change of the place ends the wait), and ends the worker when the place is no longer in use. Gives zero.
    fn rest_block(&mut self, frame_count: usize) -> Duration {
        self.write_silence(frame_count);
        // The clerk looks whether the place is in use, because that reads files.
        self.inputs.opener.ask();
        // One block each REST_WAKE keeps the outputs clocked (a write ends at the clock: a longer wait would
        // slip the flow). A change of the place (REV: position, zone, pick) ends the rest at once (Tap #38).
        rest(self.venue, self.seen, REST_WAKE);
        // A place not in use (no source, nothing reads its flows) stops after its tail; a first source or reader
        // starts it again (lib.rs wake, Tap #38). Its flows stay listed, unborn.
        let is_unused = lock(place(self.venue)).is_unused;
        if is_unused && retire(self.venue) {
            self.retired.store(true, Ordering::Release);
        }
        Duration::ZERO
    }

    /// Writes a block of silence into the mix and each zone, and clears the meters when the rest starts.
    fn write_silence(&mut self, frame_count: usize) {
        let mut state = lock(place(self.venue));
        let state = &mut *state;
        if !self.resting {
            self.resting = true;
            (state.is_resting, state.is_unused) = (true, false);
            state.positions.iter_mut().for_each(|position| position.peak.clear());
            state.master.peak.clear();
            state.zones.iter_mut().for_each(|zone| zone.peak.clear());
        }
        for out in state.master.out.iter().chain(state.zones.iter().filter_map(|zone| zone.out.as_ref())) {
            wbs_mxl::write_planar(out, self.buffers.zone.silent(out.channel_count, frame_count));
        }
    }

    /// Mixes the positions, the room and the MASTER LEVEL into the place's mix and writes it, under one lock: the opener
    /// thread takes an output out under it before it closes it (clerk.rs). Another FORMAT comes with its flow. Gives the
    /// width of the mix.
    fn mix_place(&mut self, buffers: &mut MixBuffers, frame_count: usize) -> usize {
        let mut state = lock(place(self.venue));
        let state = &mut *state;
        if self.resting {
            self.resting = false;
            (state.is_resting, state.is_unused) = (false, false);
        }
        let width = state.master.out.as_ref().map_or_else(|| state.width_due(), |flow| flow.channel_count);
        let (mix, send) = (buffers.mix.silent(width, frame_count), &mut buffers.send.silent(1, frame_count)[0]);
        for (position_index, position) in state.positions.iter_mut().enumerate() {
            let input = &self.inputs.all[position_index];
            match input.channels() {
                None => position.peak.clear(),
                Some(_) => peaks_of_double_samples(input.mono_channel(), &mut position.peak),
            }
            let source = &mut buffers.source.silent(1, frame_count)[0];
            let block = input.mono();
            source[..block.len()].copy_from_slice(block);
            self.mix_position(position_index, position, source, mix, send);
        }
        if self.venue.has_room() {
            add_room(&mut self.rooms[usize::from(self.hall)], send, buffers.wet.silent(2, frame_count), mix);
        }
        apply_master(&mut state.master, mix, self.step);
        if let Some(out) = &state.master.out {
            wbs_mxl::write_planar(out, mix);
        }
        width
    }

    /// Delays one position in a late place, and adds it into the mix at its pan and into the room send.
    fn mix_position(&mut self, position_index: usize, position: &mut Position, source: &mut [f64], mix: &mut [Vec<f64>], send: &mut [f64]) {
        let venue = self.venue;
        if !self.rings(position_index, source) {
            return;
        }
        let gain = position.gain() * distance_gain(venue, position.across, position.depth);
        let target = pan_on(venue, mix.len(), position.across, position.depth).map(|pan_gain| pan_gain * gain);
        let room_send_gain = pan::room_send(venue, position.across, position.depth) * gain;
        if venue.is_late() {
            delayed(position, source, delay_seconds(venue, position.across, position.depth) * RATE as f64, self.glide);
        }
        add_panned(source, &target, &mut position.gains, self.step, mix);
        if venue.has_room() {
            let mut send_now = position.room;
            for (mixed, sample) in send.iter_mut().zip(source.iter()) {
                send_now += (room_send_gain - send_now) * self.step;
                *mixed += sample * send_now;
            }
            position.room = send_now;
        }
    }

    /// Tells if a position is to be mixed: it is heard, or it still rings out of its delay line.
    ///
    /// Why: a late position (stadium, open field) still rings out of its line after its source stops; a silent
    /// position with nothing left in its line is skipped.
    fn rings(&mut self, position_index: usize, block: &[f64]) -> bool {
        let left = &mut self.ring[position_index];
        let heard = loud(block);
        if heard && self.venue.is_late() {
            *left = self.line;
        }
        if !heard && *left == 0 {
            return false;
        }
        if !heard {
            *left = left.saturating_sub(block.len());
        }
        true
    }

    /// Writes each zone of the PA: its source (the mix, a bus, a sub …), its level, MUTE / DIM / MONO and its talkback.
    fn write_zones(&self, buffers: &mut MixBuffers, mix_width: usize, frame_count: usize) {
        let MixBuffers { mix, zone: channels, single, key, .. } = buffers;
        let mut state = lock(place(self.venue));
        for (zone_index, zone) in state.zones.iter_mut().enumerate() {
            let [programme, talkback, sensing] = [0, 1, 2].map(|which| &self.inputs.all[place_of(zone_index, which)]);
            let played = if programme.is_mix() { Some(mix_width) } else { programme.channels().map(<[_]>::len) };
            let width = played.or(zone.out.as_ref().map(|flow| flow.channel_count)).unwrap_or(2);
            let channels = channels.silent(width, frame_count);
            if programme.is_mix() {
                channels.iter_mut().zip(mix.first(mix_width)).for_each(|(channel, mixed)| channel.copy_from_slice(mixed));
            } else if let Some(taken) = programme.channels() {
                for (channel, samples) in channels.iter_mut().zip(taken) {
                    channel.iter_mut().zip(samples).for_each(|(sample, read)| *sample = f64::from(*read));
                }
            }
            self.run_zone(zone, channels, talkback.mono(), sensing.mono(), single, key);
            // A flow of another width is on its way (clerk.rs).
            if let Some(out) = zone.out.as_ref().filter(|out| out.channel_count == width) {
                wbs_mxl::write_planar(out, channels);
            }
        }
    }

    /// Makes the block of one zone: MONO, the AMBIENT compensator, the level with the talkback, then the limiter.
    fn run_zone(&self, zone: &mut zones::Zone, channels: &mut [Vec<f64>], talkback: &[f64], sensing: &[f64], single: &mut Buffers<f32>, key: &mut Buffers<f32>) {
        if zone.mono && channels.len() > 1 {
            make_mono(channels);
        }
        // The AMBIENT key: the M417 follows the crowd in the sensing microphone, on the programme, before LEVEL.
        if zone.ambient.on && !sensing.is_empty() {
            ambient(&mut zone.ambient, channels, sensing, single, key);
        }
        apply_level(zone, channels, talkback, self.step);
        // The limiter last: nothing after it can drive the loudspeakers past its ceiling.
        zone.limiter.process(RATE, channels, single);
        peaks_of_double_samples(channels, &mut zone.peak);
    }
}

impl BlockWorker for Mixer<'_> {
    /// Follows the settings, gives back the inputs that are gone, takes those that were opened, and asks for the outputs
    /// that are due.
    fn rewire(&mut self) {
        let now = (self.now)();
        self.follow_settings(now);
        if !lock(place(self.venue)).has_its_outputs() {
            self.inputs.opener.ask();
        }
        self.inputs.meet(now);
    }

    /// Mixes the block that is due, writes the mix and the zones. Gives the time to wait before the next pass.
    fn mix_block(&mut self) -> Duration {
        let (lead, commit_seen) = self.follow_clock();
        let now = (self.now)();
        let frame_count = frames(&mut self.inputs.all[..POSITIONS], &mut self.clock, now);
        self.follow_hall();
        if frame_count == 0 {
            return self.wait_for_frames(lead, commit_seen);
        }
        // Before the lock of the place: a read waits while the Tap sleeps. The zone inputs are read too, so that a resting
        // place still hears them.
        if self.inputs.take_blocks(frame_count) {
            self.sound = (self.now)();
        }
        if (self.now)().saturating_duration_since(self.sound) >= Duration::from_secs_f64(TAIL_SECONDS) {
            return self.rest_block(frame_count);
        }
        let mut buffers = std::mem::replace(&mut self.buffers, MixBuffers::empty());
        let mix_width = self.mix_place(&mut buffers, frame_count);
        self.write_zones(&mut buffers, mix_width, frame_count);
        self.buffers = buffers;
        // With a position as the clock, the next pass waits for its next commit. In silence (the wall clock), one block each
        // 20 milliseconds (50 wakes a second, not 500): the room and the delays still ring out.
        if self.clock.at().is_none() { wbs_mxl::WAKE_TIMEOUT } else { Duration::ZERO }
    }
}

/// Adds the room of the send into the mix. The room is all around: half on the fronts, full on the surrounds
/// (2.0: full on both sides).
fn add_room(room: &mut room::Room, send: &[f64], wet: &mut [Vec<f64>], mix: &mut [Vec<f64>]) {
    let [room_left, room_right] = wet else { return };
    room.run(send, room_left, room_right);
    // (channel of the mix, the right side, its share)
    let places: &[(usize, bool, f64)] = match mix.len() {
        2 => &[(0, false, 1.0), (1, true, 1.0)],
        4 => &[(0, false, 0.5), (1, true, 0.5), (2, false, 1.0), (3, true, 1.0)],
        _ => &[(0, false, 0.5), (1, true, 0.5), (4, false, 1.0), (5, true, 1.0)],
    };
    for &(channel_index, right, share) in places {
        if let Some(bus) = mix.get_mut(channel_index) {
            let side = if right { &*room_right } else { &*room_left };
            bus.iter_mut().zip(side).for_each(|(mixed, sample)| *mixed += sample * share);
        }
    }
}

/// Adds a position's `source` into each channel of the mix at `target`, on the ramp from `gains`.
fn add_panned(source: &[f64], target: &[f64], gains: &mut Vec<f64>, step: f64, mix: &mut [Vec<f64>]) {
    gains.resize(mix.len(), 0.0);
    for (channel_index, (bus, target_gain)) in mix.iter_mut().zip(target).enumerate() {
        let mut gain_now = gains[channel_index];
        if *target_gain == 0.0 && gain_now < 1e-6 {
            gains[channel_index] = 0.0;
            continue;
        }
        for (mixed, sample) in bus.iter_mut().zip(source) {
            gain_now += (target_gain - gain_now) * step;
            *mixed += sample * gain_now;
        }
        gains[channel_index] = gain_now;
    }
}

/// Multiplies the mix by the MASTER LEVEL, on its ramp, and sets the meter of the master.
fn apply_master(master: &mut super::Master, mix: &mut [Vec<f64>], step: f64) {
    let target = level_gain(master.master_decibels);
    let mut gain = master.gain;
    let frame_count = mix.first().map_or(0, Vec::len);
    for frame_index in 0..frame_count {
        gain += (target - gain) * step;
        for channel in mix.iter_mut() {
            channel[frame_index] *= gain;
        }
    }
    master.gain = gain;
    peaks_of_double_samples(mix, &mut master.peak);
}

/// MONO: each channel gets the mean of all channels.
fn make_mono(channels: &mut [Vec<f64>]) {
    let share = 1.0 / channels.len() as f64;
    for frame_index in 0..channels[0].len() {
        let mean = channels.iter().map(|channel| channel[frame_index]).sum::<f64>() * share;
        channels.iter_mut().for_each(|channel| channel[frame_index] = mean);
    }
}

/// Applies the zone's level (MUTE, DIM, the dip while the talkback is heard) on its ramp, and adds the talkback.
fn apply_level(zone: &mut zones::Zone, channels: &mut [Vec<f64>], talkback: &[f64], step: f64) {
    let frame_count = channels.first().map_or(0, Vec::len);
    // The talkback is heard while TALK is held, or while the intercom key (or the picked talkback) carries a voice.
    if talkback.iter().any(|sample| sample.abs() > zones::KEYED) { zone.hold = zones::KEY_HOLD } else { zone.hold = zone.hold.saturating_sub(frame_count) }
    let heard = (zone.talk || zone.hold > 0) && !talkback.is_empty();
    let level_decibels = zone.level_decibels + if zone.dim { zone.dim_decibels } else { 0.0 } + if heard { zones::TALK_DIP_DECIBELS } else { 0.0 };
    let target = if zone.mute { 0.0 } else { level_gain(level_decibels.max(LEVEL_RANGE[0] + 0.1)) * if zone.level_decibels <= LEVEL_RANGE[0] { 0.0 } else { 1.0 } };
    let talk_target = if heard && !zone.mute { 1.0 } else { 0.0 };
    let (mut gain, mut talk_gain) = (zone.gain, zone.talk_gain);
    for frame_index in 0..frame_count {
        gain += (target - gain) * step;
        talk_gain += (talk_target - talk_gain) * step;
        let talk = talkback.get(frame_index).copied().unwrap_or(0.0) * talk_gain;
        for channel in channels.iter_mut() {
            channel[frame_index] = channel[frame_index] * gain + talk;
        }
    }
    (zone.gain, zone.talk_gain) = (gain, talk_gain);
}

/// Runs place `venue` on this thread, in the loop that the audio workers share (wbs_rackio `block_loop`), until the
/// place is no longer in use: it takes the receivers that were opened, reads each block, pans it, adds the delay and the room, writes the
/// mix, then writes each zone.
///
/// Why: each place is one thread, so that its positions, its master and its zones use the same clock.
pub(super) fn worker(venue: Venue) {
    let retired = AtomicBool::new(false);
    let watches = Watches::default();
    let opener = Opener::start("venue-open", PLACES, VenueClerk::new(venue, watches.clone()));
    block_loop::run(|| Mixer::new(venue, &retired, Instant::now, Inputs::new(opener, watches)), Some(&retired));
}

/// The recorded blocks of a run.
#[cfg(test)]
#[path = "recording_tests.rs"]
mod recording_tests;
#[cfg(test)]
pub(crate) use recording_tests::ONE_STUDIO;

/// The proof that a warm pass allocates nothing and opens no file, and what comes later.
#[cfg(test)]
#[path = "allocation_tests.rs"]
mod allocation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels_of;
    use crate::inputs::Input;
    use std::sync::Arc;
    use wbs_mxl::{engine, MxlFlow};
    use wbs_rackio::{HeldReader, Reader};

    /// Makes a worker with no opener thread, and its clerk.
    fn mixer_of(venue: Venue, retired: &AtomicBool) -> (Mixer<'_>, VenueClerk) {
        let watches = Watches::default();
        (Mixer::new(venue, retired, Instant::now, Inputs::new(Opener::new(PLACES), watches.clone())), VenueClerk::new(venue, watches))
    }

    /// Does passes and looks of the opener thread, until what was wanted is there.
    fn settle(mixer: &mut Mixer, clerk: &mut VenueClerk) {
        for _look in 0..3 {
            mixer.rewire();
            mixer.inputs.opener.desk().look(Instant::now(), clerk);
        }
        mixer.rewire();
    }

    /// The zone's ambient compensator: a crowd 20 decibels over the REFERENCE in the sensing microphone raises the
    /// programme to the MAXIMUM GAIN (10 decibels).
    #[test]
    fn ambient_compensation_raises_a_zone_with_its_crowd() {
        let mut insert = zones::ambient_compensator();
        insert.on = true;
        insert.dsp.set(serde_json::json!({"ratio": 1.0, "response_s": 1.0, "ref_db": -60.0, "max_gain_db": 10.0}).as_object().unwrap()).unwrap();
        let mut seed = 5u32;
        let mut last = 0.0;
        for _ in 0..300 {
            let key: Vec<f64> = (0..480).map(|_| { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; (seed as f64 / u32::MAX as f64 - 0.5) * 0.0346 }).collect();
            let mut channels = vec![vec![0.1f64; 480]; 2];
            ambient(&mut insert, &mut channels, &key, &mut Buffers::new(2), &mut Buffers::new(1));
            last = channels[1][479];
        }
        let decibels = 20.0 * (last / 0.1).log10();
        assert!((decibels - 10.0).abs() < 0.5, "{decibels:.2} dB");
    }

    #[test]
    fn a_position_takes_one_channel_with_a_hash_and_number() {
        assert_eq!(split_source("wbs-flow-bit-spitter-arp#3"), ("wbs-flow-bit-spitter-arp", Some(2)));
        assert_eq!(split_source("wbs-flow-bit-spitter-arp"), ("wbs-flow-bit-spitter-arp", None));
        assert_eq!(split_source("odd#name"), ("odd#name", None));
        assert_eq!(split_source("x#0"), ("x#0", None));
    }

    #[test]
    fn the_line_is_late() {
        let mut position = Position::new(Venue::Stadium, 0);
        let mut impulse = vec![0.0; 2000];
        impulse[0] = 1.0;
        make_line(&mut position, LONGEST_DELAY);
        delayed(&mut position, &mut impulse, 480.0, 1.0);
        assert!((impulse[480] - 1.0).abs() < 1e-9 && impulse[..480].iter().all(|sample| *sample == 0.0));
    }

    /// The first input is fed by the output of the mixer itself: the output runs on, in real time, with and
    /// without another input (Ward-Beck-Audio-Tap#52).
    #[test]
    fn an_input_fed_by_its_own_output_does_not_stop_the_mixer() {
        let folder = std::env::temp_dir().join(format!("wbs-venues-loop-{}", std::process::id()));
        let flow = |id: &str| {
            let flow = Arc::new(MxlFlow::new(&folder.to_string_lossy(), "dom", id, id, 48000, 1, 480_000, 256, "rack"));
            flow.set_clock_locked(false);
            flow.birth();
            flow
        };
        let (out, source_flow) = (flow("out"), flow("src"));
        let mut inputs: Vec<Input> = [&out, &source_flow].iter().map(|flow| Input::of(HeldReader::new(Reader::Own((*flow).clone())).expect("a born flow"))).collect();
        let started = Instant::now();
        let mut lead = Lead::new(48000, started);
        let mut all = 0;
        // 5 seconds in steps of 5 milliseconds; the other input comes after the first second.
        for step in 1..=1000u64 {
            if step > 200 {
                wbs_mxl::write_planar(&source_flow, &[vec![0.5; 240]]);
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

    /// One pass of the worker, with no thread: a position with a constant 0.5 comes out in the ARENA's mix at its pan,
    /// on the 10 millisecond ramp of the position's gain and of the MASTER LEVEL, sample by sample.
    #[test]
    fn one_pass_pans_a_position_into_the_mix_on_the_ramp() {
        let venue = Venue::Arena;
        // The rings of a test are in a folder of its own (wbs_log::test_folder), not in one that two programs share.
        std::env::remove_var("WBS_SHM_BASE");
        let home = engine();
        let source = Arc::new(MxlFlow::new(&home.shared_memory_base_folder(), &home.domain_id(), "venues-pass-input", "venues-pass-input", RATE, 1, 480_000, 256, "rack"));
        source.set_clock_locked(false);
        source.birth();
        wbs_mxl::register_flow(source.clone());
        {
            let mut state = lock(place(venue));
            state.positions.iter_mut().for_each(|position| position.flow.clear());
            state.positions[0].flow = source.flow_id.clone();
        }
        let retired = AtomicBool::new(false);
        let (mut mixer, mut clerk) = mixer_of(venue, &retired);
        settle(&mut mixer, &mut clerk); // opens the receiver and makes the output
        // The output gets its ring before the block that the test reads, as a reader's want would give it one.
        let out = lock(place(venue)).master.out.clone().expect("the ARENA has its mix flow");
        out.set_clock_locked(false);
        out.birth();
        let reader = Reader::open(&out.flow_id).expect("the mix is registered");
        // The gains and the clock start from here.
        let target: Vec<f64> = {
            let mut state = lock(place(venue));
            state.positions.iter_mut().for_each(|position| position.gains.clear());
            state.master.gain = 0.0;
            let (format, position) = (state.master.format.clone(), &state.positions[0]);
            let gain = position.gain() * distance_gain(venue, position.across, position.depth);
            pan::pan(venue, &format, position.across, position.depth).into_iter().map(|pan_gain| pan_gain * gain).take(channels_of(&format)).collect()
        };
        mixer.clock = Lead::new(RATE, Instant::now());
        std::thread::sleep(Duration::from_millis(40));
        wbs_mxl::write_planar(&source, &[vec![0.5; 480]]);
        mixer.pass();
        let head = reader.head().expect("the mix was written");
        let written = reader.read((head + reader.ring_length() - 480) % reader.ring_length(), 480);
        assert_eq!(written.len(), target.len());
        assert!(target.iter().any(|gain| *gain > 0.1), "the position is heard");
        let step = 1.0 - (-1.0 / (RAMP_SECONDS * RATE as f64)).exp();
        for (channel, target_gain) in written.iter().zip(&target) {
            for (sample_index, sample) in channel.iter().enumerate() {
                let ramp = 1.0 - (1.0 - step).powi(sample_index as i32 + 1);
                let expected = 0.5 * target_gain * ramp * ramp;
                assert!((f64::from(*sample) - expected).abs() < 1e-6, "sample {sample_index}: {sample} for {expected}");
            }
        }
    }

    /// A place with no source that nothing reads ends its worker after its tail.
    #[test]
    fn a_place_not_in_use_ends_its_worker_after_the_tail() {
        let venue = Venue::Bobsleigh;
        let retired = AtomicBool::new(false);
        let (mut mixer, mut clerk) = mixer_of(venue, &retired);
        mixer.pass();
        assert!(!retired.load(Ordering::Acquire), "a new worker mixes its tail first");
        mixer.sound = Instant::now() - Duration::from_secs_f64(TAIL_SECONDS);
        std::thread::sleep(Duration::from_millis(10));
        for _pass in 0..3 {
            assert_eq!(mixer.pass(), Duration::ZERO, "the rest is inside the pass");
            mixer.inputs.opener.desk().look(Instant::now(), &mut clerk);
        }
        // With eager rings (the feature `unlocked-clock`, which a test of the whole Audio Tap workspace turns on for
        // every crate, Ward-Beck-Audio-Tap#44) each born flow counts as read, so the place stays in use.
        assert_eq!(retired.load(Ordering::Acquire), !wbs_mxl::rings_eager());
    }
}
