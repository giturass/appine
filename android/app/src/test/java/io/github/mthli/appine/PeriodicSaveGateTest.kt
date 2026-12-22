package io.github.mthli.appine

import org.junit.Assert.assertEquals
import org.junit.Test

/** Unit tests for [PeriodicSaveGate]. */
class PeriodicSaveGateTest {
    @Test
    fun savesImmediatelyWhenForegroundIsIdle() {
        val gate = PeriodicSaveGate(intervalMs = 60_000L, deferMs = 5_000L, maxDeferMs = 30_000L)
        assertEquals(true to 60_000L, gate.onTick(foregroundActive = false, now = 1_000L))
        assertEquals(true to 60_000L, gate.onTick(foregroundActive = false, now = 61_000L))
    }

    @Test
    fun defersWhileStreamingAndSavesOnceOutputPauses() {
        val gate = PeriodicSaveGate(intervalMs = 60_000L, deferMs = 5_000L, maxDeferMs = 30_000L)
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 10_000L))
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 15_000L))
        // Output settled: save now and return to full interval.
        assertEquals(true to 60_000L, gate.onTick(foregroundActive = false, now = 20_000L))
        // A later burst starts a fresh deferral window.
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 80_000L))
    }

    @Test
    fun forcesSaveOnceMaxDeferElapsedDuringContinuousOutput() {
        val gate = PeriodicSaveGate(intervalMs = 60_000L, deferMs = 5_000L, maxDeferMs = 30_000L)
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 10_000L))
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 35_000L))
        // At 10_000 + 30_000 = 40_000, the deferral cap is reached.
        assertEquals(true to 60_000L, gate.onTick(foregroundActive = true, now = 40_000L))
        // Next cycle begins a fresh window.
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 100_000L))
    }

    @Test
    fun resetClearsPendingDeferralWindow() {
        val gate = PeriodicSaveGate(intervalMs = 60_000L, deferMs = 5_000L, maxDeferMs = 30_000L)
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 10_000L))
        gate.reset()
        // Treated as the start of a new deferral window even past the old deadline.
        assertEquals(false to 5_000L, gate.onTick(foregroundActive = true, now = 50_000L))
    }
}
