// Copyright (c) 2016 Tony Kuzub, contributor and maintainer (i@like.audio). Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0). Ward-Beck Systems is a trademark (Ward-Beck.com - Ward-Beck.ca).
//! The work around the inputs and the outputs of the STAGE that is not for its audio thread: the labels, the error text,
//! and the output flow of each master, which is as wide as its FORMAT. It runs on the opener thread (wbs_rackio opener.rs).
//!
//! Why a separate file: mix.rs is the audio loop, which opens no file and allocates nothing
//! (WardBeckSystems/WBSps.ca-Site-building-tools#64).

use crate::mix::RATE;
use crate::{channels_of, out_id, out_label, stage, MASTERS, POSITIONS};
use std::sync::Arc;
use wbs_mxl::{engine, MxlFlow};
use wbs_rackio::opener::{Clerk, Tried};
use wbs_rackio::{lock, MAXIMUM_CHANNELS, RING_SECONDS};

/// The clerk of the STAGE.
#[derive(Default)]
pub(crate) struct StageClerk {
    /// What is wrong with the input of each position ("": nothing).
    problems: [String; POSITIONS],
}

impl Clerk for StageClerk {
    fn settle(&mut self, tried: &mut [Tried]) {
        for entry in tried.iter_mut().filter(|entry| entry.is_new) {
            self.problems[entry.place] = settle_input(entry);
        }
        {
            let mut stage = lock(stage());
            for (problem, _) in self.problems.iter_mut().zip(&stage.positions).filter(|(_, position)| position.flow.is_empty()) {
                problem.clear();
            }
            stage.error = self.problems.iter().filter(|problem| !problem.is_empty()).map(String::as_str).collect::<Vec<_>>().join("; ");
        }
        (0..MASTERS).for_each(make_output);
    }
}

/// Notes the label of an input that was opened, or gives what is wrong with it. One that is too wide is refused.
fn settle_input(entry: &mut Tried) -> String {
    let number = entry.place + 1;
    let Some(opened) = &entry.reader else { return format!("POSITION {number}: {} not found", entry.source) };
    let (channel_count, rate, label) = (opened.channels(), opened.rate(), opened.label());
    if !(1..=MAXIMUM_CHANNELS).contains(&channel_count) {
        entry.reader = None;
        return format!("POSITION {number}: {channel_count} channels (1 … {MAXIMUM_CHANNELS})");
    }
    let mut stage = lock(stage());
    let position = &mut stage.positions[entry.place];
    if position.flow == entry.source {
        position.label = label;
    }
    if rate == RATE { String::new() } else { format!("POSITION {number}: {rate} Hz (the stage runs at 48 kHz)") }
}

/// Makes the output flow of a master (again) when it is not as wide as its FORMAT.
///
/// Why: the router must always find the flow `out_id(master_index)`. No flow is made or closed under the lock of the
/// stage. The worker writes the outputs under that lock, so it never writes one that was taken out here.
fn make_output(master_index: usize) {
    let (channel_count, before) = {
        let mut stage = lock(stage());
        let master = &mut stage.masters[master_index];
        if master.has_its_output() {
            return;
        }
        (channels_of(&master.format), master.out.take())
    };
    if let Some(flow) = before {
        wbs_mxl::unregister_flow(&flow.flow_id);
        flow.close();
    }
    let mxl_engine = engine();
    let (id, label) = (out_id(master_index), out_label(master_index));
    let flow = Arc::new(MxlFlow::new(&mxl_engine.shared_memory_base_folder(), &mxl_engine.domain_id(), &id, &label, RATE, channel_count, RATE as usize * RING_SECONDS, 256, "rack"));
    wbs_mxl::register_flow(flow.clone());
    wbs_log::information("stage", &format!("writing {id} ({channel_count} ch)"));
    lock(stage()).masters[master_index].out = Some(flow);
}
