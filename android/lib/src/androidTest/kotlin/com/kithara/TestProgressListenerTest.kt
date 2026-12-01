package com.kithara

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.Description
import org.junit.runner.JUnitCore
import org.junit.runner.Runner
import org.junit.runner.notification.Failure
import org.junit.runner.notification.RunNotifier

class TestProgressListenerTest {
    @Test
    fun completedCaseReportsIdentityOutcomeAndDuration() {
        val events = mutableListOf<String>()
        val listener = TestProgressListener(events::add)
        val case = Description.createTestDescription("Example", "plays")

        listener.testStarted(case)
        listener.testFinished(case)

        assertEquals("START Example#plays", events.first())
        assertTrue(events.last().matches(Regex("PASS Example#plays \\(\\d+\\.\\d{3}s\\)")))
    }

    @Test
    fun assertionFailureKeepsItsTraceAndFailedOutcome() {
        val events = mutableListOf<String>()
        val listener = TestProgressListener(events::add)
        val case = Description.createTestDescription("Example", "plays")

        listener.testStarted(case)
        listener.testFailure(Failure(case, AssertionError("missing audio")))
        listener.testFinished(case)

        assertTrue(events.contains("FAIL Example#plays"))
        assertTrue(events.any { it.contains("java.lang.AssertionError: missing audio") })
        assertTrue(events.last().startsWith("FAIL Example#plays ("))
        assertFalse(events.any { it.startsWith("PASS") })
    }

    @Test
    fun assumptionFailureRemainsSkipped() {
        val events = mutableListOf<String>()
        val listener = TestProgressListener(events::add)
        val case = Description.createTestDescription("Example", "plays")

        listener.testStarted(case)
        listener.testAssumptionFailure(Failure(case, IllegalStateException("unavailable")))
        listener.testFinished(case)

        assertEquals("SKIP Example#plays: unavailable", events[1])
        assertTrue(events.last().startsWith("SKIP Example#plays ("))
        assertFalse(events.any { it.startsWith("PASS") })
    }

    @Test
    fun runSummaryCountsFailuresAndBothKindsOfSkip() {
        val events = mutableListOf<String>()
        val listener = TestProgressListener(events::add)
        val core = JUnitCore()
        core.addListener(listener)
        val cases = listOf("pass", "fail", "assumption", "ignored").map {
            Description.createTestDescription("Example", it)
        }
        core.run(object : Runner() {
            override fun getDescription(): Description = Description.createSuiteDescription("Example")

            override fun run(notifier: RunNotifier) {
                for ((index, case) in cases.take(3).withIndex()) {
                    notifier.fireTestStarted(case)
                    if (index == 1) {
                        notifier.fireTestFailure(Failure(case, AssertionError("missing audio")))
                    }
                    if (index == 2) {
                        notifier.fireTestAssumptionFailed(Failure(case, IllegalStateException("absent")))
                    }
                    notifier.fireTestFinished(case)
                }
                notifier.fireTestIgnored(cases.last())
            }
        })

        assertEquals("SKIP Example#ignored (ignored)", events[events.lastIndex - 1])
        assertEquals("Instrumentation: 1 passed, 1 failed, 2 skipped", events.last())
    }
}
