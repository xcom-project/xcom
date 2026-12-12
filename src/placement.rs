//! Where a process runs (design rule 5). Pure: each box's slots, count,
//! capacity and speed, and the process's eligibility, in; a box or a wait out.

use crate::eligibility::Ineligible;

/// A rate within this of another is a tie.
const TIE: f64 = 1e-9;

/// A worker's thread speed against home's. A flag's ratio wins; else the
/// probe scores' ratio; else 1, when either box has not probed.
pub fn thread_speed(flagged: Option<f64>, worker_score: f64, home_score: Option<f64>) -> f64 {
    if let Some(ratio) = flagged {
        return ratio;
    }
    match home_score {
        Some(home) if worker_score > 0.0 && home > 0.0 => worker_score / home,
        _ => 1.0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PlaceMode {
    /// Eligible processes go to the box where one more would run fastest;
    /// home wins a tie.
    Auto,
    /// Every process runs at home.
    Home,
    /// Every eligible process runs on a worker. Ineligible ones still run at
    /// home, because the worker cannot give them stdin or their paths.
    Remote,
}

/// One box as placement sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Machine {
    /// Processes the box takes at once: its threads; home's less one.
    pub slots: u32,
    /// Placed processes running there now, not counting the one in question.
    pub running: u32,
    /// Capacity O in thread-equivalents (`crate::capacity`).
    pub capacity: f64,
    /// Speed of one thread against home's thread.
    pub speed: f64,
    /// Extra time a placed process runs for, as a fraction of its local time
    /// (the slope of `placed = c + (1 + slope) x local`); 0 for home.
    pub slope: f64,
}

impl Machine {
    pub fn has_free_slot(&self) -> bool {
        self.running < self.slots
    }

    /// The rate one more process would run at: `min(1, O / (k + 1))` of a
    /// thread, times thread speed, over `1 + slope`. The fixed cost c of a
    /// placed process is not in the rate.
    pub fn rate_after_one_more(&self) -> f64 {
        let share = (self.capacity / f64::from(self.running + 1)).min(1.0);
        share * self.speed / (1.0 + self.slope)
    }
}

/// One live worker's view of the process.
#[derive(Debug, Clone)]
pub struct Offer {
    pub worker: usize,
    pub machine: Machine,
    pub verdict: Result<(), Ineligible>,
}

pub struct Request<'a> {
    pub mode: PlaceMode,
    pub home: Machine,
    pub offers: &'a [Offer],
    pub late_workers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Home,
    Worker(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub target: Target,
    /// The reason as the log writes it.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Place(Decision),
    /// No box that may run the process has a free slot.
    Wait,
}

/// Forced modes are controls and ignore slots. In `Auto` a process waits
/// only when no box that may run it has a free slot; it never waits for a
/// busy faster box, because the broker does not know when that box frees.
pub fn decide(request: &Request) -> Choice {
    if request.mode == PlaceMode::Home {
        return place(Target::Home, "forced_home");
    }
    let Some(first) = request.offers.first() else {
        // Keep overflow in the placement queue so a late worker can take it.
        if request.mode == PlaceMode::Auto && request.late_workers && !request.home.has_free_slot()
        {
            return Choice::Wait;
        }
        return place(Target::Home, "no_worker");
    };
    let eligible: Vec<&Offer> = request
        .offers
        .iter()
        .filter(|o| o.verdict.is_ok())
        .collect();
    if eligible.is_empty() {
        return place(Target::Home, &first.verdict.clone().unwrap_err().code());
    }
    if request.mode == PlaceMode::Remote {
        let best = best_worker(eligible.into_iter());
        return best.map_or(Choice::Wait, |o| {
            place(Target::Worker(o.worker), "forced_remote")
        });
    }
    let best = best_worker(eligible.into_iter().filter(|o| o.machine.has_free_slot()));
    match (request.home.has_free_slot(), best) {
        (true, Some(w)) if beats_home(w, &request.home) => {
            place(Target::Worker(w.worker), "highest_rate")
        }
        (true, _) => place(Target::Home, "home_highest_rate"),
        (false, Some(w)) => place(Target::Worker(w.worker), "highest_rate"),
        (false, None) => Choice::Wait,
    }
}

fn beats_home(worker: &Offer, home: &Machine) -> bool {
    worker.machine.rate_after_one_more() > home.rate_after_one_more() + TIE
}

/// The offer with the highest rate; the first listed wins a tie.
fn best_worker<'a>(offers: impl Iterator<Item = &'a Offer>) -> Option<&'a Offer> {
    offers.fold(None, |best: Option<&Offer>, o| match best {
        Some(b) if o.machine.rate_after_one_more() <= b.machine.rate_after_one_more() + TIE => {
            Some(b)
        }
        _ => Some(o),
    })
}

fn place(target: Target, reason: &str) -> Choice {
    Choice::Place(Decision {
        target,
        reason: reason.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Target::{Home, Worker};

    fn machine(slots: u32, running: u32, capacity: f64) -> Machine {
        Machine {
            slots,
            running,
            capacity,
            speed: 1.0,
            slope: 0.0,
        }
    }

    fn sloped(speed: f64, slope: f64, base: Machine) -> Machine {
        Machine {
            speed,
            slope,
            ..base
        }
    }

    fn ok(worker: usize, machine: Machine) -> Offer {
        Offer {
            worker,
            machine,
            verdict: Ok(()),
        }
    }

    fn refused(worker: usize, machine: Machine) -> Offer {
        Offer {
            worker,
            machine,
            verdict: Err(Ineligible::CrateTypeBin),
        }
    }

    fn pick(mode: PlaceMode, home: Machine, offers: &[Offer]) -> Option<(Target, &'static str)> {
        match decide(&Request {
            mode,
            home,
            offers,
            late_workers: false,
        }) {
            Choice::Place(d) => Some((d.target, leak(d.reason))),
            Choice::Wait => None,
        }
    }

    /// Test reasons are a small fixed set; leaking keeps the table terse.
    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    #[test]
    fn the_rate_is_the_share_after_one_more_times_speed_over_one_plus_slope() {
        // O below k + 1: each of k + 1 gets O / (k + 1) of a thread.
        assert_eq!(machine(8, 3, 2.0).rate_after_one_more(), 0.5);
        // O above k + 1: a process cannot run faster than one thread.
        assert_eq!(machine(8, 3, 9.0).rate_after_one_more(), 1.0);
        let slow = sloped(0.78, 0.062, machine(8, 0, 4.0));
        assert!((slow.rate_after_one_more() - 0.78 / 1.062).abs() < 1e-12);
        // Slope 0 leaves share times speed; slope 1 halves it.
        assert_eq!(
            sloped(0.5, 0.0, machine(8, 0, 4.0)).rate_after_one_more(),
            0.5
        );
        assert!((sloped(1.0, 1.0, machine(8, 0, 4.0)).rate_after_one_more() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn a_flagged_speed_beats_the_probe_and_without_one_the_probe_stays() {
        // The flag wins even before either box has probed.
        assert_eq!(thread_speed(Some(0.78), 0.0, None), 0.78);
        assert_eq!(thread_speed(Some(0.78), 0.86, Some(1.0)), 0.78);
        // No flag: the probe scores' ratio, or 1 until both have probed.
        assert_eq!(thread_speed(None, 0.86, Some(1.0)), 0.86);
        assert_eq!(thread_speed(None, 0.0, Some(1.0)), 1.0);
        assert_eq!(thread_speed(None, 0.86, None), 1.0);
    }

    #[test]
    fn a_flagged_speed_changes_where_a_process_goes() {
        let crowded = machine(11, 4, 2.0);
        let roomy = machine(16, 2, 16.0);
        // At speed 0.78 and slope 0.062 the worker gives 0.73 of a thread,
        // above home's 0.4; at speed 0.3 it gives 0.28, below it.
        let fast = sloped(0.78, 0.062, roomy);
        let slow = sloped(0.3, 0.062, roomy);
        assert_eq!(
            pick(PlaceMode::Auto, crowded, &[ok(0, fast)]),
            Some((Worker(0), "highest_rate"))
        );
        assert_eq!(
            pick(PlaceMode::Auto, crowded, &[ok(0, slow)]),
            Some((Home, "home_highest_rate"))
        );
    }

    #[test]
    fn auto_picks_the_highest_rate_and_home_wins_a_tie() {
        let roomy = machine(16, 2, 16.0);
        // Both boxes would run one more at a full thread: a tie.
        let home = machine(11, 4, 11.0);
        assert_eq!(
            pick(PlaceMode::Auto, home, &[ok(0, roomy)]),
            Some((Home, "home_highest_rate"))
        );
        // Home's 5th process would get 2 / 5 of a thread; the worker's, a whole one.
        let crowded = machine(11, 4, 2.0);
        assert_eq!(
            pick(PlaceMode::Auto, crowded, &[ok(0, roomy)]),
            Some((Worker(0), "highest_rate"))
        );
        // Speed 0.78 and slope 0.2 give 0.65 a thread, still above home's 0.4.
        let slow = sloped(0.78, 0.2, roomy);
        assert_eq!(
            pick(PlaceMode::Auto, crowded, &[ok(0, slow)]),
            Some((Worker(0), "highest_rate"))
        );
        // At home's 0.8 the same worker loses.
        let better_home = machine(11, 4, 4.0);
        assert_eq!(
            pick(PlaceMode::Auto, better_home, &[ok(0, slow)]),
            Some((Home, "home_highest_rate"))
        );
    }

    #[test]
    fn the_first_of_equal_workers_wins_and_a_better_one_beats_it() {
        let crowded = machine(11, 4, 2.0);
        let roomy = machine(16, 2, 16.0);
        assert_eq!(
            pick(PlaceMode::Auto, crowded, &[ok(0, roomy), ok(1, roomy)]),
            Some((Worker(0), "highest_rate"))
        );
        let squeezed = machine(16, 9, 5.0);
        assert_eq!(
            pick(PlaceMode::Auto, crowded, &[ok(0, squeezed), ok(1, roomy)]),
            Some((Worker(1), "highest_rate"))
        );
    }

    #[test]
    fn a_process_waits_only_when_no_box_has_a_free_slot() {
        let full_home = machine(11, 11, 11.0);
        let full_worker = machine(16, 16, 16.0);
        assert_eq!(
            pick(PlaceMode::Auto, full_home, &[ok(0, full_worker)]),
            None
        );
        // A full home sends the process to a worker with a slot, however slow.
        let slow = sloped(0.3, 0.5, machine(16, 15, 1.0));
        assert_eq!(
            pick(PlaceMode::Auto, full_home, &[ok(0, slow)]),
            Some((Worker(0), "highest_rate"))
        );
        // A full faster worker is not waited for.
        let home = machine(11, 10, 2.0);
        assert_eq!(
            pick(PlaceMode::Auto, home, &[ok(0, full_worker)]),
            Some((Home, "home_highest_rate"))
        );
        // Refused by the worker and full at home: it waits for home.
        let free_worker = machine(16, 0, 16.0);
        assert_eq!(
            pick(PlaceMode::Auto, full_home, &[refused(0, free_worker)]),
            Some((Home, "crate_type_bin"))
        );
    }

    #[test]
    fn capacity_below_the_count_lowers_the_rate() {
        // Home runs 9 processes on 3 threads' worth of capacity; its next
        // would get 0.3 of a thread. The worker runs 3 on 12: its next gets 1.
        let home = machine(11, 9, 3.0);
        let worker = machine(16, 3, 12.0);
        assert_eq!(
            pick(PlaceMode::Auto, home, &[ok(0, worker)]),
            Some((Worker(0), "highest_rate"))
        );
    }

    #[test]
    fn a_saturated_probe_keeps_capacity_at_or_above_the_count() {
        // Nobody waits, so O is max(k, probe): home's probe found 6 threads,
        // the worker's 16. Each box's next process runs at a full thread.
        let home = machine(11, 2, 6.0);
        let worker = machine(16, 2, 16.0);
        assert_eq!(
            pick(PlaceMode::Auto, home, &[ok(0, worker)]),
            Some((Home, "home_highest_rate"))
        );
        // With 8 running, O = max(8, 6) = 8: home's 9th would get 8 / 9 of a
        // thread, and the worker's next a whole one.
        assert_eq!(
            pick(PlaceMode::Auto, machine(11, 8, 8.0), &[ok(0, worker)]),
            Some((Worker(0), "highest_rate"))
        );
    }

    #[test]
    fn no_worker_and_ineligible_processes_run_at_home() {
        let free_home = machine(11, 0, 11.0);
        let worker = machine(16, 0, 16.0);
        assert_eq!(
            pick(PlaceMode::Auto, free_home, &[]),
            Some((Home, "no_worker"))
        );
        assert_eq!(
            pick(PlaceMode::Auto, free_home, &[refused(0, worker)]),
            Some((Home, "crate_type_bin"))
        );
        assert_eq!(
            pick(
                PlaceMode::Auto,
                machine(11, 5, 1.0),
                &[refused(0, worker), ok(1, machine(16, 1, 16.0))]
            ),
            Some((Worker(1), "highest_rate"))
        );
    }

    #[test]
    fn forced_modes_ignore_slots() {
        let full_home = machine(11, 11, 11.0);
        let worker = machine(16, 16, 0.5);
        assert_eq!(
            pick(PlaceMode::Home, full_home, &[ok(0, worker)]),
            Some((Home, "forced_home"))
        );
        assert_eq!(
            pick(PlaceMode::Remote, full_home, &[ok(0, worker)]),
            Some((Worker(0), "forced_remote"))
        );
        assert_eq!(
            pick(PlaceMode::Remote, full_home, &[refused(0, worker)]),
            Some((Home, "crate_type_bin"))
        );
        assert_eq!(
            pick(PlaceMode::Remote, full_home, &[]),
            Some((Home, "no_worker"))
        );
    }
}
