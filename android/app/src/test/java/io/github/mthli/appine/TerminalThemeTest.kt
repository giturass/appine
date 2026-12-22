package io.github.mthli.appine

import android.content.res.Configuration
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TerminalThemeTest {
    private val nightDark = Configuration.UI_MODE_TYPE_NORMAL or Configuration.UI_MODE_NIGHT_YES
    private val nightLight = Configuration.UI_MODE_TYPE_NORMAL or Configuration.UI_MODE_NIGHT_NO
    private val nightUndefined = Configuration.UI_MODE_TYPE_NORMAL or Configuration.UI_MODE_NIGHT_UNDEFINED

    @Test
    fun normalizeDefaultsUnknownValuesToSystem() {
        assertEquals(Settings.THEME_SYSTEM, Settings.normalizeTerminalTheme(null))
        assertEquals(Settings.THEME_SYSTEM, Settings.normalizeTerminalTheme(""))
        assertEquals(Settings.THEME_SYSTEM, Settings.normalizeTerminalTheme("sepia"))
        assertEquals(Settings.THEME_SYSTEM, Settings.normalizeTerminalTheme(Settings.THEME_SYSTEM))
        assertEquals(Settings.THEME_DARK, Settings.normalizeTerminalTheme(Settings.THEME_DARK))
        assertEquals(Settings.THEME_LIGHT, Settings.normalizeTerminalTheme(Settings.THEME_LIGHT))
    }

    @Test
    fun nightOverrideOnlyAppliesToForcedThemes() {
        assertNull(Settings.terminalNightOverride(Settings.THEME_SYSTEM))
        assertNull(Settings.terminalNightOverride("unknown"))
        assertEquals(Configuration.UI_MODE_NIGHT_YES, Settings.terminalNightOverride(Settings.THEME_DARK))
        assertEquals(Configuration.UI_MODE_NIGHT_NO, Settings.terminalNightOverride(Settings.THEME_LIGHT))
    }

    @Test
    fun isTerminalLightResolvesForcedAndSystemModes() {
        assertTrue(Settings.isTerminalLight(Settings.THEME_LIGHT, nightDark))
        assertTrue(Settings.isTerminalLight(Settings.THEME_LIGHT, nightLight))
        assertFalse(Settings.isTerminalLight(Settings.THEME_DARK, nightDark))
        assertFalse(Settings.isTerminalLight(Settings.THEME_DARK, nightLight))

        assertTrue(Settings.isTerminalLight(Settings.THEME_SYSTEM, nightLight))
        assertFalse(Settings.isTerminalLight(Settings.THEME_SYSTEM, nightDark))
        assertFalse(Settings.isTerminalLight(Settings.THEME_SYSTEM, nightUndefined))
    }

    @Test
    fun needsThemeRecreationSkipsSystemChangesWhenForced() {
        assertFalse(Settings.needsThemeRecreation(Settings.THEME_DARK, false, Settings.THEME_DARK, nightLight))
        assertFalse(Settings.needsThemeRecreation(Settings.THEME_DARK, false, Settings.THEME_DARK, nightDark))
        assertFalse(Settings.needsThemeRecreation(Settings.THEME_LIGHT, true, Settings.THEME_LIGHT, nightDark))
        assertFalse(Settings.needsThemeRecreation(Settings.THEME_LIGHT, true, Settings.THEME_LIGHT, nightLight))
    }

    @Test
    fun needsThemeRecreationFollowsSystemNightChangesOnlyWhenOnSystem() {
        assertFalse(Settings.needsThemeRecreation(Settings.THEME_SYSTEM, false, Settings.THEME_SYSTEM, nightDark))
        assertTrue(Settings.needsThemeRecreation(Settings.THEME_SYSTEM, false, Settings.THEME_SYSTEM, nightLight))
        assertFalse(Settings.needsThemeRecreation(Settings.THEME_SYSTEM, true, Settings.THEME_SYSTEM, nightLight))
        assertTrue(Settings.needsThemeRecreation(Settings.THEME_SYSTEM, true, Settings.THEME_SYSTEM, nightDark))
        // Non-night uiMode changes (e.g. desk/car dock) do not recreate when night bit is unchanged.
        assertFalse(
            Settings.needsThemeRecreation(
                Settings.THEME_SYSTEM,
                true,
                Settings.THEME_SYSTEM,
                Configuration.UI_MODE_TYPE_CAR or Configuration.UI_MODE_NIGHT_NO,
            ),
        )
    }

    @Test
    fun needsThemeRecreationTriggersOnAnyStoredThemeChange() {
        // Switching between system and dark even while currently dark must recreate to update attachBaseContext.
        assertTrue(Settings.needsThemeRecreation(Settings.THEME_SYSTEM, false, Settings.THEME_DARK, nightDark))
        assertTrue(Settings.needsThemeRecreation(Settings.THEME_DARK, false, Settings.THEME_SYSTEM, nightDark))
        assertTrue(Settings.needsThemeRecreation(Settings.THEME_DARK, false, Settings.THEME_LIGHT, nightDark))
        assertTrue(Settings.needsThemeRecreation(Settings.THEME_LIGHT, true, Settings.THEME_DARK, nightLight))
    }
}
