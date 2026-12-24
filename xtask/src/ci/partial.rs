use std::{collections::BTreeSet, env, ffi::OsString};

use anyhow::{Result, anyhow, bail};

use crate::consts;

/// Whether a run reading variables from `var` follows its draft's passed run.
pub(crate) fn follows_draft_in(var: &dyn Fn(&str) -> Option<OsString>) -> bool {
    var(consts::QUARANTINE_REUSED_ENV).is_some_and(|value| value == "1")
}

/// Whether this job succeeded in the draft this run follows.
pub(crate) fn current_job_answered() -> Result<bool> {
    current_job_answered_in(&|key| env::var_os(key))
}

/// Whether the job named by `var` succeeded in the draft this run follows.
pub(crate) fn current_job_answered_in(var: &dyn Fn(&str) -> Option<OsString>) -> Result<bool> {
    if !follows_draft_in(var) {
        return Ok(false);
    }
    let Some(jobs) = draft_jobs_in(var)? else {
        return Ok(false);
    };
    let Some(name) = var("CI_JOB_NAME") else {
        return Ok(false);
    };
    let name = name
        .into_string()
        .map_err(|_| anyhow!("CI_JOB_NAME is not valid UTF-8"))?;
    Ok(jobs.contains(&name))
}

/// The jobs a run reading variables from `var` repeats, when it repeats only some.
pub(crate) fn repeated_jobs_in(
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<BTreeSet<String>>> {
    jobs_named_in(var, consts::QUARANTINE_JOBS_ENV)
}

/// The jobs the prior draft ran with success, when this run names them.
pub(crate) fn draft_jobs_in(
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<BTreeSet<String>>> {
    jobs_named_in(var, consts::QUARANTINE_DRAFT_JOBS_ENV)
}

fn jobs_named_in(
    var: &dyn Fn(&str) -> Option<OsString>,
    env: &str,
) -> Result<Option<BTreeSet<String>>> {
    var(env)
        .filter(|value| !value.is_empty())
        .map(|value| {
            let pattern = value
                .into_string()
                .map_err(|_| anyhow!("{env} is not valid UTF-8"))?;
            jobs_of(&pattern, env)
        })
        .transpose()
}

/// The regular expression a job's rules match its own name against: exactly
/// one of `jobs`.
pub(crate) fn pattern(jobs: &[String]) -> String {
    let names: Vec<String> = jobs
        .iter()
        .map(|job| {
            job.chars()
                .flat_map(|char| {
                    let plain = char.is_ascii_alphanumeric() || matches!(char, ':' | '-' | '_');
                    (!plain).then_some('\\').into_iter().chain([char])
                })
                .collect()
        })
        .collect();
    format!("/^({})$/", names.join("|"))
}

fn jobs_of(pattern: &str, env: &str) -> Result<BTreeSet<String>> {
    let Some(names) = pattern
        .strip_prefix("/^(")
        .and_then(|rest| rest.strip_suffix(")$/"))
    else {
        bail!("{env} `{pattern}` names no job list");
    };
    let mut jobs = BTreeSet::new();
    let mut job = String::new();
    let mut chars = names.chars();
    while let Some(char) = chars.next() {
        match char {
            '\\' => match chars.next() {
                Some(escaped) => job.push(escaped),
                None => bail!("{env} `{pattern}` ends in an escape"),
            },
            '|' => {
                jobs.insert(std::mem::take(&mut job));
            }
            char => job.push(char),
        }
    }
    jobs.insert(job);
    if jobs.contains("") {
        bail!("{env} `{pattern}` names an empty job");
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_list_reads_back_the_jobs_it_names() {
        let jobs = ["apple:test", "linux:lint", "odd|name.x"].map(str::to_owned);
        let pattern = pattern(&jobs);

        assert_eq!(pattern, r"/^(apple:test|linux:lint|odd\|name\.x)$/");
        assert_eq!(
            jobs_of(&pattern, consts::QUARANTINE_JOBS_ENV).unwrap(),
            BTreeSet::from(jobs)
        );
    }

    #[test]
    fn a_pattern_that_is_no_job_list_is_refused() {
        for pattern in ["apple:test", "/^()$/", r"/^(apple\)$/"] {
            assert!(
                jobs_of(pattern, consts::QUARANTINE_JOBS_ENV).is_err(),
                "{pattern}"
            );
        }
    }

    #[test]
    fn draft_job_evidence_reads_back_the_jobs_it_names() {
        let jobs = ["linux:lint", "web:chromium"].map(str::to_owned);
        let pattern = pattern(&jobs);
        let var = |key: &str| match key {
            consts::QUARANTINE_REUSED_ENV => Some(OsString::from("1")),
            consts::QUARANTINE_DRAFT_JOBS_ENV => Some(OsString::from(pattern.clone())),
            "CI_JOB_NAME" => Some(OsString::from("linux:lint")),
            _ => None,
        };

        assert_eq!(draft_jobs_in(&var).unwrap(), Some(BTreeSet::from(jobs)));
        assert!(current_job_answered_in(&var).unwrap());
    }

    #[test]
    fn missing_draft_job_evidence_answers_for_no_job() {
        let var = |key: &str| match key {
            consts::QUARANTINE_REUSED_ENV => Some(OsString::from("1")),
            "CI_JOB_NAME" => Some(OsString::from("linux:lint")),
            _ => None,
        };

        assert_eq!(draft_jobs_in(&var).unwrap(), None);
        assert!(!current_job_answered_in(&var).unwrap());

        let empty_draft = |key: &str| match key {
            consts::QUARANTINE_REUSED_ENV => Some(OsString::from("1")),
            consts::QUARANTINE_DRAFT_JOBS_ENV => Some(OsString::from("")),
            "CI_JOB_NAME" => Some(OsString::from("linux:lint")),
            _ => None,
        };
        assert_eq!(
            draft_jobs_in(&empty_draft).unwrap(),
            None,
            "an explicit empty draft job list names the whole plan"
        );
        assert!(!current_job_answered_in(&empty_draft).unwrap());

        let empty_jobs =
            |key: &str| (key == consts::QUARANTINE_JOBS_ENV).then(|| OsString::from(""));
        assert_eq!(
            repeated_jobs_in(&empty_jobs).unwrap(),
            None,
            "an explicit empty repeated job list names the whole plan"
        );
        let malformed =
            |key: &str| (key == consts::QUARANTINE_JOBS_ENV).then(|| OsString::from("apple:test"));
        assert!(
            repeated_jobs_in(&malformed).is_err(),
            "a nonempty value that is no job list stays refused"
        );
    }

    #[test]
    fn a_job_absent_from_draft_evidence_is_unanswered() {
        let pattern = pattern(&["linux:lint".to_owned()]);
        let var = |key: &str| match key {
            consts::QUARANTINE_REUSED_ENV => Some(OsString::from("1")),
            consts::QUARANTINE_DRAFT_JOBS_ENV => Some(OsString::from(pattern.clone())),
            "CI_JOB_NAME" => Some(OsString::from("web:chromium")),
            _ => None,
        };

        assert!(!current_job_answered_in(&var).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_quarantine_jobs_fails_closed() {
        use std::os::unix::ffi::OsStringExt;

        let var = |key: &str| {
            (key == consts::QUARANTINE_JOBS_ENV).then(|| OsString::from_vec(vec![0xff]))
        };
        assert!(repeated_jobs_in(&var).is_err());
    }
}
