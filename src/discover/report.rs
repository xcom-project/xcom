//! What `xcom workers` and `xcom run` say about the candidates.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use super::{address, resolve, Admitted, CachePolicy, Candidates, Request, State, Verdict};
use crate::private_dir::PrivateDir;
use crate::stub::XCOM_FAILED;

const RUN_CACHE_POLICY: CachePolicy = CachePolicy::Use;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    People,
    Programs,
}

pub struct WorkersArgs {
    pub source: Option<String>,
    pub format: Format,
    pub cache: CachePolicy,
}

#[derive(Serialize)]
struct Listing<'a> {
    workers: &'a [Verdict],
}

/// `xcom workers`: one line, or one JSON object, for each candidate.
pub fn workers_command(args: WorkersArgs) -> i32 {
    match list(&args) {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(e) => {
            eprintln!("xcom: {e:#}");
            XCOM_FAILED
        }
    }
}

fn list(args: &WorkersArgs) -> Result<String> {
    let configured = super::source::configured(args.source.clone())?;
    let dir = PrivateDir::create("workers")?;
    let verdicts = match &configured {
        Some(command) => resolve(&Request {
            source: Candidates::Command(command),
            dir: dir.path(),
            cache: args.cache,
        })?,
        None => {
            let found = auto_candidates()?;
            if found.is_empty() {
                anyhow::bail!(
                    "no worker source, and no paired worker answers on the network: give \
                     --source COMMAND, set {}, put {{\"worker_source\": \"COMMAND\"}} in {}, \
                     or pair a worker with `xcom pair`",
                    super::source::SOURCE_ENV,
                    super::source::config_path()
                        .map_or("the config file".into(), |p| p.display().to_string())
                );
            }
            resolve(&Request {
                source: Candidates::Given(found),
                dir: dir.path(),
                cache: args.cache,
            })?
        }
    };
    Ok(match args.format {
        Format::People => table(&verdicts),
        Format::Programs => format!(
            "{}\n",
            serde_json::to_string(&Listing { workers: &verdicts })?
        ),
    })
}

/// A table with the address, the state and the reason of each candidate.
pub fn table(verdicts: &[Verdict]) -> String {
    let rows: Vec<[String; 4]> = verdicts
        .iter()
        .map(|v| {
            [
                super::one_line(&v.name),
                super::one_line(v.address.as_deref().unwrap_or("-")),
                v.state.label().to_string(),
                super::one_line(&reason_of(v)),
            ]
        })
        .collect();
    let header = ["NAME", "ADDRESS", "STATE", "REASON"].map(String::from);
    let width = |col: usize| {
        std::iter::once(&header)
            .chain(&rows)
            .map(|r| r[col].len())
            .max()
            .unwrap_or(0)
    };
    let widths = [width(0), width(1), width(2)];
    let mut out = String::new();
    for row in std::iter::once(&header).chain(&rows) {
        out.push_str(&format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2]
        ));
    }
    out
}

/// The reason, with what an admitted worker adds: its speed and the age of
/// the admission.
fn reason_of(verdict: &Verdict) -> String {
    if verdict.state != State::Admitted {
        return verdict.reason.clone();
    }
    let mut parts = vec![verdict.reason.clone()];
    match verdict.speed {
        Some(speed) => parts.push(format!("speed {speed:.2}")),
        None => parts.push("speed from the spin probe".to_string()),
    }
    if let Some(micros) = verdict.connect_us {
        parts.push(format!("connect {}", address::show(micros)));
    }
    if let Some(age) = verdict.cached_for_secs {
        parts.push(format!("admitted {} ago", age_text(age)));
    }
    parts.join("; ")
}

fn age_text(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

/// One line for a candidate `xcom run` leaves out.
pub fn skip_line(verdict: &Verdict) -> String {
    format!(
        "xcom: {}: {} ({}); left out",
        super::one_line(&verdict.name),
        verdict.state.label(),
        super::one_line(&verdict.reason)
    )
}

/// A worker the run found out about and does not use, for the line that
/// says so and for the event.
#[derive(Debug, Clone, PartialEq)]
pub struct Miss {
    pub name: String,
    /// A code of `docs/spec/events.md`, "Machine reasons".
    pub reason: &'static str,
    /// What happened, as one line.
    pub why: String,
    pub fix: Option<String>,
    /// The line `xcom run` prints for it.
    pub line: String,
}

impl Miss {
    fn of_verdict(verdict: &Verdict) -> Miss {
        let name = super::one_line(&verdict.name);
        let fix = match verdict.state {
            State::Admitted | State::TooFar => None,
            State::NoReach | State::DoctorFailed => {
                Some(format!("run `xcom doctor {name}` to see what is missing"))
            }
            State::NoKey => Some("pair it with `xcom pair`".to_string()),
        };
        Miss {
            why: format!(
                "{} ({})",
                verdict.state.label(),
                super::one_line(&verdict.reason)
            ),
            reason: "not_admitted",
            fix,
            line: skip_line(verdict),
            name,
        }
    }
}

/// The workers `xcom run` uses when `--workers` names none, and the
/// candidates that were not admitted.
pub fn admitted_for_run(source: Candidates, dir: &Path) -> Result<(Vec<Admitted>, Vec<Miss>)> {
    if matches!(&source, Candidates::Given(found) if found.is_empty()) {
        return Ok((Vec::new(), Vec::new()));
    }
    let verdicts = resolve(&Request {
        source,
        dir,
        cache: RUN_CACHE_POLICY,
    })?;
    Ok(verdicts_for_run(&verdicts))
}

/// Admits a batch of candidates from a worker source, returning those that
/// passed and those left out.
pub fn admit_source_candidates(
    candidates: &[super::source::Candidate],
    dir: &Path,
) -> Result<(Vec<Admitted>, Vec<Miss>)> {
    if candidates.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let verdicts = super::judge_source(candidates, dir, RUN_CACHE_POLICY)?;
    Ok(verdicts_for_run(&verdicts))
}

/// Outcome of admitting one late TLS candidate from a pending worker source.
pub enum LateVerdict {
    Admitted(Box<Admitted>),
    LeftOut(Miss),
}

/// Admits one late TLS candidate from a pending worker source, without
/// touching `known_hosts`.
pub(crate) fn admit_late_tls(
    home: &super::Home,
    candidate: &super::source::Candidate,
) -> Result<LateVerdict> {
    let verdict = super::judge_late_tls(home, candidate, RUN_CACHE_POLICY)?;
    Ok(match verdict.admitted() {
        Some(admitted) => LateVerdict::Admitted(Box::new(admitted)),
        None => LateVerdict::LeftOut(Miss::of_verdict(&verdict)),
    })
}

fn verdicts_for_run(verdicts: &[Verdict]) -> (Vec<Admitted>, Vec<Miss>) {
    let misses = verdicts
        .iter()
        .filter(|v| v.state != State::Admitted)
        .map(Miss::of_verdict)
        .collect();
    let admitted = verdicts.iter().filter_map(Verdict::admitted).collect();
    (admitted, misses)
}

/// How long `xcom run` and `xcom workers` listen for paired workers.
const AUTO_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What a search for paired workers found, and what it did not.
pub struct AutoSearch {
    pub candidates: Vec<super::source::Candidate>,
    /// Paired workers that were not found, or announce another architecture.
    pub misses: Vec<Miss>,
    /// No device is paired as a worker, so nothing was searched for.
    pub nobody_paired: bool,
}

impl AutoSearch {
    /// The lines `xcom workers` and `xcom run` print for this search.
    pub fn print_lines(&self) {
        if self.nobody_paired {
            eprintln!("xcom: no worker is paired, so none is used; pair one with `xcom pair`");
        }
        for miss in &self.misses {
            eprintln!("{}", miss.line);
        }
    }
}

/// Looks for the paired workers at their remembered, declared and announced
/// spots. An advertiser that is not paired as a worker is not mentioned,
/// because it is not ours to use.
pub fn auto_search() -> Result<AutoSearch> {
    use super::auto;
    let store = crate::trust::TrustStore::load(&crate::trust::store_path()?)?;
    if !auto::has_paired_workers(&store) {
        return Ok(AutoSearch {
            candidates: Vec::new(),
            misses: Vec::new(),
            nobody_paired: true,
        });
    }
    let search = auto::find(&crate::mdns::Network::from_env(), &store, AUTO_WAIT)?;
    let mut misses = Vec::new();
    for (name, arch) in &search.other_arch {
        misses.push(Miss {
            name: name.clone(),
            reason: "other_arch",
            why: format!(
                "announced as architecture {arch}, home is {}",
                std::env::consts::ARCH
            ),
            fix: None,
            line: format!(
                "xcom: {name}: announced as architecture {arch}, home is {}; left out",
                std::env::consts::ARCH
            ),
        });
    }
    for name in &search.missing {
        misses.push(Miss {
            name: name.clone(),
            reason: "not_found",
            why: "not found on the network: no address is remembered or declared for it and \
                  mDNS announces none"
                .into(),
            fix: Some(
                "check that `xcom serve --listen ADDR:PORT` runs there; over a VPN or a network \
                 with no multicast, give its address: xcom trust set NAME --address HOST[:PORT]"
                    .into(),
            ),
            line: format!(
                "xcom: {name}: not found on the network: no address is remembered or declared \
                 for it and mDNS announces none; left out. Is `xcom serve --listen ADDR:PORT` \
                 running there? Over a VPN or a network with no multicast, give its address: \
                 xcom trust set {name} --address HOST[:PORT]"
            ),
        });
    }
    Ok(AutoSearch {
        candidates: search.candidates,
        misses,
        nobody_paired: false,
    })
}

/// The paired workers that mDNS finds now, with a line on standard error for
/// each one that does not answer. For `xcom workers`; `xcom run` reports
/// through events (`auto_search`).
pub fn auto_candidates() -> Result<Vec<super::source::Candidate>> {
    let search = auto_search()?;
    search.print_lines();
    Ok(search.candidates)
}

/// True when this machine has paired a worker, so a run with no `--workers`
/// and no source has something to look for.
pub fn has_paired_workers() -> bool {
    crate::trust::store_path()
        .ok()
        .and_then(|path| crate::trust::TrustStore::load(&path).ok())
        .is_some_and(|store| super::auto::has_paired_workers(&store))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(name: &str, state: State, reason: &str) -> Verdict {
        Verdict {
            name: name.into(),
            state,
            reason: reason.into(),
            address: Some("198.51.100.7".into()),
            connect_us: Some(3500),
            speed: None,
            cached_for_secs: None,
            route: None,
            tls_retry: None,
        }
    }

    #[test]
    fn the_table_lines_up_and_gives_each_reason() {
        let text = table(&[
            verdict(
                "far-host",
                State::TooFar,
                "3.5 ms to 198.51.100.7, the limit is 1.0 ms",
            ),
            verdict("worker", State::NoReach, "no ssh reach: no master"),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("NAME      ADDRESS       "), "{text}");
        assert!(
            lines[1].contains("too far") && lines[1].contains("3.5 ms"),
            "{text}"
        );
        assert!(
            lines[2].contains("no reach") && lines[2].contains("no master"),
            "{text}"
        );
    }

    #[test]
    fn an_admitted_worker_shows_its_speed_and_age() {
        let mut v = verdict("worker", State::Admitted, "over the master /m/worker");
        v.speed = Some(0.78);
        v.cached_for_secs = Some(7300);
        let text = reason_of(&v);
        assert!(text.contains("speed 0.78"), "{text}");
        assert!(text.contains("admitted 2 h ago"), "{text}");
        assert!(text.contains("connect 3.5 ms"), "{text}");
    }

    #[test]
    fn a_left_out_candidate_gets_one_line() {
        let line = skip_line(&verdict(
            "worker",
            State::NoReach,
            "no ssh reach: no master",
        ));
        assert_eq!(
            line,
            "xcom: worker: no reach (no ssh reach: no master); left out"
        );
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn the_json_names_the_state_in_words() {
        let v = verdict("worker", State::TooFar, "x");
        let json = serde_json::to_string(&Listing { workers: &[v] }).unwrap();
        assert!(json.contains("\"state\":\"too far\""), "{json}");
        assert!(!json.contains("route"), "{json}");
    }

    #[test]
    fn remote_text_never_puts_a_control_character_on_the_terminal() {
        let mut hostile = verdict(
            "worker",
            State::DoctorFailed,
            "bad\u{1b}[2J\u{1b}]0;pwned\u{7}\r\nxcom: injected",
        );
        hostile.address = Some("1.2.3.4\u{1b}[31m".into());
        let table = table(&[hostile.clone()]);
        let skip = skip_line(&hostile);
        for text in [table, skip] {
            let bad: Vec<char> = text
                .chars()
                .filter(|c| c.is_control() && *c != '\n')
                .collect();
            assert!(bad.is_empty(), "{bad:?} in {text:?}");
            assert_eq!(
                text.trim_end().lines().count(),
                table_or_skip_lines(&text),
                "{text:?}"
            );
        }
    }

    fn table_or_skip_lines(text: &str) -> usize {
        // A header and a row, or the one skip line; a newline from remote text
        // would add more.
        match text.starts_with("NAME") {
            true => 2,
            false => 1,
        }
    }
}
