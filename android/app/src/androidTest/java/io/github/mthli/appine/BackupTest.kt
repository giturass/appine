package io.github.mthli.appine

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.net.Uri
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import androidx.core.content.edit
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.junit.runner.RunWith
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.zip.GZIPOutputStream

/**
 * End-to-end backup export, import, validation, swap, Privacy mode separation, and TerminalService
 * lifecycle tests on Android.
 */
@RunWith(AndroidJUnit4::class)
class BackupTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context = instrumentation.targetContext

    private fun tempDir(prefix: String): File =
        File(context.cacheDir, "$prefix-${System.nanoTime()}").apply {
            deleteRecursively()
            mkdirs()
        }

    private fun tarGz(entries: List<TarEntry>): ByteArray {
        val tar = ByteArrayOutputStream()
        for (entry in entries) {
            val header = ByteArray(512)
            fun putAscii(off: Int, text: String) {
                val bytes = text.toByteArray(Charsets.UTF_8)
                System.arraycopy(bytes, 0, header, off, bytes.size)
            }
            fun putOctal(off: Int, len: Int, value: Long) {
                val s = java.lang.Long.toOctalString(value).padStart(len - 1, '0')
                putAscii(off, s)
            }
            putAscii(0, entry.path)
            putOctal(100, 8, entry.mode.toLong())
            putOctal(108, 8, 0)
            putOctal(116, 8, 0)
            putOctal(124, 12, entry.data.size.toLong())
            putOctal(136, 12, 1_700_000_000L)
            for (i in 148 until 156) header[i] = ' '.code.toByte()
            header[156] = entry.typeFlag.code.toByte()
            putAscii(257, "ustar\u0000")
            putAscii(263, "00")
            var sum = 0
            for (b in header) sum += b.toInt() and 0xff
            putOctal(148, 7, sum.toLong())
            header[155] = ' '.code.toByte()
            tar.write(header)
            if (entry.data.isNotEmpty()) {
                tar.write(entry.data)
                val rem = entry.data.size % 512
                if (rem != 0) tar.write(ByteArray(512 - rem))
            }
        }
        tar.write(ByteArray(1024))
        val out = ByteArrayOutputStream()
        GZIPOutputStream(out).use { it.write(tar.toByteArray()) }
        return out.toByteArray()
    }

    private class TarEntry(
        val path: String,
        val typeFlag: Char,
        val mode: Int,
        val data: ByteArray = ByteArray(0),
    )

    private fun elfHeader(machine: Short): ByteArray {
        val elf = ByteArray(64)
        elf[0] = 0x7f
        elf[1] = 'E'.code.toByte()
        elf[2] = 'L'.code.toByte()
        elf[3] = 'F'.code.toByte()
        elf[4] = 2 // ELFCLASS64
        elf[5] = 1 // ELFDATA2LSB
        elf[6] = 1
        val bb = ByteBuffer.wrap(elf).order(ByteOrder.LITTLE_ENDIAN)
        bb.putShort(16, 3) // ET_DYN
        bb.putShort(18, machine)
        return elf
    }

    @Test
    fun exportAndImportRoundTripSwapsStorePreservesExclusionsAndRunsGuest() {
        val work = tempDir("backup-roundtrip")
        val srcStore = File(work, "src")
        val dstStore = File(work, "dst")
        val archive = File(work, "backup.tar.gz")
        var handle = 0L
        try {
            Rootfs.prepare(context, Rootfs.Distro.ALPINE, store = srcStore)
            Native.writeFile(srcStore.path, "/root/custom.txt", "hello-backup\n".toByteArray(), 0x1a4, true)
            Native.writeFile(srcStore.path, "/tmp/transient.txt", "drop-me".toByteArray(), 0x1a4, true)
            Native.writeFile(srcStore.path, "/etc/appine/browser", "12345\ntoken\n".toByteArray(), 0x1a4, true)

            // Seed dstStore with a different store so importBackup exercises atomic swap.
            Rootfs.prepare(context, Rootfs.Distro.ALPINE, store = dstStore)
            Native.writeFile(dstStore.path, "/root/stale.txt", "old".toByteArray(), 0x1a4, true)

            val exportCancel = Native.newCancelFlag()
            val progressCalls = AtomicInteger(0)
            try {
                ParcelFileDescriptor.open(
                    archive,
                    ParcelFileDescriptor.MODE_WRITE_ONLY or ParcelFileDescriptor.MODE_CREATE or ParcelFileDescriptor.MODE_TRUNCATE,
                ).use { pfd ->
                    Rootfs.exportBackup(context, pfd, exportCancel, BackupProgress { _, _, _ ->
                        progressCalls.incrementAndGet()
                    }, store = srcStore)
                }
            } finally {
                Native.freeCancelFlag(exportCancel)
            }
            assertTrue("Export archive must be non-empty", archive.length() > 0)
            assertTrue("Export must report progress", progressCalls.get() > 0)

            val genBefore = Rootfs.generation
            val importCancel = Native.newCancelFlag()
            val distro = try {
                ParcelFileDescriptor.open(archive, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
                    Rootfs.importBackup(context, pfd, importCancel, null, store = dstStore)
                }
            } finally {
                Native.freeCancelFlag(importCancel)
            }
            assertEquals(Rootfs.Distro.ALPINE, distro)
            assertTrue("Import swap must advance Rootfs.generation", Rootfs.generation > genBefore)

            // Verify custom file survived, old dst file is gone, and exclusions took effect.
            assertEquals("hello-backup\n", Native.readFile(dstStore.path, "/root/custom.txt")?.decodeToString())
            assertNull(Native.readFile(dstStore.path, "/root/stale.txt"))
            assertNull(Native.readFile(dstStore.path, "/tmp/transient.txt"))
            assertNull(Native.readFile(dstStore.path, "/etc/appine/browser"))

            // Boot the restored store and verify /bin/sh executes cleanly.
            handle = Native.start(dstStore.path, 1, false)
            val console = Native.openConsole(handle, 24, 80)
            try {
                val pid = Native.spawn(
                    handle,
                    console,
                    "/bin/sh",
                    arrayOf("sh", "-c", "cat /root/custom.txt"),
                    ConsolePty.ENVIRONMENT,
                )
                val out = ByteArrayOutputStream()
                val buf = ByteArray(1024)
                while (true) {
                    val n = Native.read(handle, console, buf)
                    if (n <= 0) break
                    out.write(buf, 0, n)
                }
                assertEquals(0, Native.waitFor(handle, pid))
                assertTrue(out.toString("UTF-8").contains("hello-backup"))
            } finally {
                Native.closeConsole(handle, console)
            }
        } finally {
            if (handle != 0L) Native.stop(handle)
            work.deleteRecursively()
        }
    }

    @Test
    fun failedOrCancelledImportLeavesExistingStoreIntact() {
        val work = tempDir("backup-rollback")
        val store = File(work, "rootfs")
        try {
            Rootfs.prepare(context, Rootfs.Distro.ALPINE, store = store)
            Native.writeFile(store.path, "/root/keep.txt", "intact".toByteArray(), 0x1a4, true)
            val genBefore = Rootfs.generation

            fun tryImport(file: File, cancelBefore: Boolean = false): Throwable {
                val flag = Native.newCancelFlag()
                if (cancelBefore) Native.cancelFlag(flag)
                return try {
                    ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY).use { pfd ->
                        Rootfs.importBackup(context, pfd, flag, null, store = store)
                    }
                    fail("Expected import to fail for ${file.name}")
                    AssertionError()
                } catch (t: Throwable) {
                    t
                } finally {
                    Native.freeCancelFlag(flag)
                }
            }

            // 1. Corrupt non-gzip data
            val corrupt = File(work, "corrupt.tar.gz").apply { writeText("not a gzip archive") }
            assertTrue(tryImport(corrupt) is IOException)
            assertFalse(File(work, "rootfs.tmp").exists())

            // 2. Wrong architecture (x86_64 ELF)
            val wrongArch = File(work, "x86.tar.gz").apply {
                writeBytes(
                    tarGz(
                        listOf(
                            TarEntry("etc/", '5', 0x1ed),
                            TarEntry("etc/alpine-release", '0', 0x1a4, "3.24\n".toByteArray()),
                            TarEntry("etc/passwd", '0', 0x1a4, "root:x:0:0:root:/root:/bin/sh\n".toByteArray()),
                            TarEntry("bin/", '5', 0x1ed),
                            TarEntry("bin/sh", '0', 0x1ed, elfHeader(62)),
                        ),
                    ),
                )
            }
            val archErr = tryImport(wrongArch)
            assertTrue("Expected BackupError, got $archErr", archErr is Rootfs.BackupError)
            assertEquals(Rootfs.BackupFailure.WRONG_ARCHITECTURE, (archErr as Rootfs.BackupError).failure)
            assertFalse(File(work, "rootfs.tmp").exists())

            // 3. Unsupported distro (no alpine-release or debian_version)
            val unknownDistro = File(work, "unknown.tar.gz").apply {
                writeBytes(
                    tarGz(
                        listOf(
                            TarEntry("etc/", '5', 0x1ed),
                            TarEntry("etc/passwd", '0', 0x1a4, "root:x:0:0:root:/root:/bin/sh\n".toByteArray()),
                            TarEntry("bin/", '5', 0x1ed),
                            TarEntry("bin/sh", '0', 0x1ed, elfHeader(183)),
                        ),
                    ),
                )
            }
            val distroErr = tryImport(unknownDistro)
            assertTrue("Expected BackupError, got $distroErr", distroErr is Rootfs.BackupError)
            assertEquals(Rootfs.BackupFailure.UNSUPPORTED_DISTRO, (distroErr as Rootfs.BackupError).failure)
            assertFalse(File(work, "rootfs.tmp").exists())

            // 4. Cancelled import
            val cancelErr = tryImport(unknownDistro, cancelBefore = true)
            assertTrue("Expected Cancelled, got $cancelErr", cancelErr is Rootfs.Cancelled)
            assertFalse(File(work, "rootfs.tmp").exists())

            // Existing store and generation remained untouched through every failure.
            assertEquals(genBefore, Rootfs.generation)
            assertEquals("intact", Native.readFile(store.path, "/root/keep.txt")?.decodeToString())
        } finally {
            work.deleteRecursively()
        }
    }

    @Test
    fun privacyBackupAuthorizationIsIsolatedFromLogsAndRejectsLockedCallbacks() {
        val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)
        val prevPrivacy = Settings.privacyMode(context)
        prefs.edit(commit = true) { putBoolean("privacy_mode", false) }
        try {
            // While unlocked (privacy off), EXPORT_LOGS auth cannot be used for EXPORT_BACKUP and vice versa.
            ActivityScenario.launch<SettingsActivity>(Intent(context, SettingsActivity::class.java)).use { scenario ->
                scenario.onActivity { activity ->
                    val logCheck = Privacy.ExportAuthorization(0, false, Privacy.Purpose.EXPORT_LOGS)
                    val backupCheck = Privacy.ExportAuthorization(0, false, Privacy.Purpose.EXPORT_BACKUP)
                    assertEquals(Privacy.Purpose.EXPORT_LOGS, logCheck.purpose)
                    assertEquals(Privacy.Purpose.EXPORT_BACKUP, backupCheck.purpose)
                    // Cross-purpose check must always fail regardless of epoch.
                    assertFalse(Privacy.canExport(activity, logCheck, Privacy.Purpose.EXPORT_BACKUP))
                    assertFalse(Privacy.canExport(activity, backupCheck, Privacy.Purpose.EXPORT_LOGS))
                }
            }

            // Under privacy mode, locked and stale callbacks cannot arm backup export.
            prefs.edit(commit = true) { putBoolean("privacy_mode", true) }
            ActivityScenario.launch<SettingsActivity>(Intent(context, SettingsActivity::class.java)).use { scenario ->
                scenario.onActivity { activity ->
                    assertTrue(Privacy.locked(activity))
                    val stale = Privacy.ExportAuthorization(-1, true, Privacy.Purpose.EXPORT_BACKUP)
                    assertFalse(Privacy.canExport(activity, stale, Privacy.Purpose.EXPORT_BACKUP))
                    activity.onBackupExportAuthorized(stale)
                    activity.onPrivacyUnlocked()
                }
            }
        } finally {
            prefs.edit(commit = true) { putBoolean("privacy_mode", prevPrivacy) }
        }
    }

    @Test
    fun serviceExportImportLifecycleShutsDownRestartsAndResetsLoginOnImport() {
        val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)
        val prevLogin = Settings.login(context)
        val prevPrivacy = Settings.privacyMode(context)
        val work = tempDir("backup-service")
        val archive = File(work, "service-backup.tar.gz")
        val corrupt = File(work, "service-corrupt.tar.gz").apply { writeText("corrupt") }
        prefs.edit(commit = true) { putBoolean("privacy_mode", false) }

        val boundLatch = CountDownLatch(1)
        var service: TerminalService? = null
        val conn = object : ServiceConnection {
            override fun onServiceConnected(name: ComponentName, binder: IBinder) {
                service = (binder as TerminalService.LocalBinder).service
                boundLatch.countDown()
            }

            override fun onServiceDisconnected(name: ComponentName) {
                service = null
            }
        }

        val intent = Intent(context, TerminalService::class.java)
        context.startForegroundService(intent)
        assertTrue(context.bindService(intent, conn, Context.BIND_AUTO_CREATE))
        try {
            assertTrue("Service failed to bind", boundLatch.await(10, TimeUnit.SECONDS))
            val s = checkNotNull(service)

            // Wait until the service has a running kernel.
            val deadline = SystemClock.elapsedRealtime() + 60_000L
            while (s.machine == 0L && SystemClock.elapsedRealtime() < deadline) {
                SystemClock.sleep(100)
            }
            assertTrue("Kernel must be running before backup", s.machine != 0L)
            assertTrue(s.canExport)
            assertTrue(s.canImport)

            fun runServiceOp(start: () -> Boolean): Pair<TerminalService.Notice?, Boolean> {
                val restarted = CountDownLatch(1)
                val ready = CountDownLatch(1)
                var readyErr: String? = null
                val listener = object : TerminalService.Listener {
                    override fun onRestarting() { restarted.countDown() }
                    override fun onMachineReady(error: String?) {
                        readyErr = error
                        ready.countDown()
                    }
                }
                var started = false
                instrumentation.runOnMainSync {
                    s.addListener(listener)
                    started = start()
                }
                assertTrue("Expected service backup job to start", started)
                assertTrue("Expected onRestarting", restarted.await(10, TimeUnit.SECONDS))
                assertTrue("Expected kernel to restart after backup", ready.await(60, TimeUnit.SECONDS))
                var notice: TerminalService.Notice? = null
                instrumentation.runOnMainSync {
                    notice = s.takeNotice()
                    s.removeListener(listener)
                }
                return notice to (readyErr == null)
            }

            // 1. Export backup through TerminalService
            Settings.setLogin(context, ConsolePty.LOGIN_ROOT)
            val (exportNotice, exportRestartOk) = runServiceOp { s.startExport(Uri.fromFile(archive)) }
            assertTrue("Kernel must restart cleanly after export", exportRestartOk)
            assertNotNull(exportNotice)
            assertTrue("Backup export result should be shown as a toast", exportNotice!!.toast)
            assertTrue("Archive should exist after export", archive.length() > 0)
            assertEquals("Export must keep login setting", ConsolePty.LOGIN_ROOT, Settings.login(context))

            // 2. Failed import (corrupt archive) must keep login setting and restart original store
            val (failNotice, failRestartOk) = runServiceOp { s.startImport(Uri.fromFile(corrupt)) }
            assertTrue("Kernel must restart cleanly after failed import", failRestartOk)
            assertNotNull(failNotice)
            assertTrue("Backup import failure should be shown as a toast", failNotice!!.toast)
            assertEquals("Failed import must keep prior login setting", ConsolePty.LOGIN_ROOT, Settings.login(context))

            // 3. Successful import must reset login to auto and restart restored store
            val (importNotice, importRestartOk) = runServiceOp { s.startImport(Uri.fromFile(archive)) }
            assertTrue("Kernel must restart cleanly after import", importRestartOk)
            assertNotNull(importNotice)
            assertTrue("Backup import success should be shown as a toast", importNotice!!.toast)
            assertEquals("Successful import must reset login to auto", ConsolePty.LOGIN_AUTO, Settings.login(context))

            // 4. SettingsActivity exposes Export backup and Import backup preferences in System group
            ActivityScenario.launch<SettingsActivity>(Intent(context, SettingsActivity::class.java)).use { scenario ->
                scenario.onActivity { activity ->
                    val fragment = activity.supportFragmentManager.findFragmentById(R.id.content) as SettingsFragment
                    assertNotNull(fragment.findPreference("settings_export_backup"))
                    assertNotNull(fragment.findPreference("settings_import_backup"))
                }
            }
        } finally {
            context.unbindService(conn)
            Settings.setLogin(context, prevLogin)
            prefs.edit(commit = true) { putBoolean("privacy_mode", prevPrivacy) }
            work.deleteRecursively()
        }
    }

    @Test
    fun exportHoldsStoreWriteLockAgainstDocumentsProviderReads() {
        val work = tempDir("backup-lock")
        val store = File(work, "rootfs")
        val archive = File(work, "locked.tar.gz")
        try {
            Rootfs.prepare(context, Rootfs.Distro.ALPINE, store = store)
            val enteredWrite = CountDownLatch(1)
            val readerAttempted = CountDownLatch(1)
            var readerGotLockDuringExport = false
            val flag = Native.newCancelFlag()
            try {
                ParcelFileDescriptor.open(
                    archive,
                    ParcelFileDescriptor.MODE_WRITE_ONLY or ParcelFileDescriptor.MODE_CREATE or ParcelFileDescriptor.MODE_TRUNCATE,
                ).use { pfd ->
                    val reader = Thread {
                        enteredWrite.await(10, TimeUnit.SECONDS)
                        readerGotLockDuringExport = Rootfs.access.readLock().tryLock()
                        if (readerGotLockDuringExport) Rootfs.access.readLock().unlock()
                        readerAttempted.countDown()
                    }
                    reader.start()
                    Rootfs.exportBackup(
                        context,
                        pfd,
                        flag,
                        BackupProgress { _, _, _ ->
                            enteredWrite.countDown()
                            readerAttempted.await(5, TimeUnit.SECONDS)
                        },
                        store = store,
                    )
                    reader.join(5_000)
                }
            } finally {
                Native.freeCancelFlag(flag)
            }
            assertTrue("Export progress must have fired inside write lock", enteredWrite.count == 0L)
            assertFalse("DocumentsProvider readLock must be blocked while exportBackup holds writeLock", readerGotLockDuringExport)
        } finally {
            work.deleteRecursively()
        }
    }
}
