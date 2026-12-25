use std::collections::{BTreeMap, BTreeSet};

use kithara_devtools_context::common::project::{StressEvidenceConfig, StressRenderBudgets};

use super::evidence::{backtrace_signature, strip_ansi};
use crate::consts;

/// Every distinct finding, and the tries it appeared in.
pub(crate) type Findings = BTreeMap<String, BTreeSet<usize>>;

pub(crate) fn findings(
    log: &str,
    evidence: &StressEvidenceConfig,
    budgets: &StressRenderBudgets,
) -> Findings {
    let clean = strip_ansi(log);
    let mut findings = Findings::new();
    let mut attempt = 0;
    let mut block: Option<Block> = None;
    for line in clean.lines() {
        if let Some(index) = attempt_index(line) {
            finish(&mut block, attempt, &mut findings, evidence, budgets);
            attempt = index;
            continue;
        }
        if let Some(kind) = error_kind(line) {
            finish(&mut block, attempt, &mut findings, evidence, budgets);
            block = Some(Block::new(kind));
            continue;
        }
        let Some(open) = block.as_mut() else {
            continue;
        };
        if open.push(line) {
            continue;
        }
        finish(&mut block, attempt, &mut findings, evidence, budgets);
    }
    finish(&mut block, attempt, &mut findings, evidence, budgets);
    findings
}

struct Block {
    call: Option<String>,
    body: String,
    kind: String,
    stack: bool,
}

impl Block {
    fn new(kind: String) -> Self {
        Self {
            kind,
            call: None,
            body: String::new(),
            stack: false,
        }
    }

    fn push(&mut self, line: &str) -> bool {
        if line.trim().is_empty() {
            return false;
        }
        if self.call.is_none() {
            self.call = quoted(line);
        }
        self.stack |= is_frame(line);
        self.body.push_str(line);
        self.body.push('\n');
        true
    }

    fn signature(&self, evidence: &StressEvidenceConfig, budgets: &StressRenderBudgets) -> String {
        let call = self.call.as_deref().unwrap_or("unnamed call");
        match backtrace_signature(&self.body, evidence, budgets) {
            Some(frames) => format!("{} `{call}` at {frames}", self.kind),
            None if self.stack => format!("{} `{call}` — stack not symbolized", self.kind),
            None => format!("{} `{call}`", self.kind),
        }
    }
}

/// Frame line: `#<n> 0x<address> ...`.
fn is_frame(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix('#') else {
        return false;
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && rest[digits..].trim_start().starts_with("0x")
}

fn finish(
    block: &mut Option<Block>,
    attempt: usize,
    findings: &mut Findings,
    evidence: &StressEvidenceConfig,
    budgets: &StressRenderBudgets,
) {
    if let Some(open) = block.take() {
        findings
            .entry(open.signature(evidence, budgets))
            .or_default()
            .insert(attempt);
    }
}

fn error_kind(line: &str) -> Option<String> {
    let (_, tail) = line.split_once("ERROR: ")?;
    let (sanitizer, violation) = tail.split_once(": ")?;
    let violation = violation.trim();
    (!sanitizer.trim().is_empty() && !violation.is_empty())
        .then(|| format!("{}: {violation}", sanitizer.trim()))
}

fn attempt_index(line: &str) -> Option<usize> {
    line.split_once(consts::ATTEMPT_MARKER)?
        .1
        .trim()
        .parse()
        .ok()
}

fn quoted(line: &str) -> Option<String> {
    let (_, tail) = line.split_once('`')?;
    let (inside, _) = tail.split_once('`')?;
    (!inside.trim().is_empty()).then(|| inside.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> StressEvidenceConfig {
        StressEvidenceConfig::default()
    }

    #[test]
    fn a_finding_names_the_violated_contract_the_call_and_where_it_came_from() {
        let found = findings(
            consts::UNSAFE_CALL,
            &evidence(),
            &StressRenderBudgets::default(),
        );

        let (signature, attempts) = found.iter().next().expect("one finding");
        assert!(signature.contains("RealtimeSanitizer: unsafe-library-call"));
        assert!(signature.contains("`malloc`"));
        assert!(signature.contains("crates/kithara-audio/src/renderer/mix.rs:214:23"));
        assert_eq!(attempts, &BTreeSet::from([0]));
    }

    #[test]
    fn the_same_violation_on_two_attempts_is_one_finding_with_both_attempts() {
        let log = format!(
            "{ATTEMPT_MARKER}0\n{UNSAFE_CALL}\n{ATTEMPT_MARKER}3\n{UNSAFE_CALL}",
            ATTEMPT_MARKER = consts::ATTEMPT_MARKER,
            UNSAFE_CALL = consts::UNSAFE_CALL
        );

        let found = findings(&log, &evidence(), &StressRenderBudgets::default());

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found.values().next().expect("one finding"),
            &BTreeSet::from([0, 3])
        );
    }

    #[test]
    fn two_different_violations_stay_apart() {
        let log = format!(
            "{UNSAFE_CALL}\n{BLOCKING_CALL}",
            BLOCKING_CALL = consts::BLOCKING_CALL,
            UNSAFE_CALL = consts::UNSAFE_CALL
        );

        let found = findings(&log, &evidence(), &StressRenderBudgets::default());

        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn output_after_the_report_does_not_join_the_finding() {
        let found = findings(
            consts::UNSAFE_CALL,
            &evidence(),
            &StressRenderBudgets::default(),
        );

        let signature = found.keys().next().expect("one finding");
        assert!(!signature.contains("rt_metrics"), "{signature}");
    }

    #[test]
    fn a_stack_the_symbolizer_never_resolved_is_declared_unsymbolized() {
        const UNSYMBOLIZED: &str = "\
==2837838==ERROR: RealtimeSanitizer: unsafe-library-call
Intercepted call to real-time unsafe function `sched_yield` in real-time context!
    #0 0x574f04be26bc  (/cache/x86_64-unknown-linux-gnu/debug/deps/suite_stress+0xd3e6bc) (BuildId: 159d3193)
    #1 0x574f0780dd06  (/cache/x86_64-unknown-linux-gnu/debug/deps/suite_stress+0x3969d06) (BuildId: 159d3193)
";

        let found = findings(UNSYMBOLIZED, &evidence(), &StressRenderBudgets::default());

        let signature = found.keys().next().expect("one finding");
        assert!(signature.contains("`sched_yield`"), "{signature}");
        assert!(signature.contains("stack not symbolized"), "{signature}");
    }

    #[test]
    fn a_report_without_any_stack_is_not_called_unsymbolized() {
        let log = "==1==ERROR: RealtimeSanitizer: unsafe-library-call\n\
                   Intercepted call to real-time unsafe function `malloc` in real-time context!\n";

        let found = findings(log, &evidence(), &StressRenderBudgets::default());

        let signature = found.keys().next().expect("one finding");
        assert!(!signature.contains("symbolized"), "{signature}");
    }

    #[test]
    fn a_log_the_sanitizer_never_wrote_to_yields_nothing() {
        assert!(
            findings(
                "running 14 tests\ntest result: ok.\n",
                &evidence(),
                &StressRenderBudgets::default()
            )
            .is_empty()
        );
    }
}
