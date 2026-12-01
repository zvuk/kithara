package com.kithara

import android.util.Log
import java.util.Locale
import org.junit.runner.Description
import org.junit.runner.Result
import org.junit.runner.notification.Failure
import org.junit.runner.notification.RunListener

class TestProgressListener(
    private val emit: (String) -> Unit = { Log.i("KitharaTest", it) },
) : RunListener() {
    private data class Case(val started: Long, var outcome: String = "PASS")

    private val cases = mutableMapOf<Description, Case>()

    override fun testStarted(description: Description) {
        cases[description] = Case(System.nanoTime())
        emit("START ${identity(description)}")
    }

    override fun testFailure(failure: Failure) {
        cases[failure.description]?.outcome = "FAIL"
        emit("FAIL ${identity(failure.description)}")
        failure.trace.lineSequence().forEach(emit)
    }

    override fun testAssumptionFailure(failure: Failure) {
        cases[failure.description]?.outcome = "SKIP"
        emit("SKIP ${identity(failure.description)}: ${failure.message}")
    }

    override fun testIgnored(description: Description) {
        emit("SKIP ${identity(description)} (ignored)")
    }

    override fun testFinished(description: Description) {
        val case = checkNotNull(cases.remove(description)) {
            "Test finished without a start: ${identity(description)}"
        }
        val seconds = (System.nanoTime() - case.started) / 1_000_000_000.0
        emit(String.format(Locale.ROOT, "%s %s (%.3fs)", case.outcome, identity(description), seconds))
    }

    override fun testRunFinished(result: Result) {
        val assumptions = result.assumptionFailureCount
        emit(
            "Instrumentation: ${result.runCount - result.failureCount - assumptions} passed, " +
                "${result.failureCount} failed, ${result.ignoreCount + assumptions} skipped",
        )
    }

    private fun identity(description: Description): String =
        "${description.className}#${description.methodName}"
}
