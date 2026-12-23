use std::sync::Arc;

use super::settings;
use crate::jobs::{Job, Source};
use crate::scan::{Registry, Scan, StopReason};
use crate::targets::Edition;

struct Slots(Registry);

impl Slots {
    fn new(scans: usize, campaigns: usize) -> Self {
        let mut settings = settings();
        (settings.max_scans, settings.max_campaigns) = (scans, campaigns);
        Self(Registry::new(&settings))
    }

    /// A user's scan in this many parts, and its place in the queue.
    fn claim(&mut self, owner: u64, parts: usize) -> (Arc<Scan>, usize) {
        let scan = Scan::new(owner, "", None);
        scan.set_job(&Job { parts, ..Job::new(owner, Edition::Java, true, Source::default(), 1) });
        self.0.scans.insert(owner, scan.clone());
        let place = self.0.claim_slot(&scan);
        (scan, place)
    }

    fn running(&self) -> Vec<u64> {
        self.0.scans.values().filter(|scan| scan.running()).map(|scan| scan.owner).collect()
    }
}

#[test]
fn freed_slots_go_to_the_queue_in_order() {
    let mut slots = Slots::new(1, 1);
    let (first, _) = slots.claim(1, 1);
    let (second, place) = slots.claim(2, 1);
    assert_eq!((place, slots.claim(3, 1).1), (1, 2));
    slots.0.release(&first);
    assert_eq!(slots.running(), [2]);
    slots.0.request_stop(&second, None, StopReason::User);
    slots.0.release(&second);
    assert_eq!((slots.running(), slots.0.queue.len()), (vec![3], 0));
}

#[test]
fn a_waiting_campaign_lets_normal_scans_pass_but_keeps_its_turn() {
    let mut slots = Slots::new(3, 1);
    let (campaign, _) = slots.claim(1, 5);
    assert_eq!(slots.claim(2, 5).1, 1); // Waits although two slots are free
    assert_eq!((slots.claim(3, 1).1, slots.claim(4, 1).1), (0, 0));
    assert_eq!(slots.claim(5, 1).1, 2); // Every slot is busy now
    slots.0.release(&campaign);
    assert_eq!(slots.running(), [2, 3, 4]);
    assert_eq!(slots.0.campaigns_running_text(), "A campaign is already running (only one runs at a time)");
}

#[test]
fn the_campaign_limit_can_be_raised() {
    let mut slots = Slots::new(5, 2);
    assert_eq!((slots.claim(1, 2).1, slots.claim(2, 2).1, slots.claim(3, 2).1), (0, 0, 1));
    assert_eq!(slots.0.campaigns_running_text(), "2 campaigns are already running (at most 2 at a time)");
}

#[test]
fn nothing_starts_while_the_bot_shuts_down() {
    let mut slots = Slots::new(1, 1);
    let (first, _) = slots.claim(1, 1);
    slots.claim(2, 1);
    slots.0.shutting_down = true;
    slots.0.release(&first);
    assert!(slots.running().is_empty());
}

#[test]
fn a_scan_stopped_before_its_file_was_read_never_takes_a_slot() {
    let mut slots = Slots::new(1, 1);
    let scan = Scan::new(1, "", None);
    slots.0.request_stop(&scan, Some(1), StopReason::User);
    assert_eq!((slots.0.claim_slot(&scan), scan.running()), (0, false));
}
