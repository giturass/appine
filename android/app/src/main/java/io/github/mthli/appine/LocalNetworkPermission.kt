package io.github.mthli.appine

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.result.ActivityResultLauncher
import android.provider.Settings as SystemSettings

/**
 * Local network access for the guest (Android 17 and later).
 *
 * Android 17 (API 37) blocks an app's traffic to local network addresses unless the runtime
 * permission `ACCESS_LOCAL_NETWORK` is granted, and this app targets 37. The guest's sockets are
 * the app's own host sockets, so one grant covers every program a session runs (ping, ssh, SMB, a
 * LAN package mirror). Releases before 17 grant the same access implicitly through `INTERNET`.
 *
 * The terminal banner and Settings share one request history and the same system-settings fallback.
 */
internal object LocalNetworkPermission {
    /** Whether the guest may reach local network addresses now. */
    fun granted(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < 37) return true
        return context.checkSelfPermission(Manifest.permission.ACCESS_LOCAL_NETWORK) ==
            PackageManager.PERMISSION_GRANTED
    }

    /**
     * Requests the permission on an explicit user tap: launches the runtime dialog once, then
     * opens the app's system settings on later taps. A dismissed dialog counts as an attempt.
     * Never acts while locked, before Android 17, or when already granted.
     */
    fun enable(activity: Activity, request: ActivityResultLauncher<String>) {
        if (Privacy.locked(activity) || granted(activity)) return
        if (Build.VERSION.SDK_INT >= 37 &&
            activity.requestPermissionOnce(Manifest.permission.ACCESS_LOCAL_NETWORK, REQUESTED, request)
        ) {
            return
        }
        activity.openPackageSettings(SystemSettings.ACTION_APPLICATION_DETAILS_SETTINGS)
    }

    private const val REQUESTED = "requested_local_network"
}
