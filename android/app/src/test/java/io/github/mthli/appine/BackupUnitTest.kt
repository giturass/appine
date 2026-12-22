package io.github.mthli.appine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.io.File
import java.io.IOException
import java.nio.file.Files

class BackupUnitTest {
    private fun tempDir(prefix: String): File = Files.createTempDirectory(prefix).toFile()

    private fun makeStore(dir: File, marker: String) {
        dir.mkdirs()
        File(dir, "meta.db").writeText(marker)
    }

    @Test
    fun swapStoreReplacesExistingStoreAdvancesGenerationAndDeletesOld() {
        val base = tempDir("appine-swap")
        try {
            val store = File(base, "rootfs")
            val tmp = File(base, "rootfs.tmp")
            val old = File(base, "rootfs.old")
            makeStore(store, "old-store")
            makeStore(tmp, "new-store")
            makeStore(old, "stale-old")

            val beforeGen = Rootfs.generation
            var synced = false
            var swapped = false
            Rootfs.swapStore(
                tmp = tmp,
                store = store,
                old = old,
                syncParent = { synced = true },
                onSwapped = { swapped = true },
            )

            assertTrue(synced)
            assertTrue(swapped)
            assertEquals(beforeGen + 1, Rootfs.generation)
            assertEquals("new-store", File(store, "meta.db").readText())
            assertFalse(tmp.exists())
            assertFalse(old.exists())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun swapStoreWorksWhenNoPreviousStoreExists() {
        val base = tempDir("appine-swap-fresh")
        try {
            val store = File(base, "rootfs")
            val tmp = File(base, "rootfs.tmp")
            val old = File(base, "rootfs.old")
            makeStore(tmp, "imported")

            val beforeGen = Rootfs.generation
            Rootfs.swapStore(tmp = tmp, store = store, old = old, syncParent = {})

            assertEquals(beforeGen + 1, Rootfs.generation)
            assertEquals("imported", File(store, "meta.db").readText())
            assertFalse(tmp.exists())
            assertFalse(old.exists())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun swapStoreRollsBackWhenMovingNewStoreIntoPlaceFails() {
        val base = tempDir("appine-swap-rollback")
        try {
            val store = File(base, "rootfs")
            val tmp = File(base, "rootfs.tmp")
            val old = File(base, "rootfs.old")
            makeStore(store, "original")
            makeStore(tmp, "staged")

            val beforeGen = Rootfs.generation
            var onSwappedCalled = false
            try {
                Rootfs.swapStore(
                    tmp = tmp,
                    store = store,
                    old = old,
                    syncParent = {},
                    rename = { from, to ->
                        if (from == tmp && to == store) false else from.renameTo(to)
                    },
                    onSwapped = { onSwappedCalled = true },
                )
                fail("Expected IOException when tmp->store rename fails")
            } catch (_: IOException) {
                // Expected
            }

            assertFalse(onSwappedCalled)
            assertEquals(beforeGen, Rootfs.generation)
            assertEquals("original", File(store, "meta.db").readText())
            assertTrue(tmp.exists())
            assertFalse(old.exists())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun recoverSwapRestoresOldStoreWhenInterruptedBetweenRenames() {
        val base = tempDir("appine-recover-old")
        try {
            val store = File(base, "rootfs")
            val tmp = File(base, "rootfs.tmp")
            val old = File(base, "rootfs.old")
            makeStore(old, "prior-store")
            makeStore(tmp, "staged-store")

            var synced = false
            Rootfs.recoverSwap(store, syncParent = { synced = true })

            assertTrue(synced)
            assertEquals("prior-store", File(store, "meta.db").readText())
            assertFalse(old.exists())
            assertFalse(tmp.exists())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun recoverSwapDeletesLeftoverTmpAndOldWhenStoreIsReady() {
        val base = tempDir("appine-recover-cleanup")
        try {
            val store = File(base, "rootfs")
            val tmp = File(base, "rootfs.tmp")
            val old = File(base, "rootfs.old")
            makeStore(store, "active-store")
            makeStore(tmp, "leftover-tmp")
            makeStore(old, "leftover-old")

            var synced = false
            Rootfs.recoverSwap(store, syncParent = { synced = true })

            assertFalse(synced)
            assertEquals("active-store", File(store, "meta.db").readText())
            assertFalse(tmp.exists())
            assertFalse(old.exists())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun mapBackupErrorTranslatesNativeSentinels() {
        assertTrue(Rootfs.mapBackupError(IOException("backup:canceled")) is Rootfs.Cancelled)
        val cases = listOf(
            "backup:nospace" to Rootfs.BackupFailure.NO_SPACE,
            "backup:unsupported_distro" to Rootfs.BackupFailure.UNSUPPORTED_DISTRO,
            "backup:wrong_architecture" to Rootfs.BackupFailure.WRONG_ARCHITECTURE,
            "backup:invalid_archive" to Rootfs.BackupFailure.INVALID_ARCHIVE,
        )
        for ((msg, expected) in cases) {
            val mapped = Rootfs.mapBackupError(IOException(msg))
            assertTrue(msg, mapped is Rootfs.BackupError)
            assertEquals(expected, (mapped as Rootfs.BackupError).failure)
        }
        val plain = IOException("other I/O error")
        assertSame(plain, Rootfs.mapBackupError(plain))
    }

    @Test
    fun pendingBackupExportTokensAreSingleUseAndClearedOnOwnerDestruction() {
        val vm = PendingBackupExport()
        assertFalse(vm.exportAuthorized)
        assertFalse(vm.consumeExportAuthorization())

        vm.armExport()
        assertTrue(vm.exportAuthorized)
        assertTrue(vm.consumeExportAuthorization())
        assertFalse(vm.consumeExportAuthorization())

        vm.armImport()
        assertTrue(vm.importArmed)
        assertTrue(vm.consumeImportArm())
        assertFalse(vm.consumeImportArm())

        // Clearing ViewModel drops any armed state.
        vm.armExport()
        vm.armImport()
        val clear = PendingBackupExport::class.java.getDeclaredMethod("onCleared")
        clear.isAccessible = true
        clear.invoke(vm)
        assertFalse(vm.exportAuthorized)
        assertFalse(vm.importArmed)
        assertNull(vm.takePendingExportUri())
        assertNull(vm.takePendingImportUri())
        assertNotNull(vm)
    }

    @Test
    fun swapStoreRetiresOldTreeOutsideWriteLockWithUniqueTrashName() {
        val base = tempDir("appine-swap-retire")
        try {
            val store = File(base, "rootfs")
            val tmp = File(base, "rootfs.tmp")
            val old = File(base, "rootfs.old")
            makeStore(store, "old-store")
            makeStore(tmp, "new-store")

            var retired: File? = null
            var writeLockReleased = false
            Rootfs.swapStore(
                tmp = tmp,
                store = store,
                old = old,
                syncParent = {},
                retireOld = { dir ->
                    retired = dir
                    writeLockReleased = !Rootfs.access.isWriteLockedByCurrentThread
                    assertTrue(dir.exists())
                    assertEquals("old-store", File(dir, "meta.db").readText())
                    dir.deleteRecursively()
                },
            )

            assertTrue("retireOld must run outside Rootfs.access write lock", writeLockReleased)
            assertNotNull(retired)
            assertTrue("retired dir should use unique trash prefix", retired!!.name.startsWith("rootfs.trash-"))
            assertFalse(old.exists())
            assertFalse(retired!!.exists())
            assertEquals("new-store", File(store, "meta.db").readText())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun recoverSwapRetiresLeftoverTrashDirectoriesOutsideWriteLock() {
        val base = tempDir("appine-recover-trash")
        try {
            val store = File(base, "rootfs")
            val staleTrash = File(base, "rootfs.trash-123-1")
            makeStore(store, "active-store")
            makeStore(staleTrash, "interrupted-delete")

            val retired = mutableListOf<File>()
            var allUnlocked = true
            Rootfs.recoverSwap(
                store = store,
                syncParent = {},
                retire = { dir ->
                    if (Rootfs.access.isWriteLockedByCurrentThread) allUnlocked = false
                    retired.add(dir)
                    dir.deleteRecursively()
                },
            )

            assertTrue(allUnlocked)
            assertEquals(listOf(staleTrash), retired)
            assertFalse(staleTrash.exists())
            assertEquals("active-store", File(store, "meta.db").readText())
        } finally {
            base.deleteRecursively()
        }
    }

    @Test
    fun backupJobCapsStreamingProgressAt99BeforeFinalizing() {
        val importJob = TerminalService.BackupJob(TerminalService.BackupKind.IMPORT, 0L)
        assertTrue(importJob.canCancel)
        importJob.total = 1000L
        importJob.updateProgress(done = 500L, total = 0L, bytes = 500L)
        assertEquals(50, importJob.percent)
        importJob.updateProgress(done = 1000L, total = 0L, bytes = 1000L)
        assertEquals(TerminalService.BackupJob.STREAM_MAX_PERCENT, importJob.percent)

        importJob.enterFinalizing()
        assertFalse(importJob.canCancel)
        assertEquals(-1, importJob.percent)

        val exportJob = TerminalService.BackupJob(TerminalService.BackupKind.EXPORT, 0L)
        exportJob.updateProgress(done = 42L, total = 42L, bytes = 8192L)
        assertEquals(TerminalService.BackupJob.STREAM_MAX_PERCENT, exportJob.percent)
    }
}
