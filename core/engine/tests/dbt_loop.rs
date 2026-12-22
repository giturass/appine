//! Integration tests for Tier 1 strip-mined fast-loop matcher extensions (`dbt_loop.c`):
//! Counted and sentinel back-edges, forward branches, split-page LUTs, flag-setting affine groups,
//! 32-bit M_REG induction indices (`UXTW`/`SXTW`), negative constant strides, shifted `ADD`
//! pointer computations, bounded table-lookup `M_REG` streams, `ADDS`/`ADD+CBNZ`/`TBZ`/`TBNZ`
//! loop closers, early-exit conditional side branches, header-tested `while` loops, raised
//! `KICK_BUDGET`, and `ADR`/`ADRP`/`M_LITERAL` inside fast loops.
//!
//! When the host is not aarch64 Linux there is no Tier 1 and the tests pass trivially.

use std::ptr::NonNull;

use appine_engine::{
    Access, Dbt, DbtRegs, Exit, FaultKind, PAGE_SIZE, WATCH_LOAD, WATCH_STORE, prot,
};

#[path = "dbt/guest.rs"]
mod guest;
use guest::{CODE, DATA, DATA_HOST_PAGES, Guest, SVC, branch_offset, imm19};

const EXIT_SVC: &[u32] = &[SVC];

const COND_EQ: u32 = 0;
const COND_NE: u32 = 1;
const COND_HS: u32 = 2;
const COND_LO: u32 = 3;
const COND_MI: u32 = 4;
const COND_GE: u32 = 10;
const COND_LT: u32 = 11;

impl Guest {
    fn with_data() -> Self {
        Self::with_data_pattern(|i, j| ((i * 37 + j * 13 + (j >> 4) * 7 + 1) & 0xff) as u8)
    }

    fn with_code(code_at: &[(u64, &[u32])]) -> Self {
        let mut g = Self::with_data();
        for &(addr, insns) in code_at {
            g.code(addr, insns);
        }
        g
    }

    fn map_rw_page(&mut self, va: u64, host_page: usize) {
        let host = NonNull::from(&mut self.pages[host_page]).cast();
        unsafe {
            self.mmu
                .map(va, host, PAGE_SIZE, prot::READ | prot::WRITE)
                .unwrap();
        }
    }

    fn data_slot(addr: u64) -> (usize, usize) {
        let off = (addr - DATA) as usize;
        (DATA_HOST_PAGES[off / 4096], off % 4096)
    }

    fn write_data_bytes(&mut self, addr: u64, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            let (host, off) = Self::data_slot(addr + i as u64);
            self.pages[host].0[off] = b;
        }
    }

    fn write_data_u32s(&mut self, addr: u64, values: impl IntoIterator<Item = u32>) {
        for (i, v) in values.into_iter().enumerate() {
            self.write_data_bytes(addr + (i * 4) as u64, &v.to_le_bytes());
        }
    }

    fn read_data_byte(&self, addr: u64) -> u8 {
        let (host, off) = Self::data_slot(addr);
        self.pages[host].0[off]
    }

    fn run_t1(&mut self, dbt: &mut Dbt, pc: u64) -> Exit {
        self.cpu.state_mut().pc = pc;
        dbt.run(&mut self.cpu)
    }

    fn run_t0(&mut self, pc: u64) -> Exit {
        self.cpu.state_mut().pc = pc;
        self.cpu.run()
    }
}

fn tb(op: u32, from: u64, to: u64, rt: u32, bit: u32) -> u32 {
    op | ((bit >> 5) << 31) | ((bit & 31) << 19) | (branch_offset(from, to, 0x3fff) << 5) | rt
}

fn adr_enc(op: u32, rd: u32, off: u32) -> u32 {
    op | ((off & 3) << 29) | (((off >> 2) & 0x7_ffff) << 5) | rd
}

fn b_imm(from: u64, to: u64) -> u32 {
    0x1400_0000 | branch_offset(from, to, 0x3ff_ffff)
}

fn b_cond(from: u64, to: u64, cond: u32) -> u32 {
    imm19(0x5400_0000, from, to, cond)
}

fn cbz(from: u64, to: u64, rt: u32, is64: bool) -> u32 {
    imm19(if is64 { 0xb400_0000 } else { 0x3400_0000 }, from, to, rt)
}

fn cbnz(from: u64, to: u64, rt: u32, is64: bool) -> u32 {
    imm19(if is64 { 0xb500_0000 } else { 0x3500_0000 }, from, to, rt)
}

fn tbz(from: u64, to: u64, rt: u32, bit: u32) -> u32 {
    tb(0x3600_0000, from, to, rt, bit)
}

fn tbnz(from: u64, to: u64, rt: u32, bit: u32) -> u32 {
    tb(0x3700_0000, from, to, rt, bit)
}

fn adr(rd: u32, from: u64, to: u64) -> u32 {
    adr_enc(0x1000_0000, rd, (to as i64 - from as i64) as u32)
}

fn adrp(rd: u32, from: u64, to: u64) -> u32 {
    let off = (((to & !0xfff) as i64 - (from & !0xfff) as i64) >> 12) as u32;
    adr_enc(0x9000_0000, rd, off)
}

fn ldr_lit_x(rt: u32, from: u64, to: u64) -> u32 {
    imm19(0x5800_0000, from, to, rt)
}

fn ldr_lit_w(rt: u32, from: u64, to: u64) -> u32 {
    imm19(0x1800_0000, from, to, rt)
}

fn ldr_lit_sw(rt: u32, from: u64, to: u64) -> u32 {
    imm19(0x9800_0000, from, to, rt)
}

fn ldr_lit_q(rt: u32, from: u64, to: u64) -> u32 {
    imm19(0x9c00_0000, from, to, rt)
}

struct Runner<'a> {
    regs: DbtRegs,
    dbt: &'a mut Dbt,
}

fn for_each_regs(mut f: impl FnMut(&mut Runner<'_>)) {
    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let Some(mut dbt) = Dbt::with_regs(regs) else {
            return;
        };
        f(&mut Runner {
            regs,
            dbt: &mut dbt,
        });
    }
}

impl Runner<'_> {
    /// Run the same guest program under Tier 0 and Tier 1 with identical initial state, asserting
    /// identical exit, GPRs, V0..V7, SP, PC, NZCV, data pages, and (optionally) `fast_loops`.
    fn check_blocks(
        &mut self,
        pc: u64,
        code_at: &[(u64, &[u32])],
        expect_fast_loop: Option<bool>,
        setup: impl Fn(&mut Guest),
    ) -> (Exit, Guest) {
        let regs = self.regs;
        let mut g0 = Guest::with_code(code_at);
        let mut g1 = Guest::with_code(code_at);
        setup(&mut g0);
        setup(&mut g1);

        let before_fl = self.dbt.stats().fast_loops;
        let e0 = g0.run_t0(pc);
        let e1 = g1.run_t1(self.dbt, pc);
        assert_eq!(e1, e0, "exit mismatch ({regs:?})");
        let s0 = g0.cpu.state();
        let s1 = g1.cpu.state();
        assert_eq!(s1.pc, s0.pc, "pc mismatch ({regs:?})");
        assert_eq!(s1.sp, s0.sp, "sp mismatch ({regs:?})");
        assert_eq!(s1.x, s0.x, "GPR mismatch ({regs:?})");
        assert_eq!(s1.v[..8], s0.v[..8], "SIMD V0..V7 mismatch ({regs:?})");
        assert_eq!(s1.nzcv, s0.nzcv, "NZCV mismatch ({regs:?})");
        for p in 3..9 {
            assert_eq!(
                g1.pages[p].0, g0.pages[p].0,
                "data page {p} mismatch ({regs:?})"
            );
        }
        if let Some(want) = expect_fast_loop {
            if want {
                assert!(
                    self.dbt.stats().fast_loops > before_fl,
                    "expected fast loop match at {pc:#x} ({regs:?})"
                );
            } else {
                assert_eq!(
                    self.dbt.stats().fast_loops,
                    before_fl,
                    "expected fast loop rejection at {pc:#x} ({regs:?})"
                );
            }
        }
        (e1, g1)
    }

    fn check_loop(
        &mut self,
        pc: u64,
        code: &[u32],
        expect_fast_loop: Option<bool>,
        setup: impl Fn(&mut Guest),
    ) -> (Exit, Guest) {
        self.check_blocks(pc, &[(pc, code)], expect_fast_loop, setup)
    }

    /// Run `cases` against the same translated program: case 0 asserts a fast-loop match on
    /// translation, and subsequent cases reuse the cached translation.
    fn check_cases<T>(
        &mut self,
        pc: u64,
        code_at: &[(u64, &[u32])],
        cases: &[T],
        setup: impl Fn(&mut Guest, &T),
    ) {
        assert!(!cases.is_empty());
        for (i, case) in cases.iter().enumerate() {
            let expect = if i == 0 { Some(true) } else { None };
            self.check_blocks(pc, code_at, expect, |g| setup(g, case));
        }
    }

    fn check_loop_cases<T>(
        &mut self,
        pc: u64,
        code: &[u32],
        cases: &[T],
        setup: impl Fn(&mut Guest, &T),
    ) {
        self.check_cases(pc, &[(pc, code)], cases, setup);
    }

    fn assert_watchpoint(
        &mut self,
        g: &mut Guest,
        pc: u64,
        range: std::ops::Range<u64>,
        access: Access,
        label: &str,
    ) {
        let flags = match access {
            Access::Read => WATCH_LOAD,
            Access::Write => WATCH_STORE,
            Access::Exec => unreachable!("data watchpoint requires Read or Write"),
        };
        g.cpu
            .state_mut()
            .set_hw_debug(&[], &[(range.start, range.end, flags)]);
        assert_eq!(
            g.run_t1(self.dbt, pc),
            Exit::Fault {
                addr: range.start,
                access,
                kind: FaultKind::Watchpoint,
            },
            "{label} ({:?})",
            self.regs
        );
    }
}

#[test]
fn uxtw_sxtw_32bit_mreg_indices_and_wrap() {
    for_each_regs(|r| {
        // 1. UXTW #2 with 32-bit `add w6, w6, #1` + `cmp w6, w7; b.lo` crossing page 0 -> page 1.
        let p1 = CODE + 0x100;
        let code1 = [
            0xb866_582a,                  // ldr w10, [x1, w6, uxtw #2]
            0x8b0a_0000,                  // add x0, x0, x10
            0x1100_04c6,                  // add w6, w6, #1
            0x6b07_00df,                  // cmp w6, w7
            b_cond(p1 + 16, p1, COND_LO), // b.lo p1
            SVC,
        ];
        r.check_loop(p1, &code1, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0xf80; // 32 u32s in page 0, then 68 in page 1
            s.x[6] = 0xdead_beef_0000_0000; // dirty upper 32 bits!
            s.x[7] = 100;
        });

        // 2. UXTW #0 with `add w6, w6, #1` wrapping across 0xffff_ffff -> 0 mid-loop.
        //    Map a high page at DATA + 0x1_0000_0000 - PAGE_SIZE so uxtw(0xffff_fff8) hits it
        //    and uxtw(0) hits DATA.
        let p2 = CODE + 0x140;
        let code2 = [
            0x3866_482a,                  // ldrb w10, [x1, w6, uxtw]
            0x8b0a_0000,                  // add x0, x0, x10
            0x1100_04c6,                  // add w6, w6, #1
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p2 + 16, p2, COND_NE), // b.ne p2
            SVC,
        ];
        let (exit, _) = r.check_loop(p2, &code2, Some(true), |g| {
            g.map_rw_page(DATA + 0x1_0000_0000 - PAGE_SIZE, 3);
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA;
            s.x[6] = 0xffff_fff8; // 8 bytes before wrap, then wraps to 0!
            s.x[3] = 20;
        });
        assert_eq!(exit, Exit::Svc { imm: 0 }, "UXTW wrap ({:?})", r.regs);

        // 3. UXTW with pre-access `add w6, w6, #1` at 0xffff_ffff (wraps on iter 0!).
        let p3 = CODE + 0x180;
        let code3 = [
            0x1100_04c6,                  // add w6, w6, #1
            0x3866_482a,                  // ldrb w10, [x1, w6, uxtw]
            0x8b0a_0000,                  // add x0, x0, x10
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p3 + 16, p3, COND_NE), // b.ne p3
            SVC,
        ];
        r.check_loop(p3, &code3, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[6] = 0xffff_ffff; // iter 0 wraps to 0 -> prologue MUST bail!
            s.x[3] = 16;
        });

        // 4. SXTW #2 starting negative (-32) crossing 0 to +32 (no signed overflow!).
        let p4 = CODE + 0x1c0;
        let code4 = [
            0xb866_d82a,                  // ldr w10, [x1, w6, sxtw #2]
            0x8b0a_0000,                  // add x0, x0, x10
            0x1100_04c6,                  // add w6, w6, #1
            0x6b07_00df,                  // cmp w6, w7
            b_cond(p4 + 16, p4, COND_LT), // b.lt p4
            SVC,
        ];
        r.check_loop(p4, &code4, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x400; // negative offsets -128..0 and positive 0..128 in page 0
            s.x[6] = (-32i32) as u32 as u64;
            s.x[7] = 32;
        });

        // 5. SXTW crossing INT32_MAX -> INT32_MIN mid-loop (prologue must clamp before wrap!).
        let p5 = CODE + 0x200;
        let code5 = [
            0x3866_c82a,                  // ldrb w10, [x1, w6, sxtw]
            0x8b0a_0000,                  // add x0, x0, x10
            0x1100_04c6,                  // add w6, w6, #1
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p5 + 16, p5, COND_NE), // b.ne p5
            SVC,
        ];
        // Base = 0x1_0000_0000: +0x7fff_fff8 -> 0x1_7fff_fff8, -0x8000_0000 -> 0x0_8000_0000.
        let base_va = 0x1_0000_0000u64;
        let (exit, _) = r.check_loop(p5, &code5, Some(true), |g| {
            g.map_rw_page(base_va + 0x7fff_f000, 3);
            g.map_rw_page(base_va - 0x8000_0000, 4);
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = base_va;
            s.x[6] = 0x7fff_fff8; // 8 bytes before INT32_MAX -> INT32_MIN wrap!
            s.x[3] = 16;
        });
        assert_eq!(exit, Exit::Svc { imm: 0 }, "SXTW wrap ({:?})", r.regs);

        // 6. Stolen 32-bit index register (w16 in Default, w21 in Go) with UXTW #3.
        let idx_s: u32 = match r.regs {
            DbtRegs::Default => 16,
            DbtRegs::Go => 21,
        };
        let p6 = CODE + 0x240;
        let code6 = [
            0xf860_582a | (idx_s << 16),        // ldr x10, [x1, wS, uxtw #3]
            0x8b0a_0000,                        // add x0, x0, x10
            0x1100_0400 | (idx_s << 5) | idx_s, // add wS, wS, #1
            0xf100_0463,                        // subs x3, x3, #1
            b_cond(p6 + 16, p6, COND_NE),       // b.ne p6
            SVC,
        ];
        r.check_loop(p6, &code6, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[idx_s as usize] = 0;
            s.x[3] = 32;
        });
    });
}

#[test]
fn negative_constant_strides_and_page_start_boundaries() {
    for_each_regs(|r| {
        // 1. Reverse copy across contiguous page boundary (page 1 -> page 0) + TBI tag + FL_CMP_DEC.
        let p1 = CODE + 0x300;
        let code1 = [
            0xf85f_842a,                  // ldr x10, [x1], #-8
            0xf81f_844a,                  // str x10, [x2], #-8
            0xeb04_003f,                  // cmp x1, x4
            b_cond(p1 + 12, p1, COND_HS), // b.hs p1
            SVC,
        ];
        let tag = 0xcd_u64 << 56;
        r.check_loop(p1, &code1, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[1] = tag | (DATA + PAGE_SIZE + 0x80);
            s.x[2] = tag | (DATA + PAGE_SIZE + 0x100);
            s.x[4] = tag | (DATA + PAGE_SIZE - 0x80);
        });

        // 2. Reverse scan across NON-CONTIGUOUS (reversed host) pages 3 -> 2 with non-pow2 stride (-12).
        let p2 = CODE + 0x340;
        let code2 = [
            0xb85f_442a,                  // ldr w10, [x1], #-12
            0x8b0a_0000,                  // add x0, x0, x10
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p2 + 12, p2, COND_NE), // b.ne p2
            SVC,
        ];
        r.check_loop(p2, &code2, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 3 * PAGE_SIZE + 0x60;
            s.x[3] = 24;
        });

        // 3. Upper-page-boundary hazard on negative stride: iter 0 at PAGE_SIZE - 4 reads 8 bytes
        //    crossing into the next page! Prologue must reject (page_off + span > 4096).
        let p3 = CODE + 0x380;
        let code3 = [
            0xf85f_842a,                  // ldr x10, [x1], #-8
            0x8b0a_0000,                  // add x0, x0, x10
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p3 + 12, p3, COND_NE), // b.ne p3
            SVC,
        ];
        r.check_loop(p3, &code3, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            // Page 2 -> Page 3 are non-contiguous host pages; iter 0 crosses 2->3!
            s.x[1] = DATA + 3 * PAGE_SIZE - 4;
            s.x[3] = 10;
        });

        // 4. Precise fault when backward write crosses below page 0 into unmapped page!
        let p4 = CODE + 0x3c0;
        let code4 = [
            0xf81f_844a,                 // str x10, [x2], #-8
            0xf100_0463,                 // subs x3, x3, #1
            b_cond(p4 + 8, p4, COND_NE), // b.ne p4
            SVC,
        ];
        let (_, g4) = r.check_loop(p4, &code4, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[2] = DATA + 0x20; // 5 writes succeed (0x20, 0x18, 0x10, 0x08, 0x00), 6th faults at DATA-8!
            s.x[10] = 0x1122_3344_5566_7788;
            s.x[3] = 8;
        });
        assert_eq!(g4.cpu.state().pc, p4, "{:?}", r.regs);
        assert_eq!(g4.cpu.state().x[2], DATA - 8, "{:?}", r.regs);
        assert_eq!(g4.cpu.state().x[3], 3, "{:?}", r.regs);

        // 5. Watchpoint on backward-strided page must NOT be bypassed.
        let mut gw = Guest::with_code(&[(p2, &code2)]);
        let init_gw = |g: &mut Guest| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x200;
            s.x[3] = 20;
        };
        init_gw(&mut gw);
        assert_eq!(gw.run_t1(r.dbt, p2), Exit::Svc { imm: 0 }); // warm TLB
        gw.cpu.tlb_flush();
        init_gw(&mut gw);
        r.assert_watchpoint(
            &mut gw,
            p2,
            DATA + 0x1a0..DATA + 0x1a4,
            Access::Read,
            "backward watchpoint",
        );
    });
}

#[test]
fn shifted_add_pointer_computation_and_neon_streams() {
    for_each_regs(|r| {
        // 1. Vectorized NEON LDP/STP via `add x9, x1, x6, lsl #4` and `add x10, x2, x6, lsl #4`,
        //    leaving x9 and x10 LIVE at loop exit (epilogue must unshift both aliases!).
        let p1 = CODE + 0x400;
        let code1 = [
            0x8b06_1029,                  // add x9, x1, x6, lsl #4
            0x8b06_104a,                  // add x10, x2, x6, lsl #4
            0xad40_0520,                  // ldp q0, q1, [x9]
            0x4ee1_8400,                  // add v0.2d, v0.2d, v1.2d
            0xad00_0540,                  // stp q0, q1, [x10]
            0x9100_08c6,                  // add x6, x6, #2
            0xeb07_00df,                  // cmp x6, x7
            b_cond(p1 + 28, p1, COND_LO), // b.lo p1
            SVC,
        ];
        r.check_loop(p1, &code1, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[1] = DATA + 0x100;
            s.x[2] = DATA + 0x800;
            s.x[6] = 0;
            s.x[7] = 64; // 32 iters, 1024 B
        });

        // 2. sha256-shaped shifted ADD with negative ldur offset and overwritten temp register.
        let p2 = CODE + 0x440;
        let code2 = [
            0x8b06_0981,                  // add x1, x12, x6, lsl #2
            0x8b06_09a3,                  // add x3, x13, x6, lsl #2
            0x9100_04c6,                  // add x6, x6, #1
            0xb85f_c037,                  // ldur w23, [x1, #-4]
            0x0a04_0081,                  // and w1, w4, w4 (overwrites x1!)
            0xb85f_c078,                  // ldur w24, [x3, #-4]
            0x0b18_02f7,                  // add w23, w23, w24
            0x0b17_0000,                  // add w0, w0, w23
            0xf101_04df,                  // cmp x6, #65
            b_cond(p2 + 36, p2, COND_NE), // b.ne p2
            SVC,
        ];
        r.check_loop(p2, &code2, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[4] = 0x55aa;
            s.x[6] = 1;
            s.x[12] = DATA + 0x200;
            s.x[13] = DATA + 0x600;
        });

        // 3. LD1/ST1 with extended `add x9, x1, w6, uxtw #4` (32-bit index + NEON structure op).
        let p3 = CODE + 0x480;
        let code3 = [
            0x8b26_5029,                  // add x9, x1, w6, uxtw #4
            0x4c40_7120,                  // ld1 {v0.16b}, [x9]
            0x4ee0_8421,                  // add v1.2d, v1.2d, v0.2d
            0x1100_04c6,                  // add w6, w6, #1
            0x6b07_00df,                  // cmp w6, w7
            b_cond(p3 + 20, p3, COND_LO), // b.lo p3
            SVC,
        ];
        r.check_loop(p3, &code3, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[1] = DATA + 0x200;
            s.x[6] = 0;
            s.x[7] = 48;
            s.v[1] = [0, 0];
        });

        // 4. Pointer opacity violation via shifted ADD: storing derived pointer must be rejected!
        let p4 = CODE + 0x4c0;
        let code4 = [
            0x8b06_0c29,                  // add x9, x1, x6, lsl #3
            0xf940_012a,                  // ldr x10, [x9]
            0xf900_0049,                  // str x9, [x2] (leaks shifted pointer value!)
            0x9100_04c6,                  // add x6, x6, #1
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p4 + 20, p4, COND_NE), // b.ne p4
            SVC,
        ];
        r.check_loop(p4, &code4, Some(false), |g| {
            let s = g.cpu.state_mut();
            s.x[1] = DATA + 0x100;
            s.x[2] = DATA + 0x400;
            s.x[6] = 0;
            s.x[3] = 8;
        });
    });
}

#[test]
fn bounded_table_lookup_mreg_streams() {
    for_each_regs(|r| {
        // 1. Exact crc32 inner loop with table straddling contiguous 4 KiB page boundary (page 0 -> 1)!
        let p1 = CODE + 0x500;
        let code1 = [
            0x3840_1440,                  // ldrb w0, [x2], #1
            0x4a01_0000,                  // eor w0, w0, w1
            0x9240_1c00,                  // and x0, x0, #0xff
            0xb860_7a80,                  // ldr w0, [x20, x0, lsl #2]
            0x4a41_2001,                  // eor w1, w0, w1, lsr #8
            0xeb02_007f,                  // cmp x3, x2
            b_cond(p1 + 24, p1, COND_NE), // b.ne p1
            SVC,
        ];
        let before_interp = r.dbt.stats().exits_interp;
        r.check_loop(p1, &code1, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[1] = 0xffff_ffff;
            s.x[2] = DATA + 0x100;
            s.x[3] = DATA + 0x900; // 2048 bytes
            s.x[20] = DATA + 0xe00; // 1024 B table straddling page 0 -> page 1!
        });
        assert_eq!(r.dbt.stats().exits_interp, before_interp, "{:?}", r.regs);

        // 2. The same loop with the two table pages reversed in host memory.
        r.check_loop(p1, &code1, None, |g| {
            let s = g.cpu.state_mut();
            s.x[1] = 0x1234_5678;
            s.x[2] = DATA + 0x100;
            s.x[3] = DATA + 0x300;
            s.x[20] = DATA + 2 * PAGE_SIZE + 0xe00; // straddles page 2 -> page 3!
        });

        // 3. Direct LDRB + UBFX + 32-bit AND W bounded lookups with UXTW #2 and LSL #3.
        let p3 = CODE + 0x540;
        let code3 = [
            0x3840_1440,                  // ldrb w0, [x2], #1  (u_bits = 8)
            0xb860_5a84,                  // ldr w4, [x20, w0, uxtw #2] (1024 B)
            0x5302_1c05,                  // ubfx w5, w0, #2, #6 (u_bits = 6)
            0xf865_7aa5,                  // ldr x5, [x21, x5, lsl #3] (512 B)
            0x8b04_00c6,                  // add x6, x6, x4
            0x8b05_00c6,                  // add x6, x6, x5
            0xeb02_007f,                  // cmp x3, x2
            b_cond(p3 + 28, p3, COND_NE), // b.ne p3
            SVC,
        ];
        r.check_loop(p3, &code3, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[2] = DATA + 0x100;
            s.x[3] = DATA + 0x300;
            s.x[6] = 0;
            s.x[20] = DATA + 0x400;
            s.x[21] = DATA + 0x900;
        });

        // 4. Table straddling mapped page 5 into UNMAPPED page 6: if bytes only index low half
        //    (no actual out-of-bounds access), slow loop succeeds with NO false fault!
        let p4 = CODE + 0x580;
        let code4 = [
            0x3840_1440,                  // ldrb w0, [x2], #1
            0x1200_1c00,                  // and w0, w0, #0xff (u_bits = 8 -> 1024 B table)
            0xb860_7a84,                  // ldr w4, [x20, x0, lsl #2]
            0x8b04_00c6,                  // add x6, x6, x4
            0xeb02_007f,                  // cmp x3, x2
            b_cond(p4 + 20, p4, COND_NE), // b.ne p4
            SVC,
        ];
        r.check_loop(p4, &code4, Some(true), |g| {
            g.write_data_bytes(DATA + 0x100, &[0, 1, 2, 3, 4, 5, 6, 7]);
            let s = g.cpu.state_mut();
            s.x[2] = DATA + 0x100;
            s.x[3] = DATA + 0x108;
            s.x[6] = 0;
            // Base at page 5 + 0xf00: offsets 0..255 are mapped, offsets 256..1023 are UNMAPPED!
            s.x[20] = DATA + 5 * PAGE_SIZE + 0xf00;
        });

        // 5. Oversized mask (12-bit mask with lsl #2 = 16 KiB > 4096) must be rejected.
        let p5 = CODE + 0x5c0;
        let code5 = [
            0x3840_1440,                  // ldrb w0, [x2], #1
            0x9240_2c00,                  // and x0, x0, #0xfff (u_bits = 12)
            0xb860_7a84,                  // ldr w4, [x20, x0, lsl #2] (16 KiB > 4096!)
            0x8b04_00c6,                  // add x6, x6, x4
            0xeb02_007f,                  // cmp x3, x2
            b_cond(p5 + 20, p5, COND_NE), // b.ne p5
            SVC,
        ];
        r.check_loop(p5, &code5, Some(false), |g| {
            g.write_data_bytes(DATA + 0x100, &[0, 1, 2, 3, 4, 5, 6, 7]);
            let s = g.cpu.state_mut();
            s.x[2] = DATA + 0x100;
            s.x[3] = DATA + 0x108;
            s.x[6] = 0;
            s.x[20] = DATA + 0x400;
        });
    });
}

#[test]
fn loop_closing_idioms_adds_cbnz_tbz_tbnz() {
    for_each_regs(|r| {
        // 1. ADDS X3, X3, #1 + B.NE (negative counter counting up to 0, ALSO used as M_REG index!).
        let p1 = CODE + 0x600;
        let code1 = [
            0xb863_782a,                  // ldr w10, [x1, x3, lsl #2]
            0x8b0a_0000,                  // add x0, x0, x10
            0xb100_0463,                  // adds x3, x3, #1
            b_cond(p1 + 12, p1, COND_NE), // b.ne p1
            SVC,
        ];
        r.check_loop_cases(p1, &code1, &[-64i64, -3, -2, -1], |g, &cnt| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x400;
            s.x[3] = cnt as u64;
        });

        // 2. 32-bit ADDS W3, W3, #3 + B.MI (step > 1, crossing 0 from negative -> positive).
        let p2 = CODE + 0x640;
        let code2 = [
            0xb840_442a,                  // ldr w10, [x1], #4
            0x8b0a_0000,                  // add x0, x0, x10
            0x3100_0c63,                  // adds w3, w3, #3
            b_cond(p2 + 12, p2, COND_MI), // b.mi p2
            SVC,
        ];
        r.check_loop_cases(p2, &code2, &[-40i32, -5, -4, -3, 0, 5], |g, &cnt| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[3] = cnt as u32 as u64;
        });

        // 3. ADD X3, X3, #1 + CBNZ X3 (negative counter, must preserve pre-loop NZCV!).
        let p3 = CODE + 0x680;
        let code3 = [
            0xf840_842a, // ldr x10, [x1], #8
            0x8b0a_0000, // add x0, x0, x10
            0x9100_0463, // add x3, x3, #1
            cbnz(p3 + 12, p3, 3, true),
            SVC,
        ];
        r.check_loop(p3, &code3, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[3] = (-32i64) as u64;
            s.nzcv = 0x5000_0000;
        });

        // 4. SUBS X2, X2, #1 + TBZ X2, #63, loop (continue while >= 0).
        let p4 = CODE + 0x6c0;
        let code4 = [
            0xf840_842a, // ldr x10, [x1], #8
            0x8b0a_0000, // add x0, x0, x10
            0xf100_0442, // subs x2, x2, #1
            tbz(p4 + 12, p4, 2, 63),
            SVC,
        ];
        r.check_loop_cases(p4, &code4, &[40i64, 2, 1, 0, -1], |g, &cnt| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[2] = cnt as u64;
        });

        // 5. 32-bit SUB W2, W2, #2 + TBZ W2, #31, loop (step=2, preserves NZCV).
        let p5 = CODE + 0x700;
        let code5 = [
            0xb840_442a, // ldr w10, [x1], #4
            0x8b0a_0000, // add x0, x0, x10
            0x5100_0842, // sub w2, w2, #2
            tbz(p5 + 12, p5, 2, 31),
            SVC,
        ];
        r.check_loop_cases(p5, &code5, &[31i32, 30, 2, 1, 0, -1], |g, &cnt| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[2] = cnt as u32 as u64;
            s.nzcv = 0xa000_0000;
        });

        // 6. ADDS X2, X2, #1 + TBNZ X2, #63, loop (continue while < 0).
        let p6 = CODE + 0x740;
        let code6 = [
            0xf840_842a, // ldr x10, [x1], #8
            0x8b0a_0000, // add x0, x0, x10
            0xb100_0442, // adds x2, x2, #1
            tbnz(p6 + 12, p6, 2, 63),
            SVC,
        ];
        r.check_loop_cases(p6, &code6, &[-20i64, -3, -2, -1, 0, 5], |g, &cnt| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[2] = cnt as u64;
        });
    });
}

#[test]
fn early_exit_side_branches_exact_state_and_nzcv() {
    for_each_regs(|r| {
        // 1. sort-shaped counted loop with B.CC early exit + live alias + stolen regs:
        //    test both full completion AND early exit at iter 0, 1, 5, 40!
        let p1 = CODE + 0x800;
        let fail1 = CODE + 0x840;
        let stolen_r: u32 = match r.regs {
            DbtRegs::Default => 28,
            DbtRegs::Go => 25,
        };
        let code1 = [
            0xaa00_03e5 | (stolen_r << 16), // mov x5, xS (live alias BEFORE side exit!)
            0x2a01_03e2,                    // mov w2, w1
            0xb940_00a1,                    // ldr w1, [x5]
            0x6b02_003f,                    // cmp w1, w2
            b_cond(p1 + 16, fail1, COND_LO), // b.lo fail1 (early side exit!)
            0x9100_1000 | (stolen_r << 5) | stolen_r, // add xS, xS, #4
            0xeb00_00ff | (stolen_r << 16), // cmp x7, xS
            b_cond(p1 + 28, p1, COND_NE),   // b.ne p1
            SVC,
        ];
        let fail1_code = [
            0xd280_0540, // mov x0, #42 (at fail1, NZCV from cmp w1, w2 must be exact!)
            SVC,
        ];
        r.check_cases(
            p1,
            &[(p1, &code1), (fail1, &fail1_code)],
            &[None, Some(0usize), Some(1), Some(5), Some(40)],
            |g, &bad_at| {
                g.write_data_u32s(
                    DATA + 0x100,
                    (0..64u32).map(|i| {
                        if bad_at == Some(i as usize) {
                            0
                        } else {
                            i * 10 + 5
                        }
                    }),
                );
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = 1;
                s.x[stolen_r as usize] = DATA + 0x100;
                s.x[7] = DATA + 0x100 + 64 * 4;
            },
        );

        // 2. lz-shaped CBZ side exit AFTER loop-closing CMP (`cmp x0, #64; ...; cbz w1, exit; b.ne`):
        //    exit block immediately reads NZCV via `cset x9, eq`!
        let p2 = CODE + 0x880;
        let exit2 = CODE + 0x8c0;
        let code2 = [
            0x9100_0400,                   // add x0, x0, #1
            0x8b00_0082,                   // add x2, x4, x0
            0xf101_001f,                   // cmp x0, #64 (MUST NOT be omitted because cbz follows!)
            0x381f_f041,                   // sturb w1, [x2, #-1]
            0x3860_6861,                   // ldrb w1, [x3, x0]
            cbz(p2 + 20, exit2, 1, false), // cbz w1, exit2
            b_cond(p2 + 24, p2, COND_NE),  // b.ne p2
            SVC,
        ];
        let exit2_code = [
            0x9a9f_17e9, // cset x9, eq  (reads NZCV set by `cmp x0, #64`!)
            SVC,
        ];
        r.check_cases(
            p2,
            &[(p2, &code2), (exit2, &exit2_code)],
            &[None, Some(10usize), Some(64)],
            |g, &zero_at| {
                let mut buf = [0x41u8; 80];
                if let Some(pos) = zero_at {
                    buf[pos] = 0;
                }
                g.write_data_bytes(DATA + 0x200, &buf);
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = 0x41;
                s.x[3] = DATA + 0x200;
                s.x[4] = DATA + 0x400;
                s.x[9] = 99;
            },
        );

        // 3. Multi-target early exits (3 distinct targets: CBZ, B.EQ, TBNZ) + stolen regs + borrowed regs!
        let p3 = CODE + 0x900;
        let t_a = CODE + 0x960;
        let t_b = CODE + 0x980;
        let t_c = CODE + 0x9a0;
        let code3 = [
            0xb840_442a,                   // ldr w10, [x1], #4
            cbz(p3 + 4, t_a, 10, false),   // target A if w10 == 0
            0x7101_ed5f,                   // cmp w10, #123
            b_cond(p3 + 12, t_b, COND_EQ), // target B if w10 == 123
            tbnz(p3 + 16, t_c, 10, 7),     // target C if bit 7 set
            0x8b0a_0000,                   // add x0, x0, x10
            0xf100_0463,                   // subs x3, x3, #1
            b_cond(p3 + 28, p3, COND_NE),  // b.ne p3
            SVC,
        ];
        let ta_code = [0xd280_0148, SVC]; // mov x8, #10
        let tb_code = [0x9a9f_17e9, 0xd280_0288, SVC]; // cset x9, eq; mov x8, #20
        let tc_code = [0xd280_03c8, SVC]; // mov x8, #30
        r.check_cases(
            p3,
            &[
                (p3, &code3),
                (t_a, &ta_code),
                (t_b, &tb_code),
                (t_c, &tc_code),
            ],
            &[
                None,
                Some((5usize, 0u32)),
                Some((12, 123)),
                Some((18, 0x81)),
            ],
            |g, &trigger| {
                g.write_data_u32s(
                    DATA + 0x100,
                    (0..32u32).map(|i| match trigger {
                        Some((pos, val)) if pos == i as usize => val,
                        _ => i + 1,
                    }),
                );
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = DATA + 0x100;
                s.x[3] = 32;
                s.x[8] = 0;
                s.x[9] = 0;
                s.nzcv = 0x8000_0000;
            },
        );

        // 4. Unsafe mid-iteration alias created AFTER a side exit must be REJECTED (on iter 0 x5 is
        //    unshifted, on iter 1+ x5 would be shifted!).
        let p4 = CODE + 0x9c0;
        let e4 = CODE + 0xa00;
        let code4 = [
            0xb840_442a,                  // ldr w10, [x1], #4
            cbz(p4 + 4, e4, 10, false),   // side exit BEFORE `mov x5, x1`!
            0xaa01_03e5,                  // mov x5, x1
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p4 + 16, p4, COND_NE), // b.ne p4
            SVC,
        ];
        r.check_blocks(p4, &[(p4, &code4), (e4, EXIT_SVC)], Some(false), |g| {
            g.write_data_bytes(DATA + 0x100, &[0, 0, 0, 0, 1, 0, 0, 0]);
            let s = g.cpu.state_mut();
            s.x[1] = DATA + 0x100;
            s.x[3] = 8;
            s.x[5] = 0xdead_beef;
        });
    });
}

#[test]
fn header_tested_while_loops() {
    for_each_regs(|r| {
        // 1. Canonical Go-SSA header-tested while loop:
        //    `cmp x4, x5; b.ge exit; ldr x10, [x1, x4, lsl #3]; add x0, x0, x10; add x4, x4, #1; b loop`
        let p1 = CODE + 0xa80;
        let e1 = CODE + 0xac0;
        let code1 = [
            0xeb05_009f,                 // cmp x4, x5
            b_cond(p1 + 4, e1, COND_GE), // b.ge e1
            0xf864_782a,                 // ldr x10, [x1, x4, lsl #3]
            0x8b0a_0000,                 // add x0, x0, x10
            0x9100_0484,                 // add x4, x4, #1
            b_imm(p1 + 20, p1),          // b p1
        ];
        r.check_cases(
            p1,
            &[(p1, &code1), (e1, EXIT_SVC)],
            &[
                (0i64, 600i64),
                (0, 0),
                (5, 3),
                (0, 1),
                (0, 2),
                (0, 3),
                (-10, 10),
            ],
            |g, &(start, end)| {
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = DATA + 0x200;
                s.x[4] = start as u64;
                s.x[5] = end as u64;
            },
        );

        // 2. Header-tested while loop WITH inner bounds-check side exit (Go slice pattern!):
        let p2 = CODE + 0xb00;
        let e2 = CODE + 0xb40;
        let panic2 = CODE + 0xb50;
        let code2 = [
            0xeb05_009f,                      // cmp x4, x5
            b_cond(p2 + 4, e2, COND_GE),      // b.ge e2 (header exit)
            0xeb06_009f,                      // cmp x4, x6 (bounds check)
            b_cond(p2 + 12, panic2, COND_HS), // b.hs panic2 (side exit!)
            0xf864_782a,                      // ldr x10, [x1, x4, lsl #3]
            0x8b0a_0000,                      // add x0, x0, x10
            0x9100_0484,                      // add x4, x4, #1
            b_imm(p2 + 28, p2),               // b p2
        ];
        let panic2_code = [0xd280_1fe0, SVC]; // mov x0, #0xff
        r.check_cases(
            p2,
            &[(p2, &code2), (e2, EXIT_SVC), (panic2, &panic2_code)],
            &[64u64, 15, 0],
            |g, &cap| {
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = DATA + 0x100;
                s.x[4] = 0;
                s.x[5] = 40;
                s.x[6] = cap;
            },
        );

        // 3. Header-tested CBZ + SUB countdown (`cbz x3, exit; ...; sub x3, x3, #1; b loop`).
        let p3 = CODE + 0xb80;
        let e3 = CODE + 0xbc0;
        let code3 = [
            cbz(p3, e3, 3, true),
            0xf840_842a,        // ldr x10, [x1], #8
            0x8b0a_0000,        // add x0, x0, x10
            0xd100_0463,        // sub x3, x3, #1
            b_imm(p3 + 16, p3), // b p3
        ];
        r.check_cases(
            p3,
            &[(p3, &code3), (e3, EXIT_SVC)],
            &[40u64, 2, 1, 0],
            |g, &n| {
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = DATA + 0x100;
                s.x[3] = n;
                s.nzcv = 0x3000_0000;
            },
        );

        // 4. Header-tested decrementing pointer loop (`cmp x1, x2; b.lo exit; ldr [x1], #-8; b loop`).
        let p4 = CODE + 0xc00;
        let e4 = CODE + 0xc40;
        let code4 = [
            0xeb02_003f,                 // cmp x1, x2
            b_cond(p4 + 4, e4, COND_LO), // b.lo e4 (continue while x1 >=u x2)
            0xf85f_842a,                 // ldr x10, [x1], #-8
            0x8b0a_0000,                 // add x0, x0, x10
            b_imm(p4 + 16, p4),          // b p4
        ];
        r.check_blocks(p4, &[(p4, &code4), (e4, EXIT_SVC)], Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x400;
            s.x[2] = DATA + 0x200;
        });

        // 5. Header-tested loop where `cset` between `cmp` and `b.ge` reads the header CMP's NZCV:
        //    header CMP must NOT be omitted so `cset` sees exact flags on every iteration!
        let p5 = CODE + 0xc60;
        let e5 = CODE + 0xca0;
        let code5 = [
            0xeb05_009f,                 // cmp x4, x5
            0x9a9f_a7e9,                 // cset x9, lt (reads NZCV from cmp BEFORE b.ge!)
            b_cond(p5 + 8, e5, COND_GE), // b.ge e5
            0xf864_782a,                 // ldr x10, [x1, x4, lsl #3]
            0x8b0a_0000,                 // add x0, x0, x10
            0x8b09_0000,                 // add x0, x0, x9
            0x9100_0484,                 // add x4, x4, #1
            b_imm(p5 + 28, p5),          // b p5
        ];
        r.check_blocks(p5, &[(p5, &code5), (e5, EXIT_SVC)], Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[4] = 0;
            s.x[5] = 32;
            s.nzcv = 0x6000_0000; // Z=1, C=1 (lt is false before loop!)
        });
    });
}

#[test]
fn header_branch_uses_operands_at_cmp() {
    for_each_regs(|r| {
        let pc = CODE + 0x1040;
        let done = pc + 24;
        let code = [
            0xeb04_00ff,                   // cmp x7, x4
            0x9100_0467,                   // add x7, x3, #1
            b_cond(pc + 8, done, COND_HS), // b.hs done
            0x3840_1405,                   // ldrb w5, [x0], #1
            0x9100_0463,                   // add x3, x3, #1
            b_imm(pc + 20, pc),
            SVC,
        ];
        for (i, initial) in [8, 0].into_iter().enumerate() {
            let (exit, g) = r.check_loop(pc, &code, (i == 0).then_some(true), |g| {
                warm_reads(g, &[DATA]);
                let s = g.cpu.state_mut();
                s.x[0] = DATA;
                s.x[4] = 8;
                s.x[7] = initial;
            });
            assert_eq!(exit, Exit::Svc { imm: 0 });
            assert_eq!(g.cpu.state().x[3], if initial == 8 { 0 } else { 8 });
        }
    });
}

#[test]
fn unpinned_pair_load_preserves_distinct_destinations() {
    for_each_regs(|r| {
        let base = match r.regs {
            DbtRegs::Default => 16,
            DbtRegs::Go => 21,
        };
        for (i, (rt, rt2)) in [(base, base + 1), (base + 1, base)].into_iter().enumerate() {
            let pc = CODE + 0x1100 + i as u64 * 0x100;
            let mut code = vec![
                0x9100_0000 | base,                           // add xBase, x0, #0
                0xa940_0000 | (rt2 << 10) | (base << 5) | rt, // ldp xRt, xRt2, [xBase]
                0x8b00_00a5 | (rt << 16),                     // add x5, x5, xRt
                0x8b00_00c6 | (rt2 << 16),                    // add x6, x6, xRt2
                0x9100_4000,                                  // add x0, x0, #16
            ];
            for (at, unpinned) in [(pc, false), (pc + 0x40, true)] {
                let body = code.len();
                if unpinned {
                    // Exhaust free borrow registers so translation uses unpinned emit_fast_memop.
                    code.extend((0..31).map(|reg| 0xaa00_03ff | (reg << 16))); // mov xzr, xReg
                }
                code.push(0xd100_0463); // sub x3, x3, #1
                code.push(cbnz(at + 4 * code.len() as u64, at, 3, true));
                code.push(SVC);
                let (exit, _) = r.check_loop(at, &code, Some(true), |g| {
                    warm_reads(g, &[DATA]);
                    g.cpu.state_mut().x[0] = DATA;
                    g.cpu.state_mut().x[3] = 8;
                });
                assert_eq!(exit, Exit::Svc { imm: 0 });
                code.truncate(body);
            }
        }
    });
}

#[test]
fn same_page_fast_loop_tracks_latch_beyond_checked_body() {
    for_each_regs(|r| {
        let pc = CODE + 0x1400;
        let latch = pc + 255 * 4;
        let done = latch + 4;
        let base_reg: u32 = match r.regs {
            DbtRegs::Default => 16,
            DbtRegs::Go => 21,
        };
        let mut code = vec![
            cbz(pc, done, 3, true),
            0x9240_1e52, // and x18, x18, #0xff (bounds u_bits[18] = 8 for fast-loop LUT)
            0x3900_0005, // strb w5, [x0] (marks loop non-read-only so split-LUT body is skipped)
        ];
        // Self-overwriting stolen-base M_REG loads (`ldrb w18, [xS0, x18]`) pin both xS0 and x18
        // in the fast loop while preventing checked-body grouping and T0 reuse across loads so the
        // checked body hits MAX_BLOCK_WORDS before the latch.
        code.extend(std::iter::repeat_n(0x3872_6812 | (base_reg << 5), 250));
        code.extend([0x3840_1405, 0xd100_0463, b_imm(latch, pc), SVC]); // ldrb post; sub; b; svc
        let mut g = Guest::with_code(&[(pc, &code)]);
        let before = r.dbt.stats();
        assert_eq!(g.run_t1(r.dbt, pc), Exit::Svc { imm: 0 }); // zero-trip header exit
        let built = r.dbt.stats();
        assert_eq!(built.fast_loops - before.fast_loops, 1);
        assert!(
            built.insns - before.insns < 256,
            "checked body reached the latch"
        );

        g.code(latch, &[SVC]);
        r.dbt.invalidate(&g.cpu, latch, 4);
        assert_eq!(r.dbt.stats().invalidated - built.invalidated, 1);

        // The fresh instance sees the original process-global template before the live instance
        // has a chance to publish a replacement for the changed program.
        let mut fresh = Dbt::with_regs(r.regs).unwrap();
        for dbt in [&mut fresh, &mut *r.dbt] {
            g.cpu.state_mut().x[0] = DATA;
            g.cpu.state_mut().x[base_reg as usize] = DATA;
            g.cpu.state_mut().x[3] = 3;
            g.cpu.state_mut().x[18] = 0;
            let before = dbt.stats();
            assert_eq!(g.run_t1(dbt, pc), Exit::Svc { imm: 0 });
            assert_eq!(g.cpu.state().pc, done);
            assert_eq!(g.cpu.state().x[3], 2);
            assert_eq!(g.cpu.state().x[0], DATA + 1);
            assert_eq!(dbt.stats().fast_loops, before.fast_loops);
        }
    });
}

#[test]
fn adr_adrp_m_literal_and_raised_kick_budget() {
    for_each_regs(|r| {
        // 1. ADR + ADRP + read-only M_LITERAL (W, X, SW, Q) inside a fast loop (incl. stolen Rd!).
        let p1 = CODE + 0xd00;
        let lit_pool = CODE + 0xd80; // 16-byte aligned in same code page
        let stolen_r: u32 = match r.regs {
            DbtRegs::Default => 17,
            DbtRegs::Go => 22,
        };
        let code1 = [
            0xf840_842a,                           // ldr x10, [x1], #8
            adr(11, p1 + 4, lit_pool),             // adr x11, lit_pool
            adrp(stolen_r, p1 + 8, DATA),          // adrp xS, DATA
            ldr_lit_w(12, p1 + 12, lit_pool),      // ldr w12, lit_pool+0
            ldr_lit_sw(13, p1 + 16, lit_pool + 4), // ldrsw x13, lit_pool+4
            ldr_lit_x(14, p1 + 20, lit_pool + 8),  // ldr x14, lit_pool+8
            ldr_lit_q(2, p1 + 24, lit_pool + 16),  // ldr q2, lit_pool+16
            0x8b0a_0000,                           // add x0, x0, x10
            0x8b0b_0000,                           // add x0, x0, x11
            0x8b00_0000 | (stolen_r << 16),        // add x0, x0, xS
            0x8b0c_0000,                           // add x0, x0, x12
            0x8b0d_0000,                           // add x0, x0, x13
            0x8b0e_0000,                           // add x0, x0, x14
            0x4ee2_8421,                           // add v1.2d, v1.2d, v2.2d
            0xf100_0463,                           // subs x3, x3, #1
            b_cond(p1 + 60, p1, COND_NE),          // b.ne p1
            SVC,
        ];
        let lits = [
            0x1234_5678u32,
            0xffff_ff80u32, // -128 when sign-extended by ldrsw!
            0xabcd_ef01u32,
            0x0102_0304u32,
            0x1111_2222u32,
            0x3333_4444u32,
            0x5555_6666u32,
            0x7777_8888u32,
        ];
        r.check_blocks(p1, &[(p1, &code1), (lit_pool, &lits)], Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[3] = 32;
            s.v[1] = [0, 0];
        });

        // 2. Watchpoint on literal pool address must NOT be bypassed by M_LITERAL fast loop!
        let mut gw = Guest::with_code(&[(p1, &code1), (lit_pool, &lits)]);
        {
            let s = gw.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA + 0x100;
            s.x[3] = 16;
            s.v[1] = [0, 0];
        }
        r.assert_watchpoint(
            &mut gw,
            p1,
            lit_pool..lit_pool + 4,
            Access::Read,
            "M_LITERAL watchpoint",
        );

        // 3. Raised KICK_BUDGET (up to 4096 iters on a 3-insn loop): run 6000 iterations over a
        //    2-page contiguous span (4096 + 1904) and verify exact sum + prompt kick!
        let p3 = CODE + 0xe00;
        let code3 = [
            0x3840_142a,                  // ldrb w10, [x1], #1
            0x8b0a_0000,                  // add x0, x0, x10
            0xf100_0463,                  // subs x3, x3, #1
            b_cond(p3 + 12, p3, COND_NE), // b.ne p3
            SVC,
        ];
        let (_, g3) = r.check_loop(p3, &code3, Some(true), |g| {
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA;
            s.x[3] = 6000;
        });
        assert_eq!(g3.cpu.state().x[1], DATA + 6000, "{:?}", r.regs);

        // Verify store watchpoint on fast loop still triggers cleanly.
        let p4 = CODE + 0xe40;
        let code4 = [
            0x3800_142a,                 // strb w10, [x1], #1
            0xf100_0463,                 // subs x3, x3, #1
            b_cond(p4 + 8, p4, COND_NE), // b.ne p4
            SVC,
        ];
        let mut gsw = Guest::with_code(&[(p4, &code4)]);
        {
            let s = gsw.cpu.state_mut();
            s.x[1] = DATA;
            s.x[10] = 0xab;
            s.x[3] = 200;
        }
        r.assert_watchpoint(
            &mut gsw,
            p4,
            DATA + 0x50..DATA + 0x51,
            Access::Write,
            "store watchpoint",
        );
        // Also verify prompt Exit::Kick on the 3-insn raised-budget loop.
        gsw.cpu.state_mut().set_hw_debug(&[], &[]);
        gsw.cpu.tlb_flush();
        {
            let s = gsw.cpu.state_mut();
            s.x[1] = DATA;
            s.x[10] = 0xab;
            s.x[3] = 4000;
        }
        let kicker = gsw.cpu.kicker();
        unsafe { kicker.kick() };
        assert_eq!(gsw.run_t1(r.dbt, p4), Exit::Kick, "{:?}", r.regs);
        assert_eq!(gsw.read_data_byte(DATA), 0xab, "{:?}", r.regs);
    });
}

/// Populate the read TLB before entering the loop, including both ends of a split LUT.
fn warm_reads(g: &mut Guest, addresses: &[u64]) {
    let pc = CODE + 2 * PAGE_SIZE - 4;
    g.code(pc, &[0x3940_03df]); // ldrb wzr, [x30]
    let x30 = g.cpu.state().x[30];
    for &addr in addresses {
        g.cpu.state_mut().pc = pc;
        g.cpu.state_mut().x[30] = addr;
        assert_eq!(g.cpu.step(), None);
    }
    g.cpu.state_mut().x[30] = x30;
}

#[test]
fn extended_lut_loads_across_split_pages() {
    for_each_regs(|r| {
        // An invariant Xm still needs the extension. UXTB supplies a bound on its own,
        // while a full 16-bit UXTH index exceeds the largest supported LUT.
        for (ext, matched) in [(0, true), (1, false)] {
            let pc = CODE + 0x40 * ext as u64;
            let code = [
                0x3840_1429, // ldrb w9, [x1], #1
                0x8b27_0a50 | (ext << 13),
                0xb940_0216,
                0x8b16_0000,
                0xf100_0463,
                b_cond(pc + 20, pc, COND_NE),
                SVC,
            ];
            r.check_loop(pc, &code, Some(matched), |g| {
                let s = g.cpu.state_mut();
                s.x[1] = DATA;
                s.x[3] = 30;
                s.x[7] = 0xdead_beef_1234_0042;
                s.x[18] = DATA + 0xc00;
            });
        }
        for (variant, (ext, write)) in [(0, false), (1, false), (0, true)].into_iter().enumerate() {
            let pc = CODE + 0x100 + variant as u64 * 0x80;
            let mut code = vec![0x3840_1427]; // ldrb w7, [x1], #1
            if ext == 0 {
                code.push(0xca08_00e7); // eor x7, x7, x8 (unknown high bits)
            }
            code.extend([
                0x8b27_0a50 | (ext << 13), // add x16, x18, w7, uxtb/uxth #2
                0xb940_0216,               // ldr w22, [x16]
                0x8b16_0000,               // add x0, x0, x22
            ]);
            if write {
                code.push(0xb900_0160); // str w0, [x11] (aliases the LUT)
            }
            code.push(0xf100_0463); // subs x3, x3, #1
            code.push(b_cond(pc + 4 * code.len() as u64, pc, COND_NE));
            code.push(SVC);
            let table = DATA + 3 * PAGE_SIZE - 19 * 4;
            for (k, (base, count, tag, watch)) in [
                (table, 80, 0, false),
                (DATA + 4 * PAGE_SIZE - 64, 80, 0, false),
                (table, 8, 0, false),
                (table + 1, 80, 0, false),
                (DATA + PAGE_SIZE - 64, 80, 0, false),
                (table, 80, 0xab00_0000_0000_0000, false),
                (table, 80, 0, true),
                (DATA + 6 * PAGE_SIZE - 64, 80, 0, false),
            ]
            .into_iter()
            .enumerate()
            {
                let (exit, guest) = r.check_loop(pc, &code, (k == 0).then_some(true), |g| {
                    let input: Vec<_> = (0..count).map(|i| [0, 255, 18, 19][i % 4]).collect();
                    g.write_data_bytes(DATA, &input);
                    warm_reads(g, &[DATA, base]);
                    if base + 1023 < DATA + 6 * PAGE_SIZE {
                        warm_reads(g, &[base + 1023]);
                    }
                    let s = g.cpu.state_mut();
                    s.x[1] = DATA;
                    s.x[3] = count as u64;
                    s.x[8] = 0xdead_beef_1234_5600;
                    s.x[11] = base;
                    s.x[18] = base | tag;
                    if watch {
                        s.set_hw_debug(&[], &[(base, base + 4, WATCH_LOAD)]);
                    }
                });
                if watch {
                    assert_eq!(
                        exit,
                        Exit::Fault {
                            addr: base,
                            access: Access::Read,
                            kind: FaultKind::Watchpoint
                        }
                    );
                } else if base + 1023 >= DATA + 6 * PAGE_SIZE {
                    let (access, consumed) = if write {
                        (Access::Write, 1)
                    } else {
                        (Access::Read, 2)
                    };
                    assert!(
                        matches!(exit, Exit::Fault { access: a, kind: FaultKind::Page, .. } if a == access)
                    );
                    assert_eq!(guest.cpu.state().x[1], DATA + consumed);
                } else {
                    assert_eq!(exit, Exit::Svc { imm: 0 });
                }
            }
        }
    });
}

#[test]
fn sentinel_register_tests_and_exact_page_boundary() {
    for_each_regs(|r| {
        for branch in 0..5 {
            let pc = CODE + 0x400 + 0x40 * branch;
            let rt = 18;
            let test = match branch {
                0 => cbz(pc + 8, pc, rt, false),
                1 => cbnz(pc + 8, pc, rt, true),
                2 => tbz(pc + 8, pc, rt, 3),
                3 => tbnz(pc + 8, pc, rt, 3),
                _ => cbz(pc + 8, pc + 16, rt, false),
            };
            let mut code = vec![
                0xaa01_03e5, // mov x5, x1
                0x3840_1432, // ldrb w18, [x1], #1
                test,
            ];
            if branch == 4 {
                code.push(b_imm(pc + 12, pc)); // while (*p++)
            }
            code.push(SVC);
            let running = if branch == 0 || branch == 2 { 0 } else { 8 };
            let end = DATA + 6 * PAGE_SIZE;
            for (k, (len, stop, tag, watch)) in [
                (37, true, 0, false),
                (37, false, 0, false),
                (5000, true, 0, false),
                (37, true, 0xdd00_0000_0000_0000, false),
                (37, true, 0, true),
            ]
            .into_iter()
            .enumerate()
            {
                let start = end - len;
                let (exit, guest) = r.check_loop(pc, &code, (k == 0).then_some(true), |g| {
                    g.write_data_bytes(start, &vec![running; len as usize]);
                    if stop {
                        g.write_data_bytes(end - 1, &[8 ^ running]);
                    }
                    warm_reads(g, &[start]);
                    let s = g.cpu.state_mut();
                    s.x[1] = start | tag;
                    s.nzcv = 0xb000_0000;
                    if watch {
                        s.set_hw_debug(&[], &[(end - 5, end - 4, WATCH_LOAD)]);
                    }
                });
                if watch || !stop {
                    let addr = if watch { end - 5 } else { end };
                    assert_eq!(
                        exit,
                        Exit::Fault {
                            addr,
                            access: Access::Read,
                            kind: if watch {
                                FaultKind::Watchpoint
                            } else {
                                FaultKind::Page
                            }
                        }
                    );
                } else {
                    assert_eq!(exit, Exit::Svc { imm: 0 });
                    assert_eq!(guest.cpu.state().x[5], (end - 1) | tag);
                }
            }
        }
    });
}

#[test]
fn sentinel_sort_and_lz_scans() {
    for_each_regs(|r| {
        for (k, reverse) in [false, true].into_iter().enumerate() {
            let pc = CODE + 0x600 + k as u64 * 0x40;
            let code = [
                0xaa01_03e5,                                     // mov x5, x1
                if reverse { 0xb85f_c423 } else { 0xb840_4423 }, // ldr w3, [x1], #-4/+4
                if reverse { 0xd100_0673 } else { 0x9100_0673 }, // sub/add x19, x19, #1
                if reverse { 0x6b03_005f } else { 0x6b02_007f }, // cmp w2,w3 or cmp w3,w2
                b_cond(pc + 16, pc, COND_LO),
                SVC,
            ];
            let (_, g) = r.check_loop(pc, &code, Some(true), |g| {
                g.write_data_u32s(
                    DATA,
                    (0..100).map(|i| {
                        if i == 40 {
                            5
                        } else if reverse {
                            7
                        } else {
                            1
                        }
                    }),
                );
                warm_reads(g, &[DATA]);
                let s = g.cpu.state_mut();
                s.x[1] = if reverse { DATA + 99 * 4 } else { DATA };
                s.x[2] = 5;
            });
            assert_eq!(g.cpu.state().x[5], DATA + 40 * 4);
            assert_eq!(g.cpu.state().nzcv, 0x6000_0000);
        }

        for (k, same_target) in [true, false].into_iter().enumerate() {
            let pc = CODE + 0x700 + k as u64 * 0x80;
            let end = pc + 40;
            let limit = if same_target { end } else { end + 16 };
            let code = [
                0x9100_04e7, // add x7, x7, #1
                0x9100_06f7, // add x23, x23, #1
                0xeb02_00ff, // cmp x7, x2
                b_cond(pc + 12, limit, COND_EQ),
                0xf102_0cff, // cmp x7, #0x83
                b_cond(pc + 20, end, COND_EQ),
                0x3867_6861, // ldrb w1, [x3, x7]
                0x3877_6b80, // ldrb w0, [x28, x23]
                0x6b00_003f, // cmp w1, w0
                b_cond(pc + 36, pc, COND_EQ),
                SVC,
            ];
            r.check_cases(
                pc,
                &[(pc, &code), (end + 16, EXIT_SVC)],
                &[(9, 100), (200, 150), (200, 27)],
                |g, &(bound, diff)| {
                    g.write_data_bytes(DATA, &[4; 256]);
                    g.write_data_bytes(DATA + 0x100, &[4; 256]);
                    g.write_data_bytes(DATA + 0x100 + diff, &[7]);
                    warm_reads(g, &[DATA]);
                    let s = g.cpu.state_mut();
                    s.x[2] = bound;
                    s.x[3] = DATA;
                    s.x[28] = DATA + 0x100;
                },
            );
        }
    });
}

#[test]
fn internal_branches_merge_values_flags_and_store_permissions() {
    for_each_regs(|r| {
        // Cross a code page. Both paths reach the closing CMP, which must produce exit NZCV.
        let pc = CODE + PAGE_SIZE - 12;
        let code = [
            0x3840_1432, // ldrb w18, [x1], #1
            0x9100_04a5, // add x5, x5, #1
            cbz(pc + 8, pc + 16, 18, false),
            0x9100_0400, // add x0, x0, #1
            0xeb06_00bf, // cmp x5, x6
            b_cond(pc + 20, pc, COND_LO),
            SVC,
        ];
        let (_, g) = r.check_loop(pc, &code, Some(true), |g| {
            g.write_data_bytes(DATA, &[0, 1, 4, 0].repeat(25));
            warm_reads(g, &[DATA]);
            let s = g.cpu.state_mut();
            s.x[1] = DATA;
            s.x[6] = 100;
        });
        assert_eq!(g.cpu.state().x[0], 50);

        let pc = CODE + 0x900;
        let code = [
            0x3840_1432,                 // ldrb w18, [x1], #1
            0xf100_0463,                 // subs x3, x3, #1
            tbz(pc + 8, pc + 16, 18, 0), // continue to the latch
            0x3900_0052,                 // strb w18, [x2]
            b_cond(pc + 16, pc, COND_NE),
            SVC,
        ];
        for (k, (dst, input, fault)) in [
            (DATA + 0x100, 3, false),
            (DATA + 5 * PAGE_SIZE, 2, false),
            (DATA + 5 * PAGE_SIZE, 3, true),
        ]
        .into_iter()
        .enumerate()
        {
            let (exit, g) = r.check_loop(pc, &code, (k == 0).then_some(true), |g| {
                g.write_data_bytes(DATA, &[input; 50]);
                let s = g.cpu.state_mut();
                s.x[1] = DATA;
                s.x[2] = dst;
                s.x[3] = 50;
            });
            if fault {
                assert_eq!(
                    exit,
                    Exit::Fault {
                        addr: dst,
                        access: Access::Write,
                        kind: FaultKind::Page
                    }
                );
                assert_eq!(g.cpu.state().pc, pc + 12);
            } else {
                assert_eq!(exit, Exit::Svc { imm: 0 });
            }
        }

        // An internal branch to the sentinel back-edge must still test the loaded byte.
        let pc = CODE + 0x980;
        let code = [
            0x3840_1432, // ldrb w18, [x1], #1
            tbnz(pc + 4, pc + 12, 18, 1),
            0x9100_0400, // add x0, x0, #1
            cbnz(pc + 12, pc, 18, false),
            SVC,
        ];
        let (_, g) = r.check_loop(pc, &code, Some(true), |g| {
            g.write_data_bytes(DATA, &[1, 2, 1, 2, 0]);
            warm_reads(g, &[DATA]);
            g.cpu.state_mut().x[1] = DATA;
        });
        assert_eq!(g.cpu.state().x[0], 3);

        // A skipped CMP may leave the earlier unconditional SUBS flags live at the merge.
        let pc = CODE + 0xa00;
        let code = [
            0x3840_1432, // ldrb w18, [x1], #1
            0xf100_0463, // subs x3, x3, #1
            cbz(pc + 8, pc + 16, 18, false),
            0xf100_0a5f, // cmp x18, #2
            b_cond(pc + 16, pc, COND_NE),
            SVC,
        ];
        r.check_loop_cases(pc, &code, &[[1, 2, 1], [0, 0, 0]], |g, bytes| {
            g.write_data_bytes(DATA, bytes);
            warm_reads(g, &[DATA]);
            let s = g.cpu.state_mut();
            s.x[1] = DATA;
            s.x[3] = 3;
        });
    });
}

#[test]
fn reject_conditional_induction_and_uninvertible_back_edges() {
    for_each_regs(|r| {
        for (n, update) in [0x9100_0421, 0xd100_0463].into_iter().enumerate() {
            let pc = CODE + 0xb00 + n as u64 * 0x40;
            let mut code = vec![
                0x3840_1420, // ldrb w0, [x1], #1
                cbz(pc + 4, pc + 12, 0, false),
                update, // add x1, x1, #1 or sub x3, x3, #1
            ];
            if n == 0 {
                code.push(0xd100_0463);
            }
            code.push(cbnz(pc + 4 * code.len() as u64, pc, 3, true));
            code.push(SVC);
            r.check_loop(pc, &code, Some(false), |g| {
                g.write_data_bytes(DATA, &[3; 100]);
                let s = g.cpu.state_mut();
                s.x[1] = DATA;
                s.x[3] = 10;
            });
        }
        for (n, cond) in [14, 15].into_iter().enumerate() {
            let pc = CODE + 0xc00 + n as u64 * 0x40;
            let code = [
                0x3840_1420, // ldrb w0, [x1], #1
                0xf100_001f, // cmp x0, #0
                b_cond(pc + 8, pc + 16, COND_EQ),
                b_cond(pc + 12, pc, cond),
                SVC,
            ];
            r.check_loop(pc, &code, Some(false), |g| {
                g.write_data_bytes(DATA, &[1, 1, 1, 0]);
                g.cpu.state_mut().x[1] = DATA;
            });
        }
        let pc = CODE + 0xc60;
        let code = [
            0x3840_1420, // ldrb w0, [x1], #1
            cbz(pc + 4, pc + 12, 0, false),
            0x9100_0463, // add x3, x3, #1
            0xeb04_007f, // cmp x3, x4
            b_cond(pc + 16, pc, COND_LO),
            SVC,
        ];
        r.check_loop(pc, &code, Some(false), |g| {
            g.write_data_bytes(DATA, &[1, 0, 1]);
            let s = g.cpu.state_mut();
            s.x[1] = DATA;
            s.x[4] = 2;
        });

        // A skipped LSL leaves the original x9 live. Its shifted-index expression cannot
        // authorize the load on the path that bypasses it.
        let pc = CODE + 0xc80;
        let code = [
            0x3840_1440, // ldrb w0, [x2], #1
            cbz(pc + 4, pc + 12, 0, false),
            0xd37e_f4c9, // lsl x9, x6, #2
            0x3869_6832, // ldrb w18, [x1, x9]
            0x9100_04c6, // add x6, x6, #1
            0xf100_0463, // subs x3, x3, #1
            b_cond(pc + 24, pc, COND_NE),
            SVC,
        ];
        r.check_loop(pc, &code, Some(false), |g| {
            g.write_data_bytes(DATA, &[0, 1, 0, 1]);
            let s = g.cpu.state_mut();
            s.x[1] = DATA + 0x400;
            s.x[2] = DATA;
            s.x[3] = 4;
            s.x[9] = 12;
        });

        // There is no dominating NZCV writer for the conditional back-edge.
        let pc = CODE + 0xcc0;
        let code = [
            0x3840_1420,
            cbz(pc + 4, pc + 12, 0, false),
            0xf100_001f,
            b_cond(pc + 12, pc, COND_NE),
            SVC,
        ];
        r.check_loop(pc, &code, Some(false), |g| {
            g.write_data_bytes(DATA, &[0]);
            let s = g.cpu.state_mut();
            s.x[1] = DATA;
            s.nzcv = 0x4000_0000;
        });
    });
}

#[test]
fn flag_setting_affine_groups_preserve_sp_and_scaled_indices() {
    for_each_regs(|r| {
        let pc = CODE + 0xd00;
        let code = [
            0xf940_03e0, // ldr x0, [sp]
            0xb100_43f2, // adds x18, sp, #16
            0xf940_0241, // ldr x1, [x18]
            0xf100_2252, // subs x18, x18, #8
            0xf940_0242, // ldr x2, [x18]
            0xf100_205f, // cmp x2, #8
            0xb100_401f, // cmn x0, #16
            0xf940_0fe3, // ldr x3, [sp, #24]
            SVC,
        ];
        let before = r.dbt.stats().insns_grouped;
        r.check_loop(pc, &code, None, |g| g.cpu.state_mut().sp = DATA);
        assert_eq!(r.dbt.stats().insns_grouped - before, 3);

        let pc = CODE + 0xd80;
        let code = [
            0xf862_7820, // ldr x0, [x1, x2, lsl #3]
            0xb100_0442, // adds x2, x2, #1
            0xf862_7823, // ldr x3, [x1, x2, lsl #3]
            0xf100_2021, // subs x1, x1, #8
            0xf862_7824, // ldr x4, [x1, x2, lsl #3]
            SVC,
        ];
        let before = r.dbt.stats().insns_grouped;
        r.check_loop(pc, &code, None, |g| {
            let s = g.cpu.state_mut();
            s.x[1] = DATA + 32;
            s.x[2] = 4;
        });
        assert_eq!(r.dbt.stats().insns_grouped - before, 2);
    });
}

#[test]
fn split_stream_pair_and_vector_loads_restore_all_five_exits() {
    for_each_regs(|r| {
        let pc = CODE + 0x100;
        let end = pc + 13 * 4;
        let code = [
            0x3840_1427, // ldrb w7, [x1], #1
            0x1200_14e7, // and w7, w7, #63
            0x8b27_3250, // add x16, x18, w7, uxth #4
            0x2940_5a15, // ldp w21, w22, [x16]
            0x3dc0_0600, // ldr q0, [x16, #16]
            0x4cdf_7201, // ld1 {v1.16b}, [x16], #16
            tbnz(pc + 24, end + 4, 7, 0),
            tbnz(pc + 28, end + 8, 7, 1),
            tbnz(pc + 32, end + 12, 7, 2),
            tbnz(pc + 36, end + 16, 7, 3),
            0x8b16_0000, // add x0, x0, x22
            0xf100_441f, // cmp x0, #17
            tbnz(pc + 48, pc, 7, 5),
            SVC,
            SVC,
            SVC,
            SVC,
            SVC,
        ];
        for page in [3, 1] {
            let base = DATA + PAGE_SIZE * page - 512;
            for (k, last) in [0, 1, 2, 4, 8].into_iter().enumerate() {
                let (_, guest) =
                    r.check_loop(pc, &code, (page == 3 && k == 0).then_some(true), |g| {
                        g.write_data_bytes(DATA, &[32; 40]);
                        g.write_data_bytes(DATA + 40, &[last]);
                        warm_reads(g, &[DATA, base, base + 1039]);
                        let s = g.cpu.state_mut();
                        s.x[1] = DATA;
                        s.x[18] = base;
                        s.nzcv = 0xb000_0000;
                    });
                assert_eq!(guest.cpu.state().pc, end + (k as u64 + 1) * 4);
                assert_eq!(guest.cpu.state().x[16], base + u64::from(last) * 16 + 16);
            }
        }
    });
}

#[test]
fn sentinel_memcmp_runway_and_precise_store_faults() {
    for_each_regs(|r| {
        let pc = CODE + 0x800;
        let end = pc + 28;
        let code = [
            0xeb03_005f, // cmp x2, x3
            b_cond(pc + 4, end, COND_EQ),
            0x3863_6805, // ldrb w5, [x0, x3]
            0x3863_6824, // ldrb w4, [x1, x3]
            0x9100_0463, // add x3, x3, #1
            0x6b04_00bf, // cmp w5, w4
            b_cond(pc + 24, pc, COND_EQ),
            SVC,
        ];
        // The limit can stop right at the end of the last mapped page. A larger limit faults
        // at its first unmapped byte. Both cross the 1024-iteration kick budget.
        for (i, len) in [4096, 4097].into_iter().enumerate() {
            let start = DATA + 5 * PAGE_SIZE;
            let (exit, g) = r.check_loop(pc, &code, (i == 0).then_some(true), |g| {
                warm_reads(g, &[start]);
                let s = g.cpu.state_mut();
                s.x[0] = start;
                s.x[1] = start;
                s.x[2] = len;
            });
            assert_eq!(g.cpu.state().x[3], 4096);
            if i == 0 {
                assert_eq!(exit, Exit::Svc { imm: 0 });
            } else {
                assert_eq!(
                    exit,
                    Exit::Fault {
                        addr: start + PAGE_SIZE,
                        access: Access::Read,
                        kind: FaultKind::Page
                    }
                );
            }
        }

        let pc = CODE + 0x880;
        let code = [
            0x3840_1432, // ldrb w18, [x1], #1
            0x3800_1452, // strb w18, [x2], #1
            cbnz(pc + 8, pc, 18, false),
            SVC,
        ];
        for (k, stop) in [true, false].into_iter().enumerate() {
            let ro = DATA + 5 * PAGE_SIZE;
            let (exit, g) = r.check_loop(pc, &code, (k == 0).then_some(true), |g| {
                g.write_data_bytes(DATA, &[1; 100]);
                if stop {
                    g.write_data_bytes(DATA + 63, &[0]);
                }
                let s = g.cpu.state_mut();
                s.x[1] = DATA;
                s.x[2] = ro - 64;
            });
            assert_eq!(g.cpu.state().x[2], ro);
            if stop {
                assert_eq!(exit, Exit::Svc { imm: 0 });
            } else {
                assert_eq!(
                    exit,
                    Exit::Fault {
                        addr: ro,
                        access: Access::Write,
                        kind: FaultKind::Page
                    }
                );
                assert_eq!(g.cpu.state().pc, pc + 4);
            }
        }
    });
}

#[test]
fn fast_loop_direct_nwatch_prologue() {
    for_each_regs(|r| {
        let pc = CODE + 0x9c0;
        let code = [
            0xf840_8423,                  // ldr x3, [x1], #8
            0x8b03_0000,                  // add x0, x0, x3
            0xf100_0442,                  // subs x2, x2, #1
            b_cond(pc + 12, pc, COND_NE), // b.ne pc
            SVC,
        ];
        // Without watchpoints, fast loop runs and matches Tier 0.
        let (exit_ok, g_ok) = r.check_loop(pc, &code, Some(true), |g| {
            warm_reads(g, &[DATA]);
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA;
            s.x[2] = 32;
            s.nzcv = 0xb000_0000;
        });
        assert_eq!(exit_ok, Exit::Svc { imm: 0 });
        assert_eq!(g_ok.cpu.state().x[1], DATA + 32 * 8);

        // With an active watchpoint, the direct ldr wT0, [CTX, #nwatch] prologue bails to the
        // checked loop and hits the exact watchpoint on iteration 5.
        let watch_addr = DATA + 5 * 8;
        let (exit_wp, g_wp) = r.check_loop(pc, &code, None, |g| {
            warm_reads(g, &[DATA]);
            let s = g.cpu.state_mut();
            s.x[0] = 0;
            s.x[1] = DATA;
            s.x[2] = 32;
            s.set_hw_debug(&[], &[(watch_addr, watch_addr + 8, WATCH_LOAD)]);
        });
        assert_eq!(
            exit_wp,
            Exit::Fault {
                addr: watch_addr,
                access: Access::Read,
                kind: FaultKind::Watchpoint,
            }
        );
        assert_eq!(g_wp.cpu.state().x[1], watch_addr);
        assert_eq!(g_wp.cpu.state().x[2], 32 - 5);
    });
}

#[test]
fn unshifted_rotated_multi_exit_and_tail_back_fast_loops() {
    for_each_regs(|r| {
        // 1. Exact 38-instruction SWGL loop shape (g_7fff9b620fd8): 6 early side exits (2 unique
        //    targets at -0x5c and -0x60), rotated pointer induction (mov x12, x22; add x22, x12,
        //    #0x10), bounds CMPs against x11/x25/x26 (requiring unshifted [R_add, x12]), stolen
        //    regs w27/w28/x26, SP scratch frame, and a tail-duplicated early back-edge `b.cs 0x0`.
        let exit_a = CODE + 0x9e0; // -0x60 from loop head
        let exit_b = CODE + 0x9e4; // -0x5c from loop head
        let pc = CODE + 0xa40;
        let swgl_code = [
            0x3dc0_3ff3, // +0x00: ldr q19, [sp, #240]
            0x4e66_8631, // +0x04: add v17.8h, v17.8h, v6.8h
            0x4e66_8652, // +0x08: add v18.8h, v18.8h, v6.8h
            0xeb0b_02df, // +0x0c: cmp x22, x11
            0x3d80_0193, // +0x10: str q19, [x12]
            0xaa16_03ec, // +0x14: mov x12, x22
            0x54ff_fc62, // +0x18: b.cs -0x5c (exit_b)
            0x6f18_0633, // +0x1c: ushr v19.8h, v17.8h, #8
            0x6f18_0654, // +0x20: ushr v20.8h, v18.8h, #8
            0xad06_53f3, // +0x24: stp q19, q20, [sp, #192]
            0x35ff_fbdb, // +0x28: cbnz w27, -0x60 (exit_a)
            0xad46_53f3, // +0x2c: ldp q19, q20, [sp, #192]
            0xad07_d3f3, // +0x30: stp q19, q20, [sp, #240]
            0xad47_cff4, // +0x34: ldp q20, q19, [sp, #240]
            0x3d80_4bf4, // +0x38: str q20, [sp, #288]
            0x35ff_fb3c, // +0x3c: cbnz w28, -0x60 (exit_a)
            0x3dc0_4bf4, // +0x40: ldr q20, [sp, #288]
            0x3d80_47f3, // +0x44: str q19, [sp, #272]
            0x3d80_3ff4, // +0x48: str q20, [sp, #240]
            0x3dc0_3ff4, // +0x4c: ldr q20, [sp, #240]
            0x35ff_fa9d, // +0x50: cbnz w29, -0x60 (exit_a)
            0x3dc0_47f3, // +0x54: ldr q19, [sp, #272]
            0x2e21_2a94, // +0x58: sqxtun v20.8b, v20.8h
            0x9100_4196, // +0x5c: add x22, x12, #0x10
            0xeb19_02df, // +0x60: cmp x22, x25
            0x3d80_3ff3, // +0x64: str q19, [sp, #240]
            0x1a9f_97ed, // +0x68: cset w13, hi
            0xeb19_019f, // +0x6c: cmp x12, x25
            0x3dc0_3ff3, // +0x70: ldr q19, [sp, #240]
            0x6e21_2a74, // +0x74: sqxtun2 v20.16b, v19.8h
            0x3d80_3ff4, // +0x78: str q20, [sp, #240]
            0x5400_0042, // +0x7c: b.cs +0x84
            0x3707_f90d, // +0x80: tbnz w13, #0, -0x60 (exit_a)
            0xeb0c_033f, // +0x84: cmp x25, x12
            0x54ff_fbc2, // +0x88: b.cs 0x0 (tail-duplicated back-edge!)
            0xeb0c_035f, // +0x8c: cmp x26, x12
            0x54ff_f888, // +0x90: b.hi -0x60 (exit_a)
            0x17ff_ffdb, // +0x94: b 0x0
        ];
        // exit_a at pc-0x60: SVC #0; exit_b at pc-0x5c: SVC #1
        let exits = [SVC, 0xd400_0021];
        // (iters, x22_delta, w27, w28, w29, x25_off, x26_off)
        let cases: &[(u64, u64, u64, u64, u64, u64, u64)] = &[
            // Multi-page fast run taking b.cs 0x0 back-edge (x25 >= x12)
            (280, 16, 0, 0, 0, 0x3000, 0),
            // Multi-page fast run falling through to cmp x26, x12; b 0x0 (x25 < x12 && x26 <= x12)
            (64, 16, 0, 0, 0, 0, 0),
            // Rotated-peer mismatch (x22 != x12 + 16): must bail cleanly to checked loop
            (10, 32, 0, 0, 0, 0x3000, 0),
            // Early side exits on stolen w27, stolen w28, non-stolen w29, and x26 > x12
            (64, 16, 1, 0, 0, 0x3000, 0),
            (64, 16, 0, 1, 0, 0x3000, 0),
            (64, 16, 0, 0, 1, 0x3000, 0),
            (64, 16, 0, 0, 0, 0, 0x2000),
        ];
        r.check_cases(
            pc,
            &[(exit_a, &exits), (pc, &swgl_code)],
            cases,
            |g, &(iters, x22_delta, w27, w28, w29, x25_off, x26_off)| {
                let dst = DATA + PAGE_SIZE; // RW page 1..3 (sp lives on RW page 0)
                let sp = DATA;
                g.write_data_bytes(sp + 192, &[0x5a; 128]);
                warm_reads(g, &[sp, dst]);
                let s = g.cpu.state_mut();
                s.sp = sp;
                s.x[12] = dst;
                s.x[22] = dst + x22_delta;
                s.x[11] = dst + iters * 16;
                s.x[25] = dst + x25_off;
                s.x[26] = dst + x26_off;
                s.x[27] = w27;
                s.x[28] = w28;
                s.x[29] = w29;
                s.x[0] = 0x1111_2222_3333_4444; // sentinel in likely borrowed reg x0
                s.x[1] = 0x5555_6666_7777_8888; // sentinel in likely borrowed reg x1
                s.v[6] = [0x0102_0304_0506_0708, 0x090a_0b0c_0d0e_0f10];
                s.v[17] = [0x1000_2000_3000_4000, 0x5000_6000_7000_8000];
                s.v[18] = [0x8000_7000_6000_5000, 0x4000_3000_2000_1000];
                s.nzcv = 0x9000_0000;
            },
        );
        // Verify exit_b (SVC #1) vs exit_a (SVC #0) independently too!
        let _ = exit_b;

        // 2. Non-rotated unshifted pointer root compared by CMP in mid-body side exit + latch.
        let pc2 = CODE + 0xb00;
        let side2 = pc2 + 32;
        let code2 = [
            0xf940_0023,                      // ldr x3, [x1]         (unshifted: [R_add, x1])
            0x8b03_0000,                      // add x0, x0, x3
            0xeb04_003f,                      // cmp x1, x4           (reads x1 as guest VA!)
            b_cond(pc2 + 12, side2, COND_EQ), // b.eq side2
            0x9100_2021,                      // add x1, x1, #8
            0xeb02_003f,                      // cmp x1, x2           (reads x1 as guest VA!)
            b_cond(pc2 + 24, pc2, COND_LO),   // b.lo pc2
            SVC,
            0x9100_0400, // side2: add x0, x0, #1
            SVC,
        ];
        r.check_cases(
            pc2,
            &[(pc2, &code2)],
            &[(40u64, 999u64), (40, 17), (600, 999)],
            |g, &(n, stop_at)| {
                warm_reads(g, &[DATA]);
                let s = g.cpu.state_mut();
                s.x[0] = 0;
                s.x[1] = DATA;
                s.x[2] = DATA + n * 8;
                s.x[4] = DATA + stop_at * 8;
                s.x[5] = 0xdead_beef_cafe_babe; // verify borrowed reg preservation
            },
        );
    });
}
