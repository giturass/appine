package io.github.mthli.appine

import android.annotation.SuppressLint
import android.content.Context
import android.os.LocaleList
import android.text.InputType
import android.util.TypedValue
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import androidx.core.view.children
import androidx.core.view.isVisible
import androidx.core.widget.doAfterTextChanged
import java.util.Locale

/**
 * The search bar, in the tab bar's place and of its height while a search is open, so the terminal
 * keeps its rows: the text to find, how many matches there are ("3/17": the selected one counted
 * from the newest, 0 before one is selected), `↑` and `↓` to the match above (older output) and
 * below, going round, and `×` to close. Enter (the keyboard's search key) goes up, as Ghostty's
 * Enter does, Shift+Enter down, and Esc closes.
 *
 * It shows the count it is given ([setCount]) and passes the rest to a [Target]: the search itself
 * is the terminal's ([VtView.search]), which the activity connects it to. The android/terminal map.
 */
@SuppressLint("ViewConstructor") // Created only in code, never in layout files
internal class SearchBarView(context: Context, private val target: Target) : LinearLayout(context) {

    /** Where the bar's input goes: the activity, which owns the terminal view. */
    interface Target {
        /** The text to find changed; empty finds nothing. */
        fun search(needle: String)

        /** `↑` or Enter: the match above ([older]); `↓` or Shift+Enter: the one below. */
        fun step(older: Boolean)

        /** `×` or Esc. */
        fun close()
    }

    // Shares the session bar's surface so opening search does not change its visual hierarchy.
    private val mutedColor = themeColor(com.google.android.material.R.attr.colorOnSurfaceVariant)
    private val textColor = themeColor(com.google.android.material.R.attr.colorOnSurface)

    /** The text to find: one line, without suggestions (commands and paths, not words). */
    private val field = EditText(context).apply {
        background = terminalControlBackground(tonal = true)
        setPadding(dp(BAR_PADDING_DP), 0, dp(BAR_PADDING_DP), 0)
        gravity = Gravity.CENTER_VERTICAL
        setTextSize(TypedValue.COMPLEX_UNIT_DIP, TabBarView.BAR_LABEL_DP)
        setTextColor(textColor)
        setHintTextColor(mutedColor)
        setHint(R.string.find)
        isSingleLine = true
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        imeOptions = EditorInfo.IME_ACTION_SEARCH or EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN
        doAfterTextChanged {
            val needle = it?.toString().orEmpty()
            if (needle.isEmpty()) count.text = ""
            target.search(needle)
        }
        setOnEditorActionListener { _, action, _ ->
            if (action != EditorInfo.IME_ACTION_SEARCH) return@setOnEditorActionListener false
            target.step(older = true)
            true
        }
        setOnKeyListener { _, _, event -> key(event) }
    }

    private val count = TextView(context).apply {
        setTextColor(mutedColor)
        setTextSize(TypedValue.COMPLEX_UNIT_DIP, TabBarView.BAR_LABEL_DP)
        gravity = Gravity.CENTER_VERTICAL
        setPadding(dp(BAR_PADDING_DP), 0, dp(BAR_PADDING_DP), 0)
        // Digits of one width, so the count does not jiggle as it grows
        fontFeatureSettings = "'tnum'"
    }

    init {
        orientation = HORIZONTAL
        setBackgroundColor(context.terminalBackground())
        addView(field, LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f))
        addView(count, LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.MATCH_PARENT))
        addView(context.terminalIconButton(R.drawable.ic_arrow_up, R.string.find_previous) { target.step(older = true) }, item())
        addView(context.terminalIconButton(R.drawable.ic_arrow_down, R.string.find_next) { target.step(older = false) }, item())
        addView(context.terminalIconButton(R.drawable.ic_close, R.string.find_close) { target.close() }, item())
    }

    fun setTerminalBackgroundColor(color: Int) {
        setBackgroundColor(color)
        count.setTextColor(count.terminalControlColor(selected = false, backgroundColor = color))
        for (button in children.filterIsInstance<ImageView>()) button.imageTintList = button.terminalControlTint(color)
    }

    /** As tall as the tab bar ([TabBarView.BAR_DP]), whatever the parent offers. */
    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(dp(TabBarView.BAR_DP), MeasureSpec.EXACTLY))
    }

    /**
     * Shows the bar with the keyboard on the text, which is kept from the last search and
     * selected, so typing replaces it; searching for it starts again at once.
     */
    fun open() {
        isVisible = true
        field.requestFocus()
        field.selectAll()
        // Once the field is laid out and focused, or the keyboard may not come up
        field.post {
            context.getSystemService(InputMethodManager::class.java).showSoftInput(field, 0)
        }
        target.search(field.text.toString())
    }

    /** Whether the search bar is shown and it (or its text field) currently holds input focus. */
    val hasInputFocus: Boolean get() = isVisible && hasFocus()

    /** The count of [total] matches, [selected] the selected one's place (0 for none). */
    fun setCount(total: Int, selected: Int) {
        count.text = if (field.text.isEmpty()) "" else "%d/%d".format(selected, total)
    }

    /** Requests an English keyboard layout by default via [EditText.setImeHintLocales] (the setting). */
    fun setEnglishKeyboard(on: Boolean) {
        val locales = if (on) LocaleList(Locale.ENGLISH) else null
        if (field.imeHintLocales == locales) return
        field.imeHintLocales = locales
        context.getSystemService(InputMethodManager::class.java).restartInput(field)
    }

    /** Applies a special key from [ExtraKeysView] while the search bar has input focus. */
    fun extraKey(keyCode: Int, ctrl: Boolean, alt: Boolean, shift: Boolean) {
        applyExtraKeyResult(SearchExtraKeys.handleKey(keyCode, ctrl, alt, shift, editState()))
    }

    /** Applies plain text from [ExtraKeysView] while the search bar has input focus. */
    fun extraText(text: String, ctrl: Boolean, alt: Boolean) {
        applyExtraKeyResult(SearchExtraKeys.handleText(text, ctrl, alt, editState()))
    }

    private fun editState() = SearchEditState(
        text = field.text.toString(),
        selectionStart = field.selectionStart,
        selectionEnd = field.selectionEnd,
    )

    private fun applyExtraKeyResult(result: SearchExtraKeyResult) {
        when (result) {
            SearchExtraKeyResult.Close -> target.close()
            is SearchExtraKeyResult.Step -> target.step(older = result.older)
            is SearchExtraKeyResult.Edit -> {
                val editable = field.text
                if (result.replacement != null) {
                    editable.replace(result.replaceStart, result.replaceEnd, result.replacement)
                }
                val length = editable.length
                field.setSelection(
                    result.selectionStart.coerceIn(0, length),
                    result.selectionEnd.coerceIn(0, length),
                )
            }
            SearchExtraKeyResult.Consume -> Unit
        }
    }

    /**
     * A hardware key in the field: Enter goes up (Shift+Enter down) and Esc closes, on the press;
     * their releases are taken too, so the field does not act on them again.
     */
    private fun key(event: KeyEvent): Boolean {
        when (event.keyCode) {
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> {
                if (event.action == KeyEvent.ACTION_DOWN) target.step(older = !event.isShiftPressed)
            }
            KeyEvent.KEYCODE_ESCAPE -> if (event.action == KeyEvent.ACTION_DOWN) target.close()
            else -> return false
        }
        return true
    }

    private fun item() = LayoutParams(dp(TabBarView.ITEM_DP), ViewGroup.LayoutParams.MATCH_PARENT)

    private companion object {
        /** The room before the text and around the count (dp). */
        const val BAR_PADDING_DP = 12
    }
}

/** Snapshot of the search input's text and selection anchor/cursor positions. */
internal data class SearchEditState(
    val text: String,
    val selectionStart: Int,
    val selectionEnd: Int,
)

/** Outcome of applying an extra key to the focused search bar. */
internal sealed interface SearchExtraKeyResult {
    data object Close : SearchExtraKeyResult
    data class Step(val older: Boolean) : SearchExtraKeyResult
    data class Edit(
        val replaceStart: Int,
        val replaceEnd: Int,
        val replacement: String?,
        val selectionStart: Int,
        val selectionEnd: Int,
    ) : SearchExtraKeyResult
    data object Consume : SearchExtraKeyResult
}

/**
 * Pure routing and editing logic for [ExtraKeysView] while the search bar is open.
 *
 * When the search bar holds input focus, extra keys never reach the terminal: Esc closes search,
 * Up/Down step through matches, Left/Right/Home/End move or extend the selection, Del removes a
 * character or selection, plain symbols insert at the cursor (replacing any active selection), and
 * Ctrl/Alt combinations or terminal-only keys (Tab, F1-F12, PgUp/PgDn) are consumed.
 */
internal object SearchExtraKeys {
    fun routeKey(
        keyCode: Int,
        locked: Boolean,
        searchFocused: Boolean,
        onBeforeDispatch: () -> Unit,
        onSearchKey: (Int) -> Unit,
        onTerminalKey: (Int) -> Unit,
        onSearchModifiersUsed: () -> Unit,
    ) = route(keyCode, locked, searchFocused, onBeforeDispatch, onSearchKey, onTerminalKey, onSearchModifiersUsed)

    fun routeText(
        text: String,
        locked: Boolean,
        searchFocused: Boolean,
        onBeforeDispatch: () -> Unit,
        onSearchText: (String) -> Unit,
        onTerminalText: (String) -> Unit,
        onSearchModifiersUsed: () -> Unit,
    ) = route(text, locked, searchFocused, onBeforeDispatch, onSearchText, onTerminalText, onSearchModifiersUsed)

    private fun <T> route(
        input: T,
        locked: Boolean,
        searchFocused: Boolean,
        onBeforeDispatch: () -> Unit,
        onSearch: (T) -> Unit,
        onTerminal: (T) -> Unit,
        onSearchModifiersUsed: () -> Unit,
    ) {
        if (locked) return
        onBeforeDispatch()
        if (searchFocused) {
            onSearch(input)
            onSearchModifiersUsed()
        } else {
            onTerminal(input)
        }
    }

    fun handleKey(
        keyCode: Int,
        ctrl: Boolean,
        alt: Boolean,
        shift: Boolean,
        state: SearchEditState,
    ): SearchExtraKeyResult {
        if (keyCode == KeyEvent.KEYCODE_ESCAPE) return SearchExtraKeyResult.Close
        if (ctrl || alt) return SearchExtraKeyResult.Consume
        return when (keyCode) {
            KeyEvent.KEYCODE_DPAD_UP -> SearchExtraKeyResult.Step(older = true)
            KeyEvent.KEYCODE_DPAD_DOWN -> SearchExtraKeyResult.Step(older = false)
            KeyEvent.KEYCODE_DPAD_LEFT -> moveCursor(state, shift) { anchor, cursor, _ ->
                if (!shift && anchor != cursor) minOf(anchor, cursor) else prevCodePoint(state.text, cursor)
            }
            KeyEvent.KEYCODE_DPAD_RIGHT -> moveCursor(state, shift) { anchor, cursor, _ ->
                if (!shift && anchor != cursor) maxOf(anchor, cursor) else nextCodePoint(state.text, cursor)
            }
            KeyEvent.KEYCODE_MOVE_HOME -> moveCursor(state, shift) { _, _, _ -> 0 }
            KeyEvent.KEYCODE_MOVE_END -> moveCursor(state, shift) { _, _, length -> length }
            KeyEvent.KEYCODE_DEL -> deleteBackward(state)
            else -> SearchExtraKeyResult.Consume
        }
    }

    fun handleText(
        text: String,
        ctrl: Boolean,
        alt: Boolean,
        state: SearchEditState,
    ): SearchExtraKeyResult {
        if (ctrl || alt) return SearchExtraKeyResult.Consume
        val sanitized = text.replace("\r", "").replace("\n", "")
        if (sanitized.isEmpty()) return SearchExtraKeyResult.Consume
        val (anchor, cursor) = normalizedSelection(state)
        val lo = minOf(anchor, cursor)
        val hi = maxOf(anchor, cursor)
        val caret = lo + sanitized.length
        return SearchExtraKeyResult.Edit(
            replaceStart = lo,
            replaceEnd = hi,
            replacement = sanitized,
            selectionStart = caret,
            selectionEnd = caret,
        )
    }

    fun applyEdit(state: SearchEditState, edit: SearchExtraKeyResult.Edit): SearchEditState {
        val updatedText = if (edit.replacement != null) {
            state.text.replaceRange(edit.replaceStart, edit.replaceEnd, edit.replacement)
        } else {
            state.text
        }
        val length = updatedText.length
        return SearchEditState(
            text = updatedText,
            selectionStart = edit.selectionStart.coerceIn(0, length),
            selectionEnd = edit.selectionEnd.coerceIn(0, length),
        )
    }

    private fun moveCursor(
        state: SearchEditState,
        shift: Boolean,
        targetPosition: (anchor: Int, cursor: Int, length: Int) -> Int,
    ): SearchExtraKeyResult.Edit {
        val length = state.text.length
        val (anchor, cursor) = normalizedSelection(state)
        val next = targetPosition(anchor, cursor, length).coerceIn(0, length)
        val start = if (shift) anchor else next
        return SearchExtraKeyResult.Edit(
            replaceStart = 0,
            replaceEnd = 0,
            replacement = null,
            selectionStart = start,
            selectionEnd = next,
        )
    }

    private fun deleteBackward(state: SearchEditState): SearchExtraKeyResult {
        val (anchor, cursor) = normalizedSelection(state)
        val lo = minOf(anchor, cursor)
        val hi = maxOf(anchor, cursor)
        return when {
            lo != hi -> SearchExtraKeyResult.Edit(lo, hi, "", lo, lo)
            lo > 0 -> {
                val start = prevCodePoint(state.text, lo)
                SearchExtraKeyResult.Edit(start, lo, "", start, start)
            }
            else -> SearchExtraKeyResult.Consume
        }
    }

    private fun prevCodePoint(text: String, index: Int): Int =
        if (index <= 0) 0 else Character.offsetByCodePoints(text, index, -1)

    private fun nextCodePoint(text: String, index: Int): Int =
        if (index >= text.length) text.length else Character.offsetByCodePoints(text, index, 1)

    private fun normalizedSelection(state: SearchEditState): Pair<Int, Int> {
        val length = state.text.length
        val anchor = if (state.selectionStart < 0) length else state.selectionStart.coerceIn(0, length)
        val cursor = if (state.selectionEnd < 0) length else state.selectionEnd.coerceIn(0, length)
        return anchor to cursor
    }
}
