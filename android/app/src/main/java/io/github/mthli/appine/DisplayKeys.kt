package io.github.mthli.appine

import android.view.KeyEvent

/**
 * Linux input (`evdev`) keycodes, button codes, Wayland axis/touch constants, and XKB modifier
 * bitmasks matching `core/wayland/src/keymap.rs` (`EVDEV_US_KEYMAP`).
 *
 * Wayland `wl_keyboard.key` carries raw Linux evdev scancodes (XKB keycode = evdev + 8).
 */
internal object DisplayKeys {
    // ---- Linux input button codes (<linux/input-event-codes.h>) ----
    const val BTN_LEFT = 0x110
    const val BTN_RIGHT = 0x111
    const val BTN_MIDDLE = 0x112
    const val BTN_SIDE = 0x113
    const val BTN_EXTRA = 0x114

    // ---- Wayland wl_pointer::axis_source ----
    const val AXIS_SOURCE_WHEEL = 0
    const val AXIS_SOURCE_FINGER = 1

    // ---- Native.displayTouch action codes ----
    const val TOUCH_DOWN = 0
    const val TOUCH_MOTION = 1
    const val TOUCH_UP = 2
    const val TOUCH_FRAME = 3
    const val TOUCH_CANCEL = 4

    // ---- XKB modifier bits matching EVDEV_US_KEYMAP's modifier_map ----
    const val MOD_SHIFT = 1 shl 0
    const val MOD_LOCK = 1 shl 1
    const val MOD_CTRL = 1 shl 2
    const val MOD_ALT = 1 shl 3
    const val MOD_NUM_LOCK = 1 shl 4
    const val MOD_SUPER = 1 shl 6

    // ---- Frequently used Linux evdev scancodes ----
    const val KEY_ESC = 1
    const val KEY_BACKSPACE = 14
    const val KEY_TAB = 15
    const val KEY_ENTER = 28
    const val KEY_LEFTCTRL = 29
    const val KEY_LEFTSHIFT = 42
    const val KEY_RIGHTSHIFT = 54
    const val KEY_LEFTALT = 56
    const val KEY_SPACE = 57
    const val KEY_CAPSLOCK = 58
    const val KEY_NUMLOCK = 69
    const val KEY_SCROLLLOCK = 70
    const val KEY_RIGHTCTRL = 97
    const val KEY_RIGHTALT = 100
    const val KEY_HOME = 102
    const val KEY_UP = 103
    const val KEY_PAGEUP = 104
    const val KEY_LEFT = 105
    const val KEY_RIGHT = 106
    const val KEY_END = 107
    const val KEY_DOWN = 108
    const val KEY_PAGEDOWN = 109
    const val KEY_INSERT = 110
    const val KEY_DELETE = 111
    const val KEY_LEFTMETA = 125
    const val KEY_RIGHTMETA = 126

    private val keymap = HashMap<Int, Int>().apply {
        put(KeyEvent.KEYCODE_ESCAPE, KEY_ESC)

        // Number row: KEY_1 (2) .. KEY_9 (10), KEY_0 (11)
        for (i in 1..9) put(KeyEvent.KEYCODE_0 + i, 1 + i)
        put(KeyEvent.KEYCODE_0, 11)
        put(KeyEvent.KEYCODE_MINUS, 12)
        put(KeyEvent.KEYCODE_EQUALS, 13)
        put(KeyEvent.KEYCODE_DEL, KEY_BACKSPACE)
        put(KeyEvent.KEYCODE_TAB, KEY_TAB)

        // QWERTY top row
        put(KeyEvent.KEYCODE_Q, 16)
        put(KeyEvent.KEYCODE_W, 17)
        put(KeyEvent.KEYCODE_E, 18)
        put(KeyEvent.KEYCODE_R, 19)
        put(KeyEvent.KEYCODE_T, 20)
        put(KeyEvent.KEYCODE_Y, 21)
        put(KeyEvent.KEYCODE_U, 22)
        put(KeyEvent.KEYCODE_I, 23)
        put(KeyEvent.KEYCODE_O, 24)
        put(KeyEvent.KEYCODE_P, 25)
        put(KeyEvent.KEYCODE_LEFT_BRACKET, 26)
        put(KeyEvent.KEYCODE_RIGHT_BRACKET, 27)
        put(KeyEvent.KEYCODE_ENTER, KEY_ENTER)
        put(KeyEvent.KEYCODE_CTRL_LEFT, KEY_LEFTCTRL)

        // QWERTY home row
        put(KeyEvent.KEYCODE_A, 30)
        put(KeyEvent.KEYCODE_S, 31)
        put(KeyEvent.KEYCODE_D, 32)
        put(KeyEvent.KEYCODE_F, 33)
        put(KeyEvent.KEYCODE_G, 34)
        put(KeyEvent.KEYCODE_H, 35)
        put(KeyEvent.KEYCODE_J, 36)
        put(KeyEvent.KEYCODE_K, 37)
        put(KeyEvent.KEYCODE_L, 38)
        put(KeyEvent.KEYCODE_SEMICOLON, 39)
        put(KeyEvent.KEYCODE_APOSTROPHE, 40)
        put(KeyEvent.KEYCODE_GRAVE, 41)
        put(KeyEvent.KEYCODE_SHIFT_LEFT, KEY_LEFTSHIFT)
        put(KeyEvent.KEYCODE_BACKSLASH, 43)

        // QWERTY bottom row
        put(KeyEvent.KEYCODE_Z, 44)
        put(KeyEvent.KEYCODE_X, 45)
        put(KeyEvent.KEYCODE_C, 46)
        put(KeyEvent.KEYCODE_V, 47)
        put(KeyEvent.KEYCODE_B, 48)
        put(KeyEvent.KEYCODE_N, 49)
        put(KeyEvent.KEYCODE_M, 50)
        put(KeyEvent.KEYCODE_COMMA, 51)
        put(KeyEvent.KEYCODE_PERIOD, 52)
        put(KeyEvent.KEYCODE_SLASH, 53)
        put(KeyEvent.KEYCODE_SHIFT_RIGHT, KEY_RIGHTSHIFT)
        put(KeyEvent.KEYCODE_NUMPAD_MULTIPLY, 55)
        put(KeyEvent.KEYCODE_ALT_LEFT, KEY_LEFTALT)
        put(KeyEvent.KEYCODE_SPACE, KEY_SPACE)
        put(KeyEvent.KEYCODE_CAPS_LOCK, KEY_CAPSLOCK)

        // Function keys F1..F10 (59..68), F11 (87), F12 (88)
        for (i in 0 until 10) put(KeyEvent.KEYCODE_F1 + i, 59 + i)
        put(KeyEvent.KEYCODE_NUM_LOCK, KEY_NUMLOCK)
        put(KeyEvent.KEYCODE_SCROLL_LOCK, KEY_SCROLLLOCK)

        // Numpad
        put(KeyEvent.KEYCODE_NUMPAD_7, 71)
        put(KeyEvent.KEYCODE_NUMPAD_8, 72)
        put(KeyEvent.KEYCODE_NUMPAD_9, 73)
        put(KeyEvent.KEYCODE_NUMPAD_SUBTRACT, 74)
        put(KeyEvent.KEYCODE_NUMPAD_4, 75)
        put(KeyEvent.KEYCODE_NUMPAD_5, 76)
        put(KeyEvent.KEYCODE_NUMPAD_6, 77)
        put(KeyEvent.KEYCODE_NUMPAD_ADD, 78)
        put(KeyEvent.KEYCODE_NUMPAD_1, 79)
        put(KeyEvent.KEYCODE_NUMPAD_2, 80)
        put(KeyEvent.KEYCODE_NUMPAD_3, 81)
        put(KeyEvent.KEYCODE_NUMPAD_0, 82)
        put(KeyEvent.KEYCODE_NUMPAD_DOT, 83)

        put(KeyEvent.KEYCODE_F11, 87)
        put(KeyEvent.KEYCODE_F12, 88)
        put(KeyEvent.KEYCODE_NUMPAD_ENTER, 96)
        put(KeyEvent.KEYCODE_CTRL_RIGHT, KEY_RIGHTCTRL)
        put(KeyEvent.KEYCODE_NUMPAD_DIVIDE, 98)
        put(KeyEvent.KEYCODE_SYSRQ, 99)
        put(KeyEvent.KEYCODE_ALT_RIGHT, KEY_RIGHTALT)

        // Navigation & arrows
        put(KeyEvent.KEYCODE_MOVE_HOME, KEY_HOME)
        put(KeyEvent.KEYCODE_DPAD_UP, KEY_UP)
        put(KeyEvent.KEYCODE_PAGE_UP, KEY_PAGEUP)
        put(KeyEvent.KEYCODE_DPAD_LEFT, KEY_LEFT)
        put(KeyEvent.KEYCODE_DPAD_RIGHT, KEY_RIGHT)
        put(KeyEvent.KEYCODE_MOVE_END, KEY_END)
        put(KeyEvent.KEYCODE_DPAD_DOWN, KEY_DOWN)
        put(KeyEvent.KEYCODE_PAGE_DOWN, KEY_PAGEDOWN)
        put(KeyEvent.KEYCODE_INSERT, KEY_INSERT)
        put(KeyEvent.KEYCODE_FORWARD_DEL, KEY_DELETE)
        put(KeyEvent.KEYCODE_BREAK, 119)
        put(KeyEvent.KEYCODE_META_LEFT, KEY_LEFTMETA)
        put(KeyEvent.KEYCODE_META_RIGHT, KEY_RIGHTMETA)
        put(KeyEvent.KEYCODE_MENU, 127)
    }

    private val modifierKeyCodes = setOf(
        KeyEvent.KEYCODE_SHIFT_LEFT,
        KeyEvent.KEYCODE_SHIFT_RIGHT,
        KeyEvent.KEYCODE_CTRL_LEFT,
        KeyEvent.KEYCODE_CTRL_RIGHT,
        KeyEvent.KEYCODE_ALT_LEFT,
        KeyEvent.KEYCODE_ALT_RIGHT,
        KeyEvent.KEYCODE_META_LEFT,
        KeyEvent.KEYCODE_META_RIGHT,
        KeyEvent.KEYCODE_CAPS_LOCK,
        KeyEvent.KEYCODE_NUM_LOCK,
        KeyEvent.KEYCODE_SCROLL_LOCK,
    )

    /** Returns the Linux evdev scancode for [androidKeyCode], or `0` if unmapped. */
    fun evdevOf(androidKeyCode: Int): Int = keymap[androidKeyCode] ?: 0

    /** Whether [androidKeyCode] is a modifier or lock key. */
    fun isModifier(androidKeyCode: Int): Boolean = androidKeyCode in modifierKeyCodes

    /** XKB depressed-modifier bitmask extracted from Android [KeyEvent.getMetaState]. */
    fun depressedMods(metaState: Int): Int {
        var mask = 0
        if (metaState and KeyEvent.META_SHIFT_ON != 0) mask = mask or MOD_SHIFT
        if (metaState and KeyEvent.META_CTRL_ON != 0) mask = mask or MOD_CTRL
        if (metaState and KeyEvent.META_ALT_ON != 0) mask = mask or MOD_ALT
        if (metaState and KeyEvent.META_META_ON != 0) mask = mask or MOD_SUPER
        return mask
    }

    /** XKB locked-modifier bitmask (CapsLock / NumLock) from Android [KeyEvent.getMetaState]. */
    fun lockedMods(metaState: Int): Int {
        var mask = 0
        if (metaState and KeyEvent.META_CAPS_LOCK_ON != 0) mask = mask or MOD_LOCK
        if (metaState and KeyEvent.META_NUM_LOCK_ON != 0) mask = mask or MOD_NUM_LOCK
        return mask
    }

    /** Converts a UTF-16 index in [text] into the corresponding UTF-8 byte offset. */
    fun utf16OffsetToUtf8Bytes(text: CharSequence, utf16Offset: Int): Int {
        val end = utf16Offset.coerceIn(0, text.length)
        var bytes = 0
        var i = 0
        while (i < end) {
            val cp = Character.codePointAt(text, i)
            val charCount = Character.charCount(cp)
            bytes += when {
                cp <= 0x7F -> 1
                cp <= 0x7FF -> 2
                cp <= 0xFFFF -> 3
                else -> 4
            }
            i += charCount
        }
        return bytes
    }
}
