//! Which worker problems stop a run before it starts, and what the run says
//! then (`docs/live-view.md`, "Fail loudly"). Everything here is a pure
//! function of what the start found, so the rules have tests of their own.

use crate::discover::report::Miss;
use crate::live::event::{Body, LinkState};
use crate::tls::PeerRefused;

use super::workers::HelloMismatch;

/// How the run's workers were chosen. The choice decides what a missing
/// worker means: a worker named by hand is a promise; one that discovery
/// finds is a possibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    None,
    Named,
    /// `explicit` when the user wrote `--workers auto`.
    Auto {
        explicit: bool,
    },
    Source,
}

impl Selection {
    /// The `workers` of `run_started`.
    pub fn label(self) -> &'static str {
        match self {
            Selection::None => "none",
            Selection::Named => "named",
            Selection::Auto { .. } => "auto",
            Selection::Source => "source",
        }
    }
}

/// A worker that could not be used, as an event and a message say it.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub name: String,
    pub state: LinkState,
    pub reason: &'static str,
    pub why: String,
    pub fix: Option<String>,
}

impl From<Miss> for Failure {
    fn from(miss: Miss) -> Failure {
        Failure {
            name: miss.name,
            state: LinkState::LeftOut,
            reason: miss.reason,
            why: miss.why,
            fix: miss.fix,
        }
    }
}

/// Sorts the error of a worker that did not start. A refusal of pairing is
/// told apart from the rest, because its fix is known.
pub fn classify(name: &str, error: &anyhow::Error) -> Failure {
    let text = format!("{error:#}");
    let own = format!("worker {name}: ");
    let why = crate::discover::one_line(text.strip_prefix(&own).unwrap_or(&text));
    if let Some(refused) = error.downcast_ref::<PeerRefused>() {
        return Failure {
            name: name.to_string(),
            state: LinkState::Refused,
            reason: "refused",
            why: crate::discover::one_line(&refused.what),
            fix: Some(crate::discover::one_line(&refused.fix)),
        };
    }
    let (reason, fix) = if error.downcast_ref::<HelloMismatch>().is_some() {
        (
            "mismatch",
            format!(
                "install the same rustc and xcom on {name}; `xcom doctor {name}` shows the difference"
            ),
        )
    } else {
        (
            "start_failed",
            format!(
                "check that {name} is up and reachable; `xcom doctor {name}` shows what is missing"
            ),
        )
    };
    Failure {
        name: name.to_string(),
        state: LinkState::LeftOut,
        reason,
        why,
        fix: Some(fix),
    }
}

/// The event that says what became of a worker that was not used.
pub fn machine_event(failure: &Failure) -> Body {
    Body::Machine {
        machine: failure.name.clone(),
        state: failure.state,
        transport: None,
        slots: None,
        reason: failure.reason.into(),
        why: Some(failure.why.clone()),
        fix: failure.fix.clone(),
    }
}

/// What the start found, for the decision.
pub struct Facts<'a> {
    pub selection: Selection,
    pub fallback_home: bool,
    /// A device is paired as a worker.
    pub paired: bool,
    /// Candidates a source or a search offered, admitted or not.
    pub offered: usize,
    pub started: usize,
    /// True when the worker source's first answer said more may follow.
    pub pending: bool,
    /// Workers that were chosen and did not start, and candidates that were
    /// not admitted.
    pub failures: &'a [Failure],
}

/// True when the run must not start its command.
pub fn stops_run(f: &Facts) -> bool {
    if f.fallback_home {
        return false;
    }
    match f.selection {
        Selection::Named => !f.failures.is_empty(),
        Selection::Auto { explicit: true } => f.started == 0 && f.paired,
        Selection::Source => !f.pending && f.offered > 0 && f.started == 0,
        Selection::Auto { explicit: false } | Selection::None => false,
    }
}

/// What the run says when `stops_run`: what happened, what to do, and how
/// to run at home anyway.
pub fn refusal_text(f: &Facts) -> String {
    let mut out = String::new();
    match f.selection {
        Selection::Named => {}
        Selection::Auto { .. } => out
            .push_str("xcom: --workers auto found no usable worker, though a worker is paired:\n"),
        Selection::Source | Selection::None => {
            out.push_str("xcom: the worker source offered workers and none can be used:\n")
        }
    }
    for failure in f.failures {
        out.push_str(&format!(
            "xcom: worker {} cannot be used: {}\n",
            failure.name, failure.why
        ));
        if let Some(fix) = &failure.fix {
            out.push_str(&format!("xcom:   to fix it: {fix}\n"));
        }
    }
    out.push_str(
        "xcom: nothing was started. Fix the worker and run again, or add --fallback-home \
         to run at home.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(name: &str) -> Failure {
        Failure {
            name: name.into(),
            state: LinkState::Refused,
            reason: "refused",
            why: "it has not paired this home".into(),
            fix: Some("On lab-2 run: xcom trust add ID --role home".into()),
        }
    }

    fn facts<'a>(selection: Selection, failures: &'a [Failure]) -> Facts<'a> {
        Facts {
            selection,
            fallback_home: false,
            paired: true,
            offered: failures.len(),
            started: 0,
            pending: false,
            failures,
        }
    }

    #[test]
    fn a_named_worker_that_failed_stops_the_run() {
        let failures = [failure("lab-2")];
        assert!(stops_run(&facts(Selection::Named, &failures)));
        assert!(!stops_run(&facts(Selection::Named, &[])));
    }

    #[test]
    fn fallback_home_never_stops_a_run() {
        let failures = [failure("lab-2")];
        for selection in [
            Selection::Named,
            Selection::Auto { explicit: true },
            Selection::Source,
        ] {
            let f = Facts {
                fallback_home: true,
                ..facts(selection, &failures)
            };
            assert!(!stops_run(&f), "{selection:?}");
        }
    }

    #[test]
    fn auto_stops_only_when_nothing_started_and_a_worker_is_paired() {
        let failures = [failure("lab-2")];
        let auto = Selection::Auto { explicit: true };
        assert!(stops_run(&facts(auto, &failures)));
        let one_started = Facts {
            started: 1,
            ..facts(auto, &failures)
        };
        assert!(
            !stops_run(&one_started),
            "a miss is a warning when another worker works"
        );
        let nobody = Facts {
            paired: false,
            ..facts(auto, &[])
        };
        assert!(!stops_run(&nobody), "no pairing is a hint, not an error");
    }

    #[test]
    fn a_bare_run_is_never_stopped_by_a_worker() {
        let failures = [failure("lab-2")];
        assert!(!stops_run(&facts(
            Selection::Auto { explicit: false },
            &failures
        )));
        assert!(!stops_run(&facts(Selection::None, &failures)));
    }

    #[test]
    fn a_source_stops_the_run_only_when_it_offered_and_none_was_usable() {
        let failures = [failure("lab-2")];
        assert!(stops_run(&facts(Selection::Source, &failures)));
        let empty = Facts {
            offered: 0,
            ..facts(Selection::Source, &[])
        };
        assert!(!stops_run(&empty));
        let pending = Facts {
            pending: true,
            ..facts(Selection::Source, &failures)
        };
        assert!(!stops_run(&pending));
    }

    #[test]
    fn the_refusal_says_what_happened_what_to_do_and_how_to_go_on() {
        let failures = [failure("lab-2")];
        let text = refusal_text(&facts(Selection::Named, &failures));
        assert!(
            text.contains("xcom: worker lab-2 cannot be used: it has not paired this home"),
            "{text}"
        );
        assert!(
            text.contains("to fix it: On lab-2 run: xcom trust add ID --role home"),
            "{text}"
        );
        assert!(text.contains("--fallback-home"), "{text}");
        assert!(text.contains("nothing was started"), "{text}");
    }

    #[test]
    fn a_refusal_of_pairing_is_told_from_other_failures() {
        let refused = anyhow::Error::new(PeerRefused {
            what: "lab-2:7620 refused this machine: it has not paired device 4f2a9c1.".into(),
            fix: "On the worker run: xcom trust add ID --name NAME --role home".into(),
        })
        .context("worker tls:lab-2");
        let f = classify("tls:lab-2", &refused);
        assert_eq!((f.state, f.reason), (LinkState::Refused, "refused"));
        assert!(f.why.contains("refused this machine"), "{f:?}");
        assert!(
            f.fix.as_deref().unwrap().contains("xcom trust add"),
            "{f:?}"
        );
        assert!(
            !f.why.contains("xcom trust add"),
            "the fix is kept apart: {f:?}"
        );

        let other = anyhow::anyhow!("cannot connect to 10.0.0.2:7620: timed out")
            .context("worker tls:lab-2");
        let f = classify("tls:lab-2", &other);
        assert_eq!((f.state, f.reason), (LinkState::LeftOut, "start_failed"));
        assert!(f.why.starts_with("cannot connect"), "{f:?}");
        assert!(
            f.fix.as_deref().unwrap().contains("xcom doctor tls:lab-2"),
            "{f:?}"
        );
    }
}
