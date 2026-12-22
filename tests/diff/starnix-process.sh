# docker-run-options: --privileged
# difftest-files: gtest
# Fuchsia Starnix's syscall tests on processes and threads: execve and the ELF loader, exit, abort
# and zombies, thread-group lifecycle, waitpid flags and exit signals, pidfd, kcmp, futexes,
# scheduling, rlimits, prctl, sysinfo, POSIX timers, restarted reads, breakpoints, and the tests'
# own fork helpers. Run by tests/diff/gtest/run.sh, one process per test. Tests that differ for a
# reason recorded in a map, or that cannot be compared, are skipped, with the reason above them.
# kernel/process: PI futexes inherit no priority (the second fails natively in this container too)
SKIP="FutexTest.LockPiBoostsOwnerPriorityInProcStat"
SKIP="$SKIP:FutexTest.LockPiRealtimeWaiterBoostsOwnerPriorityInProcStat"
# kernel/procfs: absent per-process files (attr/, clear_refs, io, oom_adj, sched, schedstat,
# timerslack_ns, wchan)
SKIP="$SKIP:ZombieProcTest.Attr*:ZombieProcTest.ClearRefs:ZombieProcTest.Io:ZombieProcTest.OomAdj"
SKIP="$SKIP:ZombieProcTest.Sched:ZombieProcTest.Schedstat"
SKIP="$SKIP:ZombieProcTest.TimerslackNs:ZombieProcTest.Wchan"
# Hang on both sides (killed after 60 s, so only the timeout would be compared): a thread ending
# through the raw exit syscall never marks itself exited, which musl's pthread_join waits for
# (glibc waits for the kernel's tid clearing); the robust futex test execs
# syscall_test_exec_child, a helper scripts/build-starnix-tests does not build, and then waits for
# it forever
SKIP="$SKIP:ExitTest.SysExitGroupMultipleThread:RobustFutexTest.FutexStateAfterExecCheck"
# Docker sets the NOFILE and stack limits. The alarm timer is checked only 5 µs after expiry.
SKIP="$SKIP:KernelDefaults/RLimitDefaultTest.CurAndMaxDefaults/NOFILE:Timers.RealtimeAlarm"
SKIP="$SKIP:SetRLimitTest.RLimitStack:KernelDefaults/RLimitDefaultTest.CurAndMaxDefaults/STACK"
# CI lacks an alarm-capable RTC (EOPNOTSUPP before CAP_WAKE_ALARM).
SKIP="$SKIP:Timers.NoWakeAlarmCap"
# Linux may be built without utilization clamping. Compare the assertions wherever it is present.
GTEST_OPTIONAL_TESTS="SchedSetattrGetattrTest.UtilClampAndUint32MaxReset"
export GTEST_OPTIONAL_TESTS="$GTEST_OPTIONAL_TESTS:SchedSetattrGetattrTest.ForkInheritsAndResetsUtilClamp"
export GTEST_OPTIONAL_REASON="Kernel does not support SCHED_FLAG_UTIL_CLAMP."
sh /tmp/difftest-files/gtest/run.sh starnix "$SKIP" exec_test exit_test abort_test zombie_test \
    thread_group_lifecycle_test waitpid_flags_test waitpid_exit_signal_test pidfd_test kcmp_test \
    futex_test sched_test rlimit_test prctl_test sysinfo_test timers_test restart_read_test \
    sw_breakpoint_test test_helper_test trivial_test
