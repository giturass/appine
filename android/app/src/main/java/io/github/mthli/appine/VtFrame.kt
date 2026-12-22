package io.github.mthli.appine

import android.graphics.Rect
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.min

/**
 * A frame from [VtNative.frame] (the android/vtrender map), read in place: its header, its image
 * placements and its rows, in the format `hosts/android/src/vt.c` documents and writes (the two
 * change together). Valid until the next frame is taken.
 */
@JvmInline
internal value class VtFrame(private val b: ByteBuffer) {
    init {
        b.order(ByteOrder.LITTLE_ENDIAN)
    }

    val cols: Int get() = u16(0)
    val rows: Int get() = u16(2)

    /** Whether rows changed: [DIRTY_NONE], 1 for some, [DIRTY_FULL] for every one. */
    val dirty: Int get() = b.get(4).toInt()
    val cursorShown: Boolean get() = b.get(5).toInt() != 0

    /** `GhosttyCursorStyle`, or vt.c's lock ([VtNative.CURSOR_LOCK]). */
    val cursorStyle: Int get() = b.get(6).toInt()
    val cursorBlinking: Boolean get() = b.get(7).toInt() != 0
    val cursorX: Int get() = u16(8)
    val cursorY: Int get() = u16(10)
    val defaultFg: Int get() = b.getInt(12)
    val defaultBg: Int get() = b.getInt(16)

    /** 0 when the program did not set one (OSC 12). */
    val cursorColor: Int get() = b.getInt(20)

    /** The rows that follow ([takeRows]). */
    val rowCount: Int get() = u16(24)

    /** The viewport shows the active area (it is not scrolled back). */
    val atBottom: Boolean get() = b.get(26).toInt() != 0
    private val flags: Int get() = b.get(27).toInt()
    val mouseTracking: Boolean get() = flags and FLAG_MOUSE != 0
    val altScreen: Boolean get() = flags and FLAG_ALT_SCREEN != 0
    val altScroll: Boolean get() = flags and FLAG_ALT_SCROLL != 0
    /** Synchronized output hold skipped rows/images/cursor due to mismatched render dimensions. */
    val skipRows: Boolean get() = flags and FLAG_SKIP_ROWS != 0
    val selection: Boolean get() = flags and FLAG_SELECTION != 0
    val rectangle: Boolean get() = flags and FLAG_RECTANGLE != 0

    /** The search has not caught up with the terminal yet: draw again to go on. */
    val searchPending: Boolean get() = flags and FLAG_SEARCH_PENDING != 0

    /** Output after resize has not settled at parser ground, or synchronized output is held. */
    val outputPending: Boolean get() = flags and FLAG_OUTPUT_PENDING != 0

    // The selection's first and last cell in the viewport, -1 when outside it
    val selStartX: Int get() = coordinate(28)
    val selStartY: Int get() = coordinate(30)
    val selEndX: Int get() = coordinate(32)
    val selEndY: Int get() = coordinate(34)

    // The scrollable area in rows, the viewport's first row in it and the rows it shows
    val scrollTotal: Int get() = b.getInt(36)
    val scrollOffset: Int get() = b.getInt(40)
    val scrollLen: Int get() = b.getInt(44)

    /** The search's matches so far, and the selected one's place from the newest (0 for none). */
    val searchTotal: Int get() = b.getInt(48)
    val searchSelected: Int get() = b.getInt(52)
    val imageCount: Int get() = u16(56)

    /** The row after the viewport comes too (it is scrolled back). */
    val overscan: Boolean get() = b.get(58).toInt() != 0

    /** The mouse pointer's shape the program asked for (OSC 22, a `GhosttyMouseShape`). */
    val pointerShape: Int get() = b.get(59).toInt()

    /** When to draw again for an animated image's next frame, 0 when none plays. */
    val animationMs: Int get() = b.getInt(60)

    /** Reads image placement [k] into [p]. */
    fun placement(k: Int, p: VtImages.Placement) {
        val o = HEADER_BYTES + k * IMAGE_BYTES
        p.id = b.getInt(o)
        p.layer = b.get(o + 4).toInt()
        p.generation = b.getLong(o + 8)
        rect(p.dst, b.getInt(o + 16), b.getInt(o + 20), b.getInt(o + 24), b.getInt(o + 28))
        rect(p.src, b.getInt(o + 32), b.getInt(o + 36), b.getInt(o + 40), b.getInt(o + 44))
        p.imageWidth = b.getInt(o + 48)
        p.imageHeight = b.getInt(o + 52)
    }

    /**
     * Sets [r] to [w] × [h] pixels at ([x], [y]), the sizes read as unsigned (vt.c's u32) and the
     * far edges kept within an Int.
     */
    private fun rect(r: Rect, x: Int, y: Int, w: Int, h: Int) {
        val right = min(x + (w.toLong() and 0xffffffffL), Int.MAX_VALUE.toLong())
        val bottom = min(y + (h.toLong() and 0xffffffffL), Int.MAX_VALUE.toLong())
        r.set(x, y, right.toInt(), bottom.toInt())
    }

    /**
     * Copies the rows the frame brings into [screen]'s cells, up to the overscan row after the
     * viewport (y == rows), and calls [painted] with each one's y once copied.
     */
    fun takeRows(screen: VtScreen, painted: (Int) -> Unit) {
        val count = rowCount
        if (count == 0) return
        val startByte = HEADER_BYTES + imageCount * IMAGE_BYTES
        val wordCount = (b.limit() - startByte) ushr 2
        if (wordCount < ROW_HEADER_INTS) return
        val words = screen.rowBuffer(wordCount)
        val savedPos = b.position()
        b.position(startByte)
        b.asIntBuffer().get(words, 0, wordCount)
        b.position(savedPos)

        val cols = screen.cols
        val maxRow = screen.rows
        val cp = screen.cp
        val fg = screen.fg
        val bg = screen.bg
        val attrs = screen.attrs
        val clusters = screen.clusters
        val selFrom = screen.selFrom
        val selTo = screen.selTo
        val rowHasMarks = screen.rowHasMarks

        var pos = 0
        repeat(count) {
            val w0 = words[pos]
            val y = w0 and 0xffff
            val n = w0 ushr 16
            val extra = words[pos + 1]
            val w2 = words[pos + 2]
            val from = decodeCoordinate(w2 and 0xffff)
            val to = decodeCoordinate(w2 ushr 16)
            pos += ROW_HEADER_INTS
            var e = pos + n * CELL_INTS
            if (y <= maxRow) {
                selFrom[y] = if (to >= 0) from else -1
                selTo[y] = to
                val base = y * cols
                val copyCols = min(n, cols)
                var rowAttrsOr = 0
                var o = pos
                for (x in 0 until copyCols) {
                    val i = base + x
                    val codepoint = words[o]
                    cp[i] = codepoint
                    fg[i] = words[o + 1]
                    bg[i] = words[o + 2]
                    val w3 = words[o + 3]
                    val attr = w3 and 0xffff
                    attrs[i] = attr
                    rowAttrsOr = rowAttrsOr or attr
                    val more = w3 ushr 16
                    clusters[i] = if (more == 0) {
                        null
                    } else {
                        StringBuilder().apply {
                            appendCodePoint(codepoint)
                            repeat(more) {
                                appendCodePoint(words[e++])
                            }
                        }.toString()
                    }
                    o += CELL_INTS
                }
                for (x in copyCols until cols) {
                    val i = base + x
                    cp[i] = 0
                    fg[i] = 0
                    bg[i] = 0
                    attrs[i] = 0
                    clusters[i] = null
                }
                rowHasMarks[y] = (rowAttrsOr and MARK_MASK) != 0
                painted(y)
            }
            pos += n * CELL_INTS + extra
        }
    }

    private fun u16(at: Int): Int = b.getShort(at).toInt() and 0xffff

    /** A u16 coordinate, -1 for 0xffff (none). */
    private fun coordinate(at: Int): Int = decodeCoordinate(u16(at))

    private fun decodeCoordinate(raw: Int): Int = if (raw == 0xffff) -1 else raw

    companion object {
        const val DIRTY_NONE = 0
        const val DIRTY_FULL = 2

        private const val HEADER_BYTES = 64
        private const val IMAGE_BYTES = 56
        private const val ROW_HEADER_INTS = 3
        private const val CELL_INTS = 4
        private const val MARK_MASK = 3 shl 14
        private const val FLAG_MOUSE = 1
        private const val FLAG_ALT_SCREEN = 1 shl 1
        private const val FLAG_ALT_SCROLL = 1 shl 2
        private const val FLAG_SKIP_ROWS = 1 shl 3
        private const val FLAG_SELECTION = 1 shl 4
        private const val FLAG_RECTANGLE = 1 shl 5
        private const val FLAG_SEARCH_PENDING = 1 shl 6
        private const val FLAG_OUTPUT_PENDING = 1 shl 7
    }
}
