package io.github.mthli.appine

import android.content.Context
import android.content.res.ColorStateList
import android.graphics.Typeface
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import androidx.annotation.StringRes
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsAnimationCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.children
import androidx.core.view.isVisible
import com.google.android.material.button.MaterialButton
import com.google.android.material.progressindicator.LinearProgressIndicator

/**
 * Builds the terminal screen after the activity applies its theme. Owns the view hierarchy,
 * system insets and the extra keys' IME animation; the activity connects input and session state.
 */
internal class TerminalLayout(
    context: Context,
    fontSize: Float,
    host: VtView.Host,
    bar: TabBarView.Target,
    tabs: TabListView.Target,
    find: SearchBarView.Target,
    extraKeys: ExtraKeysView.Target,
    prompts: List<Prompt>,
) {
    /** One dismissible permission banner stacked above the terminal. */
    class Prompt(
        @param:StringRes val message: Int,
        @param:StringRes val dismissLabel: Int,
        val isNeeded: () -> Boolean,
        val onEnable: () -> Unit,
        val onDismiss: () -> Unit,
    )

    val screen = VtView(context, host).apply {
        setFontSize(fontSize)
        setBackgroundColor(context.terminalBackground())
    }
    private val status = TextView(context).apply {
        setTextAppearance(com.google.android.material.R.style.TextAppearance_Material3_BodyLarge)
        setTextColor(context.themeColor(com.google.android.material.R.attr.colorOnSurfaceVariant))
        setPadding(context.dp(24), context.dp(24), context.dp(24), context.dp(24))
        gravity = Gravity.CENTER
        setText(R.string.starting)
    }
    private val statusProgress = LinearProgressIndicator(context).apply {
        max = 100
        isVisible = false
    }
    private val statusCancel = MaterialButton(context, null, com.google.android.material.R.attr.materialButtonOutlinedStyle).apply {
        setText(R.string.backup_cancel)
        setTextColor(context.themeColor(com.google.android.material.R.attr.colorOnSurfaceVariant))
        strokeColor = ColorStateList.valueOf(context.themeColor(com.google.android.material.R.attr.colorOutlineVariant))
        isVisible = false
    }
    private val statusBox = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        gravity = Gravity.CENTER
        setPadding(context.dp(24), 0, context.dp(24), 0)
        addView(status, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        addView(
            statusProgress,
            LinearLayout.LayoutParams(context.dp(220), ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = context.dp(16)
            },
        )
        addView(
            statusCancel,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = context.dp(24)
            },
        )
    }
    /** The current tab's progress (OSC 9;4), along the top of the terminal. */
    val progressLine = ProgressLine(context)
    val tabBar = TabBarView(context, bar)
    val tabList = TabListView(context, tabs)

    /** In the tab bar's place while the current tab is searched. */
    val searchBar = SearchBarView(context, find).apply { isVisible = false }
    val keys = ExtraKeysView(context, extraKeys)

    private val promptViews = prompts.map { it to permissionPrompt(context, it) }

    private fun permissionPrompt(context: Context, prompt: Prompt) = LinearLayout(context).apply {
        val rowHeight = context.dp(48)
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, rowHeight)
        isVisible = false
        orientation = LinearLayout.HORIZONTAL
        setBackgroundColor(context.terminalBackground())
        fun button(action: () -> Unit) = Button(context).apply {
            setTextColor(context.themeColor(com.google.android.material.R.attr.colorOnSurfaceVariant))
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            typeface = Typeface.DEFAULT
            isAllCaps = false
            isSingleLine = true
            gravity = Gravity.CENTER
            setPadding(0, 0, 0, 0)
            minWidth = 0
            minimumWidth = 0
            minHeight = 0
            minimumHeight = 0
            backgroundTintList = null
            background = touchFeedback()
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                action()
            }
        }
        addView(button(prompt.onEnable).apply {
            setText(prompt.message)
            ellipsize = TextUtils.TruncateAt.END
            gravity = Gravity.START or Gravity.CENTER_VERTICAL
            setPadding(context.dp(16), 0, context.dp(16), 0)
        }, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f))
        addView(context.terminalIconButton(R.drawable.ic_close, prompt.dismissLabel) { prompt.onDismiss() },
            LinearLayout.LayoutParams(rowHeight, ViewGroup.LayoutParams.MATCH_PARENT))
    }

    private val content: LinearLayout
    private val body: FrameLayout
    val root: LinearLayout

    /**
     * Moves the extra keys with the IME as it shows or hides. The system lays the root out for the
     * end as the animation starts (so the terminal regrids once, at the start), and the keys are
     * drawn from where they were on screen to their new place along the IME's own curve: as it
     * shows, they rise through the IME's room to the terminal's new bottom; as it hides,
     * their opaque surface covers the terminal's new rows while passing.
     */
    private val keysFollowIme = object : WindowInsetsAnimationCompat.Callback(DISPATCH_MODE_STOP) {
        /** The IME animation being followed; an earlier one ending late leaves the keys alone. */
        private var following: WindowInsetsAnimationCompat? = null

        /** The keys' bottom before the change, relative to the content column. */
        private var startBottom = 0f

        /** How far from their place the keys start: below it as the IME shows, above as it hides. */
        private var shift = 0f

        override fun onPrepare(animation: WindowInsetsAnimationCompat) {
            if (!isIme(animation)) return
            following = animation
            // Where they are drawn, which is not their place while an earlier animation ran
            startBottom = keys.bottom + keys.translationY
        }

        override fun onStart(
            animation: WindowInsetsAnimationCompat,
            bounds: WindowInsetsAnimationCompat.BoundsCompat,
        ): WindowInsetsAnimationCompat.BoundsCompat {
            if (animation === following) {
                shift = startBottom - keys.bottom
                keys.translationY = shift
            }
            return bounds
        }

        override fun onProgress(
            insets: WindowInsetsCompat,
            runningAnimations: List<WindowInsetsAnimationCompat>,
        ): WindowInsetsCompat {
            following?.takeIf { it in runningAnimations }?.let {
                keys.translationY = shift * (1 - it.interpolatedFraction)
            }
            return insets
        }

        override fun onEnd(animation: WindowInsetsAnimationCompat) {
            if (animation !== following) return
            following = null
            keys.translationY = 0f
        }

        private fun isIme(animation: WindowInsetsAnimationCompat) =
            animation.typeMask and WindowInsetsCompat.Type.ime() != 0
    }

    init {
        // One bar's place: the search bar, as tall as the tab bar, stands in for it
        val bars = FrameLayout(context).apply {
            addView(tabBar, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
            addView(searchBar, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        }
        body = FrameLayout(context).apply {
            setBackgroundColor(context.terminalBackground())
            addView(screen)
            addView(statusBox, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
            addView(progressLine, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, context.line(), Gravity.TOP))
        }
        content = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            // Let the keys follow the IME beyond this column's bottom edge.
            clipChildren = false
            for ((_, view) in promptViews) addView(view)
            addView(body, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
            addView(keys)
        }
        val overlay = FrameLayout(context).apply {
            clipChildren = false
            addView(content, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
            // The list covers the banners, terminal and keys, including during IME animation.
            addView(tabList, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        }
        root = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(context.terminalBackground())
            // The extra keys are drawn in the IME's room while they follow it up (keysFollowIme)
            clipToPadding = false
            addView(bars, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
            addView(overlay, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        }
        // Leave room for the system bars, the display cutout and the IME, plus the bottom
        // mandatory gesture zone so the extra keys stay above the home/recents swipe strip.
        // Only the bottom edge uses mandatorySystemGestures() so top gesture padding does not
        // push the tab bar away from the status bar. In landscape the cutout can be at a side,
        // over the terminal's first or last columns.
        ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val room = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or
                        WindowInsetsCompat.Type.ime(),
            )
            val bottomGesture = insets.getInsets(WindowInsetsCompat.Type.mandatorySystemGestures()).bottom
            v.setPadding(room.left, room.top, room.right, maxOf(room.bottom, bottomGesture))
            WindowInsetsCompat.CONSUMED
        }
        ViewCompat.setWindowInsetsAnimationCallback(root, keysFollowIme)
    }

    fun setTerminalBackgroundColor(color: Int) {
        root.setBackgroundColor(color)
        body.setBackgroundColor(color)
        screen.setBackgroundColor(color)
        status.setTextColor(status.terminalControlColor(selected = false, backgroundColor = color))
        tabBar.setTerminalBackgroundColor(color)
        searchBar.setTerminalBackgroundColor(color)
        keys.setTerminalBackgroundColor(color)
        for ((_, prompt) in promptViews) {
            prompt.setBackgroundColor(color)
            for (child in prompt.children) when (child) {
                is Button -> child.setTextColor(child.terminalControlColor(selected = false, backgroundColor = color))
                is ImageView -> child.imageTintList = child.terminalControlTint(color)
            }
        }
    }

    fun updatePrompts() {
        for ((prompt, view) in promptViews) view.isVisible = prompt.isNeeded()
    }

    fun updateTabListControls() {
        val open = tabList.isVisible
        content.importantForAccessibility = if (open) {
            View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
        } else {
            View.IMPORTANT_FOR_ACCESSIBILITY_AUTO
        }
        tabBar.setListOpen(open)
    }

    fun showStatus(
        text: String,
        progressPercent: Int? = null,
        onCancel: (() -> Unit)? = null,
    ) {
        screen.visibility = View.INVISIBLE
        statusBox.visibility = View.VISIBLE
        status.text = text
        if (progressPercent != null) {
            statusProgress.isVisible = true
            if (progressPercent in 0..100) {
                statusProgress.isIndeterminate = false
                statusProgress.setProgressCompat(progressPercent, false)
            } else {
                statusProgress.isIndeterminate = true
            }
        } else {
            statusProgress.isVisible = false
        }
        if (onCancel != null) {
            statusCancel.isVisible = true
            statusCancel.setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                onCancel()
            }
        } else {
            statusCancel.isVisible = false
            statusCancel.setOnClickListener(null)
        }
    }

    fun showTerminal() {
        statusBox.visibility = View.GONE
        screen.visibility = View.VISIBLE
    }
}
