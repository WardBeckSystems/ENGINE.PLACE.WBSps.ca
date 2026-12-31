// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The inputs of a place: one for each position, and the programme, the talkback and the sensing microphone of each zone.
//!
//! Why a separate file: an input is read the same way for a position and for a zone. mix.rs (the audio) reads them, and
//! clerk.rs notes what is wrong with them. The opener thread (wbs_rackio opener.rs) opens them, so nothing here opens a
//! file or allocates (WardBeckSystems/WBSps.ca-Site-building-tools#64).

use crate::clerk::Watches;
use crate::mix::{loud, split_source};
use crate::zones::{self, MOST_ZONES};
use crate::POSITIONS;
use std::sync::Arc;
use std::time::Instant;
use wbs_mxl::CommitWatch;
use wbs_rackio::lead::Lead;
use wbs_rackio::opener::Opener;
use wbs_rackio::{Buffers, HeldReader, MAXIMUM_BLOCK};

/// The inputs of one zone: the programme, the talkback, and the sensing microphone of its M417 (the AMBIENT key).
pub(crate) const ZONE_INPUTS: usize = 3;
/// The places of the opener: the positions, then the inputs of each zone.
pub(crate) const PLACES: usize = POSITIONS + MOST_ZONES * ZONE_INPUTS;
/// The room for the name of a source. Why: a change of an input then allocates nothing.
const NAME_ROOM: usize = 128;

/// Gives the place of input `which` (0 the programme, 1 the talkback, 2 the sensing microphone) of zone `zone_index`.
pub(crate) fn place_of(zone_index: usize, which: usize) -> usize {
    POSITIONS + zone_index * ZONE_INPUTS + which
}

/// One receiver.
pub(crate) struct Input {
    /// The source, as the user picked it: a flow, one channel of it (`flow#n`), `mix` or "".
    source: String,
    /// The one channel of the flow that is picked.
    picked: Option<usize>,
    pub(crate) reader: Option<HeldReader>,
    /// The opener thread opens the flow now.
    is_waiting: bool,
    /// The commits of the flow (Tap #30). Only a position has it.
    pub(crate) watch: Option<Arc<CommitWatch>>,
    /// A block was read in this pass.
    has_block: bool,
    /// The channels of the block as one. Why: a position is one point in the place.
    mono: Buffers<f64>,
}

impl Input {
    fn new() -> Input {
        Input { source: String::with_capacity(NAME_ROOM), picked: None, reader: None, is_waiting: false, watch: None, has_block: false, mono: Buffers::new(1) }
    }

    /// Makes an input of an open flow. Why: a test has no opener.
    #[cfg(test)]
    pub(crate) fn of(reader: HeldReader) -> Input {
        Input { reader: Some(reader), ..Input::new() }
    }

    /// Tells if the source is the place's own mix.
    pub(crate) fn is_mix(&self) -> bool {
        self.source == zones::MIX
    }

    /// Gives the number of samples ready to read (at most MAXIMUM_BLOCK), or None with no flow. A flow that opens now
    /// counts as an open one with no samples, so that it stays the clock.
    fn available(&mut self) -> Option<usize> {
        match &mut self.reader {
            Some(reader) => Some(reader.available().unwrap_or(0)),
            None => self.is_waiting.then_some(0),
        }
    }

    /// Reads `frame_count` frames. A short read is filled with silence.
    pub(crate) fn take(&mut self, frame_count: usize) {
        self.has_block = false;
        // Why the check first: a read of a flow that its writer made again would make its old files again.
        if let Some(reader) = self.reader.as_mut().filter(|reader| !reader.is_let_go()) {
            let ready = reader.available().unwrap_or(0).min(frame_count);
            reader.read(ready, frame_count);
            self.has_block = true;
        }
    }

    /// Gives the channels of the block (or the one picked, flow#n; past the last channel, the last one). None: no flow is
    /// open.
    ///
    /// Why: a zone takes its source with all its channels.
    pub(crate) fn channels(&self) -> Option<&[Vec<f32>]> {
        let channels = self.reader.as_ref().filter(|_| self.has_block)?.block();
        match self.picked {
            Some(picked_channel) if !channels.is_empty() => {
                let channel_index = picked_channel.min(channels.len() - 1);
                Some(&channels[channel_index..=channel_index])
            }
            _ => Some(channels),
        }
    }

    /// Reads `frame_count` frames and sums the channels to mono.
    pub(crate) fn take_mono(&mut self, frame_count: usize) {
        self.take(frame_count);
        let mut mono = std::mem::replace(&mut self.mono, Buffers::new(0));
        let mixed = &mut mono.silent(1, frame_count)[0];
        if let Some(channels) = self.channels() {
            let share = 1.0 / channels.len().max(1) as f64;
            for channel in channels {
                mixed.iter_mut().zip(channel).for_each(|(mixed, sample)| *mixed += f64::from(*sample) * share);
            }
        }
        self.mono = mono;
    }

    /// Gives the block of the last `take_mono`. Empty: no flow is open.
    pub(crate) fn mono(&self) -> &[f64] {
        if self.has_block { &self.mono.first(1)[0] } else { &[] }
    }

    /// Gives the block of the last `take_mono` as a list of one channel. Why: the meters take one.
    pub(crate) fn mono_channel(&self) -> &[Vec<f64>] {
        self.mono.first(1)
    }

    /// Tells if the block carries sound.
    fn is_loud(&self) -> bool {
        self.channels().is_some_and(wbs_rackio::pace::loud)
    }
}

/// All the inputs of a place, by the number of their place in the opener.
pub(crate) struct Inputs {
    pub(crate) all: Vec<Input>,
    /// The thread that opens and closes the inputs, and does the work of the clerk.
    pub(crate) opener: Opener,
    watches: Watches,
}

impl Inputs {
    pub(crate) fn new(opener: Opener, watches: Watches) -> Inputs {
        Inputs { all: (0..PLACES).map(|_| Input::new()).collect(), opener, watches }
    }

    /// Takes a new source into an input, when it differs from the one that it has.
    pub(crate) fn want(&mut self, place: usize, source: &str, now: Instant) {
        let input = &mut self.all[place];
        if input.source == source {
            return;
        }
        input.source.clear();
        input.source.push_str(source);
        let (flow, picked) = split_source(source);
        (input.picked, input.watch) = (picked, None);
        if let Some(reader) = input.reader.take() {
            self.opener.give_back(reader);
        }
        self.opener.want(place, if source == zones::MIX { "" } else { flow }, now);
    }

    /// Gives back the readers whose flow is gone, and takes those that were opened.
    pub(crate) fn meet(&mut self, now: Instant) {
        let Inputs { all, opener, watches } = self;
        for (place, input) in all.iter_mut().enumerate() {
            if let Some(gone) = input.reader.take_if(|reader| reader.is_let_go()) {
                input.watch = None;
                opener.again(place, gone, now);
            }
        }
        opener.meet(|place, reader| {
            if place < POSITIONS {
                all[place].watch = wbs_rackio::lock(watches)[place].clone();
            }
            all[place].reader.replace(reader)
        });
        for (place, input) in all.iter_mut().enumerate() {
            input.is_waiting = input.reader.is_none() && opener.is_waiting(place, now);
        }
    }

    /// Reads one block of `frame_count` frames of each input. Gives true when the place has sound in: a position, a
    /// programme or a talkback. The sensing microphones are not sound of the place: they do not keep it awake.
    pub(crate) fn take_blocks(&mut self, frame_count: usize) -> bool {
        let mut is_heard = false;
        let (positions, zones) = self.all.split_at_mut(POSITIONS);
        for input in positions {
            input.take_mono(frame_count);
            is_heard |= loud(input.mono());
        }
        for zone in zones.chunks_exact_mut(ZONE_INPUTS) {
            if let [programme, talkback, sensing] = zone {
                programme.take(frame_count);
                talkback.take_mono(frame_count);
                sensing.take_mono(frame_count);
                is_heard |= programme.is_loud() || loud(talkback.mono());
            }
        }
        is_heard
    }
}

/// Gives the frames to mix now (0: wait): a position that gives frames in real time is the clock, else the wall clock
/// (wbs_rackio lead.rs).
///
/// Why: the first open input was the clock. When it was fed by the place's own output, the mixer waited for itself for good
/// (Ward-Beck-Audio-Tap#52).
pub(crate) fn frames(positions: &mut [Input], lead: &mut Lead, now: Instant) -> usize {
    let mut available = [None; POSITIONS];
    available.iter_mut().zip(positions.iter_mut()).for_each(|(frame_count, input)| *frame_count = input.available());
    let was = lead.at();
    let frame_count = lead.frames(&available, MAXIMUM_BLOCK, now);
    if let Some(lead_index) = lead.at().filter(|_| lead.at() != was) {
        if let Some(reader) = &mut positions[lead_index].reader {
            reader.keep(frame_count);
        }
    }
    frame_count
}
