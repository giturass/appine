//! Integration tests for the Tier 1 canonical-ABI trace optimizer (`dbt_trace.c`):
//! multi-block hot loops, taken-branch inversion (B.cond/CBZ/CBNZ/TBZ/TBNZ/B.AL),
//! leaf and nested non-leaf BL/RET inlining (including X30 tampering), BR/BLR
//! devirtualization (including stolen registers, BLR X30, polymorphic and TBI0 fallback),
//! cross-page invalidation and IC IVAU, lazy FP activation on non-head segments,
//! R_UNGROUP on non-head segments, watchpoints/precise faults, code-group isolation,
//! pool reuse, multithreaded concurrent execution with flushes, disk-prewarmed loops,
//! and non-loop BL/far-B profiling filters.
//!
//! When the host is not aarch64 Linux there is no Tier 1 and the tests pass trivially.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use appine_engine::{
    Access, Dbt, DbtRegs, DbtSource, DbtSpace, Exit, FaultKind, PAGE_SIZE, WATCH_LOAD, WATCH_STORE,
    install_fault_guard, prot,
};

#[path = "dbt/guest.rs"]
mod guest;
use guest::{CODE, DATA, DATA_HOST_PAGES, Guest, SVC, branch_offset, imm19};

const PAGE1: u64 = CODE + PAGE_SIZE;
const TRACE_HOT_THRESH: u64 = 4096;
const HOT_ITERS: u64 = 4200;

const COND_EQ: u32 = 0;
const COND_NE: u32 = 1;
const COND_AL: u32 = 14;

const RET: u32 = 0xd65f_03c0;

fn b_imm(from: u64, to: u64) -> u32 {
    0x1400_0000 | branch_offset(from, to, 0x3ff_ffff)
}

fn bl_imm(from: u64, to: u64) -> u32 {
    0x9400_0000 | branch_offset(from, to, 0x3ff_ffff)
}

fn b_cond(from: u64, to: u64, cond: u32) -> u32 {
    imm19(0x5400_0000, from, to, cond)
}

fn cbz_x(from: u64, to: u64, rt: u32) -> u32 {
    imm19(0xb400_0000, from, to, rt)
}

fn cbnz_x(from: u64, to: u64, rt: u32) -> u32 {
    imm19(0xb500_0000, from, to, rt)
}

fn tbnz(from: u64, to: u64, rt: u32, bit: u32) -> u32 {
    0x3700_0000
        | ((bit >> 5) << 31)
        | ((bit & 31) << 19)
        | (branch_offset(from, to, 0x3fff) << 5)
        | rt
}

fn br(rn: u32) -> u32 {
    0xd61f_0000 | (rn << 5)
}

fn blr(rn: u32) -> u32 {
    0xd63f_0000 | (rn << 5)
}

fn add_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0x9100_0000 | (imm12 << 10) | (rn << 5) | rd
}

fn subs_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0xf100_0000 | (imm12 << 10) | (rn << 5) | rd
}

fn add_reg(rd: u32, rn: u32, rm: u32) -> u32 {
    0x8b00_0000 | (rm << 16) | (rn << 5) | rd
}

fn mov_reg(rd: u32, rm: u32) -> u32 {
    0xaa00_03e0 | (rm << 16) | rd
}

fn ldr_x(rt: u32, rn: u32, off: u32) -> u32 {
    assert_eq!(off % 8, 0);
    0xf940_0000 | ((off / 8) << 10) | (rn << 5) | rt
}

fn str_x(rt: u32, rn: u32, off: u32) -> u32 {
    assert_eq!(off % 8, 0);
    0xf900_0000 | ((off / 8) << 10) | (rn << 5) | rt
}

fn stp_x_pre(rt: u32, rt2: u32, rn: u32, off: i32) -> u32 {
    assert_eq!(off % 8, 0);
    0xa980_0000 | ((((off / 8) as u32) & 0x7f) << 15) | (rt2 << 10) | (rn << 5) | rt
}

fn ldp_x_post(rt: u32, rt2: u32, rn: u32, off: i32) -> u32 {
    assert_eq!(off % 8, 0);
    0xa8c0_0000 | ((((off / 8) as u32) & 0x7f) << 15) | (rt2 << 10) | (rn << 5) | rt
}

fn cmp_imm(rn: u32, imm12: u32) -> u32 {
    subs_imm(31, rn, imm12)
}

fn for_each_regs(mut f: impl FnMut(DbtRegs, &mut Dbt)) {
    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let Some(mut dbt) = Dbt::with_regs(regs) else {
            return;
        };
        f(regs, &mut dbt);
    }
}

fn build_guest(code_at: &[(u64, &[u32])]) -> Guest {
    let mut g = Guest::with_data_pattern(|i, j| ((i * 29 + j * 11 + 3) & 0xff) as u8);
    for &(addr, insns) in code_at {
        g.code(addr, insns);
    }
    g
}

fn compare_t0_t1(
    regs: DbtRegs,
    dbt: &mut Dbt,
    code_at: &[(u64, &[u32])],
    entry: u64,
    init: impl Fn(&mut appine_engine::CpuState),
) -> (Exit, u64) {
    let mut g0 = build_guest(code_at);
    let mut g1 = build_guest(code_at);
    init(g0.cpu.state_mut());
    init(g1.cpu.state_mut());
    g0.cpu.state_mut().pc = entry;
    g1.cpu.state_mut().pc = entry;

    let before = dbt.stats().traces;
    let e0 = g0.cpu.run();
    let e1 = dbt.run(&mut g1.cpu);
    let traces = dbt.stats().traces - before;

    assert_eq!(e1, e0, "exit mismatch ({regs:?})");
    let s0 = g0.cpu.state();
    let s1 = g1.cpu.state();
    assert_eq!(s1.pc, s0.pc, "pc mismatch ({regs:?})");
    assert_eq!(s1.sp, s0.sp, "sp mismatch ({regs:?})");
    assert_eq!(s1.nzcv, s0.nzcv, "nzcv mismatch ({regs:?})");
    assert_eq!(s1.x, s0.x, "gpr mismatch ({regs:?})");
    assert_eq!(&s1.v[..8], &s0.v[..8], "v0..v7 mismatch ({regs:?})");
    for (p, &host) in DATA_HOST_PAGES.iter().enumerate() {
        assert_eq!(
            g1.pages[host].0, g0.pages[host].0,
            "data page {p} mismatch ({regs:?})"
        );
    }
    (e1, traces)
}

#[test]
fn multi_block_diamond_loop_and_branch_inversion() {
    // Loop with:
    //   head (CODE+0x00): B.cond (taken on hot path), B.AL, stolen-reg TBNZ/CBZ, cross-block SP loads
    //   mid  (CODE+0x40): diamond branch that flips on the last 10 iterations (cold side-exit)
    //   cold (CODE+0x80): cold path rejoining latch
    //   latch(CODE+0xc0): decrement counter and close loop via B.NE head
    let head = CODE;
    let mid = CODE + 0x40;
    let cold = CODE + 0x80;
    let latch = CODE + 0xc0;
    let done = CODE + 0x100;

    let head_code = [
        // Read two SP-relative values across blocks to exercise cross-block SP grouping
        ldr_x(5, 31, 0),                  // ldr x5, [sp, #0]
        cmp_imm(0, 10),                   // cmp x0, #10 (x0 = iter count)
        b_cond(head + 8, mid, COND_NE),   // taken for most iterations (inverted in trace)
        b_cond(head + 12, cold, COND_AL), // unconditional B.AL when x0 == 10
    ];
    let mid_code = [
        ldr_x(6, 31, 8),            // ldr x6, [sp, #8] (groups with head's [sp, #0]!)
        add_reg(1, 1, 5),           // x1 += x5
        tbnz(mid + 8, cold, 16, 0), // stolen in Default: cold when bit 0 of x16 set
        cbz_x(mid + 12, cold, 21),  // stolen in Go: cold when x21 == 0
        add_reg(1, 1, 6),           // hot path: x1 += x6
        b_imm(mid + 20, latch),     // folded unconditional B
    ];
    let cold_code = [
        add_imm(2, 2, 7), // cold path accumulator
        b_imm(cold + 4, latch),
    ];
    let latch_code = [
        str_x(1, 31, 16),                 // str x1, [sp, #16]
        subs_imm(0, 0, 1),                // x0 -= 1
        b_cond(latch + 8, head, COND_NE), // back-edge to head
        b_imm(latch + 12, done),
    ];
    let done_code = [SVC];
    let code_at: &[(u64, &[u32])] = &[
        (head, &head_code),
        (mid, &mid_code),
        (cold, &cold_code),
        (latch, &latch_code),
        (done, &done_code),
    ];

    for_each_regs(|regs, dbt| {
        // Phase A: run 120 iterations taking hot path -> triggers trace compilation.
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp -= 32;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[2] = 0;
            s.x[16] = 2; // bit 0 clear -> not taken
            s.x[21] = 1; // non-zero -> not taken
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected multi-block trace ({regs:?})");

        // Phase B: re-run on the SAME compiled trace flipping x16 bit 0 -> exercises TBNZ side-exit.
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp -= 32;
            s.x[0] = 25;
            s.x[1] = 3;
            s.x[2] = 11;
            s.x[16] = 3; // bit 0 set -> takes cold exit
            s.x[21] = 1;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));

        // Phase C: flip x21 == 0 -> exercises CBZ side-exit (stolen in Go).
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp -= 32;
            s.x[0] = 25;
            s.x[1] = 5;
            s.x[2] = 13;
            s.x[16] = 2;
            s.x[21] = 0; // zero -> takes cold exit
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
    });
}

#[test]
fn leaf_and_nested_nonleaf_bl_ret_inlining_and_x30_tamper() {
    // head -> BL leaf (doesn't touch x30) -> BL outer (saves x30, calls BL inner, optionally
    // tampers saved x30 when x4 != 0, restores x30, RET) -> loop back to head.
    let head = CODE;
    let leaf = CODE + 0x40;
    let outer = CODE + 0x80;
    let inner = CODE + 0xc0;
    let alt_ret = CODE + 0x100;

    let head_code = [
        bl_imm(head, leaf),      // call depth 1 (leaf)
        bl_imm(head + 4, outer), // call depth 1 (non-leaf, nested depth 2)
        subs_imm(0, 0, 1),
        cbnz_x(head + 12, head, 0),
        SVC,
    ];
    let leaf_code = [
        add_imm(1, 1, 3),
        RET, // TRACE_STEP_RET_LEAF
    ];
    let outer_code = [
        stp_x_pre(29, 30, 31, -16),      // save x29, x30
        bl_imm(outer + 4, inner),        // nested call (marks outer's x30_dirty!)
        cbz_x(outer + 8, outer + 16, 4), // if x4 == 0 skip tamper
        str_x(5, 31, 8),                 // overwrite saved x30 with x5 (alt_ret)
        ldp_x_post(29, 30, 31, 16),      // restore x29, x30
        RET,                             // TRACE_STEP_RET_GUARD
    ];
    let inner_code = [
        add_imm(1, 1, 5),
        RET, // TRACE_STEP_RET_LEAF
    ];
    let alt_ret_code = [add_imm(2, 2, 99), SVC];
    let code_at: &[(u64, &[u32])] = &[
        (head, &head_code),
        (leaf, &leaf_code),
        (outer, &outer_code),
        (inner, &inner_code),
        (alt_ret, &alt_ret_code),
    ];

    for_each_regs(|regs, dbt| {
        // Warm up and compile trace with inlined leaf + nested non-leaf calls.
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[2] = 0;
            s.x[4] = 0;
            s.x[5] = alt_ret;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected inlined-call trace ({regs:?})");

        // Re-run with x4 = 1 so outer tampers saved x30 -> RET_GUARD must miss and jump to alt_ret!
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 10;
            s.x[1] = 0;
            s.x[2] = 0;
            s.x[4] = 1;
            s.x[5] = alt_ret;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
    });
}

#[test]
fn indirect_br_and_blr_devirtualization_polymorphic_and_tbi0() {
    // Hot loop exercising:
    //   1. BR X16 (stolen in Default) -> handler1 / handler2
    //   2. BLR X21 (stolen in Go) -> callee1 / callee2
    //   3. BLR X30 (target read from X30 before X30 = pc + 4) -> callee3
    let head = CODE;
    let handler1 = CODE + 0x40;
    let handler2 = CODE + 0x80;
    let callee1 = CODE + 0xc0;
    let callee2 = CODE + 0x100;
    let callee3 = CODE + 0x140;
    let after_br = CODE + 0x180;

    let head_code = [
        add_imm(1, 1, 1),
        br(16), // BR X16 (stolen in Default)
    ];
    let handler1_code = [add_imm(1, 1, 10), b_imm(handler1 + 4, after_br)];
    let handler2_code = [add_imm(1, 1, 200), b_imm(handler2 + 4, after_br)];
    let after_br_code = [
        blr(21),        // BLR X21 (stolen in Go)
        mov_reg(30, 8), // x30 = callee3
        blr(30),        // BLR X30!
        subs_imm(0, 0, 1),
        cbnz_x(after_br + 16, head, 0),
        SVC,
    ];
    let callee1_code = [add_imm(2, 2, 3), RET];
    let callee2_code = [add_imm(2, 2, 30), RET];
    let callee3_code = [add_imm(3, 3, 7), RET];

    let code_at: &[(u64, &[u32])] = &[
        (head, &head_code),
        (handler1, &handler1_code),
        (handler2, &handler2_code),
        (after_br, &after_br_code),
        (callee1, &callee1_code),
        (callee2, &callee2_code),
        (callee3, &callee3_code),
    ];

    for_each_regs(|regs, dbt| {
        // 1. Monomorphic hot run -> compiles trace with BR_GUARD + 2x BLR_GUARD.
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[16] = handler1;
            s.x[21] = callee1;
            s.x[8] = callee3;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected devirtualized trace ({regs:?})");

        // 2. Polymorphic switch on BR X16 and BLR X21 -> guards miss cleanly.
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 10;
            s.x[16] = handler2;
            s.x[21] = callee2;
            s.x[8] = callee3;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));

        // 3. TBI0-tagged targets on BR X16, BLR X21, and BLR X30 -> guards miss and d->lookup untags.
        let tag = 0xab00_0000_0000_0000u64;
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 8;
            s.x[16] = tag | handler1;
            s.x[21] = tag | callee1;
            s.x[8] = tag | callee3;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
    });
}

#[test]
fn cross_page_trace_invalidation_and_ic_ivau() {
    // Head on CODE (page 0) calls/jumps to PAGE1 (page 1) and returns to CODE.
    // Modifying ONLY PAGE1 and invalidating PAGE1 (both via Dbt::invalidate and guest IC IVAU + DSB)
    // must retire the trace whose head lives on page 0.
    let head = CODE;
    let body_p1 = PAGE1;
    let latch = CODE + 0x20;

    let head_code = [b_imm(head, body_p1)];
    let body_v1 = [add_imm(1, 1, 1), b_imm(body_p1 + 4, latch)];
    let body_v2 = [add_imm(1, 1, 5), b_imm(body_p1 + 4, latch)];
    let latch_code = [subs_imm(0, 0, 1), cbnz_x(latch + 4, head, 0), SVC];

    for_each_regs(|regs, dbt| {
        // Subtest A: explicit Dbt::invalidate on page 1 only.
        let mut g = build_guest(&[
            (head, &head_code),
            (body_p1, &body_v1),
            (latch, &latch_code),
        ]);
        g.cpu.state_mut().x[0] = HOT_ITERS;
        g.cpu.state_mut().x[1] = 0;
        g.cpu.state_mut().pc = head;
        let before = dbt.stats().traces;
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS);
        assert!(
            dbt.stats().traces > before,
            "expected cross-page trace ({regs:?})"
        );

        // Overwrite page 1 only and invalidate page 1 only.
        g.code(body_p1, &body_v2);
        dbt.invalidate(&g.cpu, PAGE1, PAGE_SIZE);
        g.cpu.state_mut().x[0] = 10;
        g.cpu.state_mut().x[1] = 0;
        g.cpu.state_mut().pc = head;
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(
            g.cpu.state().x[1],
            50,
            "stale cross-page trace ran after page-1 invalidate ({regs:?})"
        );

        // Subtest B: guest self-modifying code using IC IVAU + DSB ISH on page 1.
        // Map page 1 writable as well so guest can store the patched instruction word.
        let p1_ptr = NonNull::from(&mut g.pages[1]).cast();
        unsafe {
            g.mmu
                .map(
                    PAGE1,
                    p1_ptr,
                    PAGE_SIZE,
                    prot::READ | prot::WRITE | prot::EXEC,
                )
                .unwrap();
        }
        g.code(body_p1, &body_v1);
        dbt.invalidate(&g.cpu, PAGE1, PAGE_SIZE);

        // Re-heat trace with v1 (+1 per iter).
        g.cpu.state_mut().x[0] = HOT_ITERS;
        g.cpu.state_mut().x[1] = 0;
        g.cpu.state_mut().pc = head;
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS);

        // Guest helper at CODE + 0x80: str w2, [x3]; ic ivau, x3; dsb ish; isb; b head
        let patcher = CODE + 0x80;
        let patch_code = [
            0xb900_0062, // str w2, [x3]
            0xd50b_7523, // ic ivau, x3
            0xd503_3b9f, // dsb ish
            0xd503_3fdf, // isb
            b_imm(patcher + 16, head),
        ];
        g.code(patcher, &patch_code);
        g.cpu.state_mut().x[0] = 10;
        g.cpu.state_mut().x[1] = 0;
        g.cpu.state_mut().x[2] = body_v2[0] as u64;
        g.cpu.state_mut().x[3] = body_p1;
        g.cpu.state_mut().pc = patcher;
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(
            g.cpu.state().x[1],
            50,
            "stale cross-page trace ran after guest IC IVAU on page 1 ({regs:?})"
        );
    });
}

#[test]
fn trace_lazy_fp_on_non_head_segment() {
    // Head on page 0 is integer-only; page 1 does FADD D0, D0, D1 (SIMD/FP).
    // Verify trace emits STUB_LOAD_FP at code[2] and produces bit-exact V0 state.
    let head = CODE;
    let fp_seg = PAGE1;
    let head_code = [add_imm(2, 2, 1), b_imm(head + 4, fp_seg)];
    let fp_code = [
        0x1e61_2800, // fadd d0, d0, d1
        subs_imm(0, 0, 1),
        cbnz_x(fp_seg + 8, head, 0),
        SVC,
    ];
    let code_at: &[(u64, &[u32])] = &[(head, &head_code), (fp_seg, &fp_code)];

    for_each_regs(|regs, dbt| {
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.v[0] = [1.5f64.to_bits(), 0];
            s.v[1] = [0.25f64.to_bits(), 0];
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected lazy-FP cross-page trace ({regs:?})");

        // Fresh run entering directly into the already-compiled trace (dbt_fp_loaded starts 0!).
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 12;
            s.v[0] = [2.0f64.to_bits(), 0];
            s.v[1] = [0.5f64.to_bits(), 0];
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
    });
}

#[test]
fn trace_ungroup_on_non_head_segment_recovers_precisely() {
    // Segment 0 (CODE): jumps to Segment 1 (PAGE1).
    // Segment 1 (PAGE1): ldr x1, [x2, #0]; cbz x3, skip; ldr x4, [x2, #16]; skip: ...
    // The two loads on x2 group together! When x2 is at page end (DATA + 4096 - 8) and x3 == 0,
    // [x2, #0] is valid (page 0) while [x2, #16] lands in page 1 (which is non-contiguous/unmapped
    // when pointing at page 5 -> unmapped page 6!). The grouped check fails R_UNGROUP twice,
    // retiring the trace and falling back to ungrouped execution with exact Tier 0 parity.
    let head = CODE;
    let body = PAGE1;
    let head_code = [b_imm(head, body)];
    let body_code = [
        ldr_x(1, 2, 0),                // leader at PAGE1 + 0
        cbz_x(body + 4, body + 12, 3), // skip second load when x3 == 0
        ldr_x(4, 2, 16),               // grouped member at +16
        add_reg(5, 5, 1),
        subs_imm(0, 0, 1),
        cbnz_x(body + 20, head, 0),
        SVC,
    ];
    let code_at: &[(u64, &[u32])] = &[(head, &head_code), (body, &body_code)];

    for_each_regs(|regs, dbt| {
        // Warm up on DATA + 0 (contiguous, both loads valid) -> compiles grouped cross-page trace.
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[2] = DATA;
            s.x[3] = 1;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected grouped trace ({regs:?})");

        // Now point x2 to last 8 bytes of DATA page 5 (page 6 is unmapped!) with x3 = 0 so
        // the second load is NOT taken -> triggers R_UNGROUP twice and retires the trace cleanly.
        let edge = DATA + 5 * PAGE_SIZE + PAGE_SIZE - 8;
        let before_ungroup = dbt.stats().ungrouped;
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 10;
            s.x[2] = edge;
            s.x[3] = 0;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(
            dbt.stats().ungrouped > before_ungroup,
            "expected R_UNGROUP on non-head trace segment ({regs:?})"
        );
    });
}

#[test]
fn trace_watchpoints_and_precise_faults() {
    let head = CODE;
    let body = PAGE1;
    let head_code = [b_imm(head, body)];
    let body_code = [
        ldr_x(1, 2, 0),
        str_x(1, 2, 8),
        add_reg(3, 3, 1),
        subs_imm(0, 0, 1),
        cbnz_x(body + 16, head, 0),
        SVC,
    ];
    let code_at: &[(u64, &[u32])] = &[(head, &head_code), (body, &body_code)];

    for_each_regs(|regs, dbt| {
        // Compile trace first.
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[2] = DATA;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected trace ({regs:?})");

        // 1. Hardware watchpoint on DATA + 8 (hit by str_x in segment 2 of compiled trace).
        let mut g0 = build_guest(code_at);
        let mut g1 = build_guest(code_at);
        for g in [&mut g0, &mut g1] {
            let s = g.cpu.state_mut();
            s.set_hw_debug(&[], &[(DATA + 8, DATA + 16, WATCH_STORE)]);
            s.x[0] = 5;
            s.x[2] = DATA;
            s.pc = head;
        }
        let e0 = g0.cpu.run();
        let e1 = dbt.run(&mut g1.cpu);
        assert_eq!(
            e1,
            Exit::Fault {
                addr: DATA + 8,
                access: Access::Write,
                kind: FaultKind::Watchpoint,
            },
            "expected watchpoint fault ({regs:?})"
        );
        assert_eq!(e1, e0);
        assert_eq!(g1.cpu.state().pc, body + 4);
        assert_eq!(g1.cpu.state().x, g0.cpu.state().x);

        // 2. Precise unmapped fault on DATA + 6*PAGE_SIZE (unmapped page).
        let unmapped = DATA + 6 * PAGE_SIZE;
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 5;
            s.x[2] = unmapped;
        });
        assert_eq!(
            exit,
            Exit::Fault {
                addr: unmapped,
                access: Access::Read,
                kind: FaultKind::Page,
            },
            "expected precise unmapped fault ({regs:?})"
        );

        // 3. Hardware watchpoint active on load too.
        let mut g0 = build_guest(code_at);
        let mut g1 = build_guest(code_at);
        for g in [&mut g0, &mut g1] {
            let s = g.cpu.state_mut();
            s.set_hw_debug(&[], &[(DATA, DATA + 8, WATCH_LOAD)]);
            s.x[0] = 5;
            s.x[2] = DATA;
            s.pc = head;
        }
        assert_eq!(dbt.run(&mut g1.cpu), g0.cpu.run());
        assert_eq!(g1.cpu.state().pc, body);
    });
}

#[test]
fn trace_code_group_retire_outside_and_pool_reuse() {
    let head = CODE;
    let body_p1 = PAGE1;
    let head_code = [b_imm(head, body_p1)];
    let body_v1 = [
        add_imm(1, 1, 2),
        subs_imm(0, 0, 1),
        cbnz_x(body_p1 + 8, head, 0),
        SVC,
    ];
    let body_v2 = [
        add_imm(1, 1, 9),
        subs_imm(0, 0, 1),
        cbnz_x(body_p1 + 8, head, 0),
        SVC,
    ];

    let Some(space) = DbtSpace::new(0x7ace_0001, DbtRegs::Default) else {
        return;
    };
    let src0 = DbtSource {
        start: CODE,
        len: PAGE_SIZE,
        id: [1, 2, 3, 4, 5],
    };
    let src1 = DbtSource {
        start: PAGE1,
        len: PAGE_SIZE,
        id: [6, 7, 8, 9, 10],
    };
    space.share(&[src0, src1]);
    let mut dbt = Dbt::attach(&space, space.new_tag().unwrap()).unwrap();

    let mut g = build_guest(&[(head, &head_code), (body_p1, &body_v1)]);
    g.cpu.state_mut().x[0] = HOT_ITERS;
    g.cpu.state_mut().pc = head;
    assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
    assert_eq!(g.cpu.state().x[1], HOT_ITERS * 2);
    assert!(dbt.stats().traces >= 1);

    // retire_outside keeping only src0 (page 0) must retire the shared trace spanning page 0 + page 1!
    space.retire_outside(&[src0]);
    g.code(body_p1, &body_v2);
    g.cpu.state_mut().x[0] = 10;
    g.cpu.state_mut().x[1] = 0;
    g.cpu.state_mut().pc = head;
    assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
    assert_eq!(g.cpu.state().x[1], 90);

    // Pool reuse: return instance with a live tag-0 trace to pool, verify unchanged page 1 reuses
    // it without recompiling, then modify page 1 and verify dbt_recheck retires the stale trace.
    drop(dbt);
    drop(space);
    let space2 = DbtSpace::new(0x7ace_0001, DbtRegs::Default).unwrap();
    let mut dbt2 = Dbt::attach(&space2, 0).unwrap();
    g.code(body_p1, &body_v1);
    g.cpu.state_mut().x[0] = HOT_ITERS;
    g.cpu.state_mut().x[1] = 0;
    g.cpu.state_mut().pc = head;
    assert!(matches!(dbt2.run(&mut g.cpu), Exit::Svc { imm: 0 }));
    assert_eq!(g.cpu.state().x[1], HOT_ITERS * 2);
    assert!(dbt2.stats().traces >= 1);
    drop(dbt2);
    drop(space2);

    let space3 = DbtSpace::new(0x7ace_0001, DbtRegs::Default).unwrap();
    let mut dbt3 = Dbt::attach(&space3, 0).unwrap();
    g.cpu.state_mut().x[0] = HOT_ITERS;
    g.cpu.state_mut().x[1] = 0;
    g.cpu.state_mut().pc = head;
    assert!(matches!(dbt3.run(&mut g.cpu), Exit::Svc { imm: 0 }));
    assert_eq!(g.cpu.state().x[1], HOT_ITERS * 2);
    assert_eq!(
        dbt3.stats().traces,
        0,
        "matching pooled tag-0 trace should be reused across dbt_recheck"
    );
    drop(dbt3);
    drop(space3);

    let space4 = DbtSpace::new(0x7ace_0001, DbtRegs::Default).unwrap();
    let mut dbt4 = Dbt::attach(&space4, 0).unwrap();
    g.code(body_p1, &body_v2);
    g.cpu.state_mut().x[0] = 10;
    g.cpu.state_mut().x[1] = 0;
    g.cpu.state_mut().pc = head;
    assert!(matches!(dbt4.run(&mut g.cpu), Exit::Svc { imm: 0 }));
    assert_eq!(g.cpu.state().x[1], 90);
}

#[test]
fn trace_multithreaded_execution_with_concurrent_flush() {
    let head = CODE;
    let body = PAGE1;
    let head_code = [b_imm(head, body)];
    let body_code = [
        add_imm(1, 1, 3),
        subs_imm(0, 0, 1),
        cbnz_x(body + 8, head, 0),
        SVC,
    ];

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let Some(space) = DbtSpace::new(0, regs) else {
            return;
        };
        let barrier = Arc::new(Barrier::new(4));
        let saw_trace = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let space = Arc::clone(&space);
            let barrier = Arc::clone(&barrier);
            let saw_trace = Arc::clone(&saw_trace);
            handles.push(thread::spawn(move || {
                let mut dbt = Dbt::attach(&space, 0).unwrap();
                let mut g = build_guest(&[(head, &head_code), (body, &body_code)]);
                barrier.wait();
                for round in 0..20u64 {
                    let iters = HOT_ITERS + (tid as u64) * 5;
                    g.cpu.state_mut().x[0] = iters;
                    g.cpu.state_mut().x[1] = 0;
                    g.cpu.state_mut().pc = head;
                    loop {
                        match dbt.run(&mut g.cpu) {
                            Exit::Svc { imm: 0 } => break,
                            Exit::Kick => continue,
                            other => panic!("unexpected exit {other:?} ({regs:?})"),
                        }
                    }
                    assert_eq!(g.cpu.state().x[1], iters * 3);
                    if tid == 0 && round % 5 == 4 {
                        dbt.flush();
                    }
                }
                if dbt.stats().traces > 0 {
                    saw_trace.store(true, Ordering::Relaxed);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            saw_trace.load(Ordering::Relaxed),
            "expected at least one trace compiled across threads ({regs:?})"
        );
    }
}

fn assert_side_exit_cycle_kickable(
    regs: DbtRegs,
    dbt: &mut Dbt,
    code_at: &[(u64, &[u32])],
    head: u64,
    label: &str,
) {
    let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
        s.x[0] = HOT_ITERS;
        s.x[2] = 0;
    });
    assert!(matches!(exit, Exit::Svc { imm: 0 }));
    assert!(traces >= 1, "expected {label} trace ({regs:?})");

    let mut g = build_guest(code_at);
    g.cpu.state_mut().x[0] = 10;
    g.cpu.state_mut().x[2] = 1;
    g.cpu.state_mut().pc = head;
    let kicker = g.cpu.kicker();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let bg = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(20));
        while !done_bg.load(Ordering::Relaxed) {
            unsafe { kicker.kick() };
            thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    let exit = dbt.run(&mut g.cpu);
    done.store(true, Ordering::Relaxed);
    bg.join().unwrap();
    assert_eq!(
        exit,
        Exit::Kick,
        "{label} side-exit cycle must remain kickable ({regs:?})"
    );
    assert!(
        g.cpu.state().x[3] > 0,
        "expected mid block to execute in {label} ({regs:?})"
    );
}

#[test]
fn trace_internal_backward_branch_side_exit_remains_kickable() {
    // Regression test for the R_CHAIN_FWD strict-order invariant:
    //   head (CODE+0x100) jumps BACKWARD internally to low (CODE+0x00).
    //   low has a conditional side-exit to mid (CODE+0x40), where mid > low BUT mid < head!
    //   mid jumps forward (R_CHAIN_FWD) back to head.
    // Because mid < head, the trace's side-exit at low MUST use R_CHAIN (not R_CHAIN_FWD) so the
    // cycle head -> low -> mid -> head still passes a kick check and terminates on cpu.kick().
    let low = CODE;
    let mid = CODE + 0x40;
    let head = CODE + 0x100;

    let head_code = [b_imm(head, low)];
    let low_code = [
        add_imm(1, 1, 1),
        cbnz_x(low + 4, mid, 2),
        subs_imm(0, 0, 1),
        cbnz_x(low + 12, head, 0),
        SVC,
    ];
    let mid_code = [add_imm(3, 3, 1), b_imm(mid + 4, head)];
    let code_a: &[(u64, &[u32])] = &[(low, &low_code), (mid, &mid_code), (head, &head_code)];
    for_each_regs(|regs, dbt| {
        assert_side_exit_cycle_kickable(regs, dbt, code_a, head, "inverted-layout");
    });

    // Subtest B: trace genuinely rooted at high PC `head` (CODE+0x100) via backward latch at
    // CODE+0x140, jumping backward internally to `low` (CODE+0x00) with side-exit to `mid`
    // (CODE+0x40), where `low < mid < head` and `mid -> head` is forward (R_CHAIN_FWD).
    let latch = CODE + 0x140;
    let low_b = [
        add_imm(1, 1, 1),
        cbnz_x(low + 4, mid, 2),
        b_imm(low + 8, latch),
    ];
    let latch_b = [subs_imm(0, 0, 1), cbnz_x(latch + 4, head, 0), SVC];
    let code_b: &[(u64, &[u32])] = &[
        (low, &low_b),
        (mid, &mid_code),
        (head, &head_code),
        (latch, &latch_b),
    ];
    for_each_regs(|regs, dbt| {
        assert_side_exit_cycle_kickable(regs, dbt, code_b, head, "high-head");
    });
}

#[test]
fn trace_cross_block_grouping_across_bl_ret_and_adrp_konst() {
    // Head loads [sp, #0], computes DATA address with ADRP, calls leaf (which loads [sp, #8] and
    // [x10, #0]), returns, then loads [sp, #16] and [x10, #8] -> groups across BL/RET!
    let head = CODE;
    let leaf = CODE + 0x40;
    let adrp_off = (((DATA & !0xfff) as i64 - (head & !0xfff) as i64) >> 12) as u32;
    let adrp_x10 = 0x9000_0000 | ((adrp_off & 3) << 29) | (((adrp_off >> 2) & 0x7_ffff) << 5) | 10;

    let head_code = [
        ldr_x(1, 31, 0), // [sp, #0]
        adrp_x10,        // x10 = DATA (known constant across BL!)
        bl_imm(head + 8, leaf),
        ldr_x(2, 31, 16), // [sp, #16] (groups with [sp, #0] and leaf's [sp, #8]!)
        ldr_x(3, 10, 8),  // [x10, #8] (known constant / grouped!)
        add_reg(4, 4, 1),
        add_reg(4, 4, 2),
        add_reg(4, 4, 3),
        subs_imm(0, 0, 1),
        cbnz_x(head + 36, head, 0),
        SVC,
    ];
    let leaf_code = [
        ldr_x(5, 31, 8), // [sp, #8]
        ldr_x(6, 10, 0), // [x10, #0]
        add_reg(4, 4, 5),
        add_reg(4, 4, 6),
        RET,
    ];
    let code_at: &[(u64, &[u32])] = &[(head, &head_code), (leaf, &leaf_code)];

    for_each_regs(|regs, dbt| {
        let before_grouped = dbt.stats().insns_grouped;
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp -= 32;
            s.x[0] = HOT_ITERS;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected cross-BL grouped trace ({regs:?})");
        assert!(
            dbt.stats().insns_grouped > before_grouped,
            "expected cross-block grouping inside trace ({regs:?})"
        );
    });
}

#[test]
fn trace_recording_aborts_precisely_on_mid_record_svc_and_fault() {
    // Loop hits TRACE_HOT_THRESH on the TRACE_HOT_THRESH-th back-edge.
    // On that exact iteration (x0 == 1), branch into an SVC or unmapped load DURING recording!
    let head = CODE;
    let body = CODE + 0x40;
    let trap = CODE + 0x80;

    let head_code = [b_imm(head, body)];
    let body_code = [
        cmp_imm(0, 1),
        b_cond(body + 4, trap, COND_EQ), // fires right when x0 == 1 (during recording!)
        add_imm(1, 1, 1),
        subs_imm(0, 0, 1),
        cbnz_x(body + 16, head, 0),
        SVC,
    ];
    let trap_svc = [add_imm(2, 2, 42), SVC];
    let trap_fault = [ldr_x(2, 3, 0), SVC];

    for_each_regs(|regs, dbt| {
        // Case 1: mid-recording SVC (on the TRACE_HOT_THRESH-th back-edge, x0 reaches 1).
        let (exit, _) = compare_t0_t1(
            regs,
            dbt,
            &[(head, &head_code), (body, &body_code), (trap, &trap_svc)],
            head,
            |s| {
                s.x[0] = TRACE_HOT_THRESH + 2;
            },
        );
        assert!(matches!(exit, Exit::Svc { imm: 0 }));

        // Case 2: mid-recording unmapped fault on a fresh Dbt.
        let mut dbt2 = Dbt::with_regs(regs).unwrap();
        let unmapped = DATA + 6 * PAGE_SIZE;
        let (exit, _) = compare_t0_t1(
            regs,
            &mut dbt2,
            &[(head, &head_code), (body, &body_code), (trap, &trap_fault)],
            head,
            |s| {
                s.x[0] = TRACE_HOT_THRESH + 2;
                s.x[3] = unmapped;
            },
        );
        assert_eq!(
            exit,
            Exit::Fault {
                addr: unmapped,
                access: Access::Read,
                kind: FaultKind::Page,
            }
        );
    });
}

#[test]
fn polymorphic_br_switch_loop_is_rejected_without_regression() {
    // Alternating BR target every iteration (h1 <-> h2): trace_confirm_indirect must detect the
    // polymorphism and decline emitting a mispredicting single-target BR_GUARD while matching Tier 0.
    let head = CODE;
    let h1 = CODE + 0x40;
    let h2 = CODE + 0x80;
    let latch = CODE + 0xc0;

    let head_code = [
        // Toggle x16 between x8 (h1) and x9 (h2) via EOR with x10 = h1 ^ h2
        0xca0a_0210, // eor x16, x16, x10
        br(16),
    ];
    let h1_code = [add_imm(1, 1, 3), b_imm(h1 + 4, latch)];
    let h2_code = [add_imm(1, 1, 5), b_imm(h2 + 4, latch)];
    let latch_code = [subs_imm(0, 0, 1), cbnz_x(latch + 4, head, 0), SVC];
    let code_at: &[(u64, &[u32])] = &[
        (head, &head_code),
        (h1, &h1_code),
        (h2, &h2_code),
        (latch, &latch_code),
    ];

    for_each_regs(|regs, dbt| {
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[8] = h1;
            s.x[9] = h2;
            s.x[10] = h1 ^ h2;
            s.x[16] = h1;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert_eq!(
            traces, 0,
            "polymorphic BR loop should not install a single-target guard ({regs:?})"
        );
    });
}

#[test]
fn cold_backward_edges_evict_and_do_not_starve_hot_trace() {
    // 1,500 distinct cold 2-block loops (exceeding TRACE_PROF_SLOTS = 1024) each execute only
    // twice so every one arms a profiling slot and never reaches TRACE_HOT_THRESH, followed by a
    // hot 2-block loop. Set-associative eviction must disarm cold trampolines and still compile
    // the hot trace, and re-running all 1,500 cold loops afterwards must stay exact.
    const COLD_LOOPS: usize = 1500;
    const EXTRA_PAGES: usize = 10; // 40 KiB > 1500 * 24 B + hot loop
    const EXTRA_CODE: u64 = CODE + 0x10_0000;
    const MOV_X2_2: u32 = 0xd280_0042; // mov x2, #2

    let mut insns = Vec::with_capacity(COLD_LOOPS * 6 + 16);
    for _ in 0..COLD_LOOPS {
        let base = EXTRA_CODE + (insns.len() as u64) * 4;
        let head = base + 4;
        let body = base + 12;
        insns.push(MOV_X2_2);
        // 2-block loop (head -> b body; pad; body -> add + subs + cbnz head) so fast_loop skips it
        insns.push(b_imm(head, body));
        insns.push(0xd503_201f); // nop (unreachable pad between head and body)
        insns.push(add_imm(1, 1, 1));
        insns.push(subs_imm(2, 2, 1));
        insns.push(cbnz_x(body + 8, head, 2));
    }
    let hot_head = EXTRA_CODE + (insns.len() as u64) * 4;
    let hot_body = hot_head + 8;
    insns.push(b_imm(hot_head, hot_body));
    insns.push(0xd503_201f);
    insns.push(add_imm(1, 1, 3));
    insns.push(subs_imm(0, 0, 1));
    insns.push(cbnz_x(hot_body + 8, hot_head, 0));
    insns.push(SVC);
    assert!(insns.len() * 4 <= EXTRA_PAGES * PAGE_SIZE as usize);

    for_each_regs(|regs, dbt| {
        let mut g = Guest::with_pages(3 + EXTRA_PAGES);
        let base_ptr = NonNull::from(&mut g.pages[3]).cast::<u8>();
        unsafe {
            g.mmu
                .map(
                    EXTRA_CODE,
                    base_ptr,
                    EXTRA_PAGES as u64 * PAGE_SIZE,
                    prot::READ | prot::EXEC,
                )
                .unwrap();
        }
        for (idx, word) in insns.iter().enumerate() {
            let off = idx * 4;
            g.pages[3 + off / 4096].0[off % 4096..off % 4096 + 4]
                .copy_from_slice(&word.to_le_bytes());
        }

        // Pass 1: arm 1,500 cold loops (forcing eviction), then run the hot loop.
        let before = dbt.stats().traces;
        {
            let s = g.cpu.state_mut();
            s.pc = EXTRA_CODE;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        let expected = (COLD_LOOPS as u64) * 2 + HOT_ITERS * 3;
        assert_eq!(g.cpu.state().x[1], expected, "pass 1 mismatch ({regs:?})");
        assert!(
            dbt.stats().traces > before,
            "hot loop after {COLD_LOOPS} cold loops must still compile a trace ({regs:?})"
        );

        // Pass 2: re-run through all disarmed/evicted cold trampolines + compiled hot trace.
        {
            let s = g.cpu.state_mut();
            s.pc = EXTRA_CODE;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], expected, "pass 2 mismatch ({regs:?})");
    });
}

#[test]
fn invalidated_trace_releases_prof_slot_for_retracing() {
    let head = CODE;
    let body = CODE + 0x40;
    let head_code = [b_imm(head, body)];
    let body_v1 = [
        add_imm(1, 1, 3),
        subs_imm(0, 0, 1),
        cbnz_x(body + 8, head, 0),
        SVC,
    ];
    let body_v2 = [
        add_imm(1, 1, 7),
        subs_imm(0, 0, 1),
        cbnz_x(body + 8, head, 0),
        SVC,
    ];

    for_each_regs(|regs, dbt| {
        let mut g = Guest::with_pages(3);
        g.code(head, &head_code);
        g.code(body, &body_v1);
        {
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS * 3);
        let after_v1 = dbt.stats().traces;
        assert!(after_v1 >= 1, "expected initial trace ({regs:?})");

        // Patch body and invalidate: dbt_trace_on_retire releases the DONE profiling slot so
        // the rewritten loop can be re-profiled and compiled into a fresh trace.
        g.code(body, &body_v2);
        dbt.invalidate(&g.cpu, body, 4);
        {
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS * 7);
        assert!(
            dbt.stats().traces > after_v1,
            "expected invalidated trace head to re-profile and re-trace ({regs:?})"
        );
    });
}

#[test]
fn hoist_invariant_single_stolen_tbi_and_balanced_sp() {
    // Multi-block loop with:
    //  - single access per iteration on invariant x19 (cannot be grouped by dbt_plan_group alone)
    //  - invariant stolen base (x16 on Default, x21 on Go)
    //  - TBI top-byte-tagged invariant base x20 (plus affine alias x5 = x20 + 16)
    //  - inlined callee doing balanced stp [sp, #-16]! / ldr [sp, #8] / ldp [sp], #16
    //  - non-invariant pointer x4 advancing by +8 with two accesses (regular group slot must not
    //    clobber hoisted dbt_groups[] slots)
    //  - early side-exit inside the callee when x6 == 1 to verify exact modified SP at side exit
    let head = CODE;
    let body = CODE + 0x40;
    let callee = CODE + 0x90;
    let early = CODE + 0xd0;

    for_each_regs(|regs, dbt| {
        let stolen = match regs {
            DbtRegs::Default => 16,
            DbtRegs::Go => 21,
        };
        let head_code = [
            // Single access on invariant x19 -> only hoisting can group this.
            ldr_x(7, 19, 8),
            add_reg(1, 1, 7),
            b_imm(head + 8, body),
        ];
        let body_code = [
            // Access via invariant stolen base + affine alias of TBI-tagged x20.
            ldr_x(8, stolen, 16),
            add_reg(1, 1, 8),
            add_imm(5, 20, 16),
            ldr_x(9, 5, 8),
            add_reg(1, 1, 9),
            // Two accesses on non-invariant x4 (forms a regular group interleaved with hoisted slots).
            ldr_x(10, 4, 0),
            ldr_x(11, 4, 8),
            add_reg(1, 1, 10),
            add_reg(1, 1, 11),
            0xd27d_0084, // eor x4, x4, #8 (non-invariant, stays inside DATA..DATA+24)
            // Call callee with balanced SP push/pop.
            bl_imm(body + 40, callee),
            subs_imm(0, 0, 1),
            cbnz_x(body + 48, head, 0),
            SVC,
        ];
        let callee_code = [
            stp_x_pre(1, 30, 31, -16),
            // Side exit while SP is pushed by -16 when x0 == x6.
            0xeb06_001f, // cmp x0, x6
            b_cond(callee + 8, early, COND_EQ),
            ldr_x(12, 31, 0),
            add_reg(1, 1, 12),
            ldp_x_post(13, 30, 31, 16),
            add_reg(1, 1, 13),
            RET,
        ];
        let early_code = [SVC];
        let code_at: &[(u64, &[u32])] = &[
            (head, &head_code),
            (body, &body_code),
            (callee, &callee_code),
            (early, &early_code),
        ];

        // Normal full run: compiles hoisted trace and runs through loop_entry.
        let grouped_before = dbt.stats().insns_grouped;
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[4] = DATA;
            s.x[6] = 0; // never hits early exit
            s.x[19] = DATA + 0x100;
            s.x[stolen as usize] = DATA + 0x200;
            s.x[20] = (0xab_u64 << 56) | (DATA + 0x300);
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected hoisted trace ({regs:?})");
        assert!(
            dbt.stats().insns_grouped > grouped_before,
            "expected hoisted invariant accesses to count as grouped ({regs:?})"
        );

        // Re-run hitting the mid-callee side exit while SP is shifted by -16: guest SP must match T0.
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 20;
            s.x[1] = 0;
            s.x[4] = DATA;
            s.x[6] = 5;
            s.x[19] = DATA + 0x100;
            s.x[stolen as usize] = DATA + 0x200;
            s.x[20] = (0xab_u64 << 56) | (DATA + 0x300);
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
    });
}

#[test]
fn hoist_const_adrp_and_literal_bases() {
    // Loop with ADRP+ADD+LDR and LDR (literal) on every iteration, closed by unconditional B.
    let head = CODE;
    let body = CODE + 0x40;
    let lit_addr = CODE + 0x80;
    // ADRP x7, DATA (page delta = (DATA - CODE) >> 12)
    let page_delta = ((DATA as i64 - CODE as i64) >> 12) as u32;
    let adrp_x7_data =
        0x9000_0007 | ((page_delta & 3) << 29) | (((page_delta >> 2) & 0x7_ffff) << 5);
    // LDR x8, lit_addr (PC = body + 12)
    let lit_disp = (((lit_addr as i64) - ((body + 12) as i64)) / 4) as u32;
    let ldr_lit_x8 = 0x5800_0008 | ((lit_disp & 0x7_ffff) << 5);

    let head_code = [cbz_x(head, body + 32, 0), b_imm(head + 4, body)];
    let body_code = [
        adrp_x7_data,
        add_imm(7, 7, 0x40),
        ldr_x(9, 7, 8),
        ldr_lit_x8,
        add_reg(1, 1, 9),
        add_reg(1, 1, 8),
        subs_imm(0, 0, 1),
        b_imm(body + 28, head), // unconditional closing back-edge -> direct branch to loop_entry
    ];
    let done_code = [SVC];
    let lit_words = [0x1122_3344, 0x5566_7788];
    let code_at: &[(u64, &[u32])] = &[
        (head, &head_code),
        (body, &body_code),
        (body + 32, &done_code),
        (lit_addr, &lit_words),
    ];

    for_each_regs(|regs, dbt| {
        let grouped_before = dbt.stats().insns_grouped;
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected const-hoisted trace ({regs:?})");
        assert!(
            dbt.stats().insns_grouped > grouped_before,
            "expected ADRP and literal accesses to be hoisted ({regs:?})"
        );
    });
}

#[test]
fn hoist_single_block_non_fast_loop_pointer_chase() {
    // Single-block pointer-chasing loop (rejected by dbt_loop.c because x2 = [x2] is not strided)
    // with one loop-invariant base load [x19, #8]: hoisting must still compile a trace and group it.
    let head = CODE;
    let loop_code = [
        ldr_x(2, 2, 0), // chase pointer (non-invariant, non-strided)
        ldr_x(3, 19, 8),
        add_reg(1, 1, 3),
        subs_imm(0, 0, 1),
        cbnz_x(head + 16, head, 0),
        SVC,
    ];

    for_each_regs(|regs, dbt| {
        let mut g0 = Guest::with_data_pattern(|_, _| 0);
        let mut g1 = Guest::with_data_pattern(|_, _| 0);
        // Self-referential 2-node cycle at DATA + 0 and DATA + 8.
        let p0 = DATA;
        let p1 = DATA + 8;
        for g in [&mut g0, &mut g1] {
            g.code(head, &loop_code);
            let page = &mut g.pages[DATA_HOST_PAGES[0]].0;
            page[0..8].copy_from_slice(&p1.to_le_bytes());
            page[8..16].copy_from_slice(&p0.to_le_bytes());
            page[0x108..0x110].copy_from_slice(&0x1234_5678_u64.to_le_bytes());
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[2] = p0;
            s.x[19] = DATA + 0x100;
        }
        let traces_before = dbt.stats().traces;
        let grouped_before = dbt.stats().insns_grouped;
        let fl_before = dbt.stats().fast_loops;
        let e0 = g0.cpu.run();
        let e1 = dbt.run(&mut g1.cpu);
        assert_eq!(e1, e0, "exit mismatch ({regs:?})");
        assert_eq!(
            g1.cpu.state().x,
            g0.cpu.state().x,
            "gpr mismatch ({regs:?})"
        );
        assert_eq!(
            dbt.stats().fast_loops,
            fl_before,
            "pointer-chase loop should not match fast_loop ({regs:?})"
        );
        assert!(
            dbt.stats().traces > traces_before,
            "single-block non-fast-loop with invariant base should compile a trace ({regs:?})"
        );
        assert!(
            dbt.stats().insns_grouped > grouped_before,
            "invariant base load should be hoisted ({regs:?})"
        );
    });
}

#[test]
fn hoist_speculative_faults_sp_alignment_watchpoints_and_invalidation() {
    // Closed loop where hoisted writes to [x19, #0] and reads from [sp, #0] sit behind a
    // conditional early exit (cbz x2, exit).
    let head = CODE;
    let body = CODE + 0x40;
    let exit_pc = CODE + 0x80;

    let head_code = [cbz_x(head, exit_pc, 2), b_imm(head + 4, body)];
    let body_v1 = [
        ldr_x(3, 31, 0),
        str_x(3, 19, 0),
        add_imm(1, 1, 1),
        subs_imm(0, 0, 1),
        cbnz_x(body + 16, head, 0),
        SVC,
    ];
    let body_v2 = [
        ldr_x(3, 31, 0),
        str_x(3, 19, 0),
        add_imm(1, 1, 5),
        subs_imm(0, 0, 1),
        cbnz_x(body + 16, head, 0),
        SVC,
    ];
    let exit_code = [SVC];
    let code_at: &[(u64, &[u32])] = &[(head, &head_code), (body, &body_v1), (exit_pc, &exit_code)];

    for_each_regs(|regs, dbt| {
        // 1. Warm up and compile the hoisted trace.
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp -= 16;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[2] = 1;
            s.x[19] = DATA;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected hoisted trace ({regs:?})");

        // 2. Re-enter with x2 == 0 (takes early exit before touching x19 or SP) while x19 is
        //    UNMAPPED and SP is MISALIGNED: pre-header must exit R_UNGROUP cleanly with NO fault.
        let unmapped = DATA + 16 * PAGE_SIZE;
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp = (s.sp - 16) + 4;
            s.x[0] = 5;
            s.x[1] = 0;
            s.x[2] = 0;
            s.x[19] = unmapped;
        });
        assert!(
            matches!(exit, Exit::Svc { imm: 0 }),
            "speculative pre-header must not fault when branch skips access ({regs:?})"
        );

        // 3. Re-enter with x2 == 1 and misaligned SP: must report exact SP alignment fault at body.
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp = (s.sp - 16) + 4;
            s.x[0] = 5;
            s.x[1] = 0;
            s.x[2] = 1;
            s.x[19] = DATA;
        });
        assert!(
            matches!(
                exit,
                Exit::Fault {
                    kind: FaultKind::StackAlignment,
                    ..
                }
            ),
            "expected exact stack alignment fault when SP access runs ({regs:?})"
        );

        // 4. Fresh Dbt for watchpoint + invalidation tests on a live hoisted trace.
        let mut dbt2 = Dbt::with_regs(regs).unwrap();
        let mut g = build_guest(code_at);
        {
            let s = g.cpu.state_mut();
            s.sp -= 16;
            s.pc = head;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[2] = 1;
            s.x[19] = DATA;
        }
        assert!(matches!(dbt2.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert!(dbt2.stats().traces >= 1);

        // Arm a store watchpoint on DATA (hoisted base x19): watchpoint must stop on the hoisted
        // store at body + 4 with exact PC and address.
        g.cpu.tlb_flush();
        {
            let s = g.cpu.state_mut();
            s.set_hw_debug(&[], &[(DATA, DATA + 8, WATCH_STORE)]);
            s.pc = head;
            s.x[0] = 10;
            s.x[1] = 0;
            s.x[2] = 1;
            s.x[19] = DATA;
        }
        assert_eq!(
            dbt2.run(&mut g.cpu),
            Exit::Fault {
                addr: DATA,
                access: Access::Write,
                kind: FaultKind::Watchpoint,
            },
            "watchpoint on hoisted base must fire accurately ({regs:?})"
        );
        assert_eq!(g.cpu.state().pc, body + 4);

        // Clear watchpoint, patch body_v2, and invalidate: dbt_retire_flush must retire code[0],
        // code[2], and code[loop_off].
        g.cpu.state_mut().set_hw_debug(&[], &[]);
        g.code(body, &body_v2);
        dbt2.invalidate(&g.cpu, body, 12);
        {
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = 20;
            s.x[1] = 0;
            s.x[2] = 1;
            s.x[19] = DATA;
        }
        assert!(matches!(dbt2.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(
            g.cpu.state().x[1],
            100,
            "invalidated hoisted trace must execute patched body ({regs:?})"
        );
    });
}

#[test]
fn prewarmed_disk_loop_compiles_trace_and_invalidates_cleanly() {
    install_fault_guard();
    let head = CODE + 0x500;
    let body = CODE + 0x540;
    let done = CODE + 0x580;
    let head_code = [cbz_x(head, done, 0), b_imm(head + 4, body)];
    let body_v1 = [
        ldr_x(3, 19, 0),
        add_reg(1, 1, 3),
        subs_imm(0, 0, 1),
        b_imm(body + 12, head),
    ];
    let body_v2 = [add_imm(1, 1, 7), subs_imm(0, 0, 1), b_imm(body + 8, head)];
    let done_code = [SVC];
    let src = DbtSource {
        start: CODE,
        len: PAGE_SIZE,
        id: [0x51, 0x52, 0x53, 0x54, 0x55],
    };

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let Some(mut export_dbt) = Dbt::with_regs(regs) else {
            return;
        };
        let mut g = build_guest(&[(head, &head_code), (body, &body_v1), (done, &done_code)]);
        g.pages[DATA_HOST_PAGES[0]].0[..8].copy_from_slice(&3u64.to_le_bytes());
        {
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = 8; // cold enough to stay plain blocks before export
            s.x[1] = 0;
            s.x[19] = DATA;
        }
        assert!(matches!(export_dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(export_dbt.stats().traces, 0);
        let count = export_dbt.space().block_count();
        let image = export_dbt
            .space()
            .export_source(&src, None, count, 0)
            .expect("export plain loop image");
        drop(export_dbt);

        let mut dbt = Dbt::with_regs(regs).unwrap();
        assert_eq!(dbt.space().prewarm_source(&g.mmu, &src, &image), Ok(count));
        {
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = 16_500; // exceeds TRACE_PREWARM_HOT_SHIFT = 14 (16384)
            s.x[1] = 0;
            s.x[19] = DATA;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], 16_500 * 3);
        assert_eq!(
            dbt.stats().blocks,
            0,
            "prewarmed loop should run without translating new plain blocks ({regs:?})"
        );
        assert_eq!(
            dbt.stats().exits_chain,
            0,
            "batch prewarm trampolines should avoid cold loop R_CHAIN exits ({regs:?})"
        );
        assert!(
            dbt.stats().traces >= 1,
            "hot prewarmed loop should compile a trace ({regs:?})"
        );

        // Mutating body and invalidating must retire the prewarmed trace cleanly.
        g.code(body, &body_v2);
        dbt.invalidate(&g.cpu, body, 16);
        {
            let s = g.cpu.state_mut();
            s.pc = head;
            s.x[0] = 20;
            s.x[1] = 0;
            s.x[19] = DATA;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], 140);
    }
}

#[test]
fn backward_bl_and_far_b_skip_trace_profiling() {
    install_fault_guard();
    // Place callee at lower PC (CODE + 0x600) and caller at higher PC (CODE + 0x640), plus a far
    // tail-call B jumping backward > 8 KiB (CODE + 0x3000 -> CODE + 0x600).
    let callee = CODE + 0x600;
    let caller = CODE + 0x640;
    let far_entry = CODE + 3 * PAGE_SIZE;
    let callee_code = [add_imm(1, 1, 1), RET];
    let caller_code = [bl_imm(caller, callee), SVC];
    let far_tail_code = [b_imm(far_entry, callee)];

    let src = DbtSource {
        start: CODE,
        len: 4 * PAGE_SIZE,
        id: [0x61, 0x62, 0x63, 0x64, 0x65],
    };

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let Some(mut dbt) = Dbt::with_regs(regs) else {
            return;
        };
        let mut g = Guest::with_pages(5);
        g.code(callee, &callee_code);
        g.code(caller, &caller_code);
        // Map two extra code pages at CODE + 2*PAGE_SIZE..CODE + 4*PAGE_SIZE backed by pages[3..5].
        g.pages[4].0[..4].copy_from_slice(&far_tail_code[0].to_le_bytes());
        unsafe {
            g.mmu
                .map(
                    CODE + 2 * PAGE_SIZE,
                    NonNull::from(&mut g.pages[3]).cast(),
                    2 * PAGE_SIZE,
                    prot::READ | prot::EXEC,
                )
                .unwrap();
        }

        // 1. Runtime backward BL and far backward B (> 8 KiB) must not trigger trace compilation.
        let mut expected = 0u64;
        for _ in 0..(TRACE_HOT_THRESH + 100) {
            let s = g.cpu.state_mut();
            s.pc = caller;
            s.x[1] = expected;
            assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
            expected += 1;
            assert_eq!(g.cpu.state().x[1], expected);

            let s = g.cpu.state_mut();
            s.pc = far_entry;
            s.x[30] = caller + 4; // SVC return landing
            assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
            expected += 1;
            assert_eq!(g.cpu.state().x[1], expected);
        }
        assert_eq!(
            dbt.stats().traces,
            0,
            "backward BL and far tail-call B must not compile traces ({regs:?})"
        );

        // 2. After disk prewarm, both edges must stay eagerly linked with zero R_CHAIN exits.
        let count = dbt.space().block_count();
        let image = dbt
            .space()
            .export_source(&src, None, count, 0)
            .expect("export call/tail image");
        drop(dbt);

        let mut pre = Dbt::with_regs(regs).unwrap();
        assert_eq!(pre.space().prewarm_source(&g.mmu, &src, &image), Ok(count));
        for _ in 0..10u64 {
            let s = g.cpu.state_mut();
            s.pc = caller;
            s.x[1] = 0;
            assert!(matches!(pre.run(&mut g.cpu), Exit::Svc { imm: 0 }));
            assert_eq!(g.cpu.state().x[1], 1);

            let s = g.cpu.state_mut();
            s.pc = far_entry;
            s.x[30] = caller + 4;
            assert!(matches!(pre.run(&mut g.cpu), Exit::Svc { imm: 0 }));
            assert_eq!(g.cpu.state().x[1], 2);
        }
        assert_eq!(
            pre.stats().exits_chain,
            0,
            "prewarmed backward BL and far B must remain eagerly linked ({regs:?})"
        );
        assert_eq!(pre.stats().traces, 0);
    }
}

#[test]
fn profiling_site_overflow_links_directly_without_trampoline_hop() {
    // Twelve distinct arms jump backward to one header (`> TRACE_PROF_SITES = 8`):
    //   head:   cbz x0, done; ldr x3, [x2, x4, lsl #3]; br x3
    //   arm[k]: add x1, x1, #(k+1); [movz x4, #(k+1)%12]; subs x0, x0, #1; b head
    // Subtest A checks that overflow arms (8..11) link directly to `head` instead of stranding on
    // an unrecorded profiling trampoline: once arm[0] compiles a trace and retires plain `head`,
    // arm[11] hits the retirement forwarding stub (1..=2 times before `dbt_sync_range` finishes
    // lazy relinking) and then runs with zero further chain exits.
    // Subtest B cycles polymorphically across all 12 arms so the trace is rejected and matches T0.
    const ARMS: usize = 12;
    let head = CODE;
    let done = CODE + 0x20;
    let ldr_x3_x2_x4_lsl3 = 0xf860_7800 | (4 << 16) | (2 << 5) | 3;
    let head_code = [cbz_x(head, done, 0), ldr_x3_x2_x4_lsl3, br(3)];
    let done_code = [SVC];

    let build_switch_guest = |arms: &[(u64, Vec<u32>)]| {
        let mut g = build_guest(&[(head, &head_code), (done, &done_code)]);
        for (k, (pc, code)) in arms.iter().enumerate() {
            g.code(*pc, code);
            g.pages[DATA_HOST_PAGES[0]].0[k * 8..(k + 1) * 8].copy_from_slice(&pc.to_le_bytes());
        }
        g
    };
    let init_dispatch = |g: &mut Guest, iters: u64, arm: u64| {
        let s = g.cpu.state_mut();
        s.pc = head;
        s.x[0] = iters;
        s.x[1] = 0;
        s.x[2] = DATA;
        s.x[4] = arm;
    };
    let run_dispatch = |g: &mut Guest, dbt: &mut Dbt, iters: u64, arm: u64| -> u64 {
        init_dispatch(g, iters, arm);
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        g.cpu.state().x[1]
    };

    let fixed_arms: Vec<(u64, Vec<u32>)> = (0..ARMS)
        .map(|k| {
            let pc = CODE + 0x40 + (k as u64) * 0x20;
            (
                pc,
                vec![
                    add_imm(1, 1, (k + 1) as u32),
                    subs_imm(0, 0, 1),
                    b_imm(pc + 8, head),
                ],
            )
        })
        .collect();

    for_each_regs(|regs, dbt| {
        let mut g = build_switch_guest(&fixed_arms);
        // Phase 1: warm all 12 arms (24 total < TRACE_HOT_THRESH) so arms 0..7 fill
        // `pr->sites[0..7]` and arms 8..11 overflow and link directly to `head`.
        for k in 0..ARMS {
            assert_eq!(run_dispatch(&mut g, dbt, 2, k as u64), 2 * (k as u64 + 1));
        }
        assert_eq!(dbt.stats().traces, 0);

        // Phase 2: drive arm[0] hot to compile a monomorphic trace and retire plain `head`.
        assert_eq!(run_dispatch(&mut g, dbt, HOT_ITERS, 0), HOT_ITERS);
        assert!(
            dbt.stats().traces >= 1,
            "monomorphic hot arm[0] should compile a trace ({regs:?})"
        );

        // Phase 3a: overflow arm[11] must hit the retired `head` forwarding stub rather than
        // hopping through the trampoline (`0` chain exits).
        let chains_before = dbt.stats().exits_chain;
        assert_eq!(
            run_dispatch(&mut g, dbt, 2, (ARMS - 1) as u64),
            2 * ARMS as u64
        );
        let relink_chains = dbt.stats().exits_chain - chains_before;
        assert!(
            (1..=2).contains(&relink_chains),
            "overflow arm must hit retired head forwarding stub 1..=2 times, got {relink_chains} ({regs:?})"
        );

        // Phase 3b: once relinked, arm[11] must reach the trace with zero further chain exits.
        let chains_after = dbt.stats().exits_chain;
        assert_eq!(
            run_dispatch(&mut g, dbt, 10, (ARMS - 1) as u64),
            10 * ARMS as u64
        );
        assert_eq!(
            dbt.stats().exits_chain,
            chains_after,
            "relinked overflow arm must take zero further chain exits ({regs:?})"
        );
    });

    let poly_arms: Vec<(u64, Vec<u32>)> = (0..ARMS)
        .map(|k| {
            let pc = CODE + 0x40 + (k as u64) * 0x20;
            let next = ((k + 1) % ARMS) as u32;
            let movz_x4_next = 0xd280_0000 | (next << 5) | 4;
            (
                pc,
                vec![
                    add_imm(1, 1, (k + 1) as u32),
                    movz_x4_next,
                    subs_imm(0, 0, 1),
                    b_imm(pc + 12, head),
                ],
            )
        })
        .collect();

    for_each_regs(|regs, dbt| {
        let mut g0 = build_switch_guest(&poly_arms);
        let mut g1 = build_switch_guest(&poly_arms);
        init_dispatch(&mut g0, HOT_ITERS * 2, 0);
        assert!(matches!(g0.cpu.run(), Exit::Svc { imm: 0 }));
        let got = run_dispatch(&mut g1, dbt, HOT_ITERS * 2, 0);
        assert_eq!(got, g0.cpu.state().x[1]);
        assert_eq!(
            dbt.stats().traces,
            0,
            "polymorphic 12-arm switch must reject trace ({regs:?})"
        );
    });
}

#[test]
fn unstable_branch_and_inner_fast_loop_reject_trace() {
    // Part A: alternating internal branch (bit 0 of loop counter x0) must fail path-stability
    // confirmation and compile 0 traces while matching Tier 0.
    let head = CODE;
    let odd = CODE + 0x40;
    let latch = CODE + 0x80;
    let done = CODE + 0xc0;
    let alt_code: &[(u64, &[u32])] = &[
        (
            head,
            &[
                tbnz(head, odd, 0, 0),
                add_imm(1, 1, 3),
                b_imm(head + 8, latch),
            ],
        ),
        (odd, &[add_imm(1, 1, 5), b_imm(odd + 4, latch)]),
        (
            latch,
            &[
                subs_imm(0, 0, 1),
                b_cond(latch + 4, head, COND_NE),
                b_imm(latch + 8, done),
            ],
        ),
        (done, &[SVC]),
    ];

    for_each_regs(|regs, dbt| {
        let (exit, traces) = compare_t0_t1(regs, dbt, alt_code, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert_eq!(
            traces, 0,
            "alternating conditional branch loop must not compile a trace ({regs:?})"
        );
    });

    // Part B: outer loop wrapping a strip-mined inner fast loop must reject trace publication so
    // the inner native fast loop is not replaced by soft-TLB-checked linear trace code.
    let outer = CODE;
    let inner = CODE + 0x40;
    let after = CODE + 0x80;
    let end = CODE + 0xc0;
    let ldr_x2_post8 = 0xf840_8482; // ldr x2, [x4], #8
    let nested_code: &[(u64, &[u32])] = &[
        (
            outer,
            &[
                mov_reg(4, 3), // x4 = DATA
                0xd280_0045,   // mov x5, #2 (2 inner iterations per outer)
                b_imm(outer + 8, inner),
            ],
        ),
        (
            inner,
            &[
                ldr_x2_post8,
                add_reg(1, 1, 2),
                subs_imm(5, 5, 1),
                b_cond(inner + 12, inner, COND_NE),
                b_imm(inner + 16, after),
            ],
        ),
        (
            after,
            &[
                subs_imm(0, 0, 1),
                b_cond(after + 4, outer, COND_NE),
                b_imm(after + 8, end),
            ],
        ),
        (end, &[SVC]),
    ];

    for_each_regs(|regs, dbt| {
        let (exit, traces) = compare_t0_t1(regs, dbt, nested_code, outer, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[3] = DATA;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(
            dbt.stats().fast_loops >= 1,
            "inner loop must compile as a fast loop ({regs:?})"
        );
        assert_eq!(
            traces, 0,
            "outer loop must not compile a trace through an inner fast loop ({regs:?})"
        );
    });
}

#[test]
fn trace_hoist_multiple_windows_per_register() {
    // Large frame/struct in loop-invariant X19 accessed across THREE distant >2 KiB windows:
    //   window 0: [x19, #0], [x19, #8]
    //   window 1: [x19, #3072], [x19, #3080]   (> GROUP_SPAN from window 0)
    //   window 2: add x20, x19, #8192; ldr x5, [x20, #0]; str x1, [x20, #8] (in page 2!)
    // Multi-window clustering must hoist ALL three windows of X19 into separate dbt_groups slots.
    let head = CODE + 0x700;
    let body = CODE + 0x740;
    let done = CODE + 0x7a0;
    let head_code = [cbz_x(head, done, 0), b_imm(head + 4, body)];
    let body_code = [
        ldr_x(2, 19, 0), // window 0: offset 0
        ldr_x(3, 19, 8), // window 0: offset 8
        add_reg(1, 1, 2),
        add_reg(1, 1, 3),
        ldr_x(4, 19, 3072), // window 1: offset 3072
        ldr_x(5, 19, 3080), // window 1: offset 3080
        add_reg(1, 1, 4),
        add_reg(1, 1, 5),
        0x9140_0a74,     // add x20, x19, #0x2000 (8192 = 2 << 12)
        ldr_x(6, 20, 0), // window 2: offset 8192
        str_x(1, 20, 8), // window 2: offset 8200 (write!)
        add_reg(1, 1, 6),
        subs_imm(0, 0, 1),
        b_cond(body + 52, head, COND_NE),
        b_imm(body + 56, done),
    ];
    let done_code = [SVC];
    let code_at: &[(u64, &[u32])] = &[(head, &head_code), (body, &body_code), (done, &done_code)];

    for_each_regs(|regs, dbt| {
        let grouped_before = dbt.stats().insns_grouped;
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[19] = DATA;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(
            traces >= 1,
            "expected multi-window hoisted trace ({regs:?})"
        );
        // All 6 memory accesses across the 3 windows of X19 should be hoisted in the trace
        // (plus in-block grouped during warmup).
        assert!(
            dbt.stats().insns_grouped - grouped_before >= 6,
            "expected all 3 windows of X19 to hoist ({regs:?})"
        );
    });
}

#[test]
fn trace_hoist_tpidr_el0_and_msr_invalidation() {
    // Part A: Hot loop reading TPIDR_EL0 via MRS (both non-stolen and stolen target registers)
    // and accessing TLS offsets directly and via ADD-derived aliases; no MSR TPIDR_EL0 appears,
    // so cpu->tpidr_el0 is hoisted into a dbt_groups slot in the pre-header.
    let head = CODE + 0x800;
    let body = CODE + 0x840;
    let done = CODE + 0x8a0;
    let mrs_tpidr = |rt: u32| 0xd53b_d040 | rt;
    let msr_tpidr = |rt: u32| 0xd51b_d040 | rt;

    for_each_regs(|regs, dbt| {
        let stolen = match regs {
            DbtRegs::Default => 16u32,
            DbtRegs::Go => 21u32,
        };
        let head_code = [
            cbz_x(head, done, 0),
            cbz_x(head + 4, done, 2), // skip TLS accesses when x2 == 0
            b_imm(head + 8, body),
        ];
        let body_code = [
            mrs_tpidr(5),         // mrs x5, tpidr_el0
            ldr_x(6, 5, 0),       // ldr x6, [x5, #0] (hoisted TPIDR)
            add_imm(7, 5, 32),    // add x7, x5, #32
            str_x(6, 7, 8),       // str x6, [x7, #8] (hoisted TPIDR @ +40, write!)
            mrs_tpidr(stolen),    // mrs xStolen, tpidr_el0
            ldr_x(8, stolen, 16), // ldr x8, [xStolen, #16] (hoisted TPIDR @ +16)
            add_reg(1, 1, 6),
            add_reg(1, 1, 8),
            subs_imm(0, 0, 1),
            b_cond(body + 36, head, COND_NE),
            b_imm(body + 40, done),
        ];
        let done_code = [SVC];
        let code_at: &[(u64, &[u32])] =
            &[(head, &head_code), (body, &body_code), (done, &done_code)];

        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[2] = 1;
            s.tpidr_el0 = DATA;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected TPIDR_EL0 hoisted trace ({regs:?})");

        // Re-enter with x2 == 0 (skips body) and unmapped tpidr_el0: speculative pre-header check
        // must exit R_UNGROUP cleanly with NO fault and match Tier 0.
        let unmapped = DATA + 16 * PAGE_SIZE;
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.x[0] = 5;
            s.x[1] = 0;
            s.x[2] = 0;
            s.tpidr_el0 = unmapped;
        });
        assert!(
            matches!(exit, Exit::Svc { imm: 0 }),
            "speculative TPIDR_EL0 pre-header must not fault when branch skips body ({regs:?})"
        );
    });

    // Part B: Loop that mutates TPIDR_EL0 via MSR TPIDR_EL0 every iteration (alternating between
    // two data pages) must NOT hoist TPIDR_EL0 and must match Tier 0 bit-for-bit.
    let head_b = CODE + 0x900;
    let body_b = CODE + 0x940;
    let done_b = CODE + 0x9a0;
    let head_b_code = [cbz_x(head_b, done_b, 0), b_imm(head_b + 4, body_b)];
    let body_b_code = [
        mrs_tpidr(5),     // mrs x5, tpidr_el0
        ldr_x(6, 5, 0),   // ldr x6, [x5, #0]
        add_reg(1, 1, 6), // x1 += *tpidr_el0
        0xca04_00a5,      // eor x5, x5, x4 (toggle between DATA and DATA + PAGE_SIZE)
        msr_tpidr(5),     // msr tpidr_el0, x5 (invalidates TPIDR invariance!)
        subs_imm(0, 0, 1),
        b_cond(body_b + 24, head_b, COND_NE),
        b_imm(body_b + 28, done_b),
    ];
    let done_b_code = [SVC];
    let code_b: &[(u64, &[u32])] = &[
        (head_b, &head_b_code),
        (body_b, &body_b_code),
        (done_b, &done_b_code),
    ];
    for_each_regs(|regs, dbt| {
        let (exit, traces) = compare_t0_t1(regs, dbt, code_b, head_b, |s| {
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[4] = PAGE_SIZE; // DATA ^ PAGE_SIZE toggles page 0 <-> page 1
            s.tpidr_el0 = DATA;
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(
            traces >= 1,
            "multi-block loop with MSR TPIDR_EL0 should still compile safely ({regs:?})"
        );
    });
}

#[test]
fn trace_hoist_loop_invariant_mreg() {
    // Hot loop exercising loop-invariant M_REG hoisting:
    //   1. [x19, x20, lsl #3] plus balanced `add x20, x20, #1; str [x19, x20, lsl #3]; sub x20, x20, #1`
    //      coalescing into one hoisted M_REG group
    //   2. [x19, w8, sxtw #2] (32-bit sign-extended index)
    //   3. [sp, x20, lsl #3] (SP-based M_REG with SP alignment check)
    //   4. [xS1, xS2, lsl #3] (both base and index stolen in Default / Go)
    let head = CODE + 0xa00;
    let body = CODE + 0xa40;
    let done = CODE + 0xac0;
    let ldr_x_lsl3 = |rt: u32, rn: u32, rm: u32| 0xf860_7800 | (rm << 16) | (rn << 5) | rt;
    let str_x_lsl3 = |rt: u32, rn: u32, rm: u32| 0xf820_7800 | (rm << 16) | (rn << 5) | rt;
    let ldr_w_sxtw2 = |rt: u32, rn: u32, rm: u32| 0xb860_d800 | (rm << 16) | (rn << 5) | rt;

    for_each_regs(|regs, dbt| {
        let (s1, s2) = match regs {
            DbtRegs::Default => (16u32, 17u32),
            DbtRegs::Go => (21u32, 22u32),
        };
        let head_code = [cbz_x(head, done, 0), b_imm(head + 4, body)];
        let body_code = [
            ldr_x_lsl3(2, 19, 20), // [x19, x20, lsl #3]
            add_imm(20, 20, 1),    // x20 += 1
            str_x_lsl3(2, 19, 20), // [x19, (x20+1), lsl #3] (coalesced @ +8, write!)
            0xd100_0694,           // sub x20, x20, #1 (returns x20 to entry + 0)
            ldr_w_sxtw2(3, 19, 8), // [x19, w8, sxtw #2] (negative signed index!)
            ldr_x_lsl3(4, 31, 20), // [sp, x20, lsl #3]
            ldr_x_lsl3(5, s1, s2), // [xS1, xS2, lsl #3] (both stolen!)
            add_reg(1, 1, 2),
            add_reg(1, 1, 3),
            add_reg(1, 1, 4),
            add_reg(1, 1, 5),
            subs_imm(0, 0, 1),
            b_cond(body + 48, head, COND_NE),
            b_imm(body + 52, done),
        ];
        let done_code = [SVC];
        let code_at: &[(u64, &[u32])] =
            &[(head, &head_code), (body, &body_code), (done, &done_code)];

        let grouped_before = dbt.stats().insns_grouped;
        let (exit, traces) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp -= 64;
            s.x[0] = HOT_ITERS;
            s.x[1] = 0;
            s.x[8] = 0xffff_ffff_ffff_fffe; // -2 in sxtw -> offset -8 from x19
            s.x[19] = DATA + 64;
            s.x[20] = 2; // offset +16
            s.x[s1 as usize] = DATA + 128;
            s.x[s2 as usize] = 3; // offset +24
        });
        assert!(matches!(exit, Exit::Svc { imm: 0 }));
        assert!(traces >= 1, "expected M_REG hoisted trace ({regs:?})");
        assert!(
            dbt.stats().insns_grouped - grouped_before >= 5,
            "all 5 loop-invariant M_REG accesses must hoist ({regs:?})"
        );

        // Verify misaligned SP still raises exact StackAlignment fault when SP M_REG executes.
        let (exit, _) = compare_t0_t1(regs, dbt, code_at, head, |s| {
            s.sp = (s.sp - 64) + 4;
            s.x[0] = 5;
            s.x[1] = 0;
            s.x[8] = 0xffff_ffff_ffff_fffe;
            s.x[19] = DATA + 64;
            s.x[20] = 2;
            s.x[s1 as usize] = DATA + 128;
            s.x[s2 as usize] = 3;
        });
        assert!(
            matches!(
                exit,
                Exit::Fault {
                    kind: FaultKind::StackAlignment,
                    ..
                }
            ),
            "misaligned SP with hoisted SP M_REG must fault precisely ({regs:?})"
        );
    });
}

#[test]
fn multithreaded_staged_trampolines_and_no_prof_bloom() {
    use appine_engine::{Cpu, Mmu};
    use std::sync::{Arc, Barrier};
    if !Dbt::is_supported() {
        return;
    }

    // Two loops on one page:
    //   1. fast_loop at CODE + 0xb00: single-block memory loop (populates no_prof_bloom)
    //   2. trace_loop at CODE + 0xb40 -> CODE + 0xb80 -> CODE + 0xb40: multi-block loop that
    //      exercises !alone TRACE_PROF_STAGING commit/abort paths under concurrent flushes.
    let fl_pc = CODE + 0xb00;
    let fl_code = [
        ldr_x(3, 19, 0),
        add_imm(19, 19, 8),
        add_reg(1, 1, 3),
        subs_imm(0, 0, 1),
        b_cond(fl_pc + 16, fl_pc, COND_NE),
        SVC,
    ];
    let head = CODE + 0xb40;
    let body = CODE + 0xb80;
    let done = CODE + 0xbc0;
    let head_code = [cbz_x(head, done, 0), b_imm(head + 4, body)];
    let body_code = [
        ldr_x(3, 19, 0),
        add_reg(1, 1, 3),
        subs_imm(0, 0, 1),
        b_imm(body + 12, head),
    ];
    let done_code = [SVC];

    let mut g = build_guest(&[
        (fl_pc, &fl_code),
        (head, &head_code),
        (body, &body_code),
        (done, &done_code),
    ]);
    for i in 0..64usize {
        g.pages[DATA_HOST_PAGES[0]].0[8 * i..8 * (i + 1)].copy_from_slice(&5u64.to_le_bytes());
    }

    let space = Arc::new(DbtSpace::new(0, DbtRegs::Default).unwrap());
    let code_ptr = NonNull::from(&mut g.pages[0]).cast::<u8>().as_ptr() as usize;
    let data_ptr = NonNull::from(&mut g.pages[DATA_HOST_PAGES[0]])
        .cast::<u8>()
        .as_ptr() as usize;
    let barrier = Arc::new(Barrier::new(4));
    let total_traces = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_fast_loops = Arc::new(std::sync::atomic::AtomicU64::new(0));

    std::thread::scope(|s| {
        for tid in 0..4usize {
            let space = Arc::clone(&space);
            let barrier = Arc::clone(&barrier);
            let total_traces = Arc::clone(&total_traces);
            let total_fast_loops = Arc::clone(&total_fast_loops);
            s.spawn(move || {
                let mut mmu = Mmu::new();
                unsafe {
                    mmu.map(
                        CODE,
                        NonNull::new(code_ptr as *mut u8).unwrap(),
                        PAGE_SIZE,
                        prot::READ | prot::EXEC,
                    )
                    .unwrap();
                    mmu.map(
                        DATA,
                        NonNull::new(data_ptr as *mut u8).unwrap(),
                        PAGE_SIZE,
                        prot::READ | prot::WRITE,
                    )
                    .unwrap();
                }
                let mut dbt = Dbt::attach(&space, 0).unwrap();
                let mut cpu = unsafe { Cpu::new(&mmu) };
                barrier.wait();

                for round in 0..8usize {
                    if tid == 0 && round == 4 {
                        dbt.flush();
                    }
                    // Run fast-loop across 64 8-byte words.
                    {
                        let st = cpu.state_mut();
                        st.pc = fl_pc;
                        st.x[0] = 64;
                        st.x[1] = 0;
                        st.x[19] = DATA;
                    }
                    loop {
                        match dbt.run(&mut cpu) {
                            Exit::Kick => continue,
                            Exit::Svc { imm: 0 } => break,
                            other => panic!("unexpected fast-loop exit: {other:?}"),
                        }
                    }
                    assert_eq!(cpu.state().x[1], 64 * 5);

                    // Run multi-block loop hot enough to trigger trace compilation.
                    {
                        let st = cpu.state_mut();
                        st.pc = head;
                        st.x[0] = HOT_ITERS;
                        st.x[1] = 0;
                        st.x[19] = DATA;
                    }
                    loop {
                        match dbt.run(&mut cpu) {
                            Exit::Kick => continue,
                            Exit::Svc { imm: 0 } => break,
                            other => panic!("unexpected trace-loop exit: {other:?}"),
                        }
                    }
                    assert_eq!(cpu.state().x[1], HOT_ITERS * 5);
                }
                total_traces.fetch_add(dbt.stats().traces, std::sync::atomic::Ordering::Relaxed);
                total_fast_loops
                    .fetch_add(dbt.stats().fast_loops, std::sync::atomic::Ordering::Relaxed);
            });
        }
    });

    assert!(
        total_fast_loops.load(std::sync::atomic::Ordering::Relaxed) >= 1,
        "fast-loop should be recognized under multithreaded execution"
    );
    assert!(
        total_traces.load(std::sync::atomic::Ordering::Relaxed) >= 1,
        "multi-block loop should promote to a trace via TRACE_PROF_STAGING"
    );
}

#[test]
fn rodata_folded_block_then_hot_trace_on_same_thread() {
    // Regression test: `trace_compile` reuses `t->xlate`. Translating a `.rodata`-folded block
    // populates `x->ro_lits[]` / `x->nro_lits`; a subsequent hot trace compiled on the same
    // thread must reset all `ro_*` fields and never patch stale literal sites into the trace.
    let ro_va = DATA + 5 * PAGE_SIZE;
    let ro_blk = CODE;
    let head = CODE + 0x80;
    let body = CODE + 0xc0;

    let adrp_off = (((ro_va & !0xfff) as i64 - (ro_blk & !0xfff) as i64) >> 12) as u32;
    let adrp_x10 = 0x9000_0000 | ((adrp_off & 3) << 29) | (((adrp_off >> 2) & 0x7_ffff) << 5) | 10;
    let ldr_q0_x10_0 = 0x3dc0_0000 | (10 << 5); // ldr q0, [x10, #0]
    let umov_x1_v0_0 = 0x4e08_3c01; // umov x1, v0.d[0]
    let ldr_x2_x10_16 = ldr_x(2, 10, 16);

    let ro_code = [
        adrp_x10,
        ldr_q0_x10_0,
        umov_x1_v0_0,
        ldr_x2_x10_16,
        add_reg(1, 1, 2),
        SVC,
    ];
    let head_code = [b_imm(head, body)];
    let body_code = [
        add_imm(1, 1, 3),
        subs_imm(0, 0, 1),
        cbnz_x(body + 8, head, 0),
        SVC,
    ];

    let mut g = build_guest(&[(ro_blk, &ro_code), (head, &head_code), (body, &body_code)]);
    let ro_page = &mut g.pages[DATA_HOST_PAGES[5]].0;
    ro_page[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    ro_page[8..16].copy_from_slice(&0x99aa_bbcc_ddee_ff00u64.to_le_bytes());
    ro_page[16..24].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let space = match DbtSpace::new(0, regs) {
            Some(s) => s,
            None => return,
        };
        let ro_src = DbtSource {
            start: ro_va,
            len: PAGE_SIZE,
            id: [0x51, 0x52, 0x53, 0x54, 0],
        };
        let _ = space.set_ro_sources(&[ro_src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();

        // Step 1: translate & run the `.rodata`-folded block on this thread (`x->nro_lits == 2`).
        {
            let st = g.cpu.state_mut();
            st.pc = ro_blk;
            st.x[1] = 0;
            st.x[2] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(
            g.cpu.state().x[1],
            0x1122_3344_5566_7788u64.wrapping_add(0x0102_0304_0506_0708)
        );

        // Step 2: immediately compile and run a hot multi-block trace on the same thread.
        let traces_before = dbt.stats().traces;
        {
            let st = g.cpu.state_mut();
            st.pc = head;
            st.x[0] = HOT_ITERS;
            st.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS * 3);
        assert!(
            dbt.stats().traces > traces_before,
            "expected hot trace to compile cleanly after rodata-folded block ({regs:?})"
        );
    }
}

#[test]
fn d4a_cross_half_trace_trampoline_compile_and_disarm() {
    if !Dbt::is_supported() {
        return;
    }
    unsafe extern "C" {
        fn appine_dbt_advance_to_arena_b_for_test(dbt: *mut core::ffi::c_void);
        fn appine_dbt_veneer_count_for_test(dbt: *const core::ffi::c_void) -> usize;
    }

    // `head` is compiled in Arena A; `body` (with backward edge `cbnz x0, head`) and its
    // profiling trampoline are compiled in Arena B (> 128 MiB away). Running HOT_ITERS exercises:
    //  1) cross-half profiling trampoline emission (`tramp[7]` -> veneer -> Arena A `head`),
    //  2) `dbt_trace_handle_hot` accepting the Arena B trampoline site bounds,
    //  3) cross-half retirement of Arena A's `head` during `trace_publish_locked`, and
    //  4) cross-half `prof_repatch_sites` & `disarm_tramp_locked` to the Arena B compiled trace.
    let head = CODE;
    let body = CODE + 0x40;
    let head_code = [
        cbz_x(head, head + 8, 0), // if x0 == 0, exit immediately (so we can compile head alone in Arena A)
        b_imm(head + 4, body),
        SVC,
    ];
    let body_code = [
        add_imm(1, 1, 7),
        subs_imm(0, 0, 1),
        cbnz_x(body + 8, head, 0),
        SVC,
    ];

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let mut g = build_guest(&[(head, &head_code), (body, &body_code)]);
        let space = DbtSpace::new(0, regs).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();

        // 1. Compile `head` in Arena A with x0 = 0 (never compiles `body`).
        {
            let st = g.cpu.state_mut();
            st.pc = head;
            st.x[0] = 0;
            st.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(
            unsafe { appine_dbt_veneer_count_for_test(space.as_raw_ptr()) },
            0
        );

        // 2. Jump into Arena B so `body`, the profiling trampoline, and the compiled trace all
        //    live in Arena B while `head` lives in Arena A.
        unsafe { appine_dbt_advance_to_arena_b_for_test(space.as_raw_ptr()) };

        // 3. Run HOT_ITERS iterations: triggers Arena B trampoline -> hot trace compile & disarm!
        let traces_before = dbt.stats().traces;
        {
            let st = g.cpu.state_mut();
            st.pc = head;
            st.x[0] = HOT_ITERS;
            st.x[1] = 0;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS * 7, "{regs:?}");
        assert!(
            dbt.stats().traces > traces_before,
            "cross-half Arena B trampoline must compile a trace ({regs:?})"
        );
        assert!(
            unsafe { appine_dbt_veneer_count_for_test(space.as_raw_ptr()) } >= 1,
            "cross-half trampoline / retirement must emit at least one center veneer ({regs:?})"
        );

        // 4. Re-run on the compiled trace to confirm disarmed trampoline & trace execution.
        {
            let st = g.cpu.state_mut();
            st.pc = head;
            st.x[0] = 100;
            st.x[1] = 5;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], 5 + 100 * 7, "{regs:?}");
    }
}

#[test]
fn trace_hoisted_load_overwriting_adrp_kills_konst() {
    // Regression test: when trace compilation hoists a loop-invariant load overwriting a register
    // that previously held a constant from `ADRP` into an `ro_source` page, `emit_decoded_memop`
    // must still clear `x->konst` on the hoist path. Otherwise a subsequent load through that
    // register would falsely fold from the stale `ro_source` address instead of reading the live
    // loaded pointer.
    let ro_va = DATA + 5 * PAGE_SIZE;
    let head = CODE;
    let body = CODE + 0x40;
    let target_ptr = DATA + 0x100;

    let adrp_off = (((ro_va & !0xfff) as i64 - (body & !0xfff) as i64) >> 12) as u32;
    let adrp_x10 = 0x9000_0000 | ((adrp_off & 3) << 29) | (((adrp_off >> 2) & 0x7_ffff) << 5) | 10;

    let head_code = [b_imm(head, body)];
    let body_code = [
        adrp_x10,         // x10 = ro_va (sets x->konst[10] = ro_va)
        ldr_x(10, 19, 0), // x10 = *(u64 *)x19 == target_ptr (hoisted; must kill konst[10])
        ldr_x(2, 10, 8),  // x2 = *(u64 *)(x10 + 8) == 7 (NOT folded *(u64 *)(ro_va + 8)!)
        add_reg(1, 1, 2),
        subs_imm(0, 0, 1),
        cbnz_x(body + 20, head, 0),
        SVC,
    ];

    let mut g = build_guest(&[(head, &head_code), (body, &body_code)]);
    g.pages[DATA_HOST_PAGES[0]].0[0..8].copy_from_slice(&target_ptr.to_le_bytes());
    g.pages[DATA_HOST_PAGES[0]].0[0x108..0x110].copy_from_slice(&7u64.to_le_bytes());
    g.pages[DATA_HOST_PAGES[5]].0[8..16].copy_from_slice(&0xdead_beef_u64.to_le_bytes());

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let space = match DbtSpace::new(0, regs) {
            Some(s) => s,
            None => return,
        };
        let ro_src = DbtSource {
            start: ro_va,
            len: PAGE_SIZE,
            id: [0x61, 0x62, 0x63, 0x64, 0],
        };
        let _ = space.set_ro_sources(&[ro_src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let traces_before = dbt.stats().traces;
        {
            let st = g.cpu.state_mut();
            st.pc = head;
            st.x[0] = HOT_ITERS;
            st.x[1] = 0;
            st.x[19] = DATA;
        }
        assert!(matches!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 }));
        assert_eq!(g.cpu.state().x[1], HOT_ITERS * 7, "{regs:?}");
        assert!(
            dbt.stats().traces > traces_before,
            "loop should compile to a trace ({regs:?})"
        );
    }
}
