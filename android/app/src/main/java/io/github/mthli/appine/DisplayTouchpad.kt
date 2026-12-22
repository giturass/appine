package io.github.mthli.appine

import android.view.MotionEvent
import kotlin.math.hypot
import kotlin.math.max

/**
 * Virtual touchpad gesture engine translating touchscreen finger gestures into relative Wayland
 * pointer events:
 * - Single-finger drag: relative pointer motion with gentle velocity-based acceleration.
 * - Single-finger tap: left click (`BTN_LEFT` down + up).
 * - Double-tap and hold + drag: left button held while dragging (selection, scrollbar, DnD);
 *   quick release completes a standard double-click.
 * - Two-finger tap: right click (`BTN_RIGHT`).
 * - Two-finger drag: smooth vertical/horizontal scroll (`wl_pointer.axis` with `FINGER` source)
 *   and `wl_pointer.axis_stop` when the scroll ends or cancels.
 * - Three-finger tap: middle click (`BTN_MIDDLE`).
 *
 * Pure state machine decoupled from Android Views via [Sink] for deterministic JVM testing.
 */
internal class DisplayTouchpad(
    private val density: Float,
    touchSlopPx: Float,
    private val sink: Sink,
) {
    interface Sink {
        fun moveDelta(dxPx: Float, dyPx: Float, timeMs: Int)
        fun button(linuxButton: Int, pressed: Boolean, timeMs: Int)
        fun scroll(dxLogical: Float, dyLogical: Float, timeMs: Int)
        fun scrollStop(stopX: Boolean, stopY: Boolean, timeMs: Int)
    }

    private data class Point(val id: Int, var x: Float, var y: Float, val downX: Float, val downY: Float)

    private val slopPx = max(touchSlopPx, 4f * density)
    private val multiTapSlopPx = max(slopPx * 1.6f, 24f * density)
    private val doubleTapSlopPx = max(slopPx * 2.5f, 40f * density)

    private val points = LinkedHashMap<Int, Point>()
    private var gestureStartMs = 0L
    private var lastEventMs = 0L
    private var maxPointers = 0
    private var movedPastSlop = false
    private var scrolling = false
    private var scrollAxisXActive = false
    private var scrollAxisYActive = false
    private var draggingLeft = false

    // Two-finger centroid tracking for smooth scrolling.
    private var prevCentroidX = 0f
    private var prevCentroidY = 0f
    private var hasCentroid = false

    // Last completed single-finger left tap for double-tap-drag detection.
    private var lastLeftTapUpMs = Long.MIN_VALUE
    private var lastLeftTapX = 0f
    private var lastLeftTapY = 0f

    // Reusable scratch buffers to avoid per-MOVE allocations on the UI thread.
    private var moveIds = IntArray(4)
    private var moveXs = FloatArray(4)
    private var moveYs = FloatArray(4)

    fun onMotionEvent(event: MotionEvent): Boolean {
        val action = event.actionMasked
        val timeMs = event.eventTime
        when (action) {
            MotionEvent.ACTION_DOWN,
            MotionEvent.ACTION_POINTER_DOWN,
            -> {
                val idx = event.actionIndex
                onPointerDown(event.getPointerId(idx), event.getX(idx), event.getY(idx), timeMs)
            }
            MotionEvent.ACTION_MOVE -> {
                val count = event.pointerCount
                if (count > moveIds.size) {
                    moveIds = IntArray(count)
                    moveXs = FloatArray(count)
                    moveYs = FloatArray(count)
                }
                for (i in 0 until count) {
                    moveIds[i] = event.getPointerId(i)
                    moveXs[i] = event.getX(i)
                    moveYs[i] = event.getY(i)
                }
                onPointersMove(moveIds, moveXs, moveYs, timeMs, count)
            }
            MotionEvent.ACTION_POINTER_UP,
            MotionEvent.ACTION_UP,
            -> {
                val idx = event.actionIndex
                onPointerUp(event.getPointerId(idx), event.getX(idx), event.getY(idx), timeMs)
            }
            MotionEvent.ACTION_CANCEL -> {
                cancel(timeMs)
            }
        }
        return true
    }

    internal fun onPointerDown(id: Int, x: Float, y: Float, timeMs: Long) {
        if (points.isEmpty()) {
            gestureStartMs = timeMs
            lastEventMs = timeMs
            maxPointers = 1
            movedPastSlop = false
            scrolling = false
            scrollAxisXActive = false
            scrollAxisYActive = false
            hasCentroid = false

            // Second tap close in time and space enters left-button hold (double-tap-drag / double-click).
            val sinceTap = timeMs - lastLeftTapUpMs
            val tapDist = hypot(x - lastLeftTapX, y - lastLeftTapY)
            if (sinceTap in 0..DOUBLE_TAP_WINDOW_MS && tapDist <= doubleTapSlopPx) {
                draggingLeft = true
                lastLeftTapUpMs = Long.MIN_VALUE
                sink.button(DisplayKeys.BTN_LEFT, pressed = true, timeMs = timeMs.toInt())
            }
        }
        points[id] = Point(id, x, y, x, y)
        if (points.size > maxPointers) {
            maxPointers = points.size
        }
        if (points.size == 2) {
            updateCentroid()
        } else {
            hasCentroid = false
            stopScrollIfActive(timeMs)
        }
        // Adding a second finger cancels any double-tap-drag state cleanly.
        if (points.size > 1 && draggingLeft) {
            draggingLeft = false
            sink.button(DisplayKeys.BTN_LEFT, pressed = false, timeMs = timeMs.toInt())
        }
        lastEventMs = timeMs
    }

    internal fun onPointersMove(
        ids: IntArray,
        xs: FloatArray,
        ys: FloatArray,
        timeMs: Long,
        count: Int = ids.size,
    ) {
        if (points.isEmpty() || count <= 0) return
        val dtMs = max(1L, timeMs - lastEventMs)

        if (points.size == 1) {
            val pt = points[ids[0]]
            if (pt != null) {
                val dx = xs[0] - pt.x
                val dy = ys[0] - pt.y
                pt.x = xs[0]
                pt.y = ys[0]

                val totalDist = hypot(pt.x - pt.downX, pt.y - pt.downY)
                if (!movedPastSlop && totalDist > slopPx) {
                    movedPastSlop = true
                }
                if ((movedPastSlop || draggingLeft) && (dx != 0f || dy != 0f)) {
                    val gain = pointerGain(dx, dy, dtMs)
                    sink.moveDelta(dx * gain, dy * gain, timeMs.toInt())
                }
            }
        } else if (points.size == 2) {
            for (i in 0 until count) {
                val pt = points[ids[i]] ?: continue
                pt.x = xs[i]
                pt.y = ys[i]
            }
            val (cx, cy) = currentCentroid()
            if (!hasCentroid) {
                prevCentroidX = cx
                prevCentroidY = cy
                hasCentroid = true
            } else {
                val cdx = cx - prevCentroidX
                val cdy = cy - prevCentroidY
                prevCentroidX = cx
                prevCentroidY = cy

                var maxTravel = 0f
                for (pt in points.values) {
                    maxTravel = max(maxTravel, hypot(pt.x - pt.downX, pt.y - pt.downY))
                }
                if (!movedPastSlop && maxTravel > slopPx) {
                    movedPastSlop = true
                    scrolling = true
                }
                if (scrolling && (cdx != 0f || cdy != 0f)) {
                    val d = max(density, 1f)
                    // Natural scrolling: dragging fingers up (cdy < 0) scrolls content down (+axis).
                    val scrollX = (-cdx / d) * SCROLL_GAIN
                    val scrollY = (-cdy / d) * SCROLL_GAIN
                    if (scrollX != 0f) scrollAxisXActive = true
                    if (scrollY != 0f) scrollAxisYActive = true
                    sink.scroll(scrollX, scrollY, timeMs.toInt())
                }
            }
        } else {
            for (i in 0 until count) {
                val pt = points[ids[i]] ?: continue
                pt.x = xs[i]
                pt.y = ys[i]
                if (hypot(pt.x - pt.downX, pt.y - pt.downY) > multiTapSlopPx) {
                    movedPastSlop = true
                }
            }
        }

        lastEventMs = timeMs
    }

    internal fun onPointerUp(id: Int, x: Float, y: Float, timeMs: Long) {
        val lifted = points.remove(id)
        if (lifted != null) {
            lifted.x = x
            lifted.y = y
            val limit = if (maxPointers > 1) multiTapSlopPx else slopPx
            if (hypot(lifted.x - lifted.downX, lifted.y - lifted.downY) > limit) {
                movedPastSlop = true
            }
        }

        if (points.size == 2) {
            updateCentroid()
        } else {
            hasCentroid = false
            stopScrollIfActive(timeMs)
        }

        if (points.isEmpty()) {
            val duration = timeMs - gestureStartMs
            val t = timeMs.toInt()
            if (draggingLeft) {
                draggingLeft = false
                sink.button(DisplayKeys.BTN_LEFT, pressed = false, timeMs = t)
            } else if (!movedPastSlop && !scrolling) {
                when (maxPointers) {
                    1 -> if (duration <= TAP_TIMEOUT_MS) {
                        sink.button(DisplayKeys.BTN_LEFT, pressed = true, timeMs = t)
                        sink.button(DisplayKeys.BTN_LEFT, pressed = false, timeMs = t)
                        lastLeftTapUpMs = timeMs
                        lastLeftTapX = lifted?.x ?: x
                        lastLeftTapY = lifted?.y ?: y
                    }
                    2 -> if (duration <= MULTI_TAP_TIMEOUT_MS) {
                        sink.button(DisplayKeys.BTN_RIGHT, pressed = true, timeMs = t)
                        sink.button(DisplayKeys.BTN_RIGHT, pressed = false, timeMs = t)
                        lastLeftTapUpMs = Long.MIN_VALUE
                    }
                    3 -> if (duration <= MULTI_TAP_TIMEOUT_MS) {
                        sink.button(DisplayKeys.BTN_MIDDLE, pressed = true, timeMs = t)
                        sink.button(DisplayKeys.BTN_MIDDLE, pressed = false, timeMs = t)
                        lastLeftTapUpMs = Long.MIN_VALUE
                    }
                }
            }
            maxPointers = 0
            movedPastSlop = false
            scrolling = false
        }
        lastEventMs = timeMs
    }

    fun cancel(timeMs: Long) {
        if (draggingLeft) {
            draggingLeft = false
            sink.button(DisplayKeys.BTN_LEFT, pressed = false, timeMs = timeMs.toInt())
        }
        stopScrollIfActive(timeMs)
        points.clear()
        maxPointers = 0
        movedPastSlop = false
        scrolling = false
        hasCentroid = false
    }

    private fun stopScrollIfActive(timeMs: Long) {
        if (scrollAxisXActive || scrollAxisYActive) {
            val stopX = scrollAxisXActive
            val stopY = scrollAxisYActive
            scrollAxisXActive = false
            scrollAxisYActive = false
            sink.scrollStop(stopX, stopY, timeMs.toInt())
        }
    }

    private fun pointerGain(dx: Float, dy: Float, dtMs: Long): Float {
        val d = max(density, 1f)
        val distDp = hypot(dx, dy) / d
        val speedDpPerMs = distDp / dtMs.toFloat()
        // 1.0x for slow precision aiming, accelerating smoothly up to 2.8x for fast flicks.
        return (1.0f + speedDpPerMs * ACCEL_SLOPE).coerceIn(1.0f, MAX_GAIN)
    }

    private fun currentCentroid(): Pair<Float, Float> {
        var sx = 0f
        var sy = 0f
        var n = 0
        for (pt in points.values) {
            sx += pt.x
            sy += pt.y
            n++
        }
        return if (n > 0) (sx / n) to (sy / n) else 0f to 0f
    }

    private fun updateCentroid() {
        val (cx, cy) = currentCentroid()
        prevCentroidX = cx
        prevCentroidY = cy
        hasCentroid = true
    }

    companion object {
        private const val TAP_TIMEOUT_MS = 240L
        private const val MULTI_TAP_TIMEOUT_MS = 300L
        private const val DOUBLE_TAP_WINDOW_MS = 280L
        private const val ACCEL_SLOPE = 1.2f
        private const val MAX_GAIN = 2.8f
        private const val SCROLL_GAIN = 0.75f
    }
}
