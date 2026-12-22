package io.github.mthli.appine

import android.view.KeyEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Pure-JVM unit tests for [DisplayTouchpad] virtual touchpad gestures and [DisplayKeys]
 * Android→evdev keycode, XKB modifier, and UTF-16→UTF-8 conversion helpers.
 */
class DisplayInputUnitTest {

    private sealed class Event {
        data class Move(val dx: Float, val dy: Float, val timeMs: Int) : Event()
        data class Button(val btn: Int, val pressed: Boolean, val timeMs: Int) : Event()
        data class Scroll(val dx: Float, val dy: Float, val timeMs: Int) : Event()
        data class ScrollStop(val stopX: Boolean, val stopY: Boolean, val timeMs: Int) : Event()
    }

    private fun makeTouchpad(density: Float = 2f, slopPx: Float = 16f): Pair<DisplayTouchpad, MutableList<Event>> {
        val log = mutableListOf<Event>()
        val tp = DisplayTouchpad(
            density = density,
            touchSlopPx = slopPx,
            sink = object : DisplayTouchpad.Sink {
                override fun moveDelta(dxPx: Float, dyPx: Float, timeMs: Int) {
                    log.add(Event.Move(dxPx, dyPx, timeMs))
                }

                override fun button(linuxButton: Int, pressed: Boolean, timeMs: Int) {
                    log.add(Event.Button(linuxButton, pressed, timeMs))
                }

                override fun scroll(dxLogical: Float, dyLogical: Float, timeMs: Int) {
                    log.add(Event.Scroll(dxLogical, dyLogical, timeMs))
                }

                override fun scrollStop(stopX: Boolean, stopY: Boolean, timeMs: Int) {
                    log.add(Event.ScrollStop(stopX, stopY, timeMs))
                }
            },
        )
        return tp to log
    }

    @Test
    fun singleFingerTapProducesLeftClick() {
        val (tp, log) = makeTouchpad()
        tp.onPointerDown(0, 100f, 100f, 1000L)
        tp.onPointerUp(0, 103f, 102f, 1080L)

        assertEquals(
            listOf(
                Event.Button(DisplayKeys.BTN_LEFT, true, 1080),
                Event.Button(DisplayKeys.BTN_LEFT, false, 1080),
            ),
            log,
        )
    }

    @Test
    fun slowSingleFingerDragMovesRelativeWithVelocityAcceleration() {
        val (tp, log) = makeTouchpad(density = 2f, slopPx = 10f)
        tp.onPointerDown(0, 100f, 100f, 1000L)
        // Below slop: no move emitted yet.
        tp.onPointersMove(intArrayOf(0), floatArrayOf(104f), floatArrayOf(100f), 1016L)
        assertTrue(log.isEmpty())

        // Past slop (slow move): emits accelerated relative motion, no click on release.
        tp.onPointersMove(intArrayOf(0), floatArrayOf(116f), floatArrayOf(100f), 1056L)
        val slowMove = log.single() as Event.Move
        assertTrue("expected positive dx, got ${slowMove.dx}", slowMove.dx >= 12f)
        assertEquals(0f, slowMove.dy, 0.001f)

        // Fast flick: higher gain multiplier than slow move.
        log.clear()
        tp.onPointersMove(intArrayOf(0), floatArrayOf(216f), floatArrayOf(100f), 1066L)
        val fastMove = log.single() as Event.Move
        assertTrue("fast flick should accelerate (${fastMove.dx})", fastMove.dx > 150f)

        log.clear()
        tp.onPointerUp(0, 216f, 100f, 1100L)
        assertTrue("dragging must not emit tap click on release", log.isEmpty())
    }

    @Test
    fun doubleTapAndDragHoldsLeftButtonUntilRelease() {
        val (tp, log) = makeTouchpad(density = 2f, slopPx = 10f)
        // First tap
        tp.onPointerDown(0, 200f, 200f, 1000L)
        tp.onPointerUp(0, 200f, 200f, 1060L)
        assertEquals(2, log.size)
        log.clear()

        // Second tap down within double-tap window -> BTN_LEFT held immediately.
        tp.onPointerDown(0, 205f, 203f, 1180L)
        assertEquals(listOf(Event.Button(DisplayKeys.BTN_LEFT, true, 1180)), log)

        // Dragging moves pointer while BTN_LEFT remains held.
        tp.onPointersMove(intArrayOf(0), floatArrayOf(240f), floatArrayOf(220f), 1200L)
        assertTrue(log[1] is Event.Move)

        // Release emits BTN_LEFT up.
        tp.onPointerUp(0, 240f, 220f, 1250L)
        assertEquals(Event.Button(DisplayKeys.BTN_LEFT, false, 1250), log.last())
    }

    @Test
    fun twoFingerTapProducesRightClickAndThreeFingerTapProducesMiddleClick() {
        val (tp, log) = makeTouchpad()
        // Two-finger tap -> right click
        tp.onPointerDown(0, 100f, 100f, 1000L)
        tp.onPointerDown(1, 160f, 100f, 1015L)
        tp.onPointerUp(1, 162f, 101f, 1090L)
        tp.onPointerUp(0, 102f, 101f, 1100L)
        assertEquals(
            listOf(
                Event.Button(DisplayKeys.BTN_RIGHT, true, 1100),
                Event.Button(DisplayKeys.BTN_RIGHT, false, 1100),
            ),
            log,
        )

        // Three-finger tap -> middle click
        log.clear()
        tp.onPointerDown(0, 100f, 100f, 2000L)
        tp.onPointerDown(1, 150f, 100f, 2010L)
        tp.onPointerDown(2, 200f, 100f, 2020L)
        tp.onPointerUp(2, 201f, 100f, 2080L)
        tp.onPointerUp(1, 151f, 100f, 2090L)
        tp.onPointerUp(0, 101f, 100f, 2100L)
        assertEquals(
            listOf(
                Event.Button(DisplayKeys.BTN_MIDDLE, true, 2100),
                Event.Button(DisplayKeys.BTN_MIDDLE, false, 2100),
            ),
            log,
        )
    }

    @Test
    fun twoFingerDragScrollsAndDoesNotRightClickOnRelease() {
        val (tp, log) = makeTouchpad(density = 2f, slopPx = 10f)
        tp.onPointerDown(0, 100f, 300f, 1000L)
        tp.onPointerDown(1, 160f, 300f, 1010L)
        // Drag both fingers up (dy = -40 px) -> natural scroll down (+dyLogical).
        tp.onPointersMove(intArrayOf(0, 1), floatArrayOf(100f, 160f), floatArrayOf(260f, 260f), 1030L)
        val scroll = log.single() as Event.Scroll
        assertEquals(0f, scroll.dx, 0.001f)
        assertTrue("dragging fingers up must scroll positive (+down), got ${scroll.dy}", scroll.dy > 0f)

        log.clear()
        tp.onPointerUp(1, 160f, 260f, 1060L)
        assertEquals(
            listOf(Event.ScrollStop(stopX = false, stopY = true, timeMs = 1060)),
            log,
        )
        log.clear()
        tp.onPointerUp(0, 100f, 260f, 1070L)
        assertTrue("lifting second finger must not emit duplicate stop or right click", log.isEmpty())
    }

    @Test
    fun diagonalScrollEmitsBothAxisStopsOnceAndCancelOrThirdFingerStopsActiveScroll() {
        val (tp, log) = makeTouchpad(density = 2f, slopPx = 10f)
        // Diagonal 2-finger drag activates both X and Y scroll axes.
        tp.onPointerDown(0, 100f, 300f, 1000L)
        tp.onPointerDown(1, 160f, 300f, 1010L)
        tp.onPointersMove(intArrayOf(0, 1), floatArrayOf(80f, 140f), floatArrayOf(260f, 260f), 1030L)
        val scroll = log.single() as Event.Scroll
        assertTrue("expected positive dx, got ${scroll.dx}", scroll.dx > 0f)
        assertTrue("expected positive dy, got ${scroll.dy}", scroll.dy > 0f)

        // Lifting one finger terminates both axes immediately and preserves 1-finger move continuation.
        log.clear()
        tp.onPointerUp(1, 140f, 260f, 1050L)
        assertEquals(listOf(Event.ScrollStop(stopX = true, stopY = true, timeMs = 1050)), log)

        log.clear()
        tp.onPointersMove(intArrayOf(0), floatArrayOf(100f), floatArrayOf(260f), 1066L)
        assertTrue("remaining finger should continue moving cursor", log.single() is Event.Move)

        // Placing a second finger back down starts a fresh horizontal-only scroll; adding a 3rd finger stops it.
        log.clear()
        tp.onPointerDown(1, 160f, 260f, 1080L)
        tp.onPointersMove(intArrayOf(0, 1), floatArrayOf(120f, 180f), floatArrayOf(260f, 260f), 1100L)
        val horiz = log.single() as Event.Scroll
        assertTrue("expected negative dx, got ${horiz.dx}", horiz.dx < 0f)
        assertEquals(0f, horiz.dy, 0.001f)

        log.clear()
        tp.onPointerDown(2, 220f, 260f, 1110L)
        assertEquals(listOf(Event.ScrollStop(stopX = true, stopY = false, timeMs = 1110)), log)

        // Clean release emits no extra stop or tap click.
        log.clear()
        tp.onPointerUp(2, 220f, 260f, 1120L)
        tp.onPointerUp(1, 180f, 260f, 1130L)
        tp.onPointerUp(0, 120f, 260f, 1140L)
        assertTrue(log.isEmpty())

        // cancel() mid-scroll stops active axes once.
        tp.onPointerDown(0, 100f, 300f, 2000L)
        tp.onPointerDown(1, 160f, 300f, 2010L)
        tp.onPointersMove(intArrayOf(0, 1), floatArrayOf(100f, 160f), floatArrayOf(250f, 250f), 2030L)
        log.clear()
        tp.cancel(2050L)
        assertEquals(listOf(Event.ScrollStop(stopX = false, stopY = true, timeMs = 2050)), log)
        log.clear()
        tp.cancel(2060L)
        assertTrue(log.isEmpty())
    }

    @Test
    fun cancelReleasesHeldDoubleTapDragButton() {
        val (tp, log) = makeTouchpad()
        tp.onPointerDown(0, 100f, 100f, 1000L)
        tp.onPointerUp(0, 100f, 100f, 1050L)
        tp.onPointerDown(0, 100f, 100f, 1150L)
        log.clear()

        tp.cancel(1200L)
        assertEquals(listOf(Event.Button(DisplayKeys.BTN_LEFT, false, 1200)), log)
    }

    @Test
    fun displayKeysEvdevAndModifiersMatchXkbKeymap() {
        assertEquals(1, DisplayKeys.evdevOf(KeyEvent.KEYCODE_ESCAPE))
        assertEquals(14, DisplayKeys.evdevOf(KeyEvent.KEYCODE_DEL))
        assertEquals(15, DisplayKeys.evdevOf(KeyEvent.KEYCODE_TAB))
        assertEquals(28, DisplayKeys.evdevOf(KeyEvent.KEYCODE_ENTER))
        assertEquals(30, DisplayKeys.evdevOf(KeyEvent.KEYCODE_A))
        assertEquals(46, DisplayKeys.evdevOf(KeyEvent.KEYCODE_C))
        assertEquals(57, DisplayKeys.evdevOf(KeyEvent.KEYCODE_SPACE))
        assertEquals(59, DisplayKeys.evdevOf(KeyEvent.KEYCODE_F1))
        assertEquals(88, DisplayKeys.evdevOf(KeyEvent.KEYCODE_F12))
        assertEquals(103, DisplayKeys.evdevOf(KeyEvent.KEYCODE_DPAD_UP))
        assertEquals(105, DisplayKeys.evdevOf(KeyEvent.KEYCODE_DPAD_LEFT))
        assertEquals(106, DisplayKeys.evdevOf(KeyEvent.KEYCODE_DPAD_RIGHT))
        assertEquals(108, DisplayKeys.evdevOf(KeyEvent.KEYCODE_DPAD_DOWN))
        assertEquals(111, DisplayKeys.evdevOf(KeyEvent.KEYCODE_FORWARD_DEL))
        assertEquals(125, DisplayKeys.evdevOf(KeyEvent.KEYCODE_META_LEFT))
        assertEquals(0, DisplayKeys.evdevOf(KeyEvent.KEYCODE_UNKNOWN))

        assertTrue(DisplayKeys.isModifier(KeyEvent.KEYCODE_CTRL_LEFT))
        assertTrue(DisplayKeys.isModifier(KeyEvent.KEYCODE_META_LEFT))
        assertFalse(DisplayKeys.isModifier(KeyEvent.KEYCODE_A))

        val depressed = DisplayKeys.depressedMods(
            KeyEvent.META_SHIFT_ON or KeyEvent.META_CTRL_ON or KeyEvent.META_ALT_ON or KeyEvent.META_META_ON,
        )
        assertEquals(
            DisplayKeys.MOD_SHIFT or DisplayKeys.MOD_CTRL or DisplayKeys.MOD_ALT or DisplayKeys.MOD_SUPER,
            depressed,
        )
        val locked = DisplayKeys.lockedMods(KeyEvent.META_CAPS_LOCK_ON or KeyEvent.META_NUM_LOCK_ON)
        assertEquals(DisplayKeys.MOD_LOCK or DisplayKeys.MOD_NUM_LOCK, locked)
    }

    @Test
    fun utf16OffsetToUtf8BytesHandlesAsciiCjkAndEmojiSurrogatePairs() {
        val s = "a你😀b"
        // UTF-16 lengths: 'a'=1, '你'=1, '😀'=2 (surrogate pair), 'b'=1 (total 5)
        // UTF-8 lengths:  'a'=1, '你'=3, '😀'=4, 'b'=1 (total 9)
        assertEquals(0, DisplayKeys.utf16OffsetToUtf8Bytes(s, 0))
        assertEquals(1, DisplayKeys.utf16OffsetToUtf8Bytes(s, 1))
        assertEquals(4, DisplayKeys.utf16OffsetToUtf8Bytes(s, 2))
        assertEquals(8, DisplayKeys.utf16OffsetToUtf8Bytes(s, 4))
        assertEquals(9, DisplayKeys.utf16OffsetToUtf8Bytes(s, 5))
        assertEquals(9, DisplayKeys.utf16OffsetToUtf8Bytes(s, 99))
    }

    @Test
    fun displayScaleNormalizationAndClipboardUtf8Truncation() {
        assertEquals(0f, Settings.normalizeDisplayScale(0f), 0.0001f)
        assertEquals(0f, Settings.normalizeDisplayScale(-1f), 0.0001f)
        assertEquals(0f, Settings.normalizeDisplayScale(Float.NaN), 0.0001f)
        assertEquals(0f, Settings.normalizeDisplayScale(3.5f), 0.0001f)
        assertEquals(1.0f, Settings.normalizeDisplayScale(1.0f), 0.0001f)
        assertEquals(1.25f, Settings.normalizeDisplayScale(1.25f), 0.0001f)
        assertEquals(1.5f, Settings.normalizeDisplayScale(1.5f), 0.0001f)
        assertEquals(2.0f, Settings.normalizeDisplayScale(2.0f), 0.0001f)

        // Truncate without splitting multi-byte CJK or emoji surrogate pairs.
        val sample = "a你😀b" // 1 + 3 + 4 + 1 = 9 UTF-8 bytes
        assertEquals("", DisplayActivity.truncateUtf8(sample, 0))
        assertEquals("a", DisplayActivity.truncateUtf8(sample, 1))
        assertEquals("a", DisplayActivity.truncateUtf8(sample, 3))
        assertEquals("a你", DisplayActivity.truncateUtf8(sample, 4))
        assertEquals("a你", DisplayActivity.truncateUtf8(sample, 7))
        assertEquals("a你😀", DisplayActivity.truncateUtf8(sample, 8))
        assertEquals(sample, DisplayActivity.truncateUtf8(sample, 9))
        assertEquals(sample, DisplayActivity.truncateUtf8(sample, 100))
    }
}
