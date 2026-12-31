// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The work of a place that is not for its audio thread: the labels and the error text of its inputs, its output flows (the
//! mix and each zone), and the look whether a resting place is still in use. It runs on the opener thread of the place
//! (wbs_rackio opener.rs).
//!
//! Why a separate file: mix.rs is the audio loop, which opens no file and allocates nothing
//! (WardBeckSystems/WBSps.ca-Site-building-tools#64).

use crate::inputs::{place_of, PLACES, ZONE_INPUTS};
use crate::mix::{split_source, RATE};
use crate::zones::{self, MOST_ZONES};
use crate::{bump, out_id, out_label, place, unused, Place, Venue, POSITIONS};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use wbs_mxl::{engine, CommitWatch, MxlFlow};
use wbs_rackio::opener::{Clerk, Tried};
use wbs_rackio::{lock, Reader, MAXIMUM_CHANNELS, RING_SECONDS};

/// The commit watch of each position's flow. Why: a watch is a map of a file, so the clerk opens it and closes it.
pub(crate) type Watches = Arc<Mutex<[Option<Arc<CommitWatch>>; POSITIONS]>>;

/// The clerk of one place.
pub(crate) struct VenueClerk {
    venue: Venue,
    watches: Watches,
    /// What is wrong with each input ("": nothing).
    problems: [String; PLACES],
}

impl VenueClerk {
    pub(crate) fn new(venue: Venue, watches: Watches) -> VenueClerk {
        VenueClerk { venue, watches, problems: std::array::from_fn(|_| String::new()) }
    }

    /// Notes the label of an input that was opened, or gives what is wrong with it. One that does not fit is refused.
    fn settle_input(&self, entry: &mut Tried) -> String {
        let name = name_of(entry.place);
        let is_position = entry.place < POSITIONS;
        let mut state = lock(place(self.venue));
        let source = source_of(&state, entry.place);
        if split_source(&source).0 != entry.source {
            return String::new(); // The user picked another flow meanwhile.
        }
        let Some(opened) = &entry.reader else { return format!("{name}: {source} not found") };
        let (channel_count, rate) = (opened.channels(), opened.rate());
        if rate != RATE && !is_position {
            entry.reader = None;
            return format!("{name}: {rate} Hz (48 kHz here)");
        }
        if !(1..=MAXIMUM_CHANNELS).contains(&channel_count) {
            entry.reader = None;
            return format!("{name}: {channel_count} channels (1 … {MAXIMUM_CHANNELS})");
        }
        let label = match split_source(&source).1 {
            Some(picked_channel) => format!("{} · CH {}", opened.label(), picked_channel + 1),
            None => opened.label(),
        };
        *label_of(&mut state, entry.place) = label;
        // The flow of the zone gets the width of its programme now, before the worker has the reader.
        if let Some(offset) = entry.place.checked_sub(POSITIONS).filter(|offset| offset % ZONE_INPUTS == 0) {
            state.zones[offset / ZONE_INPUTS].programme_width = Some(if split_source(&source).1.is_some() { 1 } else { channel_count });
        }
        drop(state);
        if is_position {
            // A flow with no ring has no header to watch. The reader is a want, so its ring comes now.
            if let Reader::Own(flow) = opened {
                flow.birth();
            }
            lock(&self.watches)[entry.place] = opened.watch().map(Arc::new);
        }
        if rate == RATE { String::new() } else { format!("{name}: {rate} Hz (the {} runs at 48 kHz)", self.venue.name()) }
    }
}

impl Clerk for VenueClerk {
    fn settle(&mut self, tried: &mut [Tried]) {
        for entry in tried.iter_mut().filter(|entry| entry.is_new) {
            self.problems[entry.place] = self.settle_input(entry);
        }
        let is_resting = {
            let mut state = lock(place(self.venue));
            for (place, problem) in self.problems.iter_mut().enumerate().filter(|(_, problem)| !problem.is_empty()) {
                if matches!(source_of(&state, place).as_str(), "" | zones::MIX) {
                    problem.clear();
                }
            }
            state.error = self.problems.iter().filter(|problem| !problem.is_empty()).map(String::as_str).collect::<Vec<_>>().join("; ");
            state.is_resting
        };
        make_outputs(self.venue);
        // The look reads the marks of the readers, which are files.
        if is_resting && unused(self.venue) {
            lock(place(self.venue)).is_unused = true;
        }
    }
}

/// Gives the name of an input for the error text.
fn name_of(place: usize) -> String {
    match place.checked_sub(POSITIONS) {
        None => format!("POSITION {}", place + 1),
        Some(offset) => format!("ZONE {}{}", offset / ZONE_INPUTS + 1, ["", " TALKBACK", " AMB"][offset % ZONE_INPUTS]),
    }
}

/// Gives the source of an input now ("" for a zone that is not there).
fn source_of(state: &Place, place: usize) -> String {
    let Some(offset) = place.checked_sub(POSITIONS) else { return state.positions[place].flow.clone() };
    let zone_index = offset / ZONE_INPUTS;
    state.zones.get(zone_index).map_or_else(String::new, |zone| match offset % ZONE_INPUTS {
        0 => zone.source.clone(),
        1 => zones::talkback_of(zone_index, &zone.talkback_source),
        _ => zone.sensing_source.clone(),
    })
}

/// Gives the place of the label of an input that has a source.
fn label_of(state: &mut Place, place: usize) -> &mut String {
    let Some(offset) = place.checked_sub(POSITIONS) else { return &mut state.positions[place].label };
    let zone = &mut state.zones[offset / ZONE_INPUTS];
    debug_assert_eq!(place_of(offset / ZONE_INPUTS, offset % ZONE_INPUTS), place);
    match offset % ZONE_INPUTS {
        0 => &mut zone.label,
        1 => &mut zone.talkback_label,
        _ => &mut zone.sensing_label,
    }
}

/// One hand at a time on the output flows. Why: a new worker of the place has a new clerk while the old one can still be at
/// work, and a zone can be removed meanwhile.
static OUTPUTS: Mutex<()> = Mutex::new(());

/// Makes the output flows of place `venue` (its mix and each zone) that are missing or that have another width than the
/// one that is due. They are unborn until a reader wants one.
///
/// Why: a place that does not run still lists its flows; a reader's want gives the flow its ring, and that wakes the
/// place (lib.rs `wanted`, Tap #38). No flow is made or closed under the lock of the place. The worker writes the outputs
/// under that lock, so it never writes one that was taken out here.
pub(crate) fn make_outputs(venue: Venue) {
    let _one = lock(&OUTPUTS);
    let (width, before) = {
        let mut state = lock(place(venue));
        let width = state.width_due();
        (width, if state.master.out.as_ref().is_none_or(|flow| flow.channel_count != width) { Some(state.master.out.take()) } else { None })
    };
    if let Some(before) = before {
        let id = out_id(venue);
        let flow = make_flow(before, &id, &out_label(venue), width);
        wbs_log::information("venues", &format!("writing {id} ({width} ch)"));
        lock(place(venue)).master.out = Some(flow);
    }
    (0..MOST_ZONES).for_each(|zone_index| make_zone_output(venue, zone_index));
}

/// Makes the flow of zone `zone_index`, when one is due.
fn make_zone_output(venue: Venue, zone_index: usize) {
    let (width, label, before) = {
        let mut state = lock(place(venue));
        let Some(width) = state.zone_width_due(zone_index) else { return };
        let zone = &mut state.zones[zone_index];
        if zone.out.as_ref().is_some_and(|flow| flow.channel_count == width) {
            return;
        }
        (width, zones::out_label(venue, zone), zone.out.take())
    };
    let flow = make_flow(before, &zones::out_id(venue, zone_index), &label, width);
    let mut state = lock(place(venue));
    // The zone is still there: `remove_zone` waits for OUTPUTS.
    if let Some(zone) = state.zones.get_mut(zone_index) {
        zone.out = Some(flow);
    }
}

/// Removes zone `number` (1 …). Its flow goes, and the zones after it move down one number: the worker asks for their flows
/// again, under the new numbers.
pub(crate) fn remove_zone(venue: Venue, number: &Value) -> Result<(), String> {
    let _one = lock(&OUTPUTS);
    let closed: Vec<Arc<MxlFlow>> = {
        let mut state = lock(place(venue));
        let zone_index = number.as_u64().filter(|candidate| (1..=state.zones.len() as u64).contains(candidate)).ok_or("zone_remove: no such zone")? as usize - 1;
        let closed = state.zones.iter_mut().skip(zone_index).filter_map(|zone| zone.out.take()).collect();
        state.zones.remove(zone_index);
        closed
    };
    closed.iter().for_each(|flow| close(flow));
    bump(venue);
    Ok(())
}

/// Closes the flow `before`, and makes and registers the flow `id`.
fn make_flow(before: Option<Arc<MxlFlow>>, id: &str, label: &str, width: usize) -> Arc<MxlFlow> {
    if let Some(flow) = before {
        close(&flow);
    }
    let mxl_engine = engine();
    let flow = Arc::new(MxlFlow::new(&mxl_engine.shared_memory_base_folder(), &mxl_engine.domain_id(), id, label, RATE, width, RATE as usize * RING_SECONDS, 256, "rack"));
    wbs_mxl::register_flow(flow.clone());
    flow
}

fn close(flow: &MxlFlow) {
    wbs_mxl::unregister_flow(&flow.flow_id);
    flow.close();
}
