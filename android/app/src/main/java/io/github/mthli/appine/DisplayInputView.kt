package io.github.mthli.appine

import android.annotation.SuppressLint
import android.content.Context
import android.os.LocaleList
import android.os.SystemClock
import android.text.InputType
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import java.util.Locale
import kotlin.math.roundToInt

/**
 * Transparent input capture overlay layered directly above the Wayland `SurfaceView` in
 * [DisplayActivity].
 *
 * Routes:
 * - Touchscreen fingers → [DisplayTouchpad] (default) or direct `wl_touch` when Direct Touch mode
 *   is enabled.
 * - Hardware mice / trackpads (`SOURCE_MOUSE` / `SOURCE_TOUCHPAD` / `TOOL_TYPE_MOUSE`) →
 *   `wl_pointer` hover, buttons, drags, and scroll wheel.
 * - Hardware keyboards (`KeyEvent`) → Linux `evdev` scancodes + XKB modifier state via
 *   [Native.displayKey], combined with any latched [DisplayExtraKeysView] modifiers.
 * - Android soft keyboard & IME (`InputConnection`) → `zwp_text_input_v3` preedit/commit/delete
 *   with automatic `wl_keyboard` ASCII fallback in native code.
 *
 * All input is dropped while [Host.isLocked] is true (Privacy Mode).
 */
@SuppressLint("ViewConstructor") // Created only in code, never in layout files
internal class DisplayInputView(
    context: Context,
    private val host: Host,
) : View(context) {

    interface Host {
        fun machineHandle(): Long
        fun isLocked(): Boolean
        fun isDirectTouch(): Boolean
        fun extraModsMask(): Int
        fun consumeExtraMods()
        fun onUserTouchInteraction()
    }

    private val touchpad = DisplayTouchpad(
        density = resources.displayMetrics.density,
        touchSlopPx = ViewConfiguration.get(context).scaledTouchSlop.toFloat(),
        sink = object : DisplayTouchpad.Sink {
            override fun moveDelta(dxPx: Float, dyPx: Float, timeMs: Int) {
                val m = activeMachine() ?: return
                Native.displayPointerDelta(m, dxPx, dyPx, timeMs)
            }

            override fun button(linuxButton: Int, pressed: Boolean, timeMs: Int) {
                // Allow button releases during resetInput() even when Privacy has just locked.
                val m = (if (!pressed) machineForRelease() else activeMachine()) ?: return
                Native.displayPointerButton(m, linuxButton, pressed, timeMs)
            }

            override fun scroll(dxLogical: Float, dyLogical: Float, timeMs: Int) {
                val m = activeMachine() ?: return
                if (dxLogical != 0f || dyLogical != 0f) {
                    Native.displayPointerAxis(
                        m,
                        dx = dxLogical,
                        dy = dyLogical,
                        discreteX = 0,
                        discreteY = 0,
                        source = DisplayKeys.AXIS_SOURCE_FINGER,
                        timeMs = timeMs,
                    )
                }
            }

            override fun scrollStop(stopX: Boolean, stopY: Boolean, timeMs: Int) {
                // Allow scroll stop during resetInput() even when Privacy has just locked.
                val m = machineForRelease() ?: return
                if (stopX || stopY) {
                    Native.displayPointerAxisStop(
                        m,
                        stopX = stopX,
                        stopY = stopY,
                        source = DisplayKeys.AXIS_SOURCE_FINGER,
                        timeMs = timeMs,
                    )
                }
            }
        },
    )

    private var pressedMouseButtons = 0
    private var activeDirectTouches = 0
    private var composingText = ""
    private var resetting = false

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    private fun activeMachine(): Long? {
        if (host.isLocked()) return null
        val m = host.machineHandle()
        return if (m != 0L) m else null
    }

    private fun machineForRelease(): Long? =
        if (resetting) host.machineHandle().takeIf { it != 0L } else activeMachine()

    private fun clearComposing(m: Long) {
        if (composingText.isNotEmpty()) {
            composingText = ""
            Native.displayImePreedit(m, null, 0, 0)
        }
    }

    /** Cancels in-flight touchpad drags, direct touches, mouse buttons, and preedit state. */
    fun resetInput() {
        val now = SystemClock.uptimeMillis()
        resetting = true
        try {
            touchpad.cancel(now)
        } finally {
            resetting = false
        }
        val m = host.machineHandle()
        if (m != 0L) {
            if (activeDirectTouches > 0) {
                activeDirectTouches = 0
                Native.displayTouch(m, DisplayKeys.TOUCH_CANCEL, 0, 0f, 0f, now.toInt())
            }
            if (pressedMouseButtons != 0) {
                syncMouseButtons(m, 0, now.toInt())
            }
            clearComposing(m)
        } else {
            activeDirectTouches = 0
            pressedMouseButtons = 0
            composingText = ""
        }
    }

    /** Sends a single non-modifier key tap (press + release) combining active extra-key modifiers. */
    fun sendExtraKey(linuxKeycode: Int) {
        val m = activeMachine() ?: return
        val mods = host.extraModsMask()
        val now = SystemClock.uptimeMillis().toInt()
        Native.displayKey(m, linuxKeycode, pressed = true, modsMask = mods, lockedMask = 0, timeMs = now)
        Native.displayKey(m, linuxKeycode, pressed = false, modsMask = mods, lockedMask = 0, timeMs = now)
        if (mods != 0) {
            host.consumeExtraMods()
            Native.displayKey(m, 0, pressed = false, modsMask = host.extraModsMask(), lockedMask = 0, timeMs = now)
        }
    }

    /** Synchronizes latched extra-key modifier bits to the compositor without pressing a key. */
    fun syncExtraModifiers(modsMask: Int) {
        val m = activeMachine() ?: return
        Native.displayKey(
            m,
            linuxKeycode = 0,
            pressed = false,
            modsMask = modsMask,
            lockedMask = 0,
            timeMs = SystemClock.uptimeMillis().toInt(),
        )
    }

    // ---- Touch & hardware pointer handling ----

    private fun isPointerDevice(event: MotionEvent): Boolean {
        if (event.isFromSource(InputDevice.SOURCE_MOUSE) ||
            event.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE) ||
            event.isFromSource(InputDevice.SOURCE_TOUCHPAD)
        ) {
            return true
        }
        return event.pointerCount > 0 && event.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        val m = activeMachine() ?: return true
        if (event.actionMasked == MotionEvent.ACTION_DOWN) {
            if (!hasFocus()) requestFocus()
            host.onUserTouchInteraction()
        }
        if (isPointerDevice(event)) {
            return handleMouseTouch(m, event)
        }
        if (host.isDirectTouch()) {
            return handleDirectTouch(m, event)
        }
        return touchpad.onMotionEvent(event)
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        val m = activeMachine() ?: return true
        if (!isPointerDevice(event)) return super.onGenericMotionEvent(event)
        val timeMs = event.eventTime.toInt()
        when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_ENTER,
            MotionEvent.ACTION_HOVER_MOVE,
            -> {
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                return true
            }
            MotionEvent.ACTION_SCROLL -> {
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                // Android +VSCROLL = wheel up; Wayland +vertical axis = scroll down.
                sendWheelAxes(
                    m,
                    stepsX = event.getAxisValue(MotionEvent.AXIS_HSCROLL),
                    stepsY = -event.getAxisValue(MotionEvent.AXIS_VSCROLL),
                    timeMs = timeMs,
                )
                return true
            }
            MotionEvent.ACTION_BUTTON_PRESS -> {
                if (!hasFocus()) requestFocus()
                host.onUserTouchInteraction()
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                val btnBit = event.actionButton
                val linuxBtn = mapAndroidButton(btnBit)
                if (linuxBtn != 0 && (pressedMouseButtons and btnBit) == 0) {
                    pressedMouseButtons = pressedMouseButtons or btnBit
                    Native.displayPointerButton(m, linuxBtn, pressed = true, timeMs = timeMs)
                }
                return true
            }
            MotionEvent.ACTION_BUTTON_RELEASE -> {
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                val btnBit = event.actionButton
                val linuxBtn = mapAndroidButton(btnBit)
                if (linuxBtn != 0 && (pressedMouseButtons and btnBit) != 0) {
                    pressedMouseButtons = pressedMouseButtons and btnBit.inv()
                    Native.displayPointerButton(m, linuxBtn, pressed = false, timeMs = timeMs)
                }
                return true
            }
        }
        return super.onGenericMotionEvent(event)
    }

    private fun handleMouseTouch(m: Long, event: MotionEvent): Boolean {
        val timeMs = event.eventTime.toInt()
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN,
            MotionEvent.ACTION_MOVE,
            -> {
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                val targetButtons = event.buttonState.let {
                    if (it == 0 && event.actionMasked == MotionEvent.ACTION_DOWN) MotionEvent.BUTTON_PRIMARY else it
                }
                syncMouseButtons(m, targetButtons, timeMs)
            }
            MotionEvent.ACTION_UP -> {
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                syncMouseButtons(m, event.buttonState, timeMs)
            }
            MotionEvent.ACTION_CANCEL -> {
                Native.displayPointerMotion(m, event.x, event.y, timeMs)
                syncMouseButtons(m, 0, timeMs)
            }
        }
        return true
    }

    private fun syncMouseButtons(m: Long, targetMask: Int, timeMs: Int) {
        val diff = pressedMouseButtons xor targetMask
        if (diff == 0) return
        for (bit in TRACKED_MOUSE_BUTTONS) {
            if (diff and bit != 0) {
                val pressed = (targetMask and bit) != 0
                val linuxBtn = mapAndroidButton(bit)
                if (linuxBtn != 0) {
                    Native.displayPointerButton(m, linuxBtn, pressed, timeMs)
                }
            }
        }
        pressedMouseButtons = targetMask
    }

    private fun mapAndroidButton(androidButton: Int): Int = when (androidButton) {
        MotionEvent.BUTTON_PRIMARY, MotionEvent.BUTTON_STYLUS_PRIMARY -> DisplayKeys.BTN_LEFT
        MotionEvent.BUTTON_SECONDARY, MotionEvent.BUTTON_STYLUS_SECONDARY -> DisplayKeys.BTN_RIGHT
        MotionEvent.BUTTON_TERTIARY -> DisplayKeys.BTN_MIDDLE
        MotionEvent.BUTTON_BACK -> DisplayKeys.BTN_SIDE
        MotionEvent.BUTTON_FORWARD -> DisplayKeys.BTN_EXTRA
        else -> 0
    }

    private fun wheelDiscrete(steps: Float): Int =
        if (steps == 0f) 0 else steps.roundToInt().let { if (it != 0) it else if (steps > 0f) 1 else -1 }

    private fun sendWheelAxes(m: Long, stepsX: Float, stepsY: Float, timeMs: Int) {
        if (stepsX == 0f && stepsY == 0f) return
        val dx = if (stepsX != 0f) stepsX * WHEEL_STEP_LOGICAL else 0f
        val dy = if (stepsY != 0f) stepsY * WHEEL_STEP_LOGICAL else 0f
        Native.displayPointerAxis(
            m,
            dx = dx,
            dy = dy,
            discreteX = wheelDiscrete(stepsX),
            discreteY = wheelDiscrete(stepsY),
            source = DisplayKeys.AXIS_SOURCE_WHEEL,
            timeMs = timeMs,
        )
    }

    private fun handleDirectTouch(m: Long, event: MotionEvent): Boolean {
        val timeMs = event.eventTime.toInt()
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN,
            MotionEvent.ACTION_POINTER_DOWN,
            -> {
                val idx = event.actionIndex
                activeDirectTouches = event.pointerCount
                Native.displayTouch(
                    m,
                    DisplayKeys.TOUCH_DOWN,
                    event.getPointerId(idx),
                    event.getX(idx),
                    event.getY(idx),
                    timeMs,
                )
                Native.displayTouch(m, DisplayKeys.TOUCH_FRAME, 0, 0f, 0f, timeMs)
            }
            MotionEvent.ACTION_MOVE -> {
                for (i in 0 until event.pointerCount) {
                    Native.displayTouch(
                        m,
                        DisplayKeys.TOUCH_MOTION,
                        event.getPointerId(i),
                        event.getX(i),
                        event.getY(i),
                        timeMs,
                    )
                }
                Native.displayTouch(m, DisplayKeys.TOUCH_FRAME, 0, 0f, 0f, timeMs)
            }
            MotionEvent.ACTION_POINTER_UP,
            MotionEvent.ACTION_UP,
            -> {
                val idx = event.actionIndex
                activeDirectTouches = (event.pointerCount - 1).coerceAtLeast(0)
                Native.displayTouch(m, DisplayKeys.TOUCH_UP, event.getPointerId(idx), 0f, 0f, timeMs)
                Native.displayTouch(m, DisplayKeys.TOUCH_FRAME, 0, 0f, 0f, timeMs)
            }
            MotionEvent.ACTION_CANCEL -> {
                activeDirectTouches = 0
                Native.displayTouch(m, DisplayKeys.TOUCH_CANCEL, 0, 0f, 0f, timeMs)
            }
        }
        return true
    }

    // ---- Hardware keyboard ----

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (isSystemKey(keyCode)) return super.onKeyDown(keyCode, event)
        return handleKeyEvent(event, pressed = true) || super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (isSystemKey(keyCode)) return super.onKeyUp(keyCode, event)
        return handleKeyEvent(event, pressed = false) || super.onKeyUp(keyCode, event)
    }

    private fun isSystemKey(keyCode: Int): Boolean = when (keyCode) {
        KeyEvent.KEYCODE_BACK,
        KeyEvent.KEYCODE_HOME,
        KeyEvent.KEYCODE_APP_SWITCH,
        KeyEvent.KEYCODE_VOLUME_UP,
        KeyEvent.KEYCODE_VOLUME_DOWN,
        KeyEvent.KEYCODE_VOLUME_MUTE,
        KeyEvent.KEYCODE_POWER,
        -> true
        else -> false
    }

    internal fun handleKeyEvent(event: KeyEvent, pressed: Boolean): Boolean {
        val m = activeMachine() ?: return true
        val evdev = DisplayKeys.evdevOf(event.keyCode)
        if (evdev == 0) return false
        val extraMods = host.extraModsMask()
        val depressed = DisplayKeys.depressedMods(event.metaState) or extraMods
        val locked = DisplayKeys.lockedMods(event.metaState)
        val timeMs = event.eventTime.toInt()
        Native.displayKey(m, evdev, pressed, depressed, locked, timeMs)
        if (!pressed && !DisplayKeys.isModifier(event.keyCode) && extraMods != 0) {
            host.consumeExtraMods()
            val afterMods = DisplayKeys.depressedMods(event.metaState) or host.extraModsMask()
            Native.displayKey(m, 0, pressed = false, modsMask = afterMods, lockedMask = locked, timeMs = timeMs)
        }
        return true
    }

    // ---- Soft keyboard & IME (zwp_text_input_v3 + wl_keyboard fallback) ----

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE
        outAttrs.hintLocales = if (Settings.englishKeyboard(context)) {
            LocaleList(Locale.ENGLISH)
        } else {
            null
        }
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        activeMachine()?.let { clearComposing(it) } ?: run { composingText = "" }
        return DisplayInputConnection()
    }

    private fun commitImeText(text: String) {
        val m = activeMachine() ?: return
        val now = SystemClock.uptimeMillis().toInt()
        if (text.isEmpty()) {
            Native.displayImePreedit(m, null, 0, 0)
            return
        }
        val mods = host.extraModsMask()
        Native.displayImeCommit(m, text, mods, now)
        if (mods != 0) {
            host.consumeExtraMods()
            Native.displayKey(m, 0, pressed = false, modsMask = host.extraModsMask(), lockedMask = 0, timeMs = now)
        }
    }

    private inner class DisplayInputConnection : BaseInputConnection(this, false) {
        override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
            val m = activeMachine() ?: return true
            val s = text?.toString().orEmpty()
            composingText = s
            if (s.isEmpty()) {
                Native.displayImePreedit(m, null, 0, 0)
            } else {
                val utf16Pos = if (newCursorPosition > 0) s.length else 0
                val bytePos = DisplayKeys.utf16OffsetToUtf8Bytes(s, utf16Pos)
                Native.displayImePreedit(m, s, bytePos, bytePos)
            }
            return true
        }

        override fun finishComposingText(): Boolean {
            if (composingText.isNotEmpty()) {
                val s = composingText
                composingText = ""
                commitImeText(s)
            }
            return true
        }

        override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
            composingText = ""
            commitImeText(text?.toString().orEmpty())
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            val m = activeMachine() ?: return true
            clearComposing(m)
            if (beforeLength > 0 || afterLength > 0) {
                Native.displayImeDeleteSurrounding(
                    m,
                    beforeLength.coerceAtLeast(0),
                    afterLength.coerceAtLeast(0),
                    SystemClock.uptimeMillis().toInt(),
                )
            }
            return true
        }

        override fun performEditorAction(editorAction: Int): Boolean {
            sendExtraKey(DisplayKeys.KEY_ENTER)
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (host.isLocked()) return true
            when (event.action) {
                KeyEvent.ACTION_DOWN -> {
                    if (event.keyCode == KeyEvent.KEYCODE_DEL) {
                        activeMachine()?.let(::clearComposing)
                    }
                    if (handleKeyEvent(event, pressed = true)) return true
                }
                KeyEvent.ACTION_UP -> {
                    if (handleKeyEvent(event, pressed = false)) return true
                }
                @Suppress("DEPRECATION")
                KeyEvent.ACTION_MULTIPLE -> {
                    @Suppress("DEPRECATION")
                    val chars = event.characters
                    if (!chars.isNullOrEmpty()) {
                        composingText = ""
                        commitImeText(chars)
                        return true
                    }
                }
            }
            return super.sendKeyEvent(event)
        }
    }

    companion object {
        private const val WHEEL_STEP_LOGICAL = 15f
        private val TRACKED_MOUSE_BUTTONS = intArrayOf(
            MotionEvent.BUTTON_PRIMARY,
            MotionEvent.BUTTON_SECONDARY,
            MotionEvent.BUTTON_TERTIARY,
            MotionEvent.BUTTON_BACK,
            MotionEvent.BUTTON_FORWARD,
            MotionEvent.BUTTON_STYLUS_PRIMARY,
            MotionEvent.BUTTON_STYLUS_SECONDARY,
        )
    }
}
