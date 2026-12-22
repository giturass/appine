package io.github.mthli.appine

import android.Manifest
import android.app.Activity
import android.app.NotificationManager
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.activity.result.ActivityResultLauncher
import androidx.core.content.edit
import android.provider.Settings as SystemSettings

/** The banner and Settings share one request history and the same system-settings fallback. */
internal object NotificationPermission {
    fun initialize(context: Context) {
        val preferences = context.activityPreferences()
        if (preferences.contains(REQUESTED)) return
        // Older versions requested on startup without saving the attempt. An upgrade may
        // inherit a permanent denial, indistinguishable from a first request via rationale.
        val installed = context.packageManager.getPackageInfo(context.packageName, 0)
        preferences.edit {
            putBoolean(REQUESTED, installed.lastUpdateTime > installed.firstInstallTime)
        }
    }

    fun enabled(context: Context): Boolean =
        context.getSystemService(NotificationManager::class.java).areNotificationsEnabled()

    fun enable(activity: Activity, request: ActivityResultLauncher<String>) {
        if (Privacy.locked(activity) || enabled(activity)) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            activity.requestPermissionOnce(Manifest.permission.POST_NOTIFICATIONS, REQUESTED, request)
        ) {
            return
        }
        val intent = Intent(SystemSettings.ACTION_APP_NOTIFICATION_SETTINGS)
            .putExtra(SystemSettings.EXTRA_APP_PACKAGE, activity.packageName)
        try {
            activity.startActivity(intent)
        } catch (_: ActivityNotFoundException) {
            activity.openPackageSettings(SystemSettings.ACTION_APPLICATION_DETAILS_SETTINGS)
        }
    }

    private const val REQUESTED = "requested_notifications"
}
