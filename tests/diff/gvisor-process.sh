# docker-run-options: --privileged
# difftest-files: gtest
# gVisor's syscall tests on processes and signals: fork, vfork, execve, exit, wait and waitid,
# pidfd, kill, tgkill, sigaction, sigprocmask, sigaltstack, sigtimedwait, group stops, signalfd,
# queued real-time signals, alarm, ptrace and futexes. Run by tests/diff/gtest/run.sh, one process
# per test. Tests that differ for a reason recorded in a map, or that cannot be compared, are
# skipped, with the reason above them.
# kernel/signal D5: no Yama (ptrace_scope reads 0, so these skip themselves on Appine)
P=PtraceTest
SKIP="$P.PrctlSetPtracer:$P.PrctlSetPtracerPersistsPastTraceeThreadExit"
SKIP="$SKIP:$P.PrctlSetPtracerPersistsPastLeaderExec:$P.PrctlSetPtracerDoesNotPersistPastNonLeaderExec"
SKIP="$SKIP:$P.PrctlSetPtracerDoesNotPersistPastTracerThreadExit"
SKIP="$SKIP:$P.PrctlSetPtracerRespectsTracerThreadID:$P.PrctlClearPtracerDoesNotAffectCurrentTracer"
SKIP="$SKIP:$P.PrctlNotInherited:$P.TraceParentNotAllowed:$P.TraceNonDescendantNotAllowed"
SKIP="$SKIP:$P.ExecvePtraceLockStress"
# The set-id execs fail natively on CI. The non-consuming wait hangs natively on CI.
SKIP="$SKIP:ExecTest.SUIDExecGainsUID:ExecTest.SGIDExecGainsGID"
SKIP="$SKIP:WaitTest.NonConsumingWaitPrefersGroupExitStatus"
# Hang on both sides until the 60 s timeout (only the timeout would be compared)
SKIP="$SKIP:SigtimedwaitTest.NullTimeoutReturnsEINTR:PidfdTest.SendSignalToStoppedChildSucceeds"
# These cases wait 10 to 30 s each and run in gvisor-slow-process.
SKIP="$SKIP:SigstopTest.Correctness:SigstopTest.RestartSyscall:SigtimedwaitTest.AlarmReturnsAlarm"
SKIP="$SKIP:AlarmTest.Restart:AlarmTest.UserModeSpinning:AlarmTest.SaSiginfo:AlarmTest.SaInterrupt"
SKIP="$SKIP:AlarmTest.Interrupt:VforkTest.ParentStopsUntilChildExecves"
SKIP="$SKIP:VforkTest.ExecedChildExitDoesntUnstopParent:VforkTest.SigchldReceivedDuringVforkIsDelivered"
SKIP="$SKIP:VforkTest.ParentStopsUntilChildExits:ExitTest.CloseFds"
# The tracking case runs on 6.12. Five notification cases run on 6.15+ and skip on older kernels.
GTEST_OPTIONAL_TESTS="PidfdTest.PidfdThreadLeaderDelayedNotification:PidfdTest.PidfdThreadSubthreadNotification"
GTEST_OPTIONAL_TESTS="$GTEST_OPTIONAL_TESTS:PidfdTest.PidfdThreadExecRevival:PidfdTest.PidfdThreadTracedSubthreadNotification"
export GTEST_OPTIONAL_TESTS="$GTEST_OPTIONAL_TESTS:PidfdTest.PidfdThreadTracedLeaderNotification"
export GTEST_OPTIONAL_REASON="PIDFD_THREAD behavior requires kernel 6.15+"
sh /tmp/difftest-files/gtest/run.sh gvisor "$SKIP" fork_test vfork_test exec_test exit_test \
    wait_test pidfd_test kill_test tgkill_test sigaction_test sigprocmask_test sigaltstack_test \
    sigtimedwait_test sigstop_test signalfd_test rtsignal_test alarm_test ptrace_test futex_test \
    exec_binary_test
