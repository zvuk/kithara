use std::{cmp::Reverse, collections::BTreeMap, fmt::Write};

use kithara_devtools_context::{
    common::style::{bold, bold_cyan, bold_red, bold_yellow, cyan, dim, green, red},
    consts,
};

use crate::{
    baseline::RatchetDiff,
    violation::{Report, Severity, Violation},
};

#[must_use]
/// Build guidance from the owning namespace's existing fix arguments.
pub fn autofix_command(namespace: &str, check: &str, args: &[&str]) -> String {
    format!("just lint {namespace} --check {check} {}", args.join(" "))
}

#[must_use]
/// Explain that an available fixer can conservatively skip an occurrence.
pub fn autofix_note(command: &str) -> String {
    format!("Autofix: `{command}` (unsupported cases may be skipped; review the diff)")
}

/// Print one repair footnote after a grouped diagnostic.
pub fn print_autofix(command: Option<&str>) {
    if let Some(command) = command {
        println!("  {}", dim(&autofix_note(command)));
    }
}

/// Map a severity word (`error|deny|warning|warn|info|hint|...`) to a
/// short emoji + colourised tag pair used in block headers.
fn severity_glyphs(severity: &str) -> (&'static str, fn(&str) -> String) {
    match severity {
        "error" | "deny" => ("🛑", bold_red as fn(&str) -> String),
        "warning" | "warn" => ("⚠️ ", bold_yellow as fn(&str) -> String),
        "info" => ("ℹ️ ", bold_cyan as fn(&str) -> String),
        "hint" => ("💡", bold_cyan as fn(&str) -> String),
        _ => ("•", bold as fn(&str) -> String),
    }
}

/// Render a single check/rule block: header, optional rule description,
/// list of locations. Used by both `xtask lint` and the ast-grep wrapper
/// so they share one visual shape.
///
/// `description` — multi-line rationale; printed once, indented two
/// spaces. `locations` yields `(location, fact)` pairs; `fact` is the
/// per-instance message (numbers, threshold details), printed under the
/// location at deeper indent. Pass `None` for `fact` when there is
/// nothing instance-specific to add.
pub fn print_check_block<I, L>(
    name: &str,
    severity: &str,
    summary: &str,
    description: Option<&str>,
    locations: I,
) where
    I: IntoIterator<Item = (L, Option<String>)>,
    L: AsRef<str>,
{
    let (icon, color) = severity_glyphs(severity);
    let bar_len = consts::RULE_BAR.chars().count();
    let visible_left = icon.chars().count().max(1) + 1 + name.chars().count();
    let pad = bar_len.saturating_sub(visible_left + summary.chars().count() + 2);
    let dots = ".".repeat(pad.max(2));
    println!(
        "{icon} {name_styled} {dots} {sum}",
        name_styled = bold(name),
        dots = dim(&dots),
        sum = color(summary),
    );
    println!("{}", dim(consts::RULE_BAR));

    if let Some(desc) = description {
        let trimmed = desc.trim_matches('\n');
        for line in trimmed.lines() {
            let body = line.trim_end();
            if body.trim().is_empty() {
                println!();
            } else {
                println!("  {}", dim(body.trim_start()));
            }
        }
        println!();
    }

    for (loc, fact) in locations {
        let raw = loc.as_ref();
        let (is_deny, rest) = raw
            .strip_prefix("DENY  ")
            .map_or((false, raw), |stripped| (true, stripped));
        let marker = if is_deny { red("▸") } else { cyan("▸") };
        let location_styled = if is_deny {
            format!("{} {}", bold_red("DENY"), rest)
        } else {
            rest.to_string()
        };
        println!("  {marker} {location_styled}");
        if let Some(f) = fact {
            for line in f.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    println!("      {}", dim(trimmed));
                }
            }
        }
    }
}

/// Print findings and their summary, or the namespace's success message.
/// An unnamed namespace reports zero checks instead of a no-check message.
pub fn print_report(
    report: &Report,
    ran: &[&'static str],
    diff: &RatchetDiff<'_>,
    namespace: Option<&str>,
) {
    if ran.is_empty()
        && let Some(namespace) = namespace
    {
        println!("OK: no {namespace} checks registered yet.");
        return;
    }
    if report.violations.is_empty() && diff.improvements.is_empty() {
        let label = namespace.map_or_else(String::new, |name| format!("{name} "));
        println!(
            "OK: {} {label}check(s) passed: {}.",
            ran.len(),
            ran.join(", ")
        );
        return;
    }
    print_grouped(report, diff);
    println!(
        "summary: {deny} deny, {warn} warn, {regr} regression(s), {new} new across {n} check(s).",
        deny = report.deny_count(),
        warn = report.warn_count(),
        regr = diff.regressions.len(),
        new = diff.new_violations.len(),
        n = ran.len(),
    );
}

/// Render a report grouped by `check`. Each check appears as a block
/// with header, optional rule description (when an explanation is
/// attached to any of its violations), then per-location lines with the
/// instance fact.
pub fn print_grouped(report: &Report, diff: &RatchetDiff<'_>) {
    if report.violations.is_empty() && diff.improvements.is_empty() {
        return;
    }

    let mut by_check: BTreeMap<&'static str, Vec<&Violation>> = BTreeMap::new();
    for v in &report.violations {
        by_check.entry(v.check).or_default().push(v);
    }

    for (idx, (check, vs)) in by_check.iter().enumerate() {
        if idx > 0 {
            println!();
        }

        let deny = vs.iter().filter(|v| v.severity == Severity::Deny).count();
        let warn = vs.iter().filter(|v| v.severity == Severity::Warn).count();
        let header_severity = if deny > 0 { "deny" } else { "warn" };
        let summary = match (deny, warn) {
            (0, w) => format!("×{w} warn"),
            (d, 0) => format!("×{d} deny"),
            (d, w) => format!("{d} deny + {w} warn"),
        };

        let mut sorted = vs.clone();
        sorted.sort_by(|a, b| {
            a.severity
                .cmp(&b.severity)
                .reverse()
                .then_with(|| a.key.cmp(&b.key))
        });

        let description = sorted.iter().find_map(|v| v.explanation.as_deref());

        let locations = repeated(&sorted).map(|(v, times)| {
            let loc = match v.severity {
                Severity::Deny => format!("DENY  {}", v.key),
                Severity::Warn => v.key.clone(),
            };
            (
                format!("{loc}{}", times_suffix(times)),
                Some(v.message.clone()),
            )
        });

        print_check_block(check, header_severity, &summary, description, locations);
        print_autofix(sorted.iter().find_map(|v| v.autofix.as_deref()));
    }

    if !diff.improvements.is_empty() {
        println!();
        let n = diff.improvements.len();
        let pad = consts::RULE_BAR
            .chars()
            .count()
            .saturating_sub(28 + format!("{n} entries").chars().count());
        let dots = ".".repeat(pad.max(2));
        println!(
            "✨ {} {} {}",
            bold("ratchet improvements"),
            dim(&dots),
            green(&format!("{n} entries")),
        );
        println!("{}", dim(consts::RULE_BAR));
        for imp in &diff.improvements {
            println!(
                "  {arrow} {check}/{key}: {from} → {to}",
                arrow = green("▸"),
                check = imp.check,
                key = imp.key,
                from = dim(&imp.from.to_string()),
                to = green(&imp.to.to_string()),
            );
        }
    }
}

/// Print ONLY the violations that FAIL the ratchet — new ones (absent from the
/// baseline) and regressions (count rose above baseline) — to stderr, each with
/// its exact location (`key` = `path[:line[:col]][:Type][::name]`) and message.
/// The grouped report above lists every current violation, including the
/// hundreds that are baselined and allowed; this focused block is the subset a
/// contributor must actually act on. Printed last and on stderr so it never
/// pollutes structured stdout (`--json` / `--report`) and is the final thing on
/// screen before the bail — no more hunting "which of 600 lines is the new one".
pub fn print_ratchet_failures(diff: &RatchetDiff<'_>) {
    if !diff.has_failures() {
        return;
    }
    if !diff.new_violations.is_empty() {
        eprintln!(
            "\n{}",
            bold_red(&format!(
                "🛑 {} NEW violation(s) not in baseline — fix the code at the responsible owner:",
                diff.new_violations.len(),
            )),
        );
        for v in &diff.new_violations {
            eprint_failing(v);
        }
    }
    if !diff.regressions.is_empty() {
        eprintln!(
            "\n{}",
            bold_red(&format!(
                "🛑 {} REGRESSION(s) — count rose above baseline:",
                diff.regressions.len(),
            )),
        );
        for v in &diff.regressions {
            eprint_failing(v);
        }
    }
}

/// One failing-violation line: severity tag + check + exact location, then the
/// instance message indented beneath.
fn eprint_failing(v: &Violation) {
    eprintln!(
        "  {arrow} [{sev}] {check}  {key}",
        arrow = red("▸"),
        sev = v.severity,
        check = bold(v.check),
        key = v.key,
    );
    for line in v.message.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            eprintln!("      {}", dim(trimmed));
        }
    }
    if let Some(command) = v.autofix.as_deref() {
        eprintln!("      {}", dim(&autofix_note(command)));
    }
}

/// Adjacent identical violations as one entry with how many there are. A check
/// that weighs a site reports it once per unit of weight, so the ratchet counts
/// the units, and a listing would otherwise repeat the line that many times.
fn repeated<'a>(vs: &'a [&'a Violation]) -> impl Iterator<Item = (&'a Violation, usize)> {
    vs.chunk_by(|a, b| a.severity == b.severity && a.key == b.key && a.message == b.message)
        .map(|run| (run[0], run.len()))
}

fn times_suffix(times: usize) -> String {
    if times > 1 {
        format!(" ×{times}")
    } else {
        String::new()
    }
}

#[must_use]
pub fn render_markdown(report: &Report, ran: &[&'static str], diff: &RatchetDiff<'_>) -> String {
    let mut out = String::new();
    out.push_str("# Architectural Audit\n\n");
    let _ = write!(
        out,
        "- checks run: {}\n- deny violations: {}\n- warn violations: {}\n- new (since baseline): {}\n- regressions: {}\n- improvements: {}\n\n",
        ran.len(),
        report.deny_count(),
        report.warn_count(),
        diff.new_violations.len(),
        diff.regressions.len(),
        diff.improvements.len(),
    );

    let mut by_check: BTreeMap<&str, Vec<&_>> = BTreeMap::new();
    for v in &report.violations {
        by_check.entry(v.check).or_default().push(v);
    }

    for (check, vs) in by_check {
        let _ = write!(out, "## {check}\n\n");
        if let Some(command) = vs.iter().find_map(|v| v.autofix.as_deref()) {
            let _ = writeln!(out, "{}\n", autofix_note(command));
        }
        out.push_str("| severity | key | message |\n");
        out.push_str("| --- | --- | --- |\n");
        for (v, times) in repeated(&vs) {
            let _ = writeln!(
                out,
                "| {} | `{}`{} | {} |",
                v.severity,
                v.key,
                times_suffix(times),
                v.message,
            );
        }
        out.push('\n');
    }

    if !diff.improvements.is_empty() {
        out.push_str("## Ratchet improvements\n\n");
        out.push_str("| check | key | from | to |\n");
        out.push_str("| --- | --- | ---: | ---: |\n");
        for imp in &diff.improvements {
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {} |",
                imp.check, imp.key, imp.from, imp.to,
            );
        }
        out.push('\n');
    }

    out
}

#[must_use]
pub fn render_json(report: &Report, ran: &[&'static str], diff: &RatchetDiff<'_>) -> String {
    let mut out = String::from("{\n");
    let _ = writeln!(
        out,
        r#"  "checks_run": [{}],"#,
        ran.iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let _ = writeln!(out, r#"  "deny": {},"#, report.deny_count());
    let _ = writeln!(out, r#"  "warn": {},"#, report.warn_count());
    let _ = writeln!(out, r#"  "new": {},"#, diff.new_violations.len());
    let _ = writeln!(out, r#"  "regressions": {},"#, diff.regressions.len());
    let _ = writeln!(out, r#"  "improvements": {},"#, diff.improvements.len());
    out.push_str(r#"  "violations": ["#);
    out.push('\n');
    for (i, v) in report.violations.iter().enumerate() {
        let sep = if i + 1 == report.violations.len() {
            ""
        } else {
            ","
        };
        let sev = match v.severity {
            Severity::Warn => "warn",
            Severity::Deny => "deny",
        };
        let autofix = v.autofix.as_deref().map_or_else(String::new, |command| {
            format!(r#", "autofix": "{}""#, json_escape(command))
        });
        let _ = writeln!(
            out,
            r#"    {{ "check": "{}", "severity": "{}", "key": "{}", "message": "{}"{} }}{}"#,
            json_escape(v.check),
            sev,
            json_escape(&v.key),
            json_escape(&v.message),
            autofix,
            sep,
        );
    }
    out.push_str("  ]\n}\n");
    out
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Wall time per check, slowest first.
///
/// The ratchets are the larger half of the lint lane's clock, and without this
/// the only way to learn which of the namespace's checks owns that time is to
/// guess. Checks run in parallel, so the sum below exceeds the namespace's
/// wall clock; it is a ranking of cost, not a stopwatch.
pub fn print_timings(namespace: &str, rows: &[(&'static str, std::time::Duration)]) {
    let mut rows = rows.to_vec();
    rows.sort_by_key(|row| Reverse(row.1));
    let total: std::time::Duration = rows.iter().map(|(_, elapsed)| *elapsed).sum();
    eprintln!("{namespace} timings (sum of check time, not wall clock):");
    for (id, elapsed) in rows {
        eprintln!("  {:>8.2}s  {id}", elapsed.as_secs_f64());
    }
    eprintln!("  {:>8.2}s  total", total.as_secs_f64());
}
