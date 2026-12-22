package io.github.mthli.appine

import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.res.Configuration
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.KeyboardShortcutGroup
import android.view.KeyboardShortcutInfo
import android.view.Menu
import android.view.View
import android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.StringRes
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.view.ContextThemeWrapper
import androidx.appcompat.widget.PopupMenu
import androidx.core.content.edit
import androidx.core.graphics.ColorUtils
import androidx.core.view.WindowCompat
import androidx.core.view.isVisible
import androidx.fragment.app.FragmentActivity
import androidx.lifecycle.Lifecycle
import com.google.android.material.color.DynamicColors
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import io.github.mthli.appine.MainActivity.Companion.PREF_FONT_SIZE

/**
 * The terminal screen: the tab bar ([TabBarView]) on top, the terminal ([VtView]) in the middle,
 * and below it the keys the soft keyboard lacks ([ExtraKeysView]: Esc, Ctrl, arrows and so on).
 * Sessions belong to [TerminalService]; this only handles display and input: the bar shows every
 * tab, the view the current tab's [VtSession]. While the current tab is searched, the search bar
 * ([SearchBarView]) takes the tab bar's place. [TerminalLayout] builds the views and handles
 * insets and the IME animation; [TerminalLinks] opens links from the terminal.
 *
 * Its dialogs and menus are Material 3 (`Theme.Appine.Terminal`); the tab bar, extra keys, search
 * bar and tab list use the terminal's background, light or dark with the terminal theme, and the
 * theme's colours for their labels. The activity itself uses FragmentActivity for AndroidX
 * authentication, retaining framework view inflation.
 */
class MainActivity : FragmentActivity(), TerminalService.Listener, Privacy.Listener {

    private lateinit var layout: TerminalLayout
    private val links = TerminalLinks(this, ::showToast)
    private var portMappingsDialog: AlertDialog? = null
    private val requestPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        layout.updatePrompts()
    }

    private var service: TerminalService? = null
    private var bound = false
    private var current: VtSession? = null
        set(value) {
            if (field !== value) dismissClipboardQuestion()
            field = value
        }

    /** [current]'s position when the tabs were last shown, where its successor is taken from. */
    private var currentIndex = 0

    /**
     * The tab a notification asked to show ([EXTRA_TAB], a [VtSession.id]), -1 for none; shown
     * once the service is bound and the kernel ready ([showRequestedTab]).
     */
    private var requestedTab = -1

    /** The last toast ([showToast]), cancelled by the next. */
    private var toast: Toast? = null

    /**
     * Key codes of active intercepted shortcuts, Escape dismissals, or volume-key switches
     * ([dispatchKeyEvent]), whose matching releases are swallowed too.
     */
    private val shortcutKeys = HashSet<Int>()

    /** The saved menu choice; Android honours the flag only while this window is visible. */
    private var keepScreenOn = false
        set(value) {
            field = value
            window.setFlags(if (value) FLAG_KEEP_SCREEN_ON else 0, FLAG_KEEP_SCREEN_ON)
        }

    /** The terminal theme choice and resolved light state this activity was built with. */
    private var appliedTheme: String? = null
    private var appliedLight = false
    private var recreatingForTheme = false

    private val closeSearchOnBack = object : OnBackPressedCallback(false) {
        override fun handleOnBackPressed() { closeSearch() }
    }

    private val closeTabListOnBack = object : OnBackPressedCallback(false) {
        override fun handleOnBackPressed() { closeTabList() }
    }

    /**
     * The question whether a program may read the clipboard ([onClipboardRead]) while it is open,
     * which answers the reads that come meanwhile too.
     */
    private var clipboardQuestion: AlertDialog? = null

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            val s = (binder as TerminalService.LocalBinder).service
            service = s
            s.addListener(this@MainActivity)
            when {
                s.machine != 0L || s.startError != null -> onMachineReady(s.startError)
                s.progress != null -> onProgress(s.progress!!)
            }
            layout.tabBar.setDisplayVisible(s.displayWindowCount > 0)
            onNotice()
        }

        override fun onServiceDisconnected(name: ComponentName) {
            service = null
        }
    }

    override fun attachBaseContext(newBase: Context) {
        super.attachBaseContext(newBase)
        // Override only night mode when the terminal theme is forced, before the window or
        // dynamic colours access resources; copying the full Configuration would pin orientation
        // and screen dimensions across handled configuration changes. Settings and the license
        // pages keep following the system.
        val night = Settings.terminalNightOverride(Settings.terminalTheme(newBase)) ?: return
        applyOverrideConfiguration(Configuration().apply { uiMode = night })
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        DynamicColors.applyToActivityIfAvailable(this)
        super.onCreate(savedInstanceState)
        appliedTheme = Settings.terminalTheme(this)
        appliedLight = isLightTheme()
        onBackPressedDispatcher.addCallback(this, closeSearchOnBack)
        onBackPressedDispatcher.addCallback(this, closeTabListOnBack)
        NotificationPermission.initialize(this)
        keepScreenOn = getPreferences(MODE_PRIVATE).getBoolean(PREF_KEEP_SCREEN_ON, false)
        // A notification's tab only when it starts this activity: one recreated (a configuration
        // change, or the system bringing it back after killing the app) or opened from Recents
        // still has the intent that first started it, whose tab the user has left since
        if (savedInstanceState == null && intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
            requestedTab = intent.getIntExtra(EXTRA_TAB, -1)
        }
        layout = TerminalLayout(
            this, savedFontSize(), Host(), Bar(), Tabs(), Find(), Keys(),
            permissionPrompts(),
        )
        layout.updatePrompts()
        renderTabs()
        WindowCompat.setDecorFitsSystemWindows(window, false)
        setContentView(layout.root)
        // The system-bar controller requires the decor created by setContentView.
        updateTerminalBackground(terminalBackground())
    }

    private fun updateTerminalBackground(color: Int) {
        layout.setTerminalBackgroundColor(color)
        val light = ColorUtils.calculateContrast(Color.BLACK, color) >= ColorUtils.calculateContrast(Color.WHITE, color)
        WindowCompat.getInsetsController(window, layout.root).apply {
            isAppearanceLightStatusBars = light
            isAppearanceLightNavigationBars = light
        }
    }

    /** A notification of a tab was tapped while this activity exists (it is `singleTask`). */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        requestedTab = intent.getIntExtra(EXTRA_TAB, -1)
        showRequestedTab()
    }

    override fun onStart() {
        super.onStart()
        if (recreateIfThemeChanged()) return
        // Settings may have changed while this activity was stopped
        onSettingsChanged()
        val intent = Intent(this, TerminalService::class.java)
        startForegroundService(intent)
        bound = bindService(intent, connection, BIND_AUTO_CREATE)
    }

    override fun onResume() {
        super.onResume()
        if (recreateIfThemeChanged()) return
        layout.updatePrompts()
        // Lifecycle reaches RESUMED after onResume returns, even if the window already has focus.
        layout.root.post { deliverClipboardRead() }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        recreateIfThemeChanged(newConfig)
    }

    /** Recreates the activity when the terminal theme or (under Follow system) night mode changed. */
    private fun recreateIfThemeChanged(config: Configuration = resources.configuration): Boolean {
        val applied = appliedTheme ?: return false
        if (recreatingForTheme) return true
        if (!Settings.needsThemeRecreation(applied, appliedLight, Settings.terminalTheme(this), config.uiMode)) {
            return false
        }
        recreatingForTheme = true
        recreate()
        return true
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) deliverClipboardRead()
    }

    override fun onPause() {
        shortcutKeys.clear()
        closeTabList()
        if (Settings.privacyMode(this)) {
            toast?.cancel()
            dismissClipboardQuestion()
        }
        super.onPause()
    }

    override fun onStop() {
        portMappingsDialog?.dismiss()
        dismissClipboardQuestion()
        service?.removeListener(this)
        if (bound) {
            unbindService(connection)
            bound = false
        }
        service = null
        super.onStop()
    }

    override fun onDestroy() {
        // Sessions outlive the Activity: do not leave them pointing at this view
        layout.screen.attach(null)
        super.onDestroy()
    }

    // ---- Privacy.Listener ----

    /** Called by the shared gate only when this resumed page can be used. */
    override fun onPrivacyUnlocked() {
        onNotice()
        deliverClipboardRead()
    }

    // ---- Permission prompts ----

    private fun permissionPrompts(): List<TerminalLayout.Prompt> {
        fun prompt(
            @StringRes message: Int,
            @StringRes dismissLabel: Int,
            dismissedKey: String,
            granted: () -> Boolean,
            enable: () -> Unit,
        ) = TerminalLayout.Prompt(
            message = message,
            dismissLabel = dismissLabel,
            isNeeded = { !granted() && !getPreferences(MODE_PRIVATE).getBoolean(dismissedKey, false) },
            onEnable = {
                if (Privacy.locked(this)) return@Prompt
                closeTabList()
                enable()
            },
            onDismiss = {
                if (Privacy.locked(this)) return@Prompt
                getPreferences(MODE_PRIVATE).edit { putBoolean(dismissedKey, true) }
                layout.updatePrompts()
            },
        )
        return listOf(
            prompt(
                R.string.notification_prompt,
                R.string.notification_prompt_dismiss,
                PREF_DISMISSED_NOTIFICATION_PROMPT,
                { NotificationPermission.enabled(this) },
                { NotificationPermission.enable(this, requestPermission) },
            ),
            prompt(
                R.string.battery_prompt,
                R.string.battery_prompt_dismiss,
                PREF_DISMISSED_BATTERY_PROMPT,
                { BatteryOptimization.isExempt(this) },
                { BatteryOptimization.requestExemption(this) },
            ),
            prompt(
                R.string.local_network_prompt,
                R.string.local_network_prompt_dismiss,
                PREF_DISMISSED_LOCAL_NETWORK_PROMPT,
                { LocalNetworkPermission.granted(this) },
                { LocalNetworkPermission.enable(this, requestPermission) },
            ),
        )
    }

    // ---- TerminalService.Listener ----

    override fun onProgress(text: String) {
        val bk = service?.backup
        layout.showStatus(
            text = text,
            progressPercent = bk?.percent,
            onCancel = bk?.takeIf { it.canCancel }?.let { { service?.cancelBackup() } },
        )
    }

    override fun onMachineReady(error: String?) {
        val s = service ?: return
        if (error != null) {
            layout.showStatus(getString(R.string.start_failed, error))
            return
        }
        layout.showTerminal()
        if (showRequestedTab()) return
        if (s.sessions.isEmpty()) {
            newSession()
        } else {
            // The tab this activity shows; for a new one (recreated, or opened again after Back
            // finished the last one), the tab the last one showed; after tabs were restored from
            // a kill, the one that was being viewed then; else the last
            show(
                current?.takeIf { it in s.sessions } ?: s.current?.takeIf { it in s.sessions }
                    ?: s.focus?.takeIf { it in s.sessions } ?: s.sessions.last(),
            )
        }
    }

    override fun onSessionsChanged() {
        val s = service ?: return
        if (current != null && current !in s.sessions) {
            // The current tab was closed: show the one after it, now in its place (the one before
            // when it was the last)
            current = null
            s.sessions.getOrNull(currentIndex.coerceAtMost(s.sessions.lastIndex))?.let { show(it, keepTabList = true) }
        }
        if (s.sessions.isEmpty() && s.machine != 0L) {
            // The last tab was closed: the UI exits. The service stays in the background while it
            // still has guest processes (services started by OpenRC and so on), and exits by itself
            // when there are none (the android/service map)
            finish()
            return
        }
        renderTabs()
    }

    /** The program in the tab shown rang the bell (the service sends only those). */
    override fun onBell() = layout.screen.bell()

    override fun onOpenUrl(url: String): Boolean = !Privacy.locked(this) && hasWindowFocus() && links.openBrowser(url)

    /**
     * Claim the current tab's OSC 52 reads before accessing the clipboard. An empty clipboard
     * gets an immediate reply. For text, the preview stays open until answered or dismissed.
     */
    override fun onClipboardRead(sessionId: Int): Boolean {
        val session = current?.takeIf { it.id == sessionId } ?: return false
        if (service?.current !== session) return false
        if (clipboardQuestion != null) return session.clipboardReads.promptActive
        val claimed = session.clipboardReads.beginPrompt(
            resumed = lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED),
            focused = hasWindowFocus(),
            locked = Privacy.locked(this),
            dismiss = {
                val dialog = clipboardQuestion
                clipboardQuestion = null
                dialog?.dismiss()
            },
        )
        if (!claimed) return false
        val clip = getSystemService(ClipboardManager::class.java).primaryClip?.takeIf { it.itemCount > 0 }
        val text = clip?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (text.isEmpty()) {
            session.answerClipboardRead("")
            return true
        }
        confirmClipboardRead(session, text)
        return true
    }

    /** A tab's reports changed: refresh the bar, the open list and the progress line. */
    override fun onTabStatus() {
        layout.tabBar.refreshStatus()
        layout.tabList.refreshStatus()
        layout.progressLine.show(current?.progress, jump = false)
    }

    /** Settings changed while this activity is visible too (split screen). */
    override fun onSettingsChanged() {
        if (recreateIfThemeChanged()) return
        layout.screen.setFillWide(Settings.fillWide(this))
        val englishKeyboard = Settings.englishKeyboard(this)
        layout.screen.setEnglishKeyboard(englishKeyboard)
        layout.searchBar.setEnglishKeyboard(englishKeyboard)
        val showTabList = Settings.showTabList(this)
        if (!showTabList) closeTabList()
        layout.tabBar.setListVisible(showTabList)
    }

    /**
     * A service notice: a backup result (toast), or a distro-switch or setup failure (dialog).
     */
    override fun onNotice() {
        if (Privacy.locked(this)) return
        val notice = service?.takeNotice() ?: return
        if (notice.toast) {
            showToast(notice.text, long = true)
        } else {
            MaterialAlertDialogBuilder(this)
                .setMessage(notice.text)
                .setPositiveButton(android.R.string.ok, null)
                .showPrivate()
        }
    }

    override fun onRestarting() {
        portMappingsDialog?.dismiss()
        closeTabList()
        closeSearch()
        current = null
        layout.tabBar.setDisplayVisible(false)
        layout.progressLine.show(null, jump = true)
        layout.screen.attach(null)
        layout.showStatus(getString(R.string.restarting))
    }

    override fun onDisplayWindowsChanged(count: Int, activeId: Long, openedFirst: Boolean) {
        layout.tabBar.setDisplayVisible(count > 0)
        if (openedFirst && lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED) && !Privacy.locked(this)) {
            openDisplay()
        }
    }

    override fun onExitAll() {
        finish()
    }

    private fun openDisplay() {
        if (Privacy.locked(this)) return
        val s = service ?: return
        if (!s.guiAvailable || s.displayWindowCount <= 0) return
        startActivity(
            Intent(this, DisplayActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_REORDER_TO_FRONT),
        )
    }

    // ---- Clipboard and notices ----

    private fun deliverClipboardRead() {
        current?.let { onClipboardRead(it.id) }
    }

    /** Settle the old session's reads before a switch or stop. A queued dismiss callback is stale. */
    private fun dismissClipboardQuestion() {
        if (clipboardQuestion != null) current?.clipboardReads?.denyPrompt()
    }

    private fun confirmClipboardRead(session: VtSession, text: String) {
        val preview = truncatePreview(text, CLIPBOARD_PREVIEW)
        fun mayAllow() = lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED) && !Privacy.locked(this)
        var allowed = false
        clipboardQuestion = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.clipboard_read_title)
            .setMessage(getString(R.string.clipboard_read, preview))
            .setPositiveButton(R.string.allow) { _, _ -> allowed = mayAllow() }
            .setNegativeButton(R.string.deny, null)
            .setOnDismissListener { dialog ->
                if (clipboardQuestion !== dialog) return@setOnDismissListener
                clipboardQuestion = null
                session.answerClipboardRead(if (allowed && mayAllow()) text else null)
                // The terminal takes the keyboard again
                layout.screen.requestFocus()
                deliverClipboardRead()
            }
            .showPrivate()
    }

    /**
     * A notice from the extra keys or links, replacing the previous toast;
     * [long] for text that takes a while to read.
     */
    private fun showToast(text: String, long: Boolean = false) {
        if (Privacy.locked(this)) return
        toast?.cancel()
        toast = Toast.makeText(this, text, if (long) Toast.LENGTH_LONG else Toast.LENGTH_SHORT).apply { show() }
    }

    // ---- Sessions ----

    /**
     * Opens a tab in the current tab's directory (that of the program in its foreground, the shell
     * at its prompt), as Ghostty's new tabs inherit the working directory; with no current tab, or
     * one whose shell has ended, in the home directory.
     */
    private fun newSession() {
        val s = service ?: return
        if (s.machine == 0L) return
        show(s.createSession(cwd = current?.cwd()))
    }

    /**
     * Shows the tab a notification named ([requestedTab]) once the kernel is ready; false when
     * there is none, or it has closed.
     */
    private fun showRequestedTab(): Boolean {
        val s = service ?: return false
        if (requestedTab < 0 || s.machine == 0L) return false
        val session = s.sessions.firstOrNull { it.id == requestedTab }
        requestedTab = -1
        session?.let { show(it) }
        return session != null
    }

    private fun show(session: VtSession, keepTabList: Boolean = false) {
        if (!keepTabList) closeTabList()
        // A search belongs to the tab it was opened in
        closeSearch()
        current = session
        layout.progressLine.show(session.progress, jump = true)
        service?.current = session
        // Starts the shell once the view knows the grid (Host.onGrid)
        layout.screen.attach(session)
        layout.screen.requestFocus()
        renderTabs()
        deliverClipboardRead()
    }

    /**
     * Shows the tabs in the bar, the current one marked ([TabBarView.render]). Called whenever
     * tabs, titles or the current tab change.
     */
    private fun renderTabs() {
        val sessions = service?.sessions.orEmpty().toList()
        val shown = current?.takeIf { it in sessions }
        if (shown != null) currentIndex = sessions.indexOf(shown)
        layout.tabBar.render(sessions, shown)
        if (layout.tabList.isVisible) {
            if (sessions.isEmpty()) closeTabList() else layout.tabList.render(sessions, shown)
        }
    }

    private fun toggleTabList() {
        if (layout.tabList.isVisible) {
            closeTabList()
            return
        }
        if (Privacy.locked(this)) return
        val sessions = service?.sessions.orEmpty().toList()
        if (sessions.isEmpty()) return
        layout.tabList.open(sessions, current)
        layout.updateTabListControls()
        closeTabListOnBack.isEnabled = true
    }

    private fun closeTabList() {
        if (!layout.tabList.isVisible) return
        val hadFocus = layout.tabList.hasFocus()
        layout.tabList.close()
        layout.updateTabListControls()
        closeTabListOnBack.isEnabled = false
        if (hadFocus) layout.screen.requestFocus()
    }

    /**
     * Shows the tab [delta] places after the current one, going round from the last to the first;
     * false when there is no other tab to show.
     */
    private fun switchBy(delta: Int): Boolean {
        val sessions = service?.sessions ?: return false
        val i = sessions.indexOf(current)
        if (i < 0 || sessions.size < 2) return false
        show(sessions[Math.floorMod(i + delta, sessions.size)])
        return true
    }

    // ---- The menu and closing tabs ----

    /**
     * `⋮`: finding text in the current tab (none: disabled), clearing its screen (also disabled on
     * the alternate screen, where Ghostty's clear_screen does nothing) or resetting its terminal
     * (disabled before its shell starts), closing the other tabs (none other: disabled) or all of
     * them, keeping the screen on, current port mappings, and Settings.
     */
    private fun showMenu(anchor: View) {
        closeTabList()
        val sessions = service?.sessions.orEmpty().toList()
        val others = sessions.filter { it != current }
        val context = ContextThemeWrapper(this, R.style.ThemeOverlay_Appine_CheckPopup)
        PopupMenu(context, anchor, Gravity.END, 0, R.style.Widget_Appine_MorePopup).apply {
            menu.add(R.string.find).apply { isEnabled = current != null }.setOnMenuItemClickListener {
                openSearch()
                true
            }
            val terminal = current?.takeIf { it.tab != 0L }
            menu.add(R.string.clear_screen).apply { isEnabled = terminal != null && !layout.screen.altScreen }
                .setOnMenuItemClickListener {
                    terminal?.clear()
                    true
                }
            menu.add(R.string.reset_terminal).apply { isEnabled = terminal != null }.setOnMenuItemClickListener {
                terminal?.reset()
                true
            }
            menu.add(R.string.close_other_tabs).apply { isEnabled = others.isNotEmpty() }.setOnMenuItemClickListener {
                confirmClose(others)
                true
            }
            menu.add(R.string.close_all_tabs).apply { isEnabled = sessions.isNotEmpty() }.setOnMenuItemClickListener {
                confirmClose(sessions)
                true
            }
            menu.add(R.string.keep_screen_on).apply {
                isCheckable = true
                isChecked = keepScreenOn
            }.setOnMenuItemClickListener { item ->
                keepScreenOn = !item.isChecked
                item.isChecked = keepScreenOn
                getPreferences(MODE_PRIVATE).edit { putBoolean(PREF_KEEP_SCREEN_ON, keepScreenOn) }
                true
            }
            menu.add(R.string.port_mappings).setOnMenuItemClickListener {
                showPortMappings()
                true
            }
            menu.add(R.string.menu_settings).setOnMenuItemClickListener {
                startActivity(Intent(this@MainActivity, SettingsActivity::class.java))
                true
            }
            show()
        }
    }

    private fun showPortMappings() {
        if (Privacy.locked(this)) return
        val boundService = service
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.port_mappings)
            .setMessage(if (boundService == null) R.string.port_mappings_unavailable else R.string.port_mappings_loading)
            .setPositiveButton(R.string.copy_ip, null)
            .setNegativeButton(R.string.close, null)
            .setOnDismissListener { if (portMappingsDialog === it) portMappingsDialog = null }
            .showPrivate()
        portMappingsDialog = dialog
        val copy = dialog.getButton(AlertDialog.BUTTON_POSITIVE).also { it.isVisible = false }
        boundService?.portMappings { mappings, lanIp ->
            if (!dialog.isShowing) return@portMappings
            if (mappings == null || service !== boundService) {
                dialog.setMessage(getString(R.string.port_mappings_unavailable))
                return@portMappings
            }
            if (mappings.isEmpty()) {
                dialog.setMessage(getString(R.string.port_mappings_empty))
                return@portMappings
            }
            val rows = mappings.joinToString("\n") { mapping ->
                getString(R.string.port_mapping_row, mapping.protocol, mapping.phonePort, mapping.guestPort)
            }
            if (lanIp == null) {
                dialog.setMessage(rows)
            } else {
                dialog.setMessage(getString(R.string.phone_lan_ip, lanIp) + "\n" + rows)
                copy.setOnClickListener {
                    if (Privacy.locked(this)) return@setOnClickListener
                    copyLanIp(lanIp)
                    dialog.dismiss()
                }
                copy.isVisible = true
            }
        }
    }

    private fun copyLanIp(ip: String) {
        getSystemService(ClipboardManager::class.java).setPrimaryClip(
            ClipData.newPlainText(getString(R.string.copy_ip), ip),
        )
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) showToast(getString(R.string.address_copied))
    }

    private fun confirmClose(session: VtSession) = confirmClose(listOf(session))

    /**
     * Ask before closing any [busy][VtSession.busy] shell, since hanging it up usually ends its
     * programs.
     */
    private fun confirmClose(targets: List<VtSession>) {
        if (targets.none { it.busy }) {
            close(targets)
            return
        }
        val one = targets.size == 1
        MaterialAlertDialogBuilder(this)
            .setTitle(
                if (one) getString(R.string.close_tab_title)
                else resources.getQuantityString(R.plurals.close_tabs_title, targets.size, targets.size)
            )
            .setMessage(if (one) R.string.close_tab_message else R.string.close_tabs_message)
            .setPositiveButton(R.string.close) { _, _ ->
                // Some may have been closed meanwhile (their kernel restarting)
                close(targets.filter { service?.sessions?.contains(it) == true })
            }
            .setNegativeButton(android.R.string.cancel, null)
            // The terminal takes the keyboard again
            .setOnDismissListener { layout.screen.requestFocus() }
            .showPrivate()
    }

    /**
     * Closes [targets], the current tab last: closed earlier, it would have another tab shown (and
     * its shell started) only to close that one too.
     */
    private fun close(targets: List<VtSession>) {
        targets.sortedBy { it == current }.forEach { close(it) }
    }

    private fun close(session: VtSession) {
        service?.removeSession(session)
    }

    // ---- Finding text ----

    /**
     * Puts the search bar in the tab bar's place, with the keyboard on it, to search the current
     * tab (the same height, so the terminal keeps its rows); Back closes it.
     */
    private fun openSearch() {
        if (current == null) return
        closeTabList()
        layout.keys.cancelPresses()
        layout.tabBar.isVisible = false
        layout.searchBar.open()
        closeSearchOnBack.isEnabled = true
    }

    /** Ends the search and brings the tab bar back; the terminal takes the keyboard again. */
    private fun closeSearch() {
        if (!layout.searchBar.isVisible) return
        layout.keys.cancelPresses()
        layout.searchBar.isVisible = false
        layout.tabBar.isVisible = true
        layout.screen.endSearch()
        layout.screen.requestFocus()
        closeSearchOnBack.isEnabled = false
    }

    // ---- Keyboard shortcuts ----

    // FragmentActivity inherits this public framework override from the restricted core base.
    @SuppressLint("RestrictedApi")
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (Privacy.locked(this)) return true
        if (event.keyCode == KeyEvent.KEYCODE_ESCAPE &&
            (layout.tabList.isVisible || layout.searchBar.isVisible || KeyEvent.KEYCODE_ESCAPE in shortcutKeys)
        ) {
            if (event.action == KeyEvent.ACTION_DOWN) {
                if (layout.tabList.isVisible) closeTabList() else if (layout.searchBar.isVisible) closeSearch()
                shortcutKeys.add(event.keyCode)
            } else if (event.action == KeyEvent.ACTION_UP) {
                shortcutKeys.remove(event.keyCode)
            }
            return true
        }
        if (event.action == KeyEvent.ACTION_DOWN && (shortcut(event) || volumeKey(event))) {
            shortcutKeys.add(event.keyCode)
            return true
        }
        // Its release too, or the terminal would send a release (Kitty protocol) for a key it never
        // saw pressed
        if (event.action == KeyEvent.ACTION_UP && shortcutKeys.remove(event.keyCode)) {
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    /** Lists the shortcuts in the system's keyboard shortcuts screen (Meta+/). */
    override fun onProvideKeyboardShortcuts(data: MutableList<KeyboardShortcutGroup>, menu: Menu?, deviceId: Int) {
        val ctrl = KeyEvent.META_CTRL_ON
        val ctrlShift = KeyEvent.META_CTRL_ON or KeyEvent.META_SHIFT_ON
        data.add(
            KeyboardShortcutGroup(
                getString(R.string.shortcuts_tabs),
                listOf(
                    KeyboardShortcutInfo(getString(R.string.new_tab), KeyEvent.KEYCODE_T, ctrlShift),
                    KeyboardShortcutInfo(getString(R.string.close_tab), KeyEvent.KEYCODE_W, ctrlShift),
                    KeyboardShortcutInfo(getString(R.string.next_tab), KeyEvent.KEYCODE_TAB, ctrl),
                    KeyboardShortcutInfo(getString(R.string.previous_tab), KeyEvent.KEYCODE_TAB, ctrlShift),
                ),
            ),
        )
        data.add(
            KeyboardShortcutGroup(
                getString(R.string.shortcuts_terminal),
                listOf(
                    KeyboardShortcutInfo(getString(R.string.find), KeyEvent.KEYCODE_F, ctrlShift),
                    KeyboardShortcutInfo(getString(R.string.previous_prompt), KeyEvent.KEYCODE_DPAD_UP, ctrlShift),
                    KeyboardShortcutInfo(getString(R.string.next_prompt), KeyEvent.KEYCODE_DPAD_DOWN, ctrlShift),
                ),
            ),
        )
    }

    /**
     * The shortcuts of a hardware keyboard, as in desktop terminals: Ctrl+Shift+T opens a tab,
     * Ctrl+Shift+W closes the current one, Ctrl+Tab and Ctrl+Shift+Tab show the next and the
     * previous one (going round), Ctrl+Shift+F finds text in it and Ctrl+Shift+↑ and ↓ scroll to
     * the previous and the next prompt (as in Ghostty on Linux; on the alternate screen, which has
     * no prompts, they go to the program). They are taken before the terminal sees them; false for
     * any other key.
     */
    private fun shortcut(event: KeyEvent): Boolean {
        if (!event.isCtrlPressed || event.isAltPressed || event.isMetaPressed) return false
        // Holding Ctrl+Tab or a jump keeps going; holding the others acts once
        val first = event.repeatCount == 0
        when {
            event.keyCode == KeyEvent.KEYCODE_TAB -> switchBy(if (event.isShiftPressed) -1 else 1)
            !event.isShiftPressed -> return false
            event.keyCode == KeyEvent.KEYCODE_T -> if (first) newSession()
            event.keyCode == KeyEvent.KEYCODE_W -> if (first) current?.let(::confirmClose)
            event.keyCode == KeyEvent.KEYCODE_F -> if (first) openSearch()
            event.keyCode == KeyEvent.KEYCODE_DPAD_UP -> return layout.screen.jumpToPrompt(-1)
            event.keyCode == KeyEvent.KEYCODE_DPAD_DOWN -> return layout.screen.jumpToPrompt(1)
            else -> return false
        }
        return true
    }

    /**
     * The volume keys switch tabs while Settings has them do so ([Settings.volumeKeysSwitchTabs], on
     * by default): up shows the previous tab and down the next, going round, once per press (a held
     * key's repeats are swallowed). With no other tab to show, or with the setting off, they are
     * left to the system, which changes the volume. False for any other key.
     */
    private fun volumeKey(event: KeyEvent): Boolean {
        val delta = when (event.keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> -1
            KeyEvent.KEYCODE_VOLUME_DOWN -> 1
            else -> return false
        }
        // Repeats follow the press: swallowed after a switch, else the volume keeps changing
        if (event.repeatCount > 0) return event.keyCode in shortcutKeys
        if (!Settings.volumeKeysSwitchTabs(this) || !switchBy(delta)) return false
        layout.screen.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
        return true
    }

    // ---- Font preferences ----

    /**
     * The terminal's font size in pixels. It is kept in dp, so that after a display size change
     * (which recreates this activity) the text keeps its size relative to the rest; a size kept in
     * pixels by earlier versions is taken at the current density and kept in dp from then on.
     */
    private fun savedFontSize(): Float {
        val prefs = getPreferences(MODE_PRIVATE)
        val density = resources.displayMetrics.density
        if (prefs.contains(PREF_FONT_SIZE_PX)) {
            val dp = prefs.getInt(PREF_FONT_SIZE_PX, 0) / density
            prefs.edit {
                putFloat(PREF_FONT_SIZE, dp)
                remove(PREF_FONT_SIZE_PX)
            }
        }
        return prefs.getFloat(PREF_FONT_SIZE, DEFAULT_FONT_DP) * density
    }

    // ---- The views' targets ----

    /** The [VtView]'s side: starting the shell, input, zoom and the extra keys' modifiers. */
    private inner class Host : VtView.Host {
        override fun onGrid(cols: Int, rows: Int, cellWidth: Int, cellHeight: Int) {
            current?.start(cols, rows, cellWidth, cellHeight)
        }

        override fun onInput(data: ByteArray) {
            if (Privacy.locked(this@MainActivity)) return
            val session = current ?: return
            if (session.isRunning) {
                session.write(data)
            } else if (data.any { it == '\r'.code.toByte() || it == '\n'.code.toByte() }) {
                // When the session has ended, Enter (from a key or the IME) closes it
                close(session)
            }
        }

        override fun onFocus(session: VtSession, data: ByteArray) {
            if (Privacy.locked(this@MainActivity)) return
            if (session.isRunning) session.write(data)
        }

        override fun onZoom(fontPx: Int) {
            getPreferences(MODE_PRIVATE).edit { putFloat(PREF_FONT_SIZE, fontPx / resources.displayMetrics.density) }
        }

        override val ctrl: Boolean get() = layout.keys.ctrl
        override val alt: Boolean get() = layout.keys.alt
        override val shift: Boolean get() = layout.keys.shift

        override fun modifiersUsed() = layout.keys.modifiersUsed()

        override fun onSearchCount(total: Int, selected: Int) = layout.searchBar.setCount(total, selected)

        override fun onBackgroundColor(color: Int) = updateTerminalBackground(color)

        override fun onLink(uri: String) = links.open(uri)
    }

    /** Taps on numbered sessions and the session-list, close, new-session and overflow controls. */
    private inner class Bar : TabBarView.Target {
        override fun listTabs() = toggleTabList()

        override fun show(session: VtSession) = this@MainActivity.show(session)

        override fun closeCurrent() {
            closeTabList()
            current?.let(::confirmClose)
        }

        override fun newTab() = newSession()

        override fun openDisplay() {
            closeTabList()
            this@MainActivity.openDisplay()
        }

        override fun menu(anchor: View) = showMenu(anchor)
    }

    /** List rows retain session identity while updates can change their positions. */
    private inner class Tabs : TabListView.Target {
        override fun show(session: VtSession) {
            if (canUse(session)) this@MainActivity.show(session)
        }

        override fun close(session: VtSession) {
            if (canUse(session)) confirmClose(session)
        }

        override fun dismiss() = closeTabList()

        private fun canUse(session: VtSession) =
            !Privacy.locked(this@MainActivity) && service?.sessions?.contains(session) == true
    }

    /** The search bar's text and buttons go to the view, which searches the current tab. */
    private inner class Find : SearchBarView.Target {
        override fun search(needle: String) = layout.screen.search(needle)

        override fun step(older: Boolean) = layout.screen.searchStep(older)

        override fun close() = closeSearch()
    }

    /**
     * The extra keys go to the search bar while its input has focus (never leaking to the
     * terminal), and otherwise to the terminal view, which reads the one-shot modifiers through
     * [Host].
     */
    private inner class Keys : ExtraKeysView.Target {
        override fun key(keyCode: Int) {
            SearchExtraKeys.routeKey(
                keyCode = keyCode,
                locked = Privacy.locked(this@MainActivity),
                searchFocused = layout.searchBar.hasInputFocus,
                onBeforeDispatch = ::closeTabList,
                onSearchKey = { layout.searchBar.extraKey(it, layout.keys.ctrl, layout.keys.alt, layout.keys.shift) },
                onTerminalKey = layout.screen::press,
                onSearchModifiersUsed = layout.keys::modifiersUsed,
            )
        }

        override fun text(text: String) {
            SearchExtraKeys.routeText(
                text = text,
                locked = Privacy.locked(this@MainActivity),
                searchFocused = layout.searchBar.hasInputFocus,
                onBeforeDispatch = ::closeTabList,
                onSearchText = { layout.searchBar.extraText(it, layout.keys.ctrl, layout.keys.alt) },
                onTerminalText = layout.screen::type,
                onSearchModifiersUsed = layout.keys::modifiersUsed,
            )
        }

        override fun notice(text: String) = showToast(text)
    }

    companion object {
        /** A [VtSession.id]: the tab to show (a tab's notification, from the service). */
        const val EXTRA_TAB = "tab"

        /** The terminal's font size in dp (a float). */
        private const val PREF_FONT_SIZE = "font_size_dp"

        /** The font size in pixels, as versions before [PREF_FONT_SIZE] kept it (an int). */
        private const val PREF_FONT_SIZE_PX = "font_size"

        private const val PREF_KEEP_SCREEN_ON = "keep_screen_on"
        private const val PREF_DISMISSED_BATTERY_PROMPT = "dismissed_battery_prompt"
        private const val PREF_DISMISSED_LOCAL_NETWORK_PROMPT = "dismissed_local_network_prompt"
        private const val PREF_DISMISSED_NOTIFICATION_PROMPT = "dismissed_notification_prompt"

        private const val DEFAULT_FONT_DP = 12f

        /**
         * Characters of the clipboard shown when asking whether a program may read it, as many as
         * of a paste (VtView).
         */
        private const val CLIPBOARD_PREVIEW = 300
    }
}
