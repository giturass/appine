package io.github.mthli.appine

import android.graphics.Paint
import android.graphics.Rect
import android.graphics.Typeface
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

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
            val samples = listOf("水", "汉", "漢", "あ", "ア", "한", "글")
            for (px in listOf(12f, 24f, 48f)) {
                renderer.setFont(px)
                for (style in listOf("Regular", "Bold", "Italic", "BoldItalic")) {
                    val paint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.SUBPIXEL_TEXT_FLAG).apply {
                        typeface = Typeface.Builder(context.assets, "fonts/IosevkaTerm-$style.ttf").build()
                        textSize = renderer.cellWidth * 2f
                        fontFeatureSettings = "'calt' 0, 'liga' 0"
                    }
                    for (ascii in listOf("M", "i", "W", "0")) {
                        assertEquals("$style $px $ascii", renderer.cellWidth.toFloat(), paint.measureText(ascii), 0.05f)
                    }
                    for (text in samples) {
                        assertTrue("Missing $style CJK fallback for $text", paint.hasGlyph(text))
                        assertEquals(
                            "$style $px $text", renderer.cellWidth * 2f, paint.measureText(text),
                            maxOf(0.5f, paint.textSize * 0.02f),
                        )
                        paint.getTextBounds(text, 0, text.length, bounds)
                        assertTrue("$style $px $text clips above the row", bounds.top + renderer.baseline >= 0)
                        assertTrue("$style $px $text clips below the row", bounds.bottom + renderer.baseline <= renderer.cellHeight)
                    }
                }
            }
        }
    }
}
