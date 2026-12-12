//! The views of a snapshot, as text. Every function here is pure: the
//! terminal rules and the clock come in as arguments, so a test needs no
//! terminal. Words carry the state; colour only helps. Output is ASCII
//! apart from what a worker's own text holds, which is cleaned first.

use super::state::{MachineRow, RowState, Snapshot, Status};
use crate::discover::one_line;

/// The most machine rows the pinned block shows; the rest are counted.
pub const MAX_ROWS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
    pub spin: bool,
}

impl Style {
    pub const PLAIN: Style = Style {
        color: false,
        spin: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Dim,
    Good,
    Warn,
    Bad,
    Strong,
}

struct Cell {
    text: String,
    tone: Tone,
}

fn cell(text: impl Into<String>) -> Cell {
    Cell {
        text: text.into(),
        tone: Tone::Plain,
    }
}

fn toned(text: impl Into<String>, tone: Tone) -> Cell {
    Cell {
        text: text.into(),
        tone,
    }
}

fn paint(text: &str, tone: Tone, style: Style) -> String {
    let code = match tone {
        _ if !style.color => return text.to_string(),
        Tone::Plain => return text.to_string(),
        Tone::Dim => "2",
        Tone::Good => "32",
        Tone::Warn => "33",
        Tone::Bad => "1;31",
        Tone::Strong => "1",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

/// Text from another machine, as one printable line.
pub fn clean(text: &str) -> String {
    one_line(text)
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    match width {
        0..=3 => text.chars().take(width).collect(),
        _ => format!("{}...", text.chars().take(width - 3).collect::<String>()),
    }
}

/// Rows of cells as lines. Columns are padded to the widest cell; the last
/// column runs free and is cut so that no line is wider than `max_width`.
fn layout(
    rows: &[Vec<Cell>],
    right: &[usize],
    max_width: Option<usize>,
    style: Style,
) -> Vec<String> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let width_of = |col: usize| {
        rows.iter()
            .filter_map(|r| r.get(col))
            .map(|c| c.text.chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..columns).map(width_of).collect();
    rows.iter()
        .map(|row| {
            let mut line = String::new();
            let mut used = 0;
            for (col, cell) in row.iter().enumerate() {
                let last = col + 1 == columns;
                let room = max_width.map(|w| w.saturating_sub(used));
                let text = match (last, room) {
                    (true, Some(room)) => truncate(&cell.text, room),
                    _ => cell.text.clone(),
                };
                let pad = widths[col].saturating_sub(text.chars().count());
                let (before, after) = match (last, right.contains(&col)) {
                    (true, _) => (0, 0),
                    (false, true) => (pad, 0),
                    (false, false) => (0, pad),
                };
                let sep = if last { 0 } else { 2 };
                line.push_str(&" ".repeat(before));
                line.push_str(&paint(&text, cell.tone, style));
                line.push_str(&" ".repeat(after + sep));
                used += before + text.chars().count() + after + sep;
            }
            line.trim_end().to_string()
        })
        .collect()
}

/// `m:ss`, or `h:mm:ss` from an hour.
pub fn clock(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=3599 => format!("{}:{:02}", s / 60, s % 60),
        _ => format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60),
    }
}

fn state_cell(row: &MachineRow) -> Cell {
    let home = row.kind == "home";
    match row.state {
        RowState::Busy => toned("busy", Tone::Good),
        RowState::Connected if home => toned("idle", Tone::Dim),
        RowState::Connected => cell("connected"),
        RowState::Lost => toned("LOST", Tone::Bad),
        RowState::Refused => toned("REFUSED", Tone::Bad),
        RowState::LeftOut => toned("LEFT OUT", Tone::Warn),
    }
}

fn name_cell(row: &MachineRow) -> Cell {
    cell(truncate(&clean(&row.name), 16))
}

fn slots_text(row: &MachineRow) -> String {
    match row.slots {
        Some(slots) => format!("{}/{}", row.running, slots),
        None => "-".into(),
    }
}

fn bar(row: &MachineRow) -> String {
    const WIDTH: u32 = 8;
    let Some(slots) = row.slots.filter(|s| *s > 0) else {
        return format!("[{}] {}", ".".repeat(WIDTH as usize), slots_text(row));
    };
    let filled = (row.running * WIDTH).div_ceil(slots).min(WIDTH);
    format!(
        "[{}{}] {}",
        "#".repeat(filled as usize),
        ".".repeat((WIDTH - filled) as usize),
        slots_text(row)
    )
}

fn rate_text(per_s: f64) -> String {
    if per_s <= 0.0 {
        "-".into()
    } else {
        format!("{per_s:.1}/s")
    }
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The note of a row: what a person needs to know about it that its
/// numbers do not say.
fn note(row: &MachineRow) -> String {
    let reason = row.reason.as_deref().map(clean).unwrap_or_default();
    match row.state {
        RowState::Lost => format!("lost ({reason}); {} ran again at home", row.reran),
        RowState::Refused | RowState::LeftOut => reason,
        _ if row.kind == "home" && row.rerun_in > 0 => {
            format!("took {}", plural(row.rerun_in, "rerun", "reruns"))
        }
        _ if row.reran > 0 => format!("{} ran again at home", row.reran),
        _ => row.unused.as_deref().map(clean).unwrap_or_default(),
    }
}

fn status_word(snap: &Snapshot) -> &'static str {
    match snap.status {
        Status::Starting => "starting",
        Status::Running => "running",
        Status::Ended => "ended",
        Status::Died => "DIED",
    }
}

fn job_line(snap: &Snapshot) -> String {
    let job = &snap.job;
    let mut line = format!(
        "jobs  {} done, {} running, {} queued; home {}, remote {}; {}",
        job.done,
        job.running,
        job.queued,
        job.at_home,
        job.remote,
        rate_text(job.per_s)
    );
    if job.reruns > 0 {
        line.push_str(&format!("; {} ran again at home", job.reruns));
    }
    line
}

/// The height the pinned block has for a run with `machines` rows.
pub fn block_height(machines: usize) -> usize {
    3 + machines.min(MAX_ROWS) + usize::from(machines > MAX_ROWS)
}

/// The pinned block: exactly `height` lines, none wider than `width`.
pub fn block(
    snap: &Snapshot,
    (width, height): (usize, usize),
    style: Style,
    tick: u64,
) -> Vec<String> {
    let spin = match (style.spin, snap.status) {
        (true, Status::Starting | Status::Running) => {
            format!(" {}", ['|', '/', '-', '\\'][(tick % 4) as usize])
        }
        _ => String::new(),
    };
    let header = format!(
        "{} {}  {}  {} {}{}",
        paint("xcom", Tone::Strong, style),
        snap.run_id,
        clean(&snap.command),
        clock(snap.elapsed_ms),
        status_word(snap),
        spin
    );
    let mut rows = vec![vec![
        toned("MACHINE", Tone::Dim),
        toned("STATE", Tone::Dim),
        toned("SLOTS", Tone::Dim),
        toned("DONE", Tone::Dim),
        toned("RATE", Tone::Dim),
        toned("NOTE", Tone::Dim),
    ]];
    let shown = snap.machines.len().min(MAX_ROWS);
    for row in &snap.machines[..shown] {
        rows.push(vec![
            name_cell(row),
            state_cell(row),
            cell(bar(row)),
            cell(row.done.to_string()),
            cell(rate_text(row.per_s)),
            cell(note(row)),
        ]);
    }
    let mut table = layout(&rows, &[3], Some(width), style);
    if snap.machines.len() > MAX_ROWS {
        table.push(format!("+{} more machines", snap.machines.len() - MAX_ROWS));
    }
    let mut lines = vec![header, job_line(snap)];
    lines.extend(table);
    lines.resize(height, String::new());
    lines
        .into_iter()
        .map(|line| fit_visible(&line, width))
        .collect()
}

/// Cuts a line to `width` visible columns, leaving escape sequences whole.
fn fit_visible(line: &str, width: usize) -> String {
    let mut out = String::new();
    let (mut seen, mut in_escape, mut cut, mut painted) = (0, false, false, false);
    for c in line.chars() {
        match (in_escape, c) {
            (true, 'm') => {
                in_escape = false;
                out.push(c);
            }
            (true, _) => out.push(c),
            (false, '\x1b') => {
                in_escape = true;
                painted = true;
                out.push(c);
            }
            (false, _) if seen < width => {
                seen += 1;
                out.push(c);
            }
            (false, _) => cut = true,
        }
    }
    if cut && painted {
        out.push_str("\x1b[0m");
    }
    out
}

/// One line for a terminal that cannot hold a block.
pub fn plain_line(snap: &Snapshot) -> String {
    let workers: Vec<String> = snap
        .machines
        .iter()
        .filter(|m| m.kind == "worker")
        .map(|m| match m.state {
            RowState::Busy | RowState::Connected => {
                format!("{} {}", clean(&m.name), slots_text(m))
            }
            _ => format!("{} {}", clean(&m.name), state_word(m.state)),
        })
        .collect();
    let mut line = format!(
        "xcom: {} done, {} running, {} queued",
        snap.job.done, snap.job.running, snap.job.queued
    );
    if !workers.is_empty() {
        line.push_str(&format!("; {}", workers.join(", ")));
    }
    line
}

fn state_word(state: RowState) -> &'static str {
    match state {
        RowState::Connected => "connected",
        RowState::Busy => "busy",
        RowState::Lost => "LOST",
        RowState::Refused => "REFUSED",
        RowState::LeftOut => "LEFT OUT",
    }
}

/// What the summary needs that a snapshot does not hold.
pub struct SummaryFacts {
    pub strict: bool,
    /// A worker problem that `--strict` fails a run for, not only a worker
    /// that failed to end in time.
    pub strict_fails: bool,
    pub ran: bool,
    /// The terminal's width, when the summary goes to one.
    pub width: Option<usize>,
}

/// What happened to each worker that was refused or left out, and what to
/// do: lines under a table, where a sentence has room.
fn problem_details(snap: &Snapshot) -> Vec<String> {
    let mut lines = Vec::new();
    let unused = snap
        .machines
        .iter()
        .filter(|m| matches!(m.state, RowState::Refused | RowState::LeftOut));
    for row in unused {
        let why = row.why.as_deref().map(clean).unwrap_or_default();
        lines.push(format!("{}: {why}", clean(&row.name)));
        if let Some(fix) = row.fix.as_deref() {
            lines.push(format!("  to fix it: {}", clean(fix)));
        }
    }
    lines
}

/// The end-of-run summary, for standard error.
pub fn summary(snap: &Snapshot, facts: &SummaryFacts, style: Style) -> String {
    let ended = clock(snap.elapsed_ms);
    let command = match (facts.ran, snap.exit) {
        (false, _) => "the command did not run".to_string(),
        (true, Some(code)) => format!("the command exited {code}"),
        (true, None) => "a signal ended the command".to_string(),
    };
    let mut rows = vec![[
        "MACHINE", "STATE", "PLACED", "DONE", "FAILED", "RERAN", "PEAK", "BUSY", "NOTE",
    ]
    .iter()
    .map(|t| toned(*t, Tone::Dim))
    .collect::<Vec<_>>()];
    for row in &snap.machines {
        rows.push(summary_row(row));
    }
    let mut out = format!("xcom: run {} ended in {ended}; {command}\n", snap.run_id);
    let room = facts.width.map(|w| w.saturating_sub(2));
    for line in layout(&rows, &[2, 3, 4, 5, 6, 7], room, style) {
        out.push_str(&format!("  {line}\n"));
    }
    for line in problem_details(snap) {
        out.push_str(&format!("  {line}\n"));
    }
    out.push_str(&problem_line(snap, facts, style));
    out
}

/// The note of a summary row. The RERAN column says how many, so a lost
/// worker's note is its reason: the row has to fit a terminal.
fn summary_note(row: &MachineRow) -> String {
    match row.state {
        RowState::Lost => format!(
            "lost ({})",
            row.reason.as_deref().map(clean).unwrap_or_default()
        ),
        _ => note(row),
    }
}

fn summary_row(row: &MachineRow) -> Vec<Cell> {
    let peak = match (row.peak, row.slots) {
        (0, _) => "-".to_string(),
        (peak, Some(slots)) => format!("{peak}/{slots}"),
        (peak, None) => peak.to_string(),
    };
    let busy = if row.busy_ms == 0 {
        "-".to_string()
    } else {
        clock(row.busy_ms)
    };
    let failed = if row.kind == "home" {
        "-".to_string()
    } else {
        row.failed.to_string()
    };
    vec![
        name_cell(row),
        state_cell(row),
        cell(row.placed.to_string()),
        cell(row.done.to_string()),
        cell(failed),
        cell(row.reran.to_string()),
        cell(peak),
        cell(busy),
        cell(summary_note(row)),
    ]
}

fn problem_line(snap: &Snapshot, facts: &SummaryFacts, style: Style) -> String {
    let n = snap.problems;
    if n == 0 {
        return String::new();
    }
    let what = plural(n, "worker problem", "worker problems");
    let text = match (facts.strict, snap.exit) {
        (_, Some(0)) if !facts.strict_fails => format!(
            "xcom: {what}; a worker that only failed to end in time does not fail a run, with or without --strict."
        ),
        (true, Some(0)) => format!("xcom: {what}; --strict made this run exit 69."),
        (true, _) => format!("xcom: {what}."),
        (false, Some(0)) => format!("xcom: {what}. Add --strict to make a run like this exit 69."),
        (false, _) => format!("xcom: {what}."),
    };
    format!("{}\n", paint(&text, Tone::Bad, style))
}

/// The screen of `xcom top`, one line each, none wider than `width`.
pub fn top_screen(snap: &Snapshot, width: usize, style: Style, tick: u64) -> Vec<String> {
    let spin = match (style.spin, snap.status) {
        (true, Status::Starting | Status::Running) => {
            format!(" {}", ['|', '/', '-', '\\'][(tick % 4) as usize])
        }
        _ => String::new(),
    };
    let mut lines = vec![
        format!(
            "{} {}  {}  {} {}{}",
            paint("xcom top", Tone::Strong, style),
            snap.run_id,
            clean(&snap.command),
            clock(snap.elapsed_ms),
            status_word(snap),
            spin
        ),
        job_line(snap),
        String::new(),
    ];
    let mut rows = vec![[
        "MACHINE", "STATE", "SLOTS", "PLACED", "DONE", "FAILED", "RERAN", "BUSY", "RATE", "NOTE",
    ]
    .iter()
    .map(|t| toned(*t, Tone::Dim))
    .collect::<Vec<_>>()];
    for row in &snap.machines {
        let failed = if row.kind == "home" {
            "-".to_string()
        } else {
            row.failed.to_string()
        };
        rows.push(vec![
            name_cell(row),
            state_cell(row),
            cell(bar(row)),
            cell(row.placed.to_string()),
            cell(row.done.to_string()),
            cell(failed),
            cell(row.reran.to_string()),
            cell(if row.busy_ms == 0 {
                "-".into()
            } else {
                clock(row.busy_ms)
            }),
            cell(rate_text(row.per_s)),
            cell(note(row)),
        ]);
    }
    lines.extend(layout(&rows, &[3, 4, 5, 6, 7, 8], Some(width), style));
    lines.extend(problem_details(snap));
    lines
        .into_iter()
        .map(|line| fit_visible(&line, width))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::state::Job;

    fn row(name: &str, state: RowState) -> MachineRow {
        MachineRow {
            name: name.into(),
            kind: if name == "home" { "home" } else { "worker" }.into(),
            state,
            transport: None,
            slots: Some(8),
            running: 4,
            placed: 9,
            done: 6,
            failed: 0,
            reran: 0,
            rerun_in: 0,
            peak: 6,
            busy_ms: 20_000,
            work_ms: 50_000,
            per_s: 1.5,
            reason: None,
            why: None,
            fix: None,
            unused: None,
        }
    }

    fn snap(machines: Vec<MachineRow>) -> Snapshot {
        Snapshot {
            v: 1,
            run_id: "20261117T142530-4f2a".into(),
            status: Status::Running,
            pid: 1,
            command: "cargo".into(),
            started_unix_ms: 0,
            elapsed_ms: 41_000,
            job: Job {
                running: 4,
                done: 6,
                queued: 2,
                at_home: 0,
                remote: 4,
                reruns: 0,
                per_s: 1.5,
            },
            machines,
            problems: 0,
            exit: None,
            xcom_exit: None,
        }
    }

    fn lost_worker() -> MachineRow {
        let mut lab = row("lab-2", RowState::Lost);
        lab.running = 0;
        lab.reran = 3;
        lab.reason = Some("heartbeat_timeout".into());
        lab
    }

    #[test]
    fn the_block_has_exactly_the_height_it_was_given_and_fits_the_width() {
        let s = snap(vec![
            row("home", RowState::Busy),
            row("lab-1", RowState::Busy),
        ]);
        for width in [40, 80, 200] {
            let lines = block(&s, (width, block_height(2)), Style::PLAIN, 0);
            assert_eq!(lines.len(), 5);
            assert!(
                lines.iter().all(|l| l.chars().count() <= width),
                "{lines:#?}"
            );
        }
    }

    #[test]
    fn the_block_names_the_job_and_every_machine_in_words() {
        let mut lab2 = lost_worker();
        lab2.slots = Some(8);
        let s = snap(vec![
            row("home", RowState::Busy),
            row("lab-1", RowState::Busy),
            lab2,
            row("lab-3", RowState::Refused),
        ]);
        let text = block(&s, (120, block_height(4)), Style::PLAIN, 0).join("\n");
        assert!(text.contains("6 done, 4 running, 2 queued"), "{text}");
        assert!(text.contains("LOST") && text.contains("REFUSED"), "{text}");
        assert!(
            text.contains("lost (heartbeat_timeout); 3 ran again at home"),
            "{text}"
        );
        assert!(text.contains("[####....] 4/8"), "{text}");
        assert!(!text.contains('\x1b'), "no colour was asked for: {text:?}");
    }

    #[test]
    fn colour_only_wraps_words_and_the_spinner_only_turns_when_asked() {
        let s = snap(vec![row("home", RowState::Busy), lost_worker()]);
        let coloured = Style {
            color: true,
            spin: true,
        };
        let a = block(&s, (100, block_height(2)), coloured, 0).join("\n");
        let b = block(&s, (100, block_height(2)), coloured, 1).join("\n");
        assert!(a.contains("\x1b[1;31mLOST\x1b[0m"), "{a:?}");
        assert!(
            a.contains("running |") && b.contains("running /"),
            "{a:?} {b:?}"
        );
        let still = Style {
            color: false,
            spin: false,
        };
        let c = block(&s, (100, block_height(2)), still, 3).join("\n");
        assert!(!c.contains("running |") && !c.contains("running \\"), "{c}");
    }

    #[test]
    fn more_than_six_machines_are_counted_not_shown() {
        let many: Vec<MachineRow> = (0..9)
            .map(|n| row(&format!("lab-{n}"), RowState::Busy))
            .collect();
        let lines = block(&snap(many), (100, block_height(9)), Style::PLAIN, 0);
        assert_eq!(lines.len(), 3 + 6 + 1);
        assert_eq!(lines.last().unwrap(), "+3 more machines");
    }

    #[test]
    fn text_from_a_worker_never_puts_a_control_character_on_the_screen() {
        let mut hostile = row("lab\u{1b}[2J-9", RowState::Refused);
        hostile.why = Some("bad\u{1b}]0;pwned\u{7}\r\nxcom: injected".into());
        hostile.fix = Some("run\u{1b}[31m this".into());
        let s = snap(vec![row("home", RowState::Busy), hostile]);
        let facts = SummaryFacts {
            strict: false,
            strict_fails: true,
            ran: true,
            width: None,
        };
        let screens = [
            block(&s, (120, block_height(2)), Style::PLAIN, 0).join("\n"),
            summary(&s, &facts, Style::PLAIN),
            top_screen(&s, 120, Style::PLAIN, 0).join("\n"),
            plain_line(&s),
        ];
        for text in screens {
            let bad: Vec<char> = text
                .chars()
                .filter(|c| c.is_control() && *c != '\n')
                .collect();
            assert!(bad.is_empty(), "{bad:?} in {text:?}");
            assert!(!text.contains("\nxcom: injected"), "{text:?}");
        }
    }

    #[test]
    fn the_summary_column_counts_processes_not_cores_so_home_may_pass_its_slots() {
        let mut home = row("home", RowState::Connected);
        home.slots = Some(7);
        home.peak = 14;
        let mut s = snap(vec![home]);
        s.status = Status::Ended;
        s.exit = Some(0);
        let facts = SummaryFacts {
            strict: false,
            strict_fails: true,
            ran: true,
            width: None,
        };
        let text = summary(&s, &facts, Style::PLAIN);
        let header = text.lines().nth(1).unwrap();
        assert!(header.contains("PEAK"), "{header}");
        assert!(!header.contains("CORES"), "{header}");
        let home_row = text.lines().nth(2).unwrap();
        assert!(home_row.contains("14/7"), "{home_row}");
    }

    #[test]
    fn the_summary_says_what_each_machine_did_and_why_one_did_not() {
        let mut home = row("home", RowState::Connected);
        home.rerun_in = 3;
        home.running = 0;
        let mut refused = row("lab-3", RowState::Refused);
        refused.placed = 0;
        refused.done = 0;
        refused.peak = 0;
        refused.busy_ms = 0;
        refused.why = Some("lab-3 refused this machine: it has not paired device 4f2a9c1.".into());
        refused.fix = Some("On the worker run: xcom trust add ID --name NAME --role home".into());
        let mut s = snap(vec![home, lost_worker(), refused]);
        s.status = Status::Ended;
        s.exit = Some(0);
        s.problems = 2;
        let text = summary(
            &s,
            &SummaryFacts {
                strict: false,
                strict_fails: true,
                ran: true,
                width: None,
            },
            Style::PLAIN,
        );
        assert!(
            text.starts_with(
                "xcom: run 20261117T142530-4f2a ended in 0:41; the command exited 0\n"
            ),
            "{text}"
        );
        assert!(text.contains("took 3 reruns"), "{text}");
        assert!(text.contains("lost (heartbeat_timeout)"), "{text}");
        assert!(
            text.contains("  to fix it: On the worker run: xcom trust add"),
            "{text}"
        );
        assert!(
            text.ends_with(
                "xcom: 2 worker problems. Add --strict to make a run like this exit 69.\n"
            ),
            "{text}"
        );
        let strict = summary(
            &s,
            &SummaryFacts {
                strict: true,
                strict_fails: true,
                ran: true,
                width: None,
            },
            Style::PLAIN,
        );
        assert!(
            strict.contains("--strict made this run exit 69."),
            "{strict}"
        );
    }

    #[test]
    fn a_clean_run_has_no_problem_line() {
        let mut s = snap(vec![
            row("home", RowState::Connected),
            row("lab-1", RowState::Connected),
        ]);
        s.status = Status::Ended;
        s.exit = Some(0);
        let text = summary(
            &s,
            &SummaryFacts {
                strict: false,
                strict_fails: true,
                ran: true,
                width: None,
            },
            Style::PLAIN,
        );
        assert!(!text.contains("problem"), "{text}");
    }

    #[test]
    fn the_plain_line_names_each_worker() {
        let s = snap(vec![
            row("home", RowState::Busy),
            row("lab-1", RowState::Busy),
            lost_worker(),
        ]);
        assert_eq!(
            plain_line(&s),
            "xcom: 6 done, 4 running, 2 queued; lab-1 4/8, lab-2 LOST"
        );
    }

    #[test]
    fn clocks_read_as_minutes_and_seconds() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(72_000), "1:12");
        assert_eq!(clock(3_661_000), "1:01:01");
    }
}
