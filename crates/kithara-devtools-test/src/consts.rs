/// The profile nextest runs when a command names none, and the profile every
/// other one inherits its unset keys from.
pub(crate) const DEFAULT_PROFILE: &str = "default";

pub(crate) const NEXTEST_PROFILE_ENV: &str = "NEXTEST_PROFILE";

#[cfg(test)]
pub(crate) const RETRYING_PROFILE: &str = "\
[profile.default]
fail-fast = false

[profile.ci]
retries = 1

[profile.ci.junit]
path = \"junit.xml\"
";

#[cfg(test)]
pub(crate) const RETRIED_PASS: &str = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<testsuites name=\"nextest-run\" tests=\"1\" failures=\"0\" errors=\"0\" uuid=\"1\" timestamp=\"t\" time=\"0.049\">
    <testsuite name=\"kithara_queue\" tests=\"1\" disabled=\"0\" errors=\"0\" failures=\"0\">
        <testcase name=\"delayed_target\" classname=\"kithara_queue\" time=\"0.019\">
            <flakyFailure message=\"panicked at delayed.rs:9\" type=\"test failure with exit code 101\">assertion failed</flakyFailure>
        </testcase>
    </testsuite>
</testsuites>
";

#[cfg(test)]
pub(crate) const FAILED_AND_RETRIED: &str = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<testsuites name=\"nextest-run\" tests=\"2\" failures=\"1\" errors=\"0\" uuid=\"1\" timestamp=\"t\" time=\"0.049\">
    <testsuite name=\"kithara_queue\" tests=\"2\" disabled=\"0\" errors=\"0\" failures=\"1\">
        <testcase name=\"stalled_target\" classname=\"kithara_queue\" time=\"0.011\">
            <failure message=\"panicked at stalled.rs:4\" type=\"test failure with exit code 101\">assertion failed</failure>
        </testcase>
        <testcase name=\"delayed_target\" classname=\"kithara_queue\" time=\"0.019\">
            <flakyFailure message=\"panicked at delayed.rs:9\" type=\"test failure with exit code 101\">assertion failed</flakyFailure>
        </testcase>
    </testsuite>
</testsuites>
";
