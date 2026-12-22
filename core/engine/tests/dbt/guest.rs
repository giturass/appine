use std::ptr::NonNull;

use appine_engine::{Cpu, Mmu, PAGE_SIZE, prot};

#[repr(C, align(4096))]
pub(super) struct Page(pub(super) [u8; 4096]);

pub(super) const CODE: u64 = 0x40_0000;
pub(super) const STACK: u64 = 0x80_0000;
pub(super) const DATA: u64 = 0x100_0000;
pub(super) const SVC: u32 = 0xd400_0001;

// Pages 2 and 3 are reversed, page 5 is read-only, and page 6 is unmapped.
pub(super) const DATA_HOST_PAGES: [usize; 6] = [3, 4, 6, 5, 7, 8];

pub(super) struct Guest {
    // The CPU and MMU must drop before their backing pages.
    pub(super) cpu: Cpu,
    pub(super) mmu: Mmu,
    pub(super) pages: Box<[Page]>,
}

impl Guest {
    pub(super) fn with_pages(n: usize) -> Self {
        assert!(n >= 3, "two code pages and one stack page are required");
        let mut pages: Box<[Page]> = (0..n).map(|_| Page([0; 4096])).collect();
        let mut mmu = Mmu::new();
        let base = NonNull::new(pages.as_mut_ptr().cast::<u8>()).unwrap();
        unsafe {
            mmu.map(CODE, base, 2 * PAGE_SIZE, prot::READ | prot::EXEC)
                .unwrap();
            mmu.map(
                STACK - PAGE_SIZE,
                base.add(2 * 4096),
                PAGE_SIZE,
                prot::READ | prot::WRITE,
            )
            .unwrap();
        }
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().sp = STACK;
        Guest { cpu, mmu, pages }
    }

    /// Writes instructions to `addr` (only the two pages this test maps are supported).
    pub(super) fn code(&mut self, addr: u64, insns: &[u32]) {
        let off = (addr - CODE) as usize;
        for (i, insn) in insns.iter().enumerate() {
            let at = off + 4 * i;
            self.pages[at / 4096].0[at % 4096..at % 4096 + 4].copy_from_slice(&insn.to_le_bytes());
        }
    }

    pub(super) fn with_data_pattern(byte_at: impl Fn(usize, usize) -> u8) -> Self {
        let mut g = Self::with_pages(3 + DATA_HOST_PAGES.len());
        for (i, page) in g.pages[3..].iter_mut().enumerate() {
            for (j, byte) in page.0.iter_mut().enumerate() {
                *byte = byte_at(i, j);
            }
        }
        for (page, &host) in DATA_HOST_PAGES.iter().enumerate() {
            let perms = if page == 5 {
                prot::READ
            } else {
                prot::READ | prot::WRITE
            };
            let ptr = NonNull::from(&mut g.pages[host]).cast();
            unsafe {
                g.mmu
                    .map(DATA + page as u64 * PAGE_SIZE, ptr, PAGE_SIZE, perms)
                    .unwrap();
            }
        }
        g
    }
}

pub(super) fn branch_offset(from: u64, to: u64, mask: u32) -> u32 {
    (((to as i64 - from as i64) / 4) as u32) & mask
}

pub(super) fn imm19(op: u32, from: u64, to: u64, low: u32) -> u32 {
    op | (branch_offset(from, to, 0x7_ffff) << 5) | low
}
