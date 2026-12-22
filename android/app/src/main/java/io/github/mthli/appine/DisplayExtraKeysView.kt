package io.github.mthli.appine

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.widget.AppCompatTextView
import androidx.core.graphics.drawable.toDrawable
import kotlin.math.max

/**
 * Compact single-row GUI extra-keys bar anchored above the soft keyboard in [DisplayActivity]:
 * `ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`, `←`, `↓`, `↑`, `→`.
 *
 * Follows [ExtraKeysView]'s one-shot and long-press lock modifier semantics and indicator drawing
 * while sending Linux evdev keycodes and XKB modifier bitmasks to Wayland clients.
 */
@SuppressLint("ViewConstructor") // Created only in code, never in layout files
internal class DisplayExtraKeysView(
    context: Context,
    private val target: Target,
) : FrameLayout(context) {

    interface Target {
        /** A non-modifier key (Esc, Tab, arrows) identified by its Linux evdev scancode. */
        fun key(linuxKeycode: Int)

        /** Called when modifier state changes so the compositor can keep XKB mods synchronized. */
        fun modifiersChanged(modsMask: Int) {}

        /** Short notification shown when a modifier is locked via long press. */
        fun notice(text: String)
    }

    private class Modifier(val bit: Int) {
        var on = false
        var locked = false
        lateinit var view: TextView
    }

    private class Key(
        val label: String,
        val repeats: Boolean = false,
        val modifier: Modifier? = null,
        val send: () -> Unit = {},
    )

    private val ctrlMod = Modifier(DisplayKeys.MOD_CTRL)
    private val altMod = Modifier(DisplayKeys.MOD_ALT)
    private val superMod = Modifier(DisplayKeys.MOD_SUPER)
    private val modifiers = arrayOf(ctrlMod, altMod, superMod)

    private val keys = listOf(
        Key("ESC") { target.key(DisplayKeys.KEY_ESC) },
        Key("TAB") { target.key(DisplayKeys.KEY_TAB) },
        Key("CTRL", modifier = ctrlMod),
        Key("ALT", modifier = altMod),
        Key("SUPER", modifier = superMod),
        Key("←", repeats = true) { target.key(DisplayKeys.KEY_LEFT) },
        Key("↓", repeats = true) { target.key(DisplayKeys.KEY_DOWN) },
        Key("↑", repeats = true) { target.key(DisplayKeys.KEY_UP) },
        Key("→", repeats = true) { target.key(DisplayKeys.KEY_RIGHT) },
    )

    private val keyViews = ArrayList<TextView>(keys.size)
    private val activePresses = mutableSetOf<Press>()
    private val indicatorPaint = ExtraKeysView.indicatorPaint(ACTIVE_COLOR)
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    private val longPressMs = ViewConfiguration.getLongPressTimeout().toLong()

    private val row = object : LinearLayout(context) {
        override fun dispatchDraw(canvas: Canvas) {
            super.dispatchDraw(canvas)
            for (m in modifiers) {
                if (m.locked) {
                    ExtraKeysView.drawIndicator(canvas, this, m.view, indicatorPaint)
                }
            }
        }
    }.apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }

    private val scroll = object : HorizontalScrollView(context) {
        override fun onInterceptTouchEvent(ev: MotionEvent): Boolean =
            canScrollHorizontally() && super.onInterceptTouchEvent(ev)

        private fun canScrollHorizontally(): Boolean =
            row.width > width - paddingLeft - paddingRight
    }.apply {
        isHorizontalScrollBarEnabled = false
        overScrollMode = OVER_SCROLL_NEVER
        addView(row, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT))
    }

    private var cellWidth = 0

    init {
        setBackgroundColor(BAR_BG)
        val divider = View(context).apply { setBackgroundColor(DIVIDER_COLOR) }
        addView(
            scroll,
            LayoutParams(LayoutParams.MATCH_PARENT, dp(ROW_HEIGHT_DP)),
        )
        addView(
            divider,
            LayoutParams(LayoutParams.MATCH_PARENT, line()),
        )

        for (key in keys) {
            val tv = object : AppCompatTextView(context) {
                override fun performClick(): Boolean {
                    super.performClick()
                    if (key.modifier != null) {
                        toggleModifier(key.modifier)
                    } else {
                        key.send()
                    }
                    return true
                }
            }.apply {
                text = key.label
                gravity = Gravity.CENTER
                isSingleLine = true
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, LABEL_DP)
                setTextColor(IDLE_COLOR)
                contentDescription = key.label
                if (key.modifier != null) {
                    setOnLongClickListener {
                        lockModifier(key.modifier)
                        true
                    }
                }
            }
            key.modifier?.view = tv
            val press = Press(tv, key)
            @SuppressLint("ClickableViewAccessibility")
            tv.setOnTouchListener(press)
            keyViews.add(tv)
            row.addView(tv, LinearLayout.LayoutParams(dp(MIN_COLUMN_DP), LayoutParams.MATCH_PARENT))
        }
    }

    val ctrl: Boolean get() = ctrlMod.on
    val alt: Boolean get() = altMod.on
    val superKey: Boolean get() = superMod.on

    /** Combined XKB depressed modifier bitmask of currently active (one-shot or locked) keys. */
    fun modsMask(): Int {
        var mask = 0
        for (m in modifiers) {
            if (m.on) mask = mask or m.bit
        }
        return mask
    }

    /** Clears one-shot modifiers after a key or committed text consumed them; locked ones stay on. */
    fun modifiersUsed() {
        var changed = false
        for (m in modifiers) {
            if (m.on && !m.locked) {
                m.on = false
                changed = true
            }
        }
        if (changed) {
            refresh()
            target.modifiersChanged(modsMask())
        }
    }

    /** Clears all active and locked modifiers (e.g., on lockscreen or activity teardown). */
    fun clearAll() {
        cancelPresses()
        var changed = false
        for (m in modifiers) {
            if (m.on || m.locked) {
                m.on = false
                m.locked = false
                changed = true
            }
        }
        if (changed) {
            refresh()
            target.modifiersChanged(0)
        }
    }

    fun cancelPresses() {
        for (p in activePresses.toList()) p.cancel()
        activePresses.clear()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val availWidth = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
        val minW = dp(MIN_COLUMN_DP)
        val colW = if (availWidth > 0) max(minW, availWidth / keys.size) else minW
        val extra = if (colW * keys.size <= availWidth) max(0, availWidth - colW * keys.size) else 0
        var changed = false
        if (colW != cellWidth) {
            cellWidth = colW
            for (i in 0 until keyViews.lastIndex) {
                val lp = keyViews[i].layoutParams as LinearLayout.LayoutParams
                if (lp.width != colW) {
                    lp.width = colW
                    keyViews[i].layoutParams = lp
                    changed = true
                }
            }
        }
        val last = keyViews.last()
        val lastLp = last.layoutParams as LinearLayout.LayoutParams
        val lastWidth = colW + extra
        if (lastLp.width != lastWidth) {
            lastLp.width = lastWidth
            last.layoutParams = lastLp
            changed = true
        }
        if (changed) {
            row.requestLayout()
        }
        super.onMeasure(
            widthMeasureSpec,
            MeasureSpec.makeMeasureSpec(dp(ROW_HEIGHT_DP), MeasureSpec.EXACTLY),
        )
    }

    override fun onDetachedFromWindow() {
        cancelPresses()
        super.onDetachedFromWindow()
    }

    private fun toggleModifier(m: Modifier) {
        if (m.locked) {
            m.on = false
            m.locked = false
        } else {
            m.on = !m.on
        }
        refresh()
        target.modifiersChanged(modsMask())
    }

    private fun lockModifier(m: Modifier) {
        if (m.locked) {
            m.on = false
            m.locked = false
        } else {
            m.on = true
            m.locked = true
            target.notice(context.getString(R.string.modifier_locked, m.view.text))
        }
        refresh()
        target.modifiersChanged(modsMask())
    }

    private fun refresh() {
        for (m in modifiers) {
            m.view.setTextColor(if (m.on) ACTIVE_COLOR else IDLE_COLOR)
        }
        row.invalidate()
    }

    private inner class Press(
        private val view: TextView,
        private val key: Key,
    ) : OnTouchListener {
        private var tracking = false
        private var acted = false
        private var repeating = false

        private val repeat = object : Runnable {
            override fun run() {
                if (!tracking) return
                key.send()
                view.postDelayed(this, REPEAT_MS)
            }
        }

        private val hold = Runnable {
            if (!tracking) return@Runnable
            view.parent?.requestDisallowInterceptTouchEvent(true)
            if (key.modifier != null) {
                acted = true
                view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
                lockModifier(key.modifier)
            } else if (key.repeats) {
                acted = true
                repeating = true
                key.send()
                view.postDelayed(repeat, REPEAT_MS)
            }
        }

        @SuppressLint("ClickableViewAccessibility")
        override fun onTouch(v: View, event: MotionEvent): Boolean {
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    tracking = true
                    acted = false
                    repeating = false
                    activePresses.add(this)
                    shade(true)
                    if (key.modifier != null || key.repeats) {
                        view.postDelayed(hold, longPressMs)
                    }
                    return true
                }
                MotionEvent.ACTION_MOVE -> {
                    if (!tracking) return false
                    if (!inside(event.x, event.y)) {
                        cancel()
                    }
                    return true
                }
                MotionEvent.ACTION_UP -> {
                    if (!tracking) return false
                    val fireTap = !acted && !repeating
                    cancel()
                    if (fireTap) {
                        view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                        view.performClick()
                    }
                    return true
                }
                MotionEvent.ACTION_CANCEL -> {
                    cancel()
                    return true
                }
            }
            return false
        }

        fun cancel() {
            tracking = false
            repeating = false
            view.removeCallbacks(hold)
            view.removeCallbacks(repeat)
            activePresses.remove(this)
            shade(false)
        }

        private fun inside(x: Float, y: Float): Boolean =
            x >= -slop && x < view.width + slop && y >= -slop && y < view.height + slop

        private fun shade(pressed: Boolean) {
            view.background = if (pressed) PRESSED_BG.toDrawable() else null
        }
    }

    companion object {
        private const val ROW_HEIGHT_DP = 36
        private const val MIN_COLUMN_DP = 40
        private const val LABEL_DP = 12f
        private const val REPEAT_MS = 80L
        private const val BAR_BG = 0xEE18181D.toInt()
        private const val DIVIDER_COLOR = 0x33FFFFFF
        private const val IDLE_COLOR = 0xFFD0D4DC.toInt()
        private const val ACTIVE_COLOR = 0xFF7CB7FF.toInt()
        private const val PRESSED_BG = 0x33FFFFFF
    }
}
