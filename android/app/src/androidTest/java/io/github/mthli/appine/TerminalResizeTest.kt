package io.github.mthli.appine

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.RenderNode
import android.os.SystemClock
import android.view.ContextThemeWrapper
import androidx.core.graphics.createBitmap
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.lang.reflect.Proxy

/** Real frames and view pixels with controlled output chunks, without a shell or IME timing. */
@RunWith(AndroidJUnit4::class)
class TerminalResizeTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()

    private class Host : VtView.Host {
        var backgroundColor = Color.BLACK
            private set
        override fun onBackgroundColor(color: Int) { backgroundColor = color }
        override fun onInput(data: ByteArray) {}
        override fun onGrid(cols: Int, rows: Int, cellWidth: Int, cellHeight: Int) {}
        override fun onZoom(fontPx: Int) {}
        override val ctrl = false
        override val alt = false
        override val shift = false
        override fun modifiersUsed() {}
        override fun onLink(uri: String) {}
        override fun onSearchCount(total: Int, selected: Int) {}
    }

    private class Fixture(val view: VtView, val tab: Long, val host: Host) {
        private val bitmaps = mutableListOf<Bitmap>()
        val renderer: VtRenderer = VtView::class.java.getDeclaredField("renderer")
            .apply { isAccessible = true }.get(view) as VtRenderer
        fun draw(): Bitmap = createBitmap(view.width, view.height).also {
            bitmaps.add(it)
            view.draw(Canvas(it))
        }
        fun drawHardware() {
            val frameNode = RenderNode("test-frame").apply {
                setPosition(0, 0, view.width, view.height)
            }
            val rc = frameNode.beginRecording()
            try {
                view.draw(rc)
            } finally {
                frameNode.endRecording()
            }
            frameNode.discardDisplayList()
        }
        @Suppress("UNCHECKED_CAST")
        fun rowNodes(): Array<RenderNode> = VtRenderer::class.java.getDeclaredField("rowNodes")
            .apply { isAccessible = true }.get(renderer) as Array<RenderNode>
        fun previewMatches(before: Bitmap): Boolean {
            val cropped = Bitmap.createBitmap(before, 0, 0, view.width, view.height)
            return try { cropped.sameAs(draw()) } finally { cropped.recycle() }
        }
        fun feed(text: String) = VtNative.print(tab, text.toByteArray())
        fun pending() = VtFrame(checkNotNull(VtNative.frame(tab, true))).outputPending
        fun close() { bitmaps.forEach(Bitmap::recycle) }
    }

    private fun withView(test: Fixture.() -> Unit) {
        val context = instrumentation.targetContext
        val root = File(context.cacheDir, "terminal-resize-${System.nanoTime()}").apply { mkdirs() }
        val tar = File(root, "rootfs.tgz")
        context.assets.open("rootfs.tgz").use { input -> tar.outputStream().use(input::copyTo) }
        val store = File(root, "store")
        Native.importRootfs(store.path, tar.path)
        val machine = Native.start(store.path, 1, false)
        val console = Native.openConsole(machine, 24, 80)
        val tab = VtNative.create(machine, console, 80, 24, 8, 16)
        try {
            instrumentation.runOnMainSync {
                val events = Proxy.newProxyInstance(
                    VtSession.Events::class.java.classLoader, arrayOf(VtSession.Events::class.java),
                ) { _, _, _ -> null } as VtSession.Events
                val session = VtSession(1, ConsolePty(machine, "", "root"), machine, events)
                // Supply the native terminal without starting the session's shell threads.
                VtSession::class.java.getDeclaredField("tab").apply { isAccessible = true }.setLong(session, tab)
                val host = Host()
                val view = VtView(ContextThemeWrapper(context, R.style.Theme_Appine_Terminal), host)
                view.attach(session)
                view.layout(0, 0, 480, 800)
                val fixture = Fixture(view, tab, host)
                try {
                    fixture.feed("\u001b[?25l" + (0..99).joinToString("\r\n") { "old row $it" })
                    fixture.test()
                } finally {
                    view.attach(null)
                    fixture.close()
                }
            }
        } finally {
            VtNative.destroy(tab)
            Native.closeConsole(machine, console)
            Native.stop(machine)
            root.deleteRecursively()
        }
    }

    @Test fun queuedFullFrameStillPreservesPaintedContent() = withView {
        val before = draw()
        VtView::class.java.getDeclaredField("full").apply { isAccessible = true }.setBoolean(view, true)
        view.layout(0, 0, 480, 400)
        assertTrue("A full-frame request must not discard the painted preview", previewMatches(before))
    }

    @Test fun subrowShrinkKeepsThePreview() = withView {
        val before = draw()
        val h = renderer.cellHeight * 8 + 2
        view.layout(0, 0, 480, h)
        assertTrue(previewMatches(before))
        view.layout(0, 0, 480, h - 1)
        assertTrue("A second layout within the same row must keep the preview", previewMatches(before))
    }

    @Test fun backgroundChangeRepaintsTheMarginOnTheFirstFrame() = withView {
        val renderer = VtView::class.java.getDeclaredField("renderer").apply { isAccessible = true }.get(view) as VtRenderer
        view.layout(0, 0, 480, renderer.cellHeight * 8 + 2)
        draw()
        feed("\u001b]11;#123456\u0007")
        val color = Color.rgb(0x12, 0x34, 0x56)
        assertEquals("The margin must use the newly accepted background", color, draw().getPixel(0, view.height - 1))
        assertEquals(color, host.backgroundColor)
        feed("\u001b]11;#000000\u0007")
        assertEquals(Color.BLACK, draw().getPixel(0, view.height - 1))
        assertEquals(Color.BLACK, host.backgroundColor)
    }

    @Test fun pendingResizeFramesKeepTheDisplayedBackground() = withView {
        val before = draw()
        view.layout(0, 0, 480, 400)
        // Keep the parser away from ground after changing the color, until the redraw is ready.
        feed("\u001b]11;#123456\u0007\u001b[?20")
        assertTrue(previewMatches(before))
        assertEquals("An undisplayed frame must not recolor the controls", Color.BLACK, host.backgroundColor)
        feed("26l")
        SystemClock.sleep(40)
        draw()
        assertEquals(Color.rgb(0x12, 0x34, 0x56), host.backgroundColor)
    }

    @Test fun splitSynchronizedOutputStaysPending() = withView {
        VtNative.resize(tab, 40, 12, 8, 16)
        feed("\u001b[?20")
        assertTrue("An unfinished sync prefix is not a redraw", pending())
        SystemClock.sleep(40)
        assertTrue("Quiet output inside a control sequence is still incomplete", pending())
        feed("26h\u001b[Hnew")
        assertTrue(pending())
        feed("\u001b[?2026l")
        SystemClock.sleep(40)
        assertFalse(pending())
    }

    @Test fun ordinaryOutputWaitsForTheBurstToSettle() = withView {
        VtNative.resize(tab, 40, 12, 8, 16)
        feed("\u001b[?25l")
        assertTrue("A cursor update can precede the actual redraw", pending())
        feed("\u001b[Hnew content")
        assertTrue(pending())
        SystemClock.sleep(40)
        assertFalse(pending())
    }

    @Test fun silentProgramDoesNotKeepThePreviewForever() = withView {
        val before = draw()
        view.layout(0, 0, 480, 400)
        assertTrue(previewMatches(before))
        SystemClock.sleep(250)
        assertFalse("The timeout must reveal the resized terminal without output", previewMatches(before))
    }

    @Test fun completedRedrawReplacesAllPreviewRows() = withView {
        val before = draw()
        view.layout(0, 0, 480, 400)
        feed("\u001b[?2026h\u001b[H\u001b[2Jnew frame")
        assertTrue(previewMatches(before))
        feed("\u001b[?2026l")
        SystemClock.sleep(40)
        assertFalse("Completed output must replace the preview before the timeout", previewMatches(before))
        val accepted = draw()
        view.onStarted()
        assertTrue("Accepted pixels must match a fresh full frame", accepted.sameAs(draw()))
    }

    @Test fun detachingDropsThePreview() = withView {
        val before = draw()
        view.layout(0, 0, 480, 400)
        assertTrue(previewMatches(before))
        view.attach(null)
        assertFalse("A detached session must not keep its resize preview", previewMatches(before))
    }

    @Test fun hardwareRecordingPopulatesAndRecoversAfterDiscard() = withView {
        drawHardware()
        val nodes = rowNodes()
        assertTrue(nodes.isNotEmpty())
        for (y in 0 until nodes.size - 1) {
            assertTrue("Viewport row $y should hold a recorded display list", nodes[y].hasDisplayList())
        }
        renderer.discardDisplayLists()
        for (y in 0 until nodes.size - 1) {
            assertFalse("Discarded row $y must drop its display list", nodes[y].hasDisplayList())
        }
        drawHardware()
        for (y in 0 until nodes.size - 1) {
            assertTrue("Discarded row $y must re-record on the next hardware draw", nodes[y].hasDisplayList())
        }
    }
}
