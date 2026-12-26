package io.github.mthli.appine

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.Typeface
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Checks bundled font metrics against Android's real CJK fallback, without starting the kernel. */
@RunWith(AndroidJUnit4::class)
class VtFontTest {
    @Test
    fun cjkUsesTwoCellsAtNaturalSizeAcrossFontSizesAndStyles() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        instrumentation.runOnMainSync {
            val context = instrumentation.targetContext
            val renderer = VtRenderer(context, VtScreen(), VtImages())
            val bounds = Rect()
            val naturalBounds = Rect()
            val samples = listOf("水", "汉", "漢", "あ", "ア", "한", "글")
            val latin = paints(renderer, "paints")
            val fallback = paints(renderer, "fallbackPaints")
            for (px in listOf(12f, 13f, 24f, 25f, 48f, 49f)) {
                renderer.setFont(px)
                for (style in 0..3) {
                    val paint = fallback[style]
                    val natural = naturalPaint(context, style, renderer.cellWidth * 2f)
                    assertEquals("$style $px fallback scale", 1f, paint.textScaleX, 0f)
                    assertEquals("$style $px shared size", natural.textSize, latin[style].textSize, 0f)
                    for (ascii in listOf("M", "i", "W", "0")) {
                        assertEquals("$style $px $ascii", renderer.cellWidth.toFloat(), latin[style].measureText(ascii), 0.05f)
                    }
                    for (text in samples) {
                        assertTrue("Missing $style CJK fallback for $text", paint.hasGlyph(text))
                        assertEquals(
                            "$style $px $text", renderer.cellWidth * 2f, paint.measureText(text),
                            maxOf(0.5f, paint.textSize * 0.02f),
                        )
                        assertEquals("$style $px $text natural advance", natural.measureText(text), paint.measureText(text), 0.05f)
                        paint.getTextBounds(text, 0, text.length, bounds)
                        natural.getTextBounds(text, 0, text.length, naturalBounds)
                        assertEquals("$style $px $text natural ink", naturalBounds, bounds)
                        assertTrue("$style $px $text clips above the row", bounds.top + renderer.baseline >= 0)
                        assertTrue("$style $px $text clips below the row", bounds.bottom + renderer.baseline <= renderer.cellHeight)
                    }
                    for (text in listOf("ｶ", "ﾝ", "\uFFA1", "\uFFE9")) {
                        assertTrue("Missing $style halfwidth fallback for $text", paint.hasGlyph(text))
                        assertEquals("$style $px $text natural advance", natural.measureText(text), paint.measureText(text), 0.05f)
                        assertTrue("$style $px $text exceeds one cell", paint.measureText(text) <= renderer.cellWidth + 0.5f)
                    }
                }
                val mixed = "M水한ｶW"
                assertEquals("$px mixed preedit", naturalPaint(context, 0, renderer.cellWidth * 2f).measureText(mixed), renderer.advance(mixed), 0.05f)
            }
        }
    }

    @Test
    fun mixedRowsAndBlockCursorKeepFallbackInkAtNaturalSize() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        instrumentation.runOnMainSync {
            val context = instrumentation.targetContext
            val screen = VtScreen()
            val renderer = VtRenderer(context, screen, VtImages())
            for (px in listOf(13f, 24f, 49f)) {
                renderer.setFont(px)
                renderer.resize(4, 1)
                for (style in 0..3) {
                    val natural = naturalPaint(context, style, renderer.cellWidth * 2f)
                    val latin = Paint(natural).apply { textScaleX = renderer.cellWidth / measureText("M") }
                    for (text in listOf("水", "ア", "한", "ｶ", "ﾝ", "\uFFE9")) {
                        natural.color = Color.WHITE
                        val span = if (text[0].code < 0xFF61) 2 else 1
                        val cp = intArrayOf('M'.code, text[0].code, if (span == 2) 0 else 'W'.code, if (span == 2) 'W'.code else 0)
                        val attrs = intArrayOf(style, style or (if (span == 2) VtRenderer.WIDE shl 12 else 0), if (span == 2) 2 shl 12 else style, style)
                        renderer.takeRows(rowFrame(cp, attrs))
                        val actual = bitmap(renderer)
                        val expected = bitmap(renderer)
                        try {
                            renderer.drawGrid(Canvas(actual), 0)
                            val canvas = Canvas(expected)
                            canvas.drawText("M", 0f, renderer.baseline.toFloat(), latin)
                            val left = renderer.cellWidth + (span * renderer.cellWidth - natural.measureText(text)) / 2f
                            canvas.drawText(text, left, renderer.baseline.toFloat(), natural)
                            canvas.drawText("W", (1 + span) * renderer.cellWidth.toFloat(), renderer.baseline.toFloat(), latin)
                            assertTrue("$style $px $text row ink differs from natural fallback", expected.sameAs(actual))

                            screen.cursorShown = true
                            screen.cursorX = 1
                            screen.cursorStyle = VtNative.CURSOR_BLOCK
                            renderer.drawCursor(Canvas(actual), focused = true, composing = false)
                            val cursor = Paint().apply { color = Color.WHITE }
                            canvas.save()
                            canvas.clipRect(renderer.cellWidth, 0, (1 + span) * renderer.cellWidth, renderer.cellHeight)
                            canvas.drawRect(renderer.cellWidth.toFloat(), 0f, (1 + span) * renderer.cellWidth.toFloat(), renderer.cellHeight.toFloat(), cursor)
                            natural.color = Color.BLACK
                            canvas.drawText(text, left, renderer.baseline.toFloat(), natural)
                            canvas.restore()
                            assertTrue("$style $px $text cursor ink differs from natural fallback", expected.sameAs(actual))
                        } finally {
                            actual.recycle()
                            expected.recycle()
                        }
                    }
                }
            }
        }
    }

    private fun naturalPaint(context: Context, style: Int, size: Float) =
        Paint(Paint.ANTI_ALIAS_FLAG or Paint.SUBPIXEL_TEXT_FLAG).apply {
            val path = if (style and 2 == 0) "fonts/JetBrainsMono.ttf" else "fonts/JetBrainsMono-Italic.ttf"
            val weight = if (style and 1 == 0) 400 else 700
            typeface = Typeface.Builder(context.assets, path).setFontVariationSettings("'wght' $weight").build()
            textSize = size
            fontFeatureSettings = "'calt' 0, 'liga' 0"
            color = Color.WHITE
        }

    private fun paints(renderer: VtRenderer, field: String): List<Paint> =
        (VtRenderer::class.java.getDeclaredField(field).apply { isAccessible = true }.get(renderer) as Array<*>)
            .map { it as Paint }

    private fun bitmap(renderer: VtRenderer) =
        Bitmap.createBitmap(4 * renderer.cellWidth, renderer.cellHeight, Bitmap.Config.ARGB_8888).apply { eraseColor(Color.BLACK) }

    private fun rowFrame(cp: IntArray, attrs: IntArray): VtFrame {
        val buffer = ByteBuffer.allocate(64 + 12 + cp.size * 16).order(ByteOrder.LITTLE_ENDIAN)
        buffer.putShort(0, cp.size.toShort())
        buffer.putShort(2, 1)
        buffer.putShort(24, 1)
        buffer.position(64)
        buffer.putInt(cp.size shl 16).putInt(0).putInt(-1)
        for (i in cp.indices) buffer.putInt(cp[i]).putInt(0).putInt(0).putInt(attrs[i])
        return VtFrame(buffer)
    }
}
