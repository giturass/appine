package io.github.mthli.appine

import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class VtRendererTest {
    @Test
    fun concealSkipsTheForegroundForEveryDecorationAndSearchMark() {
        val conceal = 1 shl 5
        for (underline in 0..5) {
            for (strikeAndOverline in 0..3) {
                for (mark in 0..2) {
                    val attrs = (underline shl 8) or (strikeAndOverline shl 6) or (mark shl 14)
                    assertTrue(VtRenderer.drawsForeground(attrs))
                    assertFalse(VtRenderer.drawsForeground(attrs or conceal))
                }
            }
        }
    }

    @Test
    fun glyphWidthCacheCachesPerPaintAndCodepointAndClearsOnFontChange() {
        val cache = GlyphWidthCache(initialCapacity = 16)
        val codepoints = intArrayOf(0x00E9, 0x2500, 0x6C34, 0x1F600, 0x10FFFF)
        var measures = 0

        for (paintIdx in 0..3) {
            for (cp in codepoints) {
                val expected = paintIdx * 100f + (cp and 0xFF)
                val first = cache.getOrPut(paintIdx, cp) {
                    measures++
                    expected
                }
                assertEquals(expected, first, 0f)
            }
        }
        assertEquals(4 * codepoints.size, measures)
        assertEquals(4 * codepoints.size, cache.size)

        // Second pass hits the cache without re-measuring.
        for (paintIdx in 0..3) {
            for (cp in codepoints) {
                val expected = paintIdx * 100f + (cp and 0xFF)
                val cached = cache.getOrPut(paintIdx, cp) {
                    measures++
                    -1f
                }
                assertEquals(expected, cached, 0f)
            }
        }
        assertEquals(4 * codepoints.size, measures)

        // Zero-width glyphs are also cached rather than treated as misses.
        var zeroMeasures = 0
        assertEquals(0f, cache.getOrPut(0, 0x200B) { zeroMeasures++; 0f }, 0f)
        assertEquals(0f, cache.getOrPut(0, 0x200B) { zeroMeasures++; 99f }, 0f)
        assertEquals(1, zeroMeasures)

        // Clearing invalidates all entries on font changes.
        cache.clear()
        assertEquals(0, cache.size)
        val remeasured = cache.getOrPut(2, 0x6C34) {
            measures++
            42.5f
        }
        assertEquals(42.5f, remeasured, 0f)
        assertEquals(4 * codepoints.size + 1, measures)
    }

    @Test
    fun glyphWidthCacheRehashesAndBoundsCapacity() {
        val cache = GlyphWidthCache(initialCapacity = 16)
        for (cp in 0x4E00 until 0x4E00 + 600) {
            val expected = (cp - 0x4E00) * 0.5f + 1f
            assertEquals(expected, cache.getOrPut(cp and 3, cp) { expected }, 0f)
        }
        assertEquals(600, cache.size)
        for (cp in 0x4E00 until 0x4E00 + 600) {
            val expected = (cp - 0x4E00) * 0.5f + 1f
            assertEquals(expected, cache.getOrPut(cp and 3, cp) { -1f }, 0f)
        }

        // Filling past MAX_CAPACITY resets cleanly without unbounded growth.
        val overflowCount = GlyphWidthCache.MAX_CAPACITY + 64
        for (i in 0 until overflowCount) {
            val cp = 0x2000 + i
            assertEquals(i.toFloat(), cache.getOrPut(0, cp) { i.toFloat() }, 0f)
        }
        assertTrue(cache.size < GlyphWidthCache.MAX_CAPACITY)
    }

    @Test
    fun encodeCodepointHandlesBmpAndSupplementarySurrogatePairs() {
        val buf = CharArray(2)
        val bmpSamples = intArrayOf('A'.code, 0x00E9, 0x6C34, 0xFFFF)
        for (cp in bmpSamples) {
            val count = VtRenderer.encodeCodepoint(cp, buf)
            assertEquals(1, count)
            assertEquals(String(Character.toChars(cp)), String(buf, 0, count))
        }

        val supplementarySamples = intArrayOf(0x10000, 0x1F600, 0x10EEEE, 0x10FFFF)
        for (cp in supplementarySamples) {
            val count = VtRenderer.encodeCodepoint(cp, buf)
            assertEquals(2, count)
            assertTrue(Character.isHighSurrogate(buf[0]))
            assertTrue(Character.isLowSurrogate(buf[1]))
            assertEquals(String(Character.toChars(cp)), String(buf, 0, count))
        }
    }

    @Test
    fun markOfSkipsLookupWhenRowUnmarkedAndInheritsOnWideTail() {
        val wide = VtRenderer.WIDE shl 12
        val spacerTail = 2 shl 12
        val match = VtRenderer.MARK_MATCH shl 14
        val selected = VtRenderer.MARK_SELECTED shl 14

        // Row 0 (cols 0..3): [wide+match, tail, narrow+selected, narrow]
        // Row 1 (cols 0..3): [tail (at col 0!), narrow, wide+selected, tail]
        val attrs = intArrayOf(
            wide or match, spacerTail, selected, 0,
            spacerTail, 0, wide or selected, spacerTail,
        )

        // Fast path: unmarked rows always return MARK_NONE.
        for (i in attrs.indices) {
            assertEquals(VtRenderer.MARK_NONE, VtRenderer.markOf(attrs, i, i % 4, rowMarked = false))
        }

        // Marked row 0: wide tail inherits MARK_MATCH from cell 0.
        assertEquals(VtRenderer.MARK_MATCH, VtRenderer.markOf(attrs, 0, 0, rowMarked = true))
        assertEquals(VtRenderer.MARK_MATCH, VtRenderer.markOf(attrs, 1, 1, rowMarked = true))
        assertEquals(VtRenderer.MARK_SELECTED, VtRenderer.markOf(attrs, 2, 2, rowMarked = true))
        assertEquals(VtRenderer.MARK_NONE, VtRenderer.markOf(attrs, 3, 3, rowMarked = true))

        // Marked row 1: tail at col 0 must NOT read attrs[3] from row 0.
        val attrsWithPrevMark = attrs.copyOf().also { it[3] = selected }
        assertEquals(VtRenderer.MARK_NONE, VtRenderer.markOf(attrsWithPrevMark, 4, 0, rowMarked = true))
        assertEquals(VtRenderer.MARK_SELECTED, VtRenderer.markOf(attrsWithPrevMark, 7, 3, rowMarked = true))
    }

    @Test
    fun glyphsKeepNaturalSizeAndOnlyShrinkOverflow() {
        // Narrow characters, CJK fallback, and short emoji clusters are never enlarged.
        for (advance in floatArrayOf(0f, 8f, 16f, 20f, 20.5f)) {
            assertEquals(1f, VtRenderer.computeGlyphScale(advance, w = 20), 0f)
        }
        // Overflow past w + 0.5f shrinks evenly to w / advance.
        assertEquals(20f / 20.51f, VtRenderer.computeGlyphScale(20.51f, w = 20), 1e-6f)
        assertEquals(20f / 25f, VtRenderer.computeGlyphScale(25f, w = 20), 1e-6f)
        assertEquals(10f / 14f, VtRenderer.computeGlyphScale(14f, w = 10), 1e-6f)

        // Batched canvas scale around (0, midY) with x = l / s maps every point identically to
        // per-glyph scale around (l, midY) with x = l.
        val s = 0.8f
        val l = 137.5f
        val dx = 11.25f
        val perGlyphX = l + s * ((l + dx) - l)
        val batchedX = s * (l / s + dx)
        assertEquals(perGlyphX, batchedX, 1e-4f)
    }

    @Test
    fun vtFrameTakeRowsTracksRowHasMarksAcrossUpdates() {
        val screen = VtScreen()
        screen.resize(cols = 4, rows = 2)
        assertFalse(screen.rowHasMarks[0])
        assertFalse(screen.rowHasMarks[1])
        assertFalse(screen.rowHasMarks[2])

        fun buildFrame(rowSpecs: List<Pair<Int, IntArray>>): VtFrame {
            val rowBytes = rowSpecs.sumOf { (_, attrs) -> 12 + attrs.size * 16 }
            val buf = ByteBuffer.allocate(64 + rowBytes).order(ByteOrder.LITTLE_ENDIAN)
            buf.putShort(0, 4) // cols
            buf.putShort(2, 2) // rows
            buf.putShort(24, rowSpecs.size.toShort()) // rowCount
            var pos = 64
            for ((y, rowAttrs) in rowSpecs) {
                buf.putShort(pos, y.toShort())
                buf.putShort(pos + 2, rowAttrs.size.toShort())
                buf.putInt(pos + 4, 0) // extra
                buf.putShort(pos + 8, 0xffff.toShort())
                buf.putShort(pos + 10, 0xffff.toShort())
                pos += 12
                for (a in rowAttrs) {
                    buf.putInt(pos, 'a'.code)
                    buf.putInt(pos + 4, 0)
                    buf.putInt(pos + 8, 0)
                    buf.putShort(pos + 12, a.toShort())
                    buf.putShort(pos + 14, 0)
                    pos += 16
                }
            }
            return VtFrame(buf)
        }

        val matchAttr = VtRenderer.MARK_MATCH shl 14
        val frame1 = buildFrame(
            listOf(
                0 to intArrayOf(0, 0, 0, 0),
                1 to intArrayOf(0, matchAttr, 0, 0),
                2 to intArrayOf(0, 0, 0, 0), // overscan row
            ),
        )
        frame1.takeRows(screen) {}
        assertFalse(screen.rowHasMarks[0])
        assertTrue(screen.rowHasMarks[1])
        assertFalse(screen.rowHasMarks[2])

        // Incremental frame clearing row 1's marks resets rowHasMarks[1].
        val frame2 = buildFrame(listOf(1 to intArrayOf(0, 0, 0, 0)))
        frame2.takeRows(screen) {}
        assertFalse(screen.rowHasMarks[0])
        assertFalse(screen.rowHasMarks[1])
    }

    @Test
    fun rowDisplayStateTracksValidityDirtyOverscanAndDiscard() {
        val state = RowDisplayState()
        state.resize(rows = 3)

        // Fresh grid: no row is valid or needs recording yet.
        for (y in 0..3) {
            assertFalse(state.isValid(y))
            assertFalse(state.needsRecord(y, hasDisplayList = false))
            assertFalse(state.needsRecord(y, hasDisplayList = true))
        }
        assertEquals(3, RowDisplayState.visibleRowCount(rows = 3, scrollPx = 0))
        assertEquals(4, RowDisplayState.visibleRowCount(rows = 3, scrollPx = 5))

        // First frame delivers viewport rows 0..2 and overscan row 3.
        for (y in 0..3) state.markDirty(y)
        for (y in 0..3) {
            assertTrue(state.isValid(y))
            assertTrue(state.needsRecord(y, hasDisplayList = true))
        }

        // Hardware draw with scrollPx == 0 records only rows 0..2; overscan row 3 stays dirty.
        for (y in 0 until RowDisplayState.visibleRowCount(3, 0)) state.markRecorded(y)
        for (y in 0..2) {
            assertFalse(state.needsRecord(y, hasDisplayList = true))
            // After RenderNode.discardDisplayList(), hasDisplayList is false -> must re-record.
            assertTrue(state.needsRecord(y, hasDisplayList = false))
        }
        assertTrue(state.needsRecord(3, hasDisplayList = true))

        // Scrolling reveals overscan row 3, which then records and clears dirty.
        state.markRecorded(3)
        assertFalse(state.needsRecord(3, hasDisplayList = true))

        // Incremental frame dirties only row 1; rows 0, 2, 3 remain clean.
        state.markDirty(1)
        assertFalse(state.needsRecord(0, hasDisplayList = true))
        assertTrue(state.needsRecord(1, hasDisplayList = true))
        assertFalse(state.needsRecord(2, hasDisplayList = true))
        assertFalse(state.needsRecord(3, hasDisplayList = true))
        state.markRecorded(1)

        // invalidateAll marks every valid row dirty, while leaving uninitialized rows invalid.
        state.resize(rows = 2)
        state.markRecorded(1) // no-op on EMPTY row
        assertFalse(state.isValid(1))
        state.markDirty(0)
        state.markRecorded(0)
        state.invalidateAll()
        assertTrue(state.needsRecord(0, hasDisplayList = true))
        assertFalse(state.isValid(1))
        assertFalse(state.needsRecord(1, hasDisplayList = false))

        // Out-of-bounds indices are safely ignored.
        state.markDirty(-1)
        state.markDirty(99)
        state.markRecorded(-1)
        state.markRecorded(99)
        assertFalse(state.isValid(-1))
        assertFalse(state.isValid(99))
    }

    @Test
    fun vtFrameTakeRowsBulkUnpacksCellsClustersSelectionAndBounds() {
        val screen = VtScreen()
        screen.resize(cols = 4, rows = 2)

        // Frame 1:
        // - row 0: 3 cells (< cols=4), including a multi-codepoint cluster on cell 1 (`e` + U+0301 + U+1F600)
        //   and explicit selection [1, 3). Cell 3 must be cleared to 0.
        // - row 1: 5 cells (> cols=4) to verify clamping + skipping extra cells without corrupting
        //   subsequent rows.
        // - row 2 (overscan): 2 cells.
        val extraCodepoints = intArrayOf(0x0301, 0x1F600)
        val row0Bytes = 12 + 3 * 16 + extraCodepoints.size * 4
        val row1Bytes = 12 + 5 * 16
        val row2Bytes = 12 + 2 * 16
        val buf = ByteBuffer.allocateDirect(64 + row0Bytes + row1Bytes + row2Bytes)
            .order(ByteOrder.LITTLE_ENDIAN)
        buf.putShort(0, 4) // cols
        buf.putShort(2, 2) // rows
        buf.putShort(24, 3) // rowCount

        var pos = 64
        // Row 0
        buf.putShort(pos, 0)
        buf.putShort(pos + 2, 3)
        buf.putInt(pos + 4, extraCodepoints.size)
        buf.putShort(pos + 8, 1) // selStart
        buf.putShort(pos + 10, 3) // selEnd
        pos += 12
        // cell 0: 'A'
        buf.putInt(pos, 'A'.code)
        buf.putInt(pos + 4, 0x11223344)
        buf.putInt(pos + 8, 0x55667788)
        buf.putShort(pos + 12, 0x0005)
        buf.putShort(pos + 14, 0)
        pos += 16
        // cell 1: 'e' + 2 trailing extra codepoints (stored sequentially after the row's cells)
        buf.putInt(pos, 'e'.code)
        buf.putInt(pos + 4, -0x01000000)
        buf.putInt(pos + 8, 0)
        buf.putShort(pos + 12, 0x4001) // attrs with high bit set (unsigned u16)
        buf.putShort(pos + 14, extraCodepoints.size.toShort())
        pos += 16
        // cell 2: U+00A0
        buf.putInt(pos, 0x00A0)
        buf.putInt(pos + 4, 1)
        buf.putInt(pos + 8, 2)
        buf.putShort(pos + 12, 0)
        buf.putShort(pos + 14, 0)
        pos += 16
        for (cp in extraCodepoints) {
            buf.putInt(pos, cp)
            pos += 4
        }

        // Row 1: 5 cells (> cols=4)
        buf.putShort(pos, 1)
        buf.putShort(pos + 2, 5)
        buf.putInt(pos + 4, 0)
        buf.putShort(pos + 8, 0xffff.toShort())
        buf.putShort(pos + 10, 0xffff.toShort())
        pos += 12
        for (c in 0 until 5) {
            buf.putInt(pos, '0'.code + c)
            buf.putInt(pos + 4, 10 + c)
            buf.putInt(pos + 8, 20 + c)
            buf.putShort(pos + 12, c.toShort())
            buf.putShort(pos + 14, 0)
            pos += 16
        }

        // Row 2 (overscan)
        buf.putShort(pos, 2)
        buf.putShort(pos + 2, 2)
        buf.putInt(pos + 4, 0)
        buf.putShort(pos + 8, 0xffff.toShort())
        buf.putShort(pos + 10, 0xffff.toShort())
        pos += 12
        for (c in 0 until 2) {
            buf.putInt(pos, 'X'.code + c)
            buf.putInt(pos + 4, 30 + c)
            buf.putInt(pos + 8, 40 + c)
            buf.putShort(pos + 12, 0)
            buf.putShort(pos + 14, 0)
            pos += 16
        }

        // Pre-dirty cell 3 on row 0 to verify n < cols clears it.
        screen.cp[3] = 'Z'.code
        screen.fg[3] = 999
        screen.bg[3] = 888
        screen.attrs[3] = 777
        screen.clusters[3] = "stale"

        val painted = mutableListOf<Int>()
        VtFrame(buf).takeRows(screen) { painted.add(it) }

        assertEquals(listOf(0, 1, 2), painted)
        // Row 0 cells
        assertEquals('A'.code, screen.cp[0])
        assertEquals(0x11223344, screen.fg[0])
        assertEquals(0x55667788, screen.bg[0])
        assertEquals(0x0005, screen.attrs[0])
        assertEquals(null, screen.clusters[0])
        assertEquals('e'.code, screen.cp[1])
        assertEquals(0x4001, screen.attrs[1])
        assertEquals("e\u0301\uD83D\uDE00", screen.clusters[1])
        assertEquals(0x00A0, screen.cp[2])
        assertEquals(0, screen.cp[3])
        assertEquals(0, screen.fg[3])
        assertEquals(0, screen.bg[3])
        assertEquals(0, screen.attrs[3])
        assertEquals(null, screen.clusters[3])
        assertEquals(1, screen.selFrom[0])
        assertEquals(3, screen.selTo[0])
        assertTrue(screen.rowHasMarks[0])

        // Row 1 cells (clamped to 4, cell 4 ignored without desyncing row 2)
        for (c in 0 until 4) {
            assertEquals('0'.code + c, screen.cp[4 + c])
            assertEquals(10 + c, screen.fg[4 + c])
            assertEquals(20 + c, screen.bg[4 + c])
            assertEquals(c, screen.attrs[4 + c])
        }
        assertEquals(-1, screen.selFrom[1])
        assertEquals(-1, screen.selTo[1])

        // Row 2 overscan cells
        assertEquals('X'.code, screen.cp[8])
        assertEquals('Y'.code, screen.cp[9])
        assertEquals(0, screen.cp[10])

        // Empty frame (rowCount == 0) is a no-op.
        val emptyBuf = ByteBuffer.allocateDirect(64).order(ByteOrder.LITTLE_ENDIAN)
        emptyBuf.putShort(0, 4)
        emptyBuf.putShort(2, 2)
        emptyBuf.putShort(24, 0)
        painted.clear()
        VtFrame(emptyBuf).takeRows(screen) { painted.add(it) }
        assertTrue(painted.isEmpty())
        assertEquals('A'.code, screen.cp[0])
    }

    @Test
    fun isBlankCodepointMatchesEmptySpaceAndNbspOnly() {
        assertTrue(VtRenderer.isBlankCodepoint(0))
        assertTrue(VtRenderer.isBlankCodepoint(' '.code))
        assertTrue(VtRenderer.isBlankCodepoint(0x00A0))
        assertFalse(VtRenderer.isBlankCodepoint('A'.code))
        assertFalse(VtRenderer.isBlankCodepoint(0x2502)) // │
        assertFalse(VtRenderer.isBlankCodepoint(0x0301)) // combining acute
        assertFalse(VtRenderer.isBlankCodepoint(0x3000)) // ideographic space
    }

    @Test
    fun vtGlyphsEmitLineRectsMatchesUnmergedGeometryAndMergesCollinearArms() {
        data class RectI(val x0: Int, val y0: Int, val x1: Int, val y1: Int)

        fun rasterize(rects: List<RectI>, w: Int, h: Int): BooleanArray {
            val grid = BooleanArray(w * h)
            for (r in rects) {
                for (y in r.y0.coerceAtLeast(0) until r.y1.coerceAtMost(h)) {
                    for (x in r.x0.coerceAtLeast(0) until r.x1.coerceAtMost(w)) {
                        grid[y * w + x] = true
                    }
                }
            }
            return grid
        }

        fun unmergedReference(arms: Int, w: Int, h: Int, light: Int): List<RectI> {
            val up = arms / 1000
            val right = arms / 100 % 10
            val down = arms / 10 % 10
            val left = arms % 10
            val t = maxOf(
                if (up in 1..2) VtGlyphs.armWidth(up, light) else 0,
                if (down in 1..2) VtGlyphs.armWidth(down, light) else 0,
                if (left in 1..2) VtGlyphs.armWidth(left, light) else 0,
                if (right in 1..2) VtGlyphs.armWidth(right, light) else 0,
            )
            val cx = (w - t) / 2
            val cy = (h - t) / 2
            val x1 = (w - 3 * light) / 2
            val x2 = x1 + 2 * light
            val y1 = (h - 3 * light) / 2
            val y2 = y1 + 2 * light
            val midX = w / 2
            val midY = h / 2
            val out = mutableListOf<RectI>()

            if (up in 1..2) {
                val sw = VtGlyphs.armWidth(up, light)
                val lx = (w - sw) / 2
                val end = when {
                    left == 3 && right == 3 -> if (down != 0) cy + t else y1 + light
                    left == 3 || right == 3 -> y2 + light
                    else -> cy + t
                }
                out.add(RectI(lx, 0, lx + sw, end))
            }
            if (down in 1..2) {
                val sw = VtGlyphs.armWidth(down, light)
                val lx = (w - sw) / 2
                val start = when {
                    left == 3 && right == 3 -> if (up != 0) cy else y2
                    left == 3 || right == 3 -> y1
                    else -> cy
                }
                out.add(RectI(lx, start, lx + sw, h))
            }
            if (left in 1..2) {
                val sw = VtGlyphs.armWidth(left, light)
                val ty = (h - sw) / 2
                val end = when {
                    up == 3 && down == 3 -> if (right != 0) cx + t else x1 + light
                    up == 3 || down == 3 -> x2 + light
                    else -> cx + t
                }
                out.add(RectI(0, ty, end, ty + sw))
            }
            if (right in 1..2) {
                val sw = VtGlyphs.armWidth(right, light)
                val ty = (h - sw) / 2
                val start = when {
                    up == 3 && down == 3 -> if (left != 0) cx else x2
                    up == 3 || down == 3 -> x1
                    else -> cx
                }
                out.add(RectI(start, ty, w, ty + sw))
            }
            if (right == 3) {
                out.add(RectI(VtGlyphs.doubleEdge(up, down, x2, x1, 0, w, light, midX, false), y1, w, y1 + light))
                out.add(RectI(VtGlyphs.doubleEdge(down, up, x2, x1, 0, w, light, midX, false), y2, w, y2 + light))
            }
            if (left == 3) {
                out.add(RectI(0, y1, VtGlyphs.doubleEdge(up, down, x1 + light, x2 + light, 0, w, light, midX, true), y1 + light))
                out.add(RectI(0, y2, VtGlyphs.doubleEdge(down, up, x1 + light, x2 + light, 0, w, light, midX, true), y2 + light))
            }
            if (down == 3) {
                out.add(RectI(x1, VtGlyphs.doubleEdge(left, right, y2, y1, 0, h, light, midY, false), x1 + light, h))
                out.add(RectI(x2, VtGlyphs.doubleEdge(right, left, y2, y1, 0, h, light, midY, false), x2 + light, h))
            }
            if (up == 3) {
                out.add(RectI(x1, 0, x1 + light, VtGlyphs.doubleEdge(left, right, y1 + light, y2 + light, 0, h, light, midY, true)))
                out.add(RectI(x2, 0, x2 + light, VtGlyphs.doubleEdge(right, left, y1 + light, y2 + light, 0, h, light, midY, true)))
            }
            return out
        }

        val configs = listOf(
            Triple(18, 36, 2),
            Triple(19, 37, 2),
            Triple(24, 48, 3),
            Triple(27, 55, 4),
        )
        for ((w, h, t) in configs) {
            for (code in 0x2500..0x257F) {
                val arms = VtGlyphs.ARMS[code - 0x2500]
                if (arms == 0) continue
                val actual = mutableListOf<RectI>()
                VtGlyphs.emitLineRects(arms, 0, 0, w, h, t) { l, top, r, b ->
                    actual.add(RectI(l, top, r, b))
                }
                val expected = unmergedReference(arms, w, h, t)
                assertTrue(
                    "Pixel mismatch for U+${code.toString(16)} at ${w}x$h t=$t: actual=$actual expected=$expected",
                    rasterize(actual, w, h).contentEquals(rasterize(expected, w, h)),
                )
                assertTrue(actual.size <= expected.size)
            }
        }

        // Verify collinear single arms collapse to minimum rectangle counts.
        fun countRects(code: Int): Int {
            var count = 0
            VtGlyphs.emitLineRects(VtGlyphs.ARMS[code - 0x2500], 0, 0, 20, 40, 2) { _, _, _, _ ->
                count++
            }
            return count
        }
        assertEquals(1, countRects(0x2500)) // ─
        assertEquals(1, countRects(0x2501)) // ━
        assertEquals(1, countRects(0x2502)) // │
        assertEquals(1, countRects(0x2503)) // ┃
        assertEquals(2, countRects(0x251C)) // ├
        assertEquals(2, countRects(0x253C)) // ┼
        assertEquals(2, countRects(0x2514)) // └
    }
}
