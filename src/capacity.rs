//! A box's capacity O (design rule 5): the thread-equivalents that xcom's
//! processes get there at their own niceness. With k of them running, each
//! runs at `min(1, O / k)` of a thread.
//!
//! O is measured. While the placed processes wait for a CPU (run time below
//! 0.9 of run plus wait in `schedstat`, over 5 s), O is the thread-equivalents
//! they received. Otherwise O is the larger of k and the last probe: one
//! spinner per slot for 200 ms at the work's niceness. A probe runs when the
//! work first arrives and again once the box has run no placed process for
//! 10 s.
//!
//! `Meter` and the free functions are pure; `Gauge` adds the clock, `/proc`
//! and the spinners, and is what the agent and the broker each hold.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How far back one reading of the share looks.
pub const WINDOW: Duration = Duration::from_secs(5);
/// Placed processes that ran less than this share of run plus wait count as waiting.
pub const WAITING_BELOW: f64 = 0.9;
/// How long the spinners run.
pub const PROBE_LENGTH: Duration = Duration::from_millis(200);
/// With no placed process running for this long, the next reading is a probe.
pub const IDLE_BEFORE_PROBE: Duration = Duration::from_secs(10);

/// What one probe found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    /// Thread-equivalents the spinners got: their CPU time over wall time.
    pub threads: f64,
    /// Millions of spin-loop iterations per CPU second of one thread. The
    /// loop is the same on every box, so the ratio of two boxes is their
    /// thread speed.
    pub speed: f64,
}

/// A thread of a placed process: its pid and tid.
pub type TaskKey = (u32, u32);

/// Cumulative scheduler time of one thread, in nanoseconds, from
/// `/proc/PID/task/TID/schedstat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskSched {
    pub task: TaskKey,
    pub run_ns: u64,
    pub wait_ns: u64,
}

/// What the placed processes got over the window.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Share {
    pub run_ns: u64,
    pub wait_ns: u64,
    /// The time in the window during which a placed process existed.
    pub span: Duration,
}

impl Share {
    /// True when the processes wanted more CPU than they got.
    pub fn waited(&self) -> bool {
        let wanted = self.run_ns + self.wait_ns;
        wanted > 0 && (self.run_ns as f64) < WAITING_BELOW * wanted as f64
    }

    /// Thread-equivalents received while processes existed.
    pub fn received(&self) -> f64 {
        match self.span.as_secs_f64() {
            0.0 => 0.0,
            span => self.run_ns as f64 / 1e9 / span,
        }
    }
}

/// O from the window's share, the processes running now and the last probe.
pub fn capacity(share: &Share, running: u32, last_probe: f64) -> f64 {
    match share.waited() {
        true => share.received(),
        false => f64::from(running).max(last_probe),
    }
}

/// Thread-equivalents and speed from the spinners' CPU time and iteration
/// counts over `wall`. A spinner that got no CPU time adds nothing to speed.
pub fn probe_result(spinners: &[(Duration, u64)], wall: Duration) -> Probe {
    let cpu: f64 = spinners.iter().map(|(cpu, _)| cpu.as_secs_f64()).sum();
    let iterations: u64 = spinners.iter().map(|(_, n)| n).sum();
    Probe {
        threads: match wall.as_secs_f64() {
            0.0 => 0.0,
            wall => cpu / wall,
        },
        speed: match cpu {
            c if c > 0.0 => iterations as f64 / c / 1e6,
            _ => 0.0,
        },
    }
}

/// Time spent in one interval between two observations.
struct Step {
    at: Instant,
    run_ns: u64,
    wait_ns: u64,
    /// Zero when no placed process existed.
    span: Duration,
}

/// The window and the probe schedule. No clock, no `/proc`.
#[derive(Default)]
pub struct Meter {
    last: HashMap<TaskKey, (u64, u64)>,
    steps: VecDeque<Step>,
    previous: Option<Instant>,
    busy_until: Option<Instant>,
    probed_at: Option<Instant>,
    probe: Option<Probe>,
}

impl Meter {
    /// Takes the cumulative times of every live thread of the placed
    /// processes at `now`, and how many processes run. A thread seen for the
    /// first time counts from zero; one that has gone leaves what it did
    /// since the last observation uncounted.
    pub fn observe(&mut self, now: Instant, tasks: &[TaskSched], running: u32) {
        let (mut run_ns, mut wait_ns) = (0, 0);
        let mut seen = HashMap::with_capacity(tasks.len());
        for t in tasks {
            let (run0, wait0) = self.last.get(&t.task).copied().unwrap_or((0, 0));
            run_ns += t.run_ns.saturating_sub(run0);
            wait_ns += t.wait_ns.saturating_sub(wait0);
            seen.insert(t.task, (t.run_ns, t.wait_ns));
        }
        self.last = seen;
        let since = self.previous.map_or(Duration::ZERO, |p| now - p);
        let span = if tasks.is_empty() && running == 0 {
            Duration::ZERO
        } else {
            since
        };
        self.steps.push_back(Step {
            at: now,
            run_ns,
            wait_ns,
            span,
        });
        self.previous = Some(now);
        if running > 0 {
            self.busy_until = Some(now);
        }
        while self
            .steps
            .front()
            .is_some_and(|s| now.duration_since(s.at) > WINDOW)
        {
            self.steps.pop_front();
        }
    }

    pub fn share(&self) -> Share {
        self.steps.iter().fold(Share::default(), |sum, s| Share {
            run_ns: sum.run_ns + s.run_ns,
            wait_ns: sum.wait_ns + s.wait_ns,
            span: sum.span + s.span,
        })
    }

    /// O now, with `running` placed processes.
    pub fn capacity(&self, running: u32) -> f64 {
        capacity(
            &self.share(),
            running,
            self.probe.map_or(0.0, |p| p.threads),
        )
    }

    pub fn last_probe(&self) -> Option<Probe> {
        self.probe
    }

    pub fn record_probe(&mut self, now: Instant, probe: Probe) {
        self.probe = Some(probe);
        self.probed_at = Some(now);
    }

    /// True before the first probe, and after `IDLE_BEFORE_PROBE` with no
    /// placed process running, once for each such idle stretch.
    pub fn probe_due(&self, now: Instant, running: u32) -> bool {
        let (Some(probed), busy) = (self.probed_at, self.busy_until) else {
            return true;
        };
        let idle = busy.is_some_and(|b| b > probed && now.duration_since(b) >= IDLE_BEFORE_PROBE);
        running == 0 && idle
    }
}

/// A box's meter with its clock, its `/proc` and its spinners. `slots` is
/// how many spinners a probe runs: the box's threads, home's less one.
pub struct Gauge {
    slots: u32,
    meter: Mutex<Meter>,
    /// Serializes probes, so two callers wanting the first probe run one.
    probing: Mutex<()>,
    /// The work's niceness, from its latest spawn.
    nice: Mutex<Option<i32>>,
}

impl Gauge {
    pub fn new(slots: u32) -> Self {
        Gauge {
            slots: slots.max(1),
            meter: Mutex::default(),
            probing: Mutex::default(),
            nice: Mutex::default(),
        }
    }

    pub fn note_nice(&self, nice: i32) {
        *self.nice.lock().unwrap_or_else(|p| p.into_inner()) = Some(nice);
    }

    fn nice(&self) -> Option<i32> {
        *self.nice.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reads the placed processes' threads now. `roots` are the processes
    /// xcom started on this box; their descendants count with them.
    pub fn tick(&self, roots: &[u32]) {
        let tasks = read_tasks(roots);
        self.meter()
            .observe(Instant::now(), &tasks, roots.len() as u32);
    }

    pub fn capacity(&self, running: u32) -> f64 {
        self.meter().capacity(running)
    }

    pub fn last_probe(&self) -> Option<Probe> {
        self.meter().last_probe()
    }

    /// Probes at niceness `nice` unless one has run already.
    pub fn probe_first(&self, nice: i32) {
        let _one = self.probing.lock().unwrap_or_else(|p| p.into_inner());
        if self.meter().last_probe().is_none() {
            self.run_probe(nice);
        }
    }

    /// Probes if the schedule says so, at the work's niceness; a no-op
    /// until a spawn has told the gauge what that is.
    pub fn probe_if_due(&self, running: u32) {
        let Some(nice) = self.nice() else { return };
        let _one = self.probing.lock().unwrap_or_else(|p| p.into_inner());
        if self.meter().probe_due(Instant::now(), running) {
            self.run_probe(nice);
        }
    }

    /// Runs one probe, which takes `PROBE_LENGTH`.
    pub fn probe_now(&self, nice: i32) {
        let _one = self.probing.lock().unwrap_or_else(|p| p.into_inner());
        self.run_probe(nice);
    }

    fn run_probe(&self, nice: i32) {
        let probe = spin(self.slots, nice, PROBE_LENGTH);
        self.meter().record_probe(Instant::now(), probe);
    }

    fn meter(&self) -> MutexGuard<'_, Meter> {
        self.meter.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// `threads` spinners at niceness `nice` for `length`.
fn spin(threads: u32, nice: i32, length: Duration) -> Probe {
    let began = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|_| std::thread::spawn(move || spinner(nice, length)))
        .collect();
    let results: Vec<_> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    probe_result(&results, began.elapsed().max(length))
}

/// One spinner: its CPU time and iteration count. A dependent multiply
/// chain, so the count follows the core's speed, not its width.
fn spinner(nice: i32, length: Duration) -> (Duration, u64) {
    // SAFETY: plain calls on this thread. A niceness below the thread's
    // current one needs privilege; without it the spinner keeps its own.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, nice) };
    let (began, cpu_began) = (Instant::now(), thread_cpu());
    let (mut x, mut n) = (0x9E37_79B9_7F4A_7C15u64, 0u64);
    while began.elapsed() < length {
        for _ in 0..4096 {
            x = x.wrapping_mul(0x2545_F491_4F6C_DD1D).rotate_left(13) ^ n;
            n += 1;
        }
    }
    std::hint::black_box(x);
    (thread_cpu() - cpu_began, n)
}

fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec, and the clock id is a constant.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Every thread of `roots` and their descendants, from `/proc`. A box
/// without `schedstat` gives none, and then O is the probe's.
fn read_tasks(roots: &[u32]) -> Vec<TaskSched> {
    if roots.is_empty() {
        return Vec::new();
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, ppid) in read_parents() {
        children.entry(ppid).or_default().push(pid);
    }
    let mut tasks = Vec::new();
    let mut todo = roots.to_vec();
    while let Some(pid) = todo.pop() {
        todo.extend(children.get(&pid).into_iter().flatten());
        tasks.extend(threads_of(pid));
    }
    tasks
}

fn read_parents() -> Vec<(u32, u32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            Some((pid, parent_of(&text)?))
        })
        .collect()
}

/// The parent from a `/proc/PID/stat` line. The command name may hold
/// spaces and parentheses, so fields are counted from the last `)`.
fn parent_of(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn threads_of(pid: u32) -> Vec<TaskSched> {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|tid| {
            let text = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/schedstat")).ok()?;
            let (run_ns, wait_ns) = parse_schedstat(&text)?;
            Some(TaskSched {
                task: (pid, tid),
                run_ns,
                wait_ns,
            })
        })
        .collect()
}

/// Run and wait nanoseconds from a `schedstat` line: `run wait slices`.
fn parse_schedstat(text: &str) -> Option<(u64, u64)> {
    let mut fields = text.split_whitespace();
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000_000;

    fn share(run: u64, wait: u64, secs: u64) -> Share {
        Share {
            run_ns: run,
            wait_ns: wait,
            span: Duration::from_secs(secs),
        }
    }

    #[test]
    fn processes_that_wait_get_the_threads_they_received() {
        // Four processes over 5 s: 10 s of run, 10 s of wait.
        let s = share(10 * SEC, 10 * SEC, 5);
        assert!(s.waited());
        assert_eq!(capacity(&s, 4, 12.0), 2.0);
    }

    #[test]
    fn processes_that_do_not_wait_leave_the_larger_of_k_and_the_probe() {
        let s = share(95 * SEC / 10, SEC / 2, 5);
        assert!(!s.waited());
        assert_eq!(capacity(&s, 3, 7.5), 7.5);
        assert_eq!(capacity(&s, 9, 7.5), 9.0);
    }

    #[test]
    fn the_waiting_line_is_nine_tenths() {
        assert!(share(89, 11, 1).waited());
        assert!(!share(90, 10, 1).waited());
    }

    #[test]
    fn no_process_is_the_saturated_probe_path() {
        let s = Share::default();
        assert!(!s.waited());
        assert_eq!(capacity(&s, 0, 11.4), 11.4);
        assert_eq!(capacity(&s, 0, 0.0), 0.0);
    }

    #[test]
    fn spinners_give_threads_and_speed() {
        let ms = Duration::from_millis;
        let p = probe_result(&[(ms(100), 50_000_000), (ms(100), 50_000_000)], ms(200));
        assert_eq!(p.threads, 1.0);
        assert_eq!(p.speed, 500.0);
        let starved = probe_result(&[(Duration::ZERO, 10)], ms(200));
        assert_eq!((starved.threads, starved.speed), (0.0, 0.0));
    }

    fn t(tid: u32, run: u64, wait: u64) -> TaskSched {
        TaskSched {
            task: (1, tid),
            run_ns: run,
            wait_ns: wait,
        }
    }

    #[test]
    fn the_meter_sums_what_each_thread_did_since_the_last_look() {
        let mut m = Meter::default();
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        m.observe(t0, &[], 0);
        m.observe(t0 + sec(1), &[t(1, SEC / 2, SEC / 2)], 1);
        m.observe(t0 + sec(2), &[t(1, SEC, SEC), t(2, SEC / 2, 0)], 1);
        let s = m.share();
        assert_eq!((s.run_ns, s.wait_ns), (SEC * 3 / 2, SEC));
        assert_eq!(s.span, sec(2));
        assert!(s.waited());
    }

    #[test]
    fn the_meter_forgets_what_is_older_than_the_window() {
        let mut m = Meter::default();
        let t0 = Instant::now();
        m.observe(t0, &[t(1, 0, 0)], 1);
        m.observe(t0 + Duration::from_secs(1), &[t(1, SEC, 4 * SEC)], 1);
        m.observe(t0 + Duration::from_secs(8), &[t(1, 7 * SEC, 4 * SEC)], 1);
        // The step at t0 + 1 s is 7 s old; only the last step stays.
        assert_eq!(m.share().run_ns, 6 * SEC);
        assert_eq!(m.share().wait_ns, 0);
    }

    #[test]
    fn a_probe_is_due_at_the_start_and_once_after_ten_idle_seconds() {
        let mut m = Meter::default();
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        assert!(m.probe_due(t0, 0));
        m.record_probe(
            t0,
            Probe {
                threads: 4.0,
                speed: 1.0,
            },
        );
        assert!(
            !m.probe_due(t0 + sec(60), 0),
            "nothing has run since the probe"
        );
        m.observe(t0 + sec(61), &[t(1, SEC, 0)], 1);
        assert!(!m.probe_due(t0 + sec(62), 1), "a process is running");
        assert!(!m.probe_due(t0 + sec(65), 0), "idle for 4 s");
        assert!(m.probe_due(t0 + sec(71), 0), "idle for 10 s");
        m.record_probe(
            t0 + sec(71),
            Probe {
                threads: 4.0,
                speed: 1.0,
            },
        );
        assert!(!m.probe_due(t0 + sec(100), 0), "once for each idle stretch");
    }

    #[test]
    fn schedstat_and_stat_lines_parse() {
        assert_eq!(
            parse_schedstat("863859970 988806768 360\n"),
            Some((863859970, 988806768))
        );
        assert_eq!(parse_schedstat(""), None);
        assert_eq!(parent_of("42 (a (b) c) S 7 42 42 0"), Some(7));
    }

    #[test]
    fn this_process_has_threads_with_scheduler_time() {
        let me = std::process::id();
        let tasks = read_tasks(&[me]);
        assert!(tasks.iter().any(|t| t.task.0 == me), "{tasks:?}");
        assert!(read_tasks(&[]).is_empty());
    }

    /// The first CPU this process may run on, for `taskset -c`: a box or a
    /// container can leave CPU 0 out of the allowed set, and pinning to it then fails.
    fn first_allowed_cpu() -> String {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let list = status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .unwrap()
            .trim();
        list.split([',', '-']).next().unwrap().to_string()
    }

    #[test]
    fn three_processes_on_one_cpu_wait_and_share_one_thread() {
        let cpu = first_allowed_cpu();
        let spin = ["-c", cpu.as_str(), "sh", "-c", "while :; do :; done"];
        let mut children: Vec<_> = (0..3)
            .map(|_| {
                std::process::Command::new("taskset")
                    .args(spin)
                    .spawn()
                    .unwrap()
            })
            .collect();
        let roots: Vec<u32> = children.iter().map(|c| c.id()).collect();
        let gauge = Gauge::new(4);
        for _ in 0..4 {
            gauge.tick(&roots);
            std::thread::sleep(Duration::from_millis(500));
        }
        gauge.tick(&roots);
        let o = gauge.capacity(3);
        children.iter_mut().for_each(|c| drop(c.kill()));
        children.iter_mut().for_each(|c| drop(c.wait()));
        // Three runnable threads on one CPU get at most that CPU between
        // them, less what other tests take from it.
        assert!((0.05..=1.3).contains(&o), "O = {o}");
    }

    #[test]
    fn a_probe_of_two_spinners_gets_about_two_threads() {
        let p = spin(2, 0, Duration::from_millis(100));
        assert!(p.threads > 0.2 && p.threads <= 2.2, "{p:?}");
        assert!(p.speed > 0.0, "{p:?}");
    }
}
