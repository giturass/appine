use super::*;
use appine_engine::{DbtCacheImage, dbt_cache_fingerprint, import_dbt_templates, trim_dbt_pool};

const SOURCE: DbtSource = DbtSource {
    start: CODE,
    len: PAGE_SIZE * 2,
    id: [1, 2, 3, 4, 5],
};
const START: u64 = CODE + 0x640;
const LOOP: u64 = CODE + PAGE_SIZE - 16;

fn guest() -> Guest {
    let mut g = Guest::with_data();
    let sub = START + 128;
    g.code(
        START,
        &[
            bl(START, sub),
            cbnz_x0(START + 4, START + 12),
            SVC,
            0xf1000c1f, // cmp x0, #3
            b_cond(START + 16, START + 24, 0),
            SVC,
            0x37000040, // tbnz w0, #0, +8
            SVC,
            ADD_X1_1,
            SVC,
        ],
    );
    g.code(sub, &[movz_x0(3), 0xf9000080, 0xf9000480, RET]); // str x0,[x4,#0/8]
    g.code(
        LOOP,
        &[
            0xad405854,
            0xad405c95,
            0xad416858,
            0x91010042,
            0xad416c99,
            0x91010084,
            0x4ef587bd,
            0x4ef487bd,
            0x4ef887bd,
            0x4ef987bd,
            0xeb0200df,
            b_cond(LOOP + 44, LOOP, 1),
            SVC,
        ],
    );
    g
}

fn execute(dbt: &mut Dbt, g: &mut Guest) -> [u64; 2] {
    g.cpu.state_mut().x[4] = DATA;
    assert_eq!(g.run_at(dbt, START), 3);
    assert_eq!(g.cpu.state().x[1], 1);
    assert_eq!((g.data(0, 0), g.data(0, 8)), (3, 3));
    g.cpu.state_mut().x[2] = DATA + 64;
    g.cpu.state_mut().x[4] = DATA + 64;
    g.cpu.state_mut().x[6] = DATA + 64 * 33;
    g.run_at(dbt, LOOP);
    assert_eq!(g.cpu.state().x[2], DATA + 64 * 33);
    g.cpu.state().v[29]
}

#[test]
fn disk_templates_round_trip_and_grow() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    assert_ne!(
        dbt_cache_fingerprint(DbtRegs::Default),
        dbt_cache_fingerprint(DbtRegs::Go)
    );
    for regs in [DbtRegs::Default, DbtRegs::Go] {
        trim_dbt_pool();
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let expected = execute(&mut dbt, &mut guest());
        assert!(dbt.stats().fast_loops > 0 && dbt.stats().insns_grouped > 0);
        let count = dbt.space().block_count();
        assert!(
            dbt.space()
                .export_source(&SOURCE, None, count + 1, 0)
                .is_none()
        );
        assert!(
            dbt.space()
                .export_source(&SOURCE, None, 0, usize::MAX)
                .is_none()
        );
        let image = dbt.space().export_source(&SOURCE, None, count, 0).unwrap();
        drop(dbt);
        trim_dbt_pool();

        let mut partial = guest();
        partial.mmu.unmap(CODE + PAGE_SIZE, PAGE_SIZE).unwrap();
        let private = DbtSpace::new(0, regs).unwrap();
        let available = private
            .prewarm_source(&partial.mmu, &SOURCE, &image)
            .unwrap();
        assert!(available > 0 && available < count);
        let registered = DbtSpace::new(0, regs).unwrap();
        registered.set_memops(&[DbtMemop {
            pc: START,
            kind: MEMOP_MEMSET,
            reserved: 0,
        }]);
        assert_eq!(
            registered.prewarm_source(&guest().mmu, &SOURCE, &image),
            Ok(count - 1)
        );
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let mut g = guest();
        assert_eq!(
            dbt.space().prewarm_source(&g.mmu, &SOURCE, &image),
            Ok(count)
        );
        assert_eq!(dbt.space().prewarm_source(&g.mmu, &SOURCE, &image), Ok(0));
        assert_eq!(execute(&mut dbt, &mut g), expected);
        assert_eq!(dbt.stats().blocks, 0);

        let extra = CODE + 0x1800;
        g.code(extra, &[movz_x0(41), SVC]);
        assert_eq!(g.run_at(&mut dbt, extra), 41);
        let grown = dbt
            .space()
            .export_source(&SOURCE, Some(&image), count + 1, 0)
            .unwrap();
        assert!(grown.as_bytes().len() > image.as_bytes().len());
        drop(dbt);
        trim_dbt_pool();
        assert_eq!(import_dbt_templates(&grown, &SOURCE, regs), Ok(count + 1));
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let mut g = guest();
        assert_eq!(execute(&mut dbt, &mut g), expected);
        g.code(extra, &[movz_x0(41), SVC]);
        assert_eq!(g.run_at(&mut dbt, extra), 41);
        assert_eq!(dbt.stats().blocks_shared, dbt.stats().blocks);
        assert!(dbt.stats().blocks > 0);
    }
}

fn word(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn put(bytes: &mut [u8], off: usize, value: u32) {
    bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

// Independent contiguous-input XXH64 reference; the engine hashes two discontiguous slices.
fn sign(bytes: &mut [u8]) {
    use std::num::Wrapping as W;
    const P: [W<u64>; 5] = [
        W(11400714785074694791),
        W(14029467366897019727),
        W(1609587929392839161),
        W(9650029242287828579),
        W(2870177450012600261),
    ];
    let rot = |v: W<u64>, n| W(v.0.rotate_left(n));
    let round = |acc, x| rot(acc + x * P[1], 31) * P[0];
    let lane = |b: &[u8]| W(u64::from_le_bytes(b.try_into().unwrap()));
    let input = [&bytes[..152], &bytes[160..]].concat();
    let mut stripes = input.chunks_exact(32);
    let mut lanes = [P[0] + P[1], P[1], W(0), W(0) - P[0]];
    for stripe in &mut stripes {
        for (acc, b) in lanes.iter_mut().zip(stripe.chunks_exact(8)) {
            *acc = round(*acc, lane(b));
        }
    }
    let mut h = rot(lanes[0], 1) + rot(lanes[1], 7) + rot(lanes[2], 12) + rot(lanes[3], 18);
    for x in lanes {
        h = (h ^ round(W(0), x)) * P[0] + P[3];
    }
    h += W(input.len() as u64);
    let mut tail = stripes.remainder().chunks_exact(8);
    for b in &mut tail {
        h = rot(h ^ round(W(0), lane(b)), 27) * P[0] + P[3];
    }
    let mut rest = tail.remainder();
    if rest.len() >= 4 {
        h = rot(h ^ (W(u64::from(word(rest, 0))) * P[0]), 23) * P[1] + P[2];
        rest = &rest[4..];
    }
    for b in rest {
        h = rot(h ^ (W(u64::from(*b)) * P[4]), 11) * P[0];
    }
    h = (h ^ (h >> 33)) * P[1];
    h = (h ^ (h >> 29)) * P[2];
    bytes[152..160].copy_from_slice(&(h ^ (h >> 32)).0.to_le_bytes());
}

#[test]
fn malformed_images_fail_before_any_publication() {
    let _guard = lock_pool();
    let Some(mut dbt) = Dbt::new() else { return };
    appine_engine::install_fault_guard();
    let mut g = guest();
    execute(&mut dbt, &mut g);
    let image = dbt.space().export_source(&SOURCE, None, 1, 0).unwrap();
    let original = image.as_bytes();
    drop(dbt);
    trim_dbt_pool();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let reject = |bytes: Vec<u8>, src: &DbtSource| {
        // The test mutates a genuine engine image to exercise rejection before execution.
        let bytes = unsafe { DbtCacheImage::from_trusted_storage(bytes) };
        assert_eq!(import_dbt_templates(&bytes, src, DbtRegs::Default), Err(()));
        assert_eq!(space.prewarm_source(&g.mmu, src, &bytes), Err(()));
        assert_eq!(space.block_count(), 0);
    };
    let mut signed = original.to_vec();
    sign(&mut signed);
    assert_eq!(signed, original);
    for offset in [
        0, 8, 12, 16, 20, 24, 40, 56, 64, 72, 112, 120, 128, 136, 144, 148,
    ] {
        let mut bytes = original.to_vec();
        bytes[offset] ^= 1;
        sign(&mut bytes);
        reject(bytes, &SOURCE);
    }
    for offset in [24, 152, 160, original.len() - 1] {
        let mut bytes = original.to_vec();
        bytes[offset] ^= 1;
        reject(bytes, &SOURCE);
    }
    for end in [64, 160, 213, original.len() - 1] {
        reject(original[..end].to_vec(), &SOURCE);
    }
    let mut trailing = original.to_vec();
    trailing.push(0);
    let payload = trailing.len() as u32 - 160;
    put(&mut trailing, 148, payload);
    sign(&mut trailing);
    reject(trailing, &SOURCE);
    for src in [
        DbtSource {
            start: CODE + PAGE_SIZE,
            ..SOURCE
        },
        DbtSource {
            id: [
                SOURCE.id[0],
                SOURCE.id[1],
                SOURCE.id[2] + PAGE_SIZE,
                SOURCE.id[3],
                SOURCE.id[4],
            ],
            ..SOURCE
        },
        DbtSource {
            id: [0; 5],
            ..SOURCE
        },
        DbtSource {
            start: u64::MAX - 4095,
            ..SOURCE
        },
    ] {
        reject(original.to_vec(), &src);
    }
    assert_eq!(import_dbt_templates(&image, &SOURCE, DbtRegs::Go), Err(()));

    let mut pos = 160;
    let mut cases = Vec::new();
    let mut tested_cond = false;
    let mut last = 0;
    while pos < original.len() {
        let ng = word(original, pos + 8);
        let nh = word(original, pos + 12);
        let nr = word(original, pos + 16);
        let nl = word(original, pos + 20);
        let host = pos + 48 + 4 * ng as usize;
        let rel = host + 4 * nh as usize;
        let link = rel + 4 * nr as usize;
        cases.extend([
            (pos, 1),
            (pos, CODE as u32 - 4),
            (pos, (CODE + PAGE_SIZE * 2) as u32),
            (pos + 8, 0),
            (pos + 8, 1024),
            (pos + 12, 2),
            (pos + 12, 4097),
            (pos + 24, ng + 1),
            (pos + 40, ng + 1),
            (pos + 44, 3),
            (pos + 44, 4),
            (host, 0),
            (host + 4, 0),
            (host + 4, word(original, host + 4) & 0xff00001f),
        ]);
        if nr > 0 {
            let reloc = word(original, rel);
            cases.extend([
                (rel, nh << 4),
                (rel, (reloc & !15) | 5),
                (rel, (reloc & !15) | 15),
                (host + 4 * (reloc >> 4) as usize, 0),
            ]);
        }
        for j in 0..nl as usize {
            let l = link + 16 * j;
            cases.extend([
                (l, u32::MAX),
                (l + 4, nh),
                (l + 8, 3),
                (host + 4 * (word(original, l) & 0x1fff_ffff) as usize, 0),
            ]);
            let branch = word(original, l + 4);
            if branch != u32::MAX {
                tested_cond = true;
                cases.push((host + 4 * branch as usize, 0));
            }
        }
        last = pos;
        pos = link + 16 * nl as usize;
    }
    assert!(tested_cond);
    for (offset, value) in cases {
        let mut bytes = original.to_vec();
        put(&mut bytes, offset, value);
        sign(&mut bytes);
        reject(bytes, &SOURCE);
    }
    let mut mismatch = original.to_vec();
    mismatch[last + 48] ^= 1;
    sign(&mut mismatch);
    let image = unsafe { DbtCacheImage::from_trusted_storage(mismatch) };
    assert_eq!(space.prewarm_source(&g.mmu, &SOURCE, &image), Err(()));
    assert_eq!(space.block_count(), 0);
    let mut cold = Dbt::attach(&space, 0).unwrap();
    execute(&mut cold, &mut guest());
    assert_eq!(cold.stats().blocks_shared, 0);
}

// A fetch through this executable PTE raises SIGBUS after the backing file is truncated.
fn with_truncated_mapping(name: &str, run: impl FnOnce(&Mmu)) {
    use std::os::fd::AsRawFd;

    let path = std::env::temp_dir().join(format!("appine-{name}-{}", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(SOURCE.len).unwrap();
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SOURCE.len as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            CODE,
            NonNull::new(ptr.cast()).unwrap(),
            SOURCE.len,
            prot::EXEC,
        )
        .unwrap();
    }
    file.set_len(0).unwrap();
    run(&mmu);
    drop(mmu);
    unsafe { libc::munmap(ptr, SOURCE.len as usize) };
}

#[test]
fn truncated_guest_mapping_rejects_prewarm_and_releases_space() {
    let _guard = lock_pool();
    let Some(mut dbt) = Dbt::new() else { return };
    appine_engine::install_fault_guard();
    let mut g = guest();
    execute(&mut dbt, &mut g);
    let image = dbt.space().export_source(&SOURCE, None, 1, 0).unwrap();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    with_truncated_mapping("prewarm", |mmu| {
        assert_eq!(space.prewarm_source(mmu, &SOURCE, &image), Err(()));
    });
    assert_eq!(space.block_count(), 0);
    let mut runner = Dbt::attach(&space, 0).unwrap();
    execute(&mut runner, &mut guest());
    assert!(runner.stats().blocks > 0);
}

#[test]
fn prewarm_and_sole_runner_publish_each_pc_once() {
    use std::sync::Barrier;

    const N: usize = 512;
    // Use an isolated code base so unlocked concurrent tests at CODE + 0x100 cannot evict
    // templates from the global TEMPLATES_PER_PC chain before export_source runs.
    const BASE: u64 = 0x50_0000;
    const SRC: DbtSource = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        ..SOURCE
    };
    fn program() -> Guest {
        let mut g = Guest::new();
        for i in 0..N {
            g.code(CODE + 8 * i as u64, &[movz_x0(i as u16), SVC]);
        }
        let host = NonNull::new(g.pages[0].0.as_mut_ptr()).unwrap();
        unsafe {
            g.mmu
                .map(BASE, host, PAGE_SIZE, prot::READ | prot::EXEC)
                .unwrap();
        }
        g
    }
    let _guard = lock_pool();
    let Some(mut seed) = Dbt::new() else { return };
    appine_engine::install_fault_guard();
    let mut g = program();
    for i in 0..N {
        g.run_at(&mut seed, BASE + 8 * i as u64);
    }
    let image = seed.space().export_source(&SRC, None, N, 0).unwrap();
    for _ in 0..8 {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        g.run_at(&mut runner, BASE);
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let g = program();
                start.wait();
                space.prewarm_source(&g.mmu, &SRC, &image).unwrap()
            });
            start.wait();
            for i in 1..N - 1 {
                assert_eq!(g.run_at(&mut runner, BASE + 8 * i as u64), i as u64);
            }
            let installed = reader.join().unwrap();
            assert!((1..N).contains(&installed));
            assert_eq!(
                g.run_at(&mut runner, BASE + 8 * (N - 1) as u64),
                (N - 1) as u64
            );
        });
        assert_eq!(space.block_count(), N);
        space.retire_outside(&[]);
        assert_eq!(space.block_count(), 0);
    }
}

#[test]
fn prewarmed_blocks_appear_in_perf_map() {
    if !Dbt::is_supported() {
        return;
    }
    if std::env::var_os("APPINE_TEST_PREWARM_PERF").is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("APPINE_TEST_PREWARM_PERF", "1")
                .env("APPINE_PERF_MAP", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    appine_engine::install_fault_guard();
    let mut seed = Dbt::new().unwrap();
    let mut g = guest();
    execute(&mut seed, &mut g);
    let image = seed.space().export_source(&SOURCE, None, 1, 0).unwrap();
    let path = format!("/tmp/perf-{}.map", std::process::id());
    let before = std::fs::read_to_string(&path).unwrap();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let count = space.prewarm_source(&g.mmu, &SOURCE, &image).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    let entries = after.strip_prefix(&before).unwrap();
    assert_eq!(entries.lines().count(), count);
    assert!(
        entries
            .lines()
            .any(|line| line.ends_with(&format!(" g_{START:x}")))
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn prewarm_skips_when_fault_guard_not_installed() {
    if !Dbt::is_supported() {
        return;
    }
    if std::env::var_os("APPINE_TEST_PREWARM_NO_GUARD").is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("APPINE_TEST_PREWARM_NO_GUARD", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    let mut seed = Dbt::new().unwrap();
    let mut g = guest();
    execute(&mut seed, &mut g);
    let image = seed.space().export_source(&SOURCE, None, 1, 0).unwrap();
    // Map a truncated file: without an armed guard, touching it would terminate the process.
    with_truncated_mapping("noguard", |mmu| {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        assert_eq!(space.prewarm_source(mmu, &SOURCE, &image), Ok(0));
        assert_eq!(space.block_count(), 0);
    });
}

#[test]
fn tagged_space_prewarm_requires_shared_ranges_and_exact_span() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    let mut seed = Dbt::new().unwrap();
    let mut g = guest();
    let expected = execute(&mut seed, &mut g);
    let image = seed.space().export_source(&SOURCE, None, 1, 0).unwrap();
    drop(seed);
    trim_dbt_pool();

    // Tagged space without any published shared table must not accept tag-0 blocks.
    let no_shared = DbtSpace::new(0, DbtRegs::Default).unwrap();
    assert!(no_shared.new_tag().is_some());
    assert_eq!(no_shared.prewarm_source(&g.mmu, &SOURCE, &image), Ok(0));
    assert_eq!(no_shared.block_count(), 0);

    // Sub-page shared range covering only [START, START + 64) excludes `sub` (START + 128)
    // and `LOOP` on the same/next page.
    let partial = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let tag = partial.new_tag().unwrap();
    let sub_range = DbtSource {
        start: START,
        len: 64,
        id: SOURCE.id,
    };
    partial.share(&[sub_range]);
    let installed = partial.prewarm_source(&g.mmu, &SOURCE, &image).unwrap();
    assert!(installed > 0);
    let full = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let full_count = full.prewarm_source(&g.mmu, &SOURCE, &image).unwrap();
    assert!(installed < full_count);
    let mut runner = Dbt::attach(&partial, tag).unwrap();
    assert_eq!(execute(&mut runner, &mut guest()), expected);
    assert!(runner.stats().blocks > 0);
}

#[test]
fn merge_images_unions_without_template_arena() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    let mut g = Guest::new();
    let pc_a = CODE + 0x1400;
    let pc_b = CODE + 0x1500;
    g.code(pc_a, &[movz_x0(11), SVC]);
    g.code(pc_b, &[movz_x0(22), SVC]);

    trim_dbt_pool();
    let mut dbt_a = Dbt::new().unwrap();
    assert_eq!(g.run_at(&mut dbt_a, pc_a), 11);
    let img_a = dbt_a.space().export_source(&SOURCE, None, 1, 0).unwrap();
    drop(dbt_a);

    trim_dbt_pool();
    let mut dbt_b = Dbt::new().unwrap();
    assert_eq!(g.run_at(&mut dbt_b, pc_b), 22);
    let img_b = dbt_b.space().export_source(&SOURCE, None, 1, 0).unwrap();
    drop(dbt_b);

    // Trim the global template arena completely before merging to prove independence.
    trim_dbt_pool();
    let merged = img_a.merge(&img_b, &SOURCE, DbtRegs::Default).unwrap();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    assert_eq!(space.prewarm_source(&g.mmu, &SOURCE, &merged), Ok(2));
    let mut runner = Dbt::attach(&space, 0).unwrap();
    assert_eq!(g.run_at(&mut runner, pc_a), 11);
    assert_eq!(g.run_at(&mut runner, pc_b), 22);
    assert_eq!(runner.stats().blocks, 0);
}

#[test]
fn has_source_blocks_tracks_live_and_parked_shared_blocks() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    trim_dbt_pool();
    let page0 = DbtSource {
        start: CODE,
        len: PAGE_SIZE,
        id: [10, 20, 0, 30, PAGE_SIZE],
    };
    let page1 = DbtSource {
        start: CODE + PAGE_SIZE,
        len: PAGE_SIZE,
        id: [10, 21, 0, 30, PAGE_SIZE],
    };
    let disjoint = DbtSource {
        start: CODE + PAGE_SIZE * 4,
        len: PAGE_SIZE,
        id: [10, 22, 0, 30, PAGE_SIZE],
    };
    let invalid_sources = [
        DbtSource { start: 0, ..page0 },
        DbtSource {
            start: CODE + 4,
            ..page0
        },
        DbtSource { len: 0, ..page0 },
    ];
    let pc0 = CODE + 0x100;
    let pc1 = CODE + PAGE_SIZE + 0x100;

    // Private tagged blocks must not count as shared source blocks.
    let tagged = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let tag = tagged.new_tag().unwrap();
    let mut g = Guest::new();
    g.code(pc0, &[movz_x0(5), SVC]);
    let mut runner = Dbt::attach(&tagged, tag).unwrap();
    assert_eq!(g.run_at(&mut runner, pc0), 5);
    assert_eq!(tagged.source_block_count(&page0), 0);
    assert!(!tagged.has_source_blocks(&page0));
    drop(runner);
    drop(tagged);

    // Live shared blocks are reported; invalid and disjoint sources return false.
    let key = 0x51a7_cafe;
    {
        let mut g = Guest::new();
        g.code(pc0, &[movz_x0(11), SVC]);
        g.code(pc1, &[movz_x0(22), SVC]);
        let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        assert_eq!(g.run_at(&mut runner, pc0), 11);
        assert_eq!(g.run_at(&mut runner, pc1), 22);
        assert_eq!(space.source_block_count(&page0), 1);
        assert_eq!(space.source_block_count(&page1), 1);
        assert!(space.has_source_blocks(&page0));
        assert!(space.has_source_blocks(&page1));
        assert!(!space.has_source_blocks(&disjoint));
        for bad in &invalid_sources {
            assert!(!space.has_source_blocks(bad));
        }
        drop(runner);
        space.set_sources(&[page0, page1]);
    }

    // Reusing the pooled space with page1 unmapped parks page1's block during dbt_recheck.
    let mut g = Guest::new();
    g.code(pc0, &[movz_x0(11), SVC]);
    g.mmu.unmap(CODE + PAGE_SIZE, PAGE_SIZE).unwrap();
    let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
    space.trust(&[page0]);
    let mut runner = Dbt::attach(&space, 0).unwrap();
    assert_eq!(g.run_at(&mut runner, pc0), 11);
    assert!(space.has_source_blocks(&page0));
    assert_eq!(space.source_block_count(&page1), 0);
    assert!(space.has_source_blocks(&page1));

    // Invalidating live blocks and retiring parked blocks clear has_source_blocks.
    g.code(pc0, &[movz_x0(99), SVC]);
    runner.invalidate(&g.cpu, CODE, PAGE_SIZE);
    assert!(!space.has_source_blocks(&page0));
    assert!(space.has_source_blocks(&page1));
    space.retire_outside(&[page0]);
    assert!(!space.has_source_blocks(&page1));
}

#[test]
fn source_block_counts_and_large_has_source_blocks_match_single_queries() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    trim_dbt_pool();
    let page0 = DbtSource {
        start: CODE,
        len: PAGE_SIZE,
        id: [1, 1, 0, 1, PAGE_SIZE],
    };
    let page1 = DbtSource {
        start: CODE + PAGE_SIZE,
        len: PAGE_SIZE,
        id: [1, 2, 0, 1, PAGE_SIZE],
    };
    let both = DbtSource {
        start: CODE,
        len: PAGE_SIZE * 2,
        id: [1, 3, 0, 1, PAGE_SIZE * 2],
    };
    let disjoint = DbtSource {
        start: CODE + PAGE_SIZE * 8,
        len: PAGE_SIZE,
        id: [1, 4, 0, 1, PAGE_SIZE],
    };
    let large_hit = DbtSource {
        start: CODE,
        len: PAGE_SIZE * 300,
        id: [1, 5, 0, 1, PAGE_SIZE * 300],
    };
    let large_miss = DbtSource {
        start: CODE + PAGE_SIZE * 400,
        len: PAGE_SIZE * 300,
        id: [1, 6, 0, 1, PAGE_SIZE * 300],
    };
    let invalid = DbtSource { start: 0, ..page0 };

    let mut g = Guest::new();
    let pc0_a = CODE + 0x100;
    let pc0_b = CODE + 0x120;
    let pc1 = CODE + PAGE_SIZE + 0x100;
    g.code(pc0_a, &[movz_x0(1), SVC]);
    g.code(pc0_b, &[movz_x0(2), SVC]);
    g.code(pc1, &[movz_x0(3), SVC]);

    let key = 0x51a7_beef;
    {
        let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        assert_eq!(g.run_at(&mut runner, pc0_a), 1);
        assert_eq!(g.run_at(&mut runner, pc0_b), 2);
        assert_eq!(g.run_at(&mut runner, pc1), 3);

        assert!(space.source_block_counts(&[]).is_empty());
        // Sorted disjoint fast path.
        assert_eq!(
            space.source_block_counts(&[page0, page1, disjoint]),
            vec![2, 1, 0]
        );
        // Unsorted, overlapping, and invalid fallback path.
        assert_eq!(
            space.source_block_counts(&[both, invalid, page1, page0, disjoint]),
            vec![3, 0, 1, 2, 0]
        );
        // Exercise both bucket-scan (<= 256 pages) and linear-scan (> 256 pages) paths.
        assert!(space.has_source_blocks(&page0));
        assert!(!space.has_source_blocks(&disjoint));
        assert!(space.has_source_blocks(&large_hit));
        assert!(!space.has_source_blocks(&large_miss));

        drop(runner);
        space.set_sources(&[page0, page1]);
    }

    // Parked blocks are excluded from live counts but remain visible to has_source_blocks.
    let mut g_parked = Guest::new();
    g_parked.code(pc0_a, &[movz_x0(1), SVC]);
    g_parked.mmu.unmap(CODE + PAGE_SIZE, PAGE_SIZE).unwrap();
    let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
    space.trust(&[page0]);
    let mut runner = Dbt::attach(&space, 0).unwrap();
    assert_eq!(g_parked.run_at(&mut runner, pc0_a), 1);
    assert_eq!(space.source_block_counts(&[page0, page1]), vec![2, 0]);
    assert!(space.has_source_blocks(&page1));
    assert!(space.has_source_blocks(&large_hit));
}

#[test]
fn trace_head_hints_export_merge_and_prioritize_prewarm() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();

    // Isolated multi-page region for 521 small 2-block loops (32 B each = 16,672 B -> 5 pages).
    const BASE: u64 = 0x60_0000;
    const NPAGES: usize = 5;
    const COLD_LOOPS: usize = 520; // > TRACE_PREWARM_SLOTS (512)
    const UNHINTED_LOOPS: usize = 64;
    const SRC: DbtSource = DbtSource {
        start: BASE,
        len: NPAGES as u64 * PAGE_SIZE,
        id: [0x71, 0x72, 0x73, 0x74, 0x75],
    };

    // Each loop k at BASE + 32*k (head = +0, body = +12, done = +28):
    //   head: cbz x0, done; b body; nop
    //   body: add x1, x1, #1; subs x0, x0, #1; b head
    //   done: svc #0
    let build_loops = |nloops: usize| -> Guest {
        let mut g = Guest::with_pages(NPAGES + 2);
        for k in 0..nloops {
            let head = BASE + (k as u64) * 32;
            let body = head + 12;
            let done = head + 24;
            let insns = [
                cbz_x0(head, done),
                b(head + 4, body),
                0xd503_201f, // nop (keeps body at +12)
                ADD_X1_1,
                0xf100_0400, // subs x0, x0, #1
                b(body + 8, head),
                SVC,
                0xd503_201f,
            ];
            let page = (k * 32) / PAGE_SIZE as usize;
            let off = (k * 32) % PAGE_SIZE as usize;
            for (i, w) in insns.iter().enumerate() {
                g.pages[page].0[off + 4 * i..off + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        for p in 0..NPAGES {
            let host = NonNull::new(g.pages[p].0.as_mut_ptr()).unwrap();
            unsafe {
                g.mmu
                    .map(
                        BASE + p as u64 * PAGE_SIZE,
                        host,
                        PAGE_SIZE,
                        prot::READ | prot::EXEC,
                    )
                    .unwrap();
            }
        }
        g
    };

    let run_loop = |dbt: &mut Dbt, g: &mut Guest, k: usize, iters: u64| {
        let s = g.cpu.state_mut();
        s.pc = BASE + (k as u64) * 32;
        s.x[0] = iters;
        s.x[1] = 0;
        assert_eq!(dbt.run(&mut g.cpu), Exit::Svc { imm: 0 });
        assert_eq!(g.cpu.state().x[1], iters);
    };

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        // Part A: Unhinted image with 64 loops — sequential slot allocation must give every single
        // loop its own collision-free prewarm slot (no birthday-paradox misses).
        trim_dbt_pool();
        let mut g = build_loops(UNHINTED_LOOPS);
        let mut cold_seed = Dbt::with_regs(regs).unwrap();
        for k in 0..UNHINTED_LOOPS {
            run_loop(&mut cold_seed, &mut g, k, 3);
        }
        assert_eq!(cold_seed.stats().traces, 0);
        let unhinted_count = cold_seed.space().source_block_count(&SRC);
        let unhinted_img = cold_seed
            .space()
            .export_source(&SRC, None, unhinted_count, 0)
            .expect("export unhinted image");
        drop(cold_seed);

        let mut unhinted_run = Dbt::with_regs(regs).unwrap();
        assert_eq!(
            unhinted_run
                .space()
                .prewarm_source(&g.mmu, &SRC, &unhinted_img),
            Ok(unhinted_count)
        );
        for k in 0..UNHINTED_LOOPS {
            run_loop(&mut unhinted_run, &mut g, k, 16_500);
        }
        assert_eq!(
            unhinted_run.stats().traces,
            UNHINTED_LOOPS as u64,
            "all {UNHINTED_LOOPS} unhinted prewarmed loops must compile traces without slot collisions ({regs:?})"
        );
        assert_eq!(unhinted_run.stats().blocks, 0);
        assert_eq!(unhinted_run.stats().exits_chain, 0);
        drop(unhinted_run);

        // Part B: 520 cold loops (> TRACE_PREWARM_SLOTS = 512) + 1 hot loop at index 520.
        // Promote loop 520 to a live trace, export hinted image, and verify loop 520 is STILL
        // exported (with RECORD_FLAG_TRACE_HEAD) and prioritized ahead of all 520 cold loops,
        // while cold loops receive zero wasted trampolines.
        trim_dbt_pool();
        let mut g = build_loops(COLD_LOOPS + 1);
        let hot_idx = COLD_LOOPS;
        let mut hot_seed = Dbt::with_regs(regs).unwrap();
        for k in 0..COLD_LOOPS {
            run_loop(&mut hot_seed, &mut g, k, 3);
        }
        run_loop(&mut hot_seed, &mut g, hot_idx, 4_200);
        assert_eq!(
            hot_seed.stats().traces,
            1,
            "hot loop must promote to a live trace ({regs:?})"
        );
        let expected_blocks = (COLD_LOOPS + 1) * 3; // head + body + done per loop
        assert_eq!(
            hot_seed.space().source_block_count(&SRC),
            expected_blocks,
            "promoted trace head must stay counted as an exportable block ({regs:?})"
        );
        let hinted_img = hot_seed
            .space()
            .export_source(&SRC, None, expected_blocks, 0)
            .expect("export hinted image including promoted trace head");
        drop(hot_seed);

        let mut hinted_run = Dbt::with_regs(regs).unwrap();
        assert_eq!(
            hinted_run.space().prewarm_source(&g.mmu, &SRC, &hinted_img),
            Ok(expected_blocks)
        );
        // Hinted hot loop fires at TRACE_HOT_SHIFT (4096) without being starved by 520 cold loops.
        run_loop(&mut hinted_run, &mut g, hot_idx, 4_200);
        assert_eq!(
            hinted_run.stats().traces,
            1,
            "hinted hot loop must compile a trace despite 520 preceding cold loops ({regs:?})"
        );
        assert_eq!(hinted_run.stats().blocks, 0);
        assert_eq!(hinted_run.stats().exits_chain, 0);

        // Cold unhinted loops must NOT have wasted prewarm trampolines in a hinted image.
        run_loop(&mut hinted_run, &mut g, 0, 16_500);
        assert_eq!(
            hinted_run.stats().traces,
            1,
            "cold unhinted loop must not waste a prewarm trampoline when image is hinted ({regs:?})"
        );
        drop(hinted_run);

        // Part C: Merging an unhinted image with a hinted image (with empty template arena) and
        // upgrading an unhinted base via export_source(Some(&base)) both preserve trace-head hints.
        trim_dbt_pool();
        let mut base_seed = Dbt::with_regs(regs).unwrap();
        for k in 0..=hot_idx {
            run_loop(&mut base_seed, &mut g, k, 3);
        }
        assert_eq!(base_seed.stats().traces, 0);
        let base_unhinted = base_seed
            .space()
            .export_source(&SRC, None, expected_blocks, 0)
            .expect("export unhinted base");
        drop(base_seed);

        trim_dbt_pool();
        let merged = base_unhinted
            .merge(&hinted_img, &SRC, regs)
            .expect("merge unhinted + hinted");
        let mut merged_run = Dbt::with_regs(regs).unwrap();
        assert_eq!(
            merged_run.space().prewarm_source(&g.mmu, &SRC, &merged),
            Ok(expected_blocks)
        );
        run_loop(&mut merged_run, &mut g, hot_idx, 4_200);
        assert_eq!(
            merged_run.stats().traces,
            1,
            "merged image must preserve trace-head hint ({regs:?})"
        );
        drop(merged_run);

        // Upgrade base_unhinted -> hinted via export_source(Some(&base_unhinted)) with empty arena!
        trim_dbt_pool();
        let mut upgrade_dbt = Dbt::with_regs(regs).unwrap();
        assert_eq!(
            upgrade_dbt
                .space()
                .prewarm_source(&g.mmu, &SRC, &base_unhinted),
            Ok(expected_blocks)
        );
        // Loop 0 is within the first 512 sequential slots of base_unhinted -> heats & promotes!
        run_loop(&mut upgrade_dbt, &mut g, 0, 16_500);
        assert_eq!(upgrade_dbt.stats().traces, 1);
        let upgraded = upgrade_dbt
            .space()
            .export_source(&SRC, Some(&base_unhinted), expected_blocks, 0)
            .expect("upgrade unhinted base with trace-head hint");
        drop(upgrade_dbt);

        let mut verify_upgrade = Dbt::with_regs(regs).unwrap();
        assert_eq!(
            verify_upgrade
                .space()
                .prewarm_source(&g.mmu, &SRC, &upgraded),
            Ok(expected_blocks)
        );
        run_loop(&mut verify_upgrade, &mut g, 0, 4_200);
        assert_eq!(
            verify_upgrade.stats().traces,
            1,
            "upgraded base image must carry trace-head hint ({regs:?})"
        );
        run_loop(&mut verify_upgrade, &mut g, 1, 16_500);
        assert_eq!(
            verify_upgrade.stats().traces,
            1,
            "upgraded hinted image must skip cold loop 1 ({regs:?})"
        );
    }
}

#[test]
fn xxh64_checksum_matches_contiguous_reference_for_all_lengths() {
    if !Dbt::is_supported() {
        return;
    }
    unsafe extern "C" {
        fn appine_dbt_disk_checksum_for_test(buf: *const u8, len: usize) -> u64;
    }

    let mut lengths: Vec<usize> = (160..=512).collect();
    lengths.extend([1024, 4096, 4097, 4100, 4103, 4104, 65_536 + 13]);
    let mut state = 0xd1b5_4a32_d192_ed03u64;
    for len in lengths {
        let mut buf = vec![0u8; len];
        for b in &mut buf {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (state >> 56) as u8;
        }
        // Put non-zero sentinel bytes in the checksum field itself to prove they are skipped.
        buf[152..160].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());
        let got = unsafe { appine_dbt_disk_checksum_for_test(buf.as_ptr(), buf.len()) };
        sign(&mut buf);
        let expected = u64::from_le_bytes(buf[152..160].try_into().unwrap());
        assert_eq!(got, expected, "XXH64 checksum mismatch at len={len}");
    }
}

#[test]
fn validate_and_prewarm_validated_source_round_trip() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    for regs in [DbtRegs::Default, DbtRegs::Go] {
        let other_regs = match regs {
            DbtRegs::Default => DbtRegs::Go,
            DbtRegs::Go => DbtRegs::Default,
        };
        trim_dbt_pool();
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let expected = execute(&mut dbt, &mut guest());
        let count = dbt.space().block_count();
        let image = dbt.space().export_source(&SOURCE, None, count, 0).unwrap();
        let raw_bytes = image.as_bytes().to_vec();
        drop(dbt);
        trim_dbt_pool();

        // Wrong regs, wrong file base, flipped byte, and zeroed buffer fail validate().
        let image = image.validate(SOURCE, other_regs).err().unwrap();
        let wrong_source = DbtSource {
            start: SOURCE.start + PAGE_SIZE,
            ..SOURCE
        };
        let image = image.validate(wrong_source, regs).err().unwrap();
        let mut flipped = raw_bytes.clone();
        *flipped.last_mut().unwrap() ^= 1;
        // SAFETY: synthetic mutated engine image used only to test validation rejection.
        let bad = unsafe { DbtCacheImage::from_trusted_storage(flipped) };
        assert!(bad.validate(SOURCE, regs).is_err());
        // SAFETY: zeroed buffer used only to test validation rejection.
        let zeroed = unsafe { DbtCacheImage::from_trusted_storage(vec![0u8; 160]) };
        assert!(zeroed.validate(SOURCE, regs).is_err());

        // Valid image passes off-BKL validation and installs via prewarm_validated_source.
        let validated = image.validate(SOURCE, regs).ok().unwrap();
        assert_eq!(validated.source(), &SOURCE);
        assert_eq!(validated.regs(), regs);

        // Wrong DbtSpace regs is rejected cleanly.
        let wrong_space = DbtSpace::new(0, other_regs).unwrap();
        assert_eq!(
            wrong_space.prewarm_validated_source(&guest().mmu, &validated),
            Err(())
        );

        // Cold empty DbtSpace exercises hoisted empty-space fast paths in verify_guest/link_batch.
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let mut g = guest();
        assert_eq!(
            dbt.space().prewarm_validated_source(&g.mmu, &validated),
            Ok(count)
        );
        // Second prewarm on populated DbtSpace skips existing entries (has_table == true).
        assert_eq!(
            dbt.space().prewarm_validated_source(&g.mmu, &validated),
            Ok(0)
        );
        assert_eq!(execute(&mut dbt, &mut g), expected);
        assert_eq!(dbt.stats().blocks, 0);

        // Registered memops are still skipped when has_memops == true.
        let with_memops = DbtSpace::new(0, regs).unwrap();
        with_memops.set_memops(&[DbtMemop {
            pc: START,
            kind: MEMOP_MEMSET,
            reserved: 0,
        }]);
        assert_eq!(
            with_memops.prewarm_validated_source(&guest().mmu, &validated),
            Ok(count - 1)
        );

        // Guest word mismatch still rejects the whole validated image.
        let mut stale = guest();
        stale.code(START, &[movz_x0(99), SVC]);
        let fresh = DbtSpace::new(0, regs).unwrap();
        assert_eq!(
            fresh.prewarm_validated_source(&stale.mmu, &validated),
            Err(())
        );
        assert_eq!(fresh.block_count(), 0);
    }
}

#[test]
fn streaming_export_handles_empty_arena_and_superpage_prewarm_recheck() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();

    // Map an isolated 2 MiB-aligned superpage for executable code to exercise exec_span_view's
    // 2 MiB superpage caching across prewarm, single-pass dbt_recheck, and streaming export.
    const SUPER_BASE: u64 = 0x2000_0000;
    const SUPER_LEN: u64 = 1 << 21;
    const SUPER_SRC: DbtSource = DbtSource {
        start: SUPER_BASE,
        len: SUPER_LEN,
        id: [0x91, 0x92, 0x93, 0x94, SUPER_LEN],
    };
    const NBLOCKS: usize = 16;

    let mut backing = vec![0u8; SUPER_LEN as usize + PAGE_SIZE as usize];
    let align_off = (PAGE_SIZE as usize - (backing.as_ptr() as usize & (PAGE_SIZE as usize - 1)))
        & (PAGE_SIZE as usize - 1);
    let host_base = NonNull::new(unsafe { backing.as_mut_ptr().add(align_off) }).unwrap();
    let write_block = |buf: &mut [u8], idx: usize, val: u16| {
        let off = align_off + idx * PAGE_SIZE as usize;
        let insns = [movz_x0(val), SVC];
        for (k, w) in insns.iter().enumerate() {
            buf[off + 4 * k..off + 4 * k + 4].copy_from_slice(&w.to_le_bytes());
        }
    };
    for i in 0..NBLOCKS {
        write_block(&mut backing, i, (i + 1) as u16);
    }
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(SUPER_BASE, host_base, SUPER_LEN, prot::READ | prot::EXEC)
            .unwrap();
    }
    let mut cpu = unsafe { Cpu::new(&mmu) };

    trim_dbt_pool();
    let key = 0x9192_9394u64;
    let image = {
        let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        for i in 0..NBLOCKS {
            cpu.state_mut().pc = SUPER_BASE + i as u64 * PAGE_SIZE;
            assert_eq!(runner.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], (i + 1) as u64);
        }
        assert_eq!(space.source_block_count(&SUPER_SRC), NBLOCKS);
        let img = space
            .export_source(&SUPER_SRC, None, NBLOCKS, 0)
            .expect("streaming export must produce a valid image");
        // After trimming templates while the space stays live, !merge must return None in O(1).
        trim_dbt_pool();
        assert!(space.export_source(&SUPER_SRC, None, 1, 0).is_none());
        drop(runner);
        space.set_sources(&[SUPER_SRC]);
        img
    };

    // Prewarm into a shared code-group space whose shared ranges wholly cover SUPER_SRC
    // (hoisted in_shared_range fast path + 2 MiB superpage exec_span_view).
    let shared_space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    shared_space.share(&[SUPER_SRC]);
    assert_eq!(
        shared_space.prewarm_source(&mmu, &SUPER_SRC, &image),
        Ok(NBLOCKS)
    );

    // Mutate > half of the pooled blocks in place so single-pass dbt_recheck abandons and flushes.
    for i in 0..(NBLOCKS / 2 + 1) {
        write_block(&mut backing, i, (100 + i) as u16);
    }
    let reused = DbtSpace::new(key, DbtRegs::Default).unwrap();
    let mut runner = Dbt::attach(&reused, 0).unwrap();
    cpu.state_mut().pc = SUPER_BASE;
    assert_eq!(runner.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 100);
    assert_eq!(runner.stats().flushes, 1);
}

#[test]
fn image_entry_count_and_template_generation_track_exports_and_resets() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();
    let gen0 = appine_engine::dbt_template_generation();

    let mut dbt = Dbt::new().unwrap();
    let mut g = guest();
    execute(&mut dbt, &mut g);
    let count = dbt.space().block_count();
    let image = dbt.space().export_source(&SOURCE, None, count, 0).unwrap();
    assert_eq!(image.entry_count(), count);

    let short = unsafe { DbtCacheImage::from_trusted_storage(vec![0u8; 64]) };
    assert_eq!(short.entry_count(), 0);
    let bad_magic = unsafe { DbtCacheImage::from_trusted_storage(vec![0u8; 160]) };
    assert_eq!(bad_magic.entry_count(), 0);

    // Trimming resets the populated template arena and bumps its generation.
    trim_dbt_pool();
    let gen1 = appine_engine::dbt_template_generation();
    assert!(
        gen1 > gen0,
        "expected template generation to advance: {gen0} -> {gen1}"
    );

    // Importing a valid image into a freshly trimmed arena preserves the new generation and
    // serves subsequent translations as template hits.
    assert_eq!(
        import_dbt_templates(&image, &SOURCE, DbtRegs::Default),
        Ok(count)
    );
    let mut fresh = Dbt::new().unwrap();
    let mut g2 = guest();
    execute(&mut fresh, &mut g2);
    assert!(fresh.stats().blocks_shared >= count as u64);
}

#[test]
fn capacity_flush_preserves_counts_and_exports_while_invalidation_and_explicit_flush_clear() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
    }

    const BASE: u64 = 0x70_0000;
    const N0: usize = 10;
    const N1: usize = 8;
    const N2: usize = 6;
    let src0 = DbtSource {
        start: BASE,
        len: 4096,
        id: [70, 1, 0, 1, 4096],
    };
    let src1 = DbtSource {
        start: BASE + 4096,
        len: 4096,
        id: [70, 2, 0, 1, 4096],
    };
    let src2 = DbtSource {
        start: BASE + 8192,
        len: 4096,
        id: [70, 3, 0, 1, 4096],
    };
    let src_all = DbtSource {
        start: BASE,
        len: 3 * 4096,
        id: [70, 99, 0, 1, 3 * 4096],
    };

    let mut page0 = Box::new(Page([0; 4096]));
    let mut page1 = Box::new(Page([0; 4096]));
    let mut page2 = Box::new(Page([0; 4096]));
    let fill = |page: &mut Page, n: usize, tag: u16| {
        for i in 0..n {
            let mov = 0xd280_0000 | (((tag + i as u16) as u32) << 5); // mov x0, #(tag+i)
            let svc = 0xd400_0001u32; // svc #0
            page.0[8 * i..8 * i + 4].copy_from_slice(&mov.to_le_bytes());
            page.0[8 * i + 4..8 * i + 8].copy_from_slice(&svc.to_le_bytes());
        }
    };
    fill(&mut page0, N0, 100);
    fill(&mut page1, N1, 200);
    fill(&mut page2, N2, 300);

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            src0.start,
            NonNull::from(page0.as_mut()).cast(),
            4096,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            src1.start,
            NonNull::from(page1.as_mut()).cast(),
            4096,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            src2.start,
            NonNull::from(page2.as_mut()).cast(),
            4096,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }
    let mut cpu = unsafe { Cpu::new(&mmu) };
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let mut dbt = Dbt::attach(&space, 0).unwrap();

    let run_block = |dbt: &mut Dbt, cpu: &mut Cpu, pc: u64, expect: u64| {
        cpu.state_mut().pc = pc;
        assert_eq!(dbt.run(cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], expect);
    };

    for i in 0..N0 {
        run_block(
            &mut dbt,
            &mut cpu,
            src0.start + 8 * i as u64,
            (100 + i) as u64,
        );
    }
    for i in 0..N1 {
        run_block(
            &mut dbt,
            &mut cpu,
            src1.start + 8 * i as u64,
            (200 + i) as u64,
        );
    }
    for i in 0..(N2 - 1) {
        run_block(
            &mut dbt,
            &mut cpu,
            src2.start + 8 * i as u64,
            (300 + i) as u64,
        );
    }
    assert_eq!(space.block_count(), N0 + N1 + N2 - 1);

    // Trigger a real capacity flush (NEED_FLUSH without DBT_FLUSH_WANTED) by exhausting cache_words
    // and translating the final block of page2.
    unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
    run_block(
        &mut dbt,
        &mut cpu,
        src2.start + 8 * (N2 - 1) as u64,
        (300 + N2 - 1) as u64,
    );
    assert_eq!(dbt.stats().flushes, 1);

    // Re-execute some pre-flush blocks so they are live again; deduplication must keep counts exact.
    for i in 0..3 {
        run_block(
            &mut dbt,
            &mut cpu,
            src0.start + 8 * i as u64,
            (100 + i) as u64,
        );
    }
    assert_eq!(space.block_count(), N0 + N1 + N2);
    assert_eq!(
        space.source_block_counts(&[src0, src1, src2]),
        vec![N0, N1, N2]
    );
    assert!(space.has_source_blocks(&src1));

    // Both streaming export (base=None) and merge export (base=Some) must include flushed blocks.
    let img_all = space
        .export_source(&src_all, None, N0 + N1 + N2, 0)
        .expect("streaming export must include capacity-flushed blocks");
    assert_eq!(img_all.entry_count(), N0 + N1 + N2);

    let img0_only = space.export_source(&src0, None, N0, 0).unwrap();
    assert_eq!(img0_only.entry_count(), N0);
    let img_all_merged = space
        .export_source(&src_all, Some(&img_all), N0 + N1 + N2, 0)
        .unwrap();
    assert_eq!(img_all_merged.entry_count(), N0 + N1 + N2);

    // Invalidating page1 must drop page1's flushed blocks while preserving page0 and page2.
    dbt.invalidate(&cpu, src1.start, 4096);
    assert_eq!(
        space.source_block_counts(&[src0, src1, src2]),
        vec![N0, 0, N2]
    );
    assert!(!space.has_source_blocks(&src1));

    // retire_outside must drop flushed blocks outside retained sources.
    space.retire_outside(&[src0]);
    assert_eq!(
        space.source_block_counts(&[src0, src1, src2]),
        vec![N0, 0, 0]
    );
    assert_eq!(space.block_count(), N0);

    // Explicit flush (DBT_FLUSH_WANTED) must discard all flushed history.
    dbt.flush();
    run_block(&mut dbt, &mut cpu, src2.start, 300);
    assert_eq!(
        space.source_block_counts(&[src0, src1, src2]),
        vec![0, 0, 1]
    );
    assert_eq!(space.block_count(), 1);
}

#[test]
fn from_disk_tracking_and_dedup_import_separate_new_blocks_across_capacity_flush() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
    }

    const BASE: u64 = 0x72_0000;
    const NA: usize = 12;
    const NB: usize = 9;
    const NC: usize = 5;
    let src = DbtSource {
        start: BASE,
        len: 4096,
        id: [72, 1, 0, 1, 4096],
    };
    let mut page = Box::new(Page([0; 4096]));
    for i in 0..(NA + NB + NC) {
        let mov = 0xd280_0000 | (((500 + i) as u32) << 5);
        let svc = 0xd400_0001u32;
        page.0[8 * i..8 * i + 4].copy_from_slice(&mov.to_le_bytes());
        page.0[8 * i + 4..8 * i + 8].copy_from_slice(&svc.to_le_bytes());
    }
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            src.start,
            NonNull::from(page.as_mut()).cast(),
            4096,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }
    let run_range = |dbt: &mut Dbt, cpu: &mut Cpu, range: std::ops::Range<usize>| {
        for i in range {
            cpu.state_mut().pc = src.start + 8 * i as u64;
            assert_eq!(dbt.run(cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], (500 + i) as u64);
        }
    };

    // Process 1 translates [0..NA) and exports img_a.
    let img_a = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..NA);
        let (tot, new) = space.source_persist_counts(&[src]);
        assert_eq!((tot, new), (vec![NA], vec![NA]));
        space.export_source(&src, None, NA, 0).unwrap()
    };

    // Fresh arena: import img_a (marks templates from_disk = true).
    trim_dbt_pool();
    assert_eq!(import_dbt_templates(&img_a, &src, DbtRegs::Default), Ok(NA));

    // Process 2 executes [0..NA) (from disk) + [NA..NA+NB) (new), then hits a capacity flush,
    // re-executes part of [0..NA) and executes [NA+NB..NA+NB+NC) (new).
    let delta = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..(NA + NB));
        assert_eq!(
            space.source_persist_counts(&[src]),
            (vec![NA + NB], vec![NB])
        );
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_range(&mut dbt, &mut cpu, (NA + NB)..(NA + NB + NC));
        run_range(&mut dbt, &mut cpu, 0..4);
        assert_eq!(
            space.source_persist_counts(&[src]),
            (vec![NA + NB + NC], vec![NB + NC])
        );
        space.export_new_source(&src, 1, 0).unwrap()
    };
    assert_eq!(delta.entry_count(), NB + NC);

    // Merging base + delta covers all NA + NB + NC blocks.
    let merged = img_a.merge(&delta, &src, DbtRegs::Default).unwrap();
    assert_eq!(merged.entry_count(), NA + NB + NC);

    // Re-importing merged into the already-populated arena deduplicates in place without
    // resetting the arena and marks all NA + NB + NC templates from_disk = true.
    let gen_before = appine_engine::dbt_template_generation();
    assert_eq!(
        import_dbt_templates(&merged, &src, DbtRegs::Default),
        Ok(NA + NB + NC)
    );
    assert_eq!(appine_engine::dbt_template_generation(), gen_before);

    let space3 = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let mut dbt3 = Dbt::attach(&space3, 0).unwrap();
    let mut cpu3 = unsafe { Cpu::new(&mmu) };
    run_range(&mut dbt3, &mut cpu3, 0..(NA + NB + NC));
    assert_eq!(
        space3.source_persist_counts(&[src]),
        (vec![NA + NB + NC], vec![0])
    );
}

#[test]
fn mapped_templates_fetch_export_replace_stale_gen_and_trim() {
    use appine_engine::{MappedTemplateError, MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
    }

    // Use >64 KiB of serialized `.dbt` records (~700 blocks across 3 pages) so the single-pass
    // 64 KiB chunked xxh64_advance path is exercised on both valid and corrupted images.
    const BASE: u64 = 0x74_0000;
    const NA: usize = 700;
    const NB: usize = 20;
    const TOTAL: usize = NA + NB;
    let src = DbtSource {
        start: BASE,
        len: 12288,
        id: [74, 1, 0, 1, 12288],
    };
    let mut pages = Box::new([Page([0; 4096]), Page([0; 4096]), Page([0; 4096])]);
    for i in 0..TOTAL {
        let mov = 0xd280_0000 | (((100 + i) as u32) << 5);
        let svc = 0xd400_0001u32;
        let off = 8 * i;
        let page = &mut pages[off / 4096].0;
        let in_page = off % 4096;
        page[in_page..in_page + 4].copy_from_slice(&mov.to_le_bytes());
        page[in_page + 4..in_page + 8].copy_from_slice(&svc.to_le_bytes());
    }
    let mut mmu = Mmu::new();
    for (idx, page) in pages.iter_mut().enumerate() {
        unsafe {
            mmu.map(
                src.start + (idx as u64) * 4096,
                NonNull::from(page).cast(),
                4096,
                prot::READ | prot::EXEC,
            )
            .unwrap();
        }
    }
    let run_range = |dbt: &mut Dbt, cpu: &mut Cpu, range: std::ops::Range<usize>| {
        for i in range {
            cpu.state_mut().pc = src.start + 8 * i as u64;
            assert_eq!(dbt.run(cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], (100 + i) as u64);
        }
    };

    let tmp_dir = std::env::temp_dir().join(format!("appine-mapped-tmpl-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let write_and_map = |name: &str, bytes: &[u8]| -> DbtCacheImage {
        let path = tmp_dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), bytes.len()) }.unwrap()
    };

    // Build img_a (> 64 KiB) from [0..NA).
    let img_a = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..NA);
        space.export_source(&src, None, NA, 0).unwrap()
    };
    assert!(
        img_a.as_bytes().len() > 65536,
        "expected >64 KiB image to exercise chunked streaming XXH64, got {}",
        img_a.as_bytes().len()
    );

    // 1. Fresh template store: import mapped img_a zero-copy and verify fetch, from_disk, and
    //    export (both live blocks and capacity-flushed blocks) work with an empty anonymous arena.
    trim_dbt_pool();
    let gen0 = appine_engine::dbt_template_generation();
    let mapped_a = write_and_map("a.dbt", img_a.as_bytes());
    let imported = import_dbt_mapped_templates(mapped_a, &src, DbtRegs::Default, Some(gen0));
    assert_eq!(
        imported.ok(),
        Some(MappedTemplateImport::Loaded {
            entries: NA,
            generation: gen0,
        })
    );
    assert_eq!(appine_engine::dbt_template_generation(), gen0);

    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..NA);
        assert_eq!(dbt.stats().blocks_shared, NA as u64);
        assert_eq!(space.source_persist_counts(&[src]), (vec![NA], vec![0]));

        // Export directly from mapped templates (anonymous arena is still empty!).
        let reexported = space.export_source(&src, None, NA, 0).unwrap();
        assert_eq!(reexported.entry_count(), NA);

        // Also verify capacity-flushed lookup finds mapped templates by hash.
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        let reexported_flushed = space.export_source(&src, None, NA, 0).unwrap();
        assert_eq!(reexported_flushed.entry_count(), NA);
    }

    // 2. Translate [NA..TOTAL) live (creating from_disk=false entries in anonymous arena), merge,
    //    then replace the mapped image in place without bumping generation. Subsequent runs must
    //    hit the mapped image first and report from_disk=true (0 new blocks).
    let delta = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, NA..TOTAL);
        assert_eq!(space.source_persist_counts(&[src]), (vec![NB], vec![NB]));
        space.export_new_source(&src, 1, 0).unwrap()
    };
    let merged = img_a.merge(&delta, &src, DbtRegs::Default).unwrap();
    assert_eq!(merged.entry_count(), TOTAL);
    let mapped_ab = write_and_map("ab.dbt", merged.as_bytes());
    let replaced = import_dbt_mapped_templates(mapped_ab, &src, DbtRegs::Default, Some(gen0));
    assert_eq!(
        replaced.ok(),
        Some(MappedTemplateImport::Loaded {
            entries: TOTAL,
            generation: gen0,
        })
    );
    assert_eq!(appine_engine::dbt_template_generation(), gen0);
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..TOTAL);
        assert_eq!(dbt.stats().blocks_shared, TOTAL as u64);
        assert_eq!(space.source_persist_counts(&[src]), (vec![TOTAL], vec![0]));
    }

    // 3. Stale-generation abort: trim bumps generation, so importing with expected_gen == Some(gen0)
    //    must return StaleGeneration and leave the mapped store empty.
    trim_dbt_pool();
    let gen1 = appine_engine::dbt_template_generation();
    assert!(gen1 > gen0);
    let mapped_stale = write_and_map("stale.dbt", img_a.as_bytes());
    assert_eq!(
        import_dbt_mapped_templates(mapped_stale, &src, DbtRegs::Default, Some(gen0)).ok(),
        Some(MappedTemplateImport::StaleGeneration)
    );
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..4);
        assert_eq!(dbt.stats().blocks_shared, 0);
    }

    // 4. Bit flip past the 64 KiB chunk boundary must fail single-pass streaming XXH64 and
    //    return Err(Invalid(raw)) with the original bytes intact.
    trim_dbt_pool();
    let mut corrupt = img_a.as_bytes().to_vec();
    let flip_idx = corrupt.len() - 1;
    corrupt[flip_idx] ^= 0x01;
    let mapped_bad = write_and_map("bad.dbt", &corrupt);
    match import_dbt_mapped_templates(mapped_bad, &src, DbtRegs::Default, None) {
        Err(MappedTemplateError::Invalid(raw)) => assert_eq!(raw.as_bytes(), corrupt.as_slice()),
        Ok(other) => panic!("expected Invalid, got Ok({other:?})"),
        Err(MappedTemplateError::OutOfMemory) => panic!("unexpected OutOfMemory"),
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn immutable_mapped_direct_staging_batching_revocation_and_multithreaded_races() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();

    const BASE: u64 = 0x70_0000;
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [0x91, 0x92, 0x93, 0x94, 0x95],
    };

    // Layout on BASE (1 page):
    //   +0x00 b0: cbz x1, cold_err (+0x80); b b1 (+0x08)   (conditional; same-page fallthrough +0x08)
    //   +0x08 b1: add x0, x0, #1; b b2 (+0x14)
    //   +0x14 b2: add x0, x0, #2; b b3 (+0x20)
    //   +0x20 b3: add x0, x0, #4; b b4 (+0x2c)
    //   +0x2c b4: add x0, x0, #8; b b5 (+0x38)
    //   +0x38 b5: add x0, x0, #16; svc #0
    //   +0x80 cold_err: movz x0, #999; svc #0
    //   +0xc0 loop_head: cbz x2, loop_done (+0xe0); add x0, x0, #1; b loop_body (+0xd0)
    //   +0xd0 loop_body: subs x2, x2, #1; b loop_head (+0xc0)
    //   +0xe0 loop_done: svc #0
    let add_x0 = |imm: u32| -> u32 { 0x9100_0000 | (imm << 10) };
    let cbz_x1 = |from: u64, to: u64| -> u32 {
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x7_ffff;
        0xb400_0001 | (off << 5)
    };
    let cbz_x2 = |from: u64, to: u64| -> u32 {
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x7_ffff;
        0xb400_0002 | (off << 5)
    };
    let subs_x2_1: u32 = 0xf100_0442; // subs x2, x2, #1

    let build_page = |b5_imm: u32| -> Box<Page> {
        let mut page = Box::new(Page([0; 4096]));
        let mut put = |off: usize, insns: &[u32]| {
            for (i, w) in insns.iter().enumerate() {
                page.0[off + 4 * i..off + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
            }
        };
        put(
            0x00,
            &[cbz_x1(BASE, BASE + 0x80), b(BASE + 0x04, BASE + 0x08)],
        );
        put(0x08, &[add_x0(1), b(BASE + 0x0c, BASE + 0x14)]);
        put(0x14, &[add_x0(2), b(BASE + 0x18, BASE + 0x20)]);
        put(0x20, &[add_x0(4), b(BASE + 0x24, BASE + 0x2c)]);
        put(0x2c, &[add_x0(8), b(BASE + 0x30, BASE + 0x38)]);
        put(0x38, &[add_x0(b5_imm), SVC]);
        put(0x80, &[movz_x0(999), SVC]);
        put(
            0xc0,
            &[
                cbz_x2(BASE + 0xc0, BASE + 0xe0),
                add_x0(1),
                b(BASE + 0xc8, BASE + 0xd0),
            ],
        );
        put(0xd0, &[subs_x2_1, b(BASE + 0xd4, BASE + 0xc0)]);
        put(0xe0, &[SVC]);
        page
    };

    let mut page = build_page(16);
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    // Seed all 10 blocks (6 chain + 1 cold_err + 3 loop) into a `.dbt` image.
    trim_dbt_pool();
    let img = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        // Run chain fallthrough path (6 blocks).
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 31);
        // Run cold_err path (1 block).
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[1] = 0;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 999);
        // Run 2-block loop (3 blocks: head + body + done).
        cpu.state_mut().pc = BASE + 0xc0;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 3;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 3);
        let n = space.source_block_count(&src);
        assert_eq!(n, 10);
        space.export_source(&src, None, n, 0).unwrap()
    };

    let tmp_dir = std::env::temp_dir().join(format!("appine-w11-direct-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join("chain.dbt");
    std::fs::write(&path, img.as_bytes()).unwrap();
    let map_img = || -> DbtCacheImage {
        let file = std::fs::File::open(&path).unwrap();
        unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), img.as_bytes().len()) }.unwrap()
    };

    trim_dbt_pool();
    assert!(matches!(
        import_dbt_mapped_templates(map_img(), &src, DbtRegs::Default, None),
        Ok(MappedTemplateImport::Loaded { entries: 10, .. })
    ));

    // 1. Direct staging + batching: b0 -> b1..b5 materializes in one batch with 0 chain exits,
    //    never speculatively materializes cold_err, and marks all 6 blocks from_disk=true.
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 31);
        assert_eq!(
            dbt.stats().exits_chain,
            0,
            "entire fallthrough+uncond chain must materialize and link in one batch"
        );
        assert_eq!(
            space.source_persist_counts(&[src]),
            (vec![6], vec![0]),
            "cold taken branch must not be speculatively materialized, and all 6 must be from_disk"
        );

        // 2. Intra-batch hot-loop trace promotion still triggers on mapped direct-staged loops.
        cpu.state_mut().pc = BASE + 0xc0;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert!(
            dbt.stats().traces >= 1,
            "loop materialized in a batch must still promote to a hot trace"
        );
    }

    // 3. Revocation via invalidate() (`ic ivau`) taints overlapping immutable sources so modified
    //    guest code is detected rather than running stale mapped templates.
    {
        let mut mut_page = build_page(100);
        let mut mut_mmu = Mmu::new();
        unsafe {
            mut_mmu
                .map(
                    BASE,
                    NonNull::from(&mut *mut_page).cast(),
                    PAGE_SIZE,
                    prot::READ | prot::EXEC,
                )
                .unwrap();
        }
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mut_mmu) };
        dbt.invalidate(&cpu, BASE, PAGE_SIZE);
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(
            cpu.state().x[0],
            115,
            "invalidate() must revoke immutable trust and pick up mutated b5 (+100)"
        );
    }

    // 4. Revocation via set_immutable_sources(&[]) immediately restores memcmp verification.
    {
        let mut mut_page = build_page(100);
        let mut mut_mmu = Mmu::new();
        unsafe {
            mut_mmu
                .map(
                    BASE,
                    NonNull::from(&mut *mut_page).cast(),
                    PAGE_SIZE,
                    prot::READ | prot::EXEC,
                )
                .unwrap();
        }
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        space.set_immutable_sources(&[]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mut_mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 115);
    }

    // 5. Unmapped page fault stays precise even when immutable source + mapped template exist.
    {
        let empty_mmu = Mmu::new();
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&empty_mmu) };
        cpu.state_mut().pc = BASE;
        assert!(matches!(dbt.run(&mut cpu), Exit::Fault { addr: BASE, .. }));
    }

    // 6. Multithreaded (!alone) concurrent direct staging + flush races stay sound.
    {
        let space = Arc::new(DbtSpace::new(0, DbtRegs::Default).unwrap());
        space.set_immutable_sources(&[src]);
        let page_ptr = NonNull::from(&mut *page).cast::<u8>().as_ptr() as usize;
        let barrier = Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|s| {
            for tid in 0..4usize {
                let space = Arc::clone(&space);
                let barrier = Arc::clone(&barrier);
                s.spawn(move || {
                    let mut local_mmu = Mmu::new();
                    unsafe {
                        local_mmu
                            .map(
                                BASE,
                                NonNull::new(page_ptr as *mut u8).unwrap(),
                                PAGE_SIZE,
                                prot::READ | prot::EXEC,
                            )
                            .unwrap();
                    }
                    let mut dbt = Dbt::attach(&space, 0).unwrap();
                    let mut cpu = unsafe { Cpu::new(&local_mmu) };
                    barrier.wait();
                    for iter in 0..64 {
                        if tid == 0 && iter % 16 == 8 {
                            dbt.flush();
                        }
                        cpu.state_mut().pc = BASE;
                        cpu.state_mut().x[0] = 0;
                        cpu.state_mut().x[1] = 1;
                        loop {
                            match dbt.run(&mut cpu) {
                                Exit::Kick => continue,
                                Exit::Svc { imm: 0 } => break,
                                other => panic!("unexpected exit: {other:?}"),
                            }
                        }
                        assert_eq!(cpu.state().x[0], 31);
                    }
                });
            }
        });
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn reserve_table_presizes_and_runs_blocks() {
    if !Dbt::is_supported() {
        return;
    }
    const BASE: u64 = 0x72_0000;
    let mut page = Box::new(Page([0; 4096]));
    for i in 0..16usize {
        let mov = movz_x0(100 + i as u16);
        page.0[8 * i..8 * i + 4].copy_from_slice(&mov.to_le_bytes());
        page.0[8 * i + 4..8 * i + 8].copy_from_slice(&SVC.to_le_bytes());
    }
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    // Below TABLE_MIN_BITS threshold: no-op.
    space.reserve_table(0);
    space.reserve_table(16);
    // Grow to a larger capacity and verify idempotence + upper clamp.
    space.reserve_table(32_768);
    space.reserve_table(16_384);
    space.reserve_table(usize::MAX);

    let mut dbt = Dbt::attach(&space, 0).unwrap();
    let mut cpu = unsafe { Cpu::new(&mmu) };
    for i in 0..16usize {
        cpu.state_mut().pc = BASE + 8 * i as u64;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 100 + i as u64);
    }
    assert_eq!(space.block_count(), 16);
}

#[test]
fn table_bloom_elf_reserve_park_revive_and_lockfree_templates() {
    use std::sync::{Arc, Barrier};

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const BASE: u64 = 0x2400_0000;
    let mut page0 = Box::new(Page([0; 4096]));
    let mut page1 = Box::new(Page([0; 4096]));
    // 64 tiny blocks per page: movz x0, #val; svc #0
    for i in 0..64usize {
        write_page_words(&mut page0, 8 * i, &[movz_x0(200 + i as u16), SVC]);
        write_page_words(&mut page1, 8 * i, &[movz_x0(500 + i as u16), SVC]);
    }

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page0).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            BASE + PAGE_SIZE,
            NonNull::from(&mut *page1).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    // 1. Registering a large (> 16 MiB) immutable ELF text source pre-sizes d->table and activates
    //    d->table_bloom from block #1.
    let large_src = DbtSource {
        start: BASE,
        len: 32 << 20,
        id: [77, 88, 0, 9999, 32 << 20],
    };
    const KEY: u64 = 0x5a01;
    {
        let space = DbtSpace::new(KEY, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[large_src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        for i in 0..64usize {
            cpu.state_mut().pc = BASE + 8 * i as u64;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], 200 + i as u64);
        }
        assert_eq!(space.block_count(), 64);

        // Flush clears table_bloom; re-running blocks must re-insert and hit cleanly.
        dbt.flush();
        for i in 0..64usize {
            cpu.state_mut().pc = BASE + 8 * i as u64;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], 200 + i as u64);
        }
        // Mark source parkable and return space to pool for stale reuse + park/revive check.
        space.set_sources(&[DbtSource {
            start: BASE,
            len: PAGE_SIZE,
            id: [77, 88, 0, 9999, PAGE_SIZE],
        }]);
    }

    // 2. Reuse pooled space with BASE initially unmapped (parks page0 blocks), then map BASE and
    //    revive them through table_relink + d->table_bloom.
    {
        let mut mmu2 = Mmu::new();
        unsafe {
            mmu2.map(
                BASE + PAGE_SIZE,
                NonNull::from(&mut *page1).cast(),
                PAGE_SIZE,
                prot::READ | prot::EXEC,
            )
            .unwrap();
        }
        let space = DbtSpace::new(KEY, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu2) };
        cpu.state_mut().pc = BASE + PAGE_SIZE;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 500);

        unsafe {
            mmu2.map(
                BASE,
                NonNull::from(&mut *page0).cast(),
                PAGE_SIZE,
                prot::READ | prot::EXEC,
            )
            .unwrap();
        }
        for i in 0..64usize {
            cpu.state_mut().pc = BASE + 8 * i as u64;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], 200 + i as u64);
        }
    }

    // 3. Multi-threaded lock-free template_alloc + 16-bit bucket_tags store/fetch stress test.
    trim_dbt_pool();
    let mmu_addr = (&mmu as *const Mmu) as usize;
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mmu_ref = unsafe { &*(mmu_addr as *const Mmu) };
            let mut cpu = unsafe { Cpu::new(mmu_ref) };
            bar.wait();
            for round in 0..2usize {
                for i in 0..64usize {
                    let idx = (i + tid * 13 + round * 7) & 63;
                    let base = if (tid + round) & 1 == 0 {
                        BASE
                    } else {
                        BASE + PAGE_SIZE
                    };
                    let want = if (tid + round) & 1 == 0 { 200 } else { 500 } + idx as u64;
                    cpu.state_mut().pc = base + 8 * idx as u64;
                    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
                    assert_eq!(cpu.state().x[0], want);
                }
            }
            dbt.stats()
        }));
    }
    let mut total_shared = 0u64;
    for h in handles {
        total_shared += h.join().unwrap().blocks_shared;
    }
    assert!(
        total_shared > 0,
        "concurrent threads should share templates through bucket_tags"
    );
    trim_dbt_pool();
}

#[test]
fn mapped_trace_hints_filter_cold_loops_and_keep_hinted_traces() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();

    const BASE: u64 = 0x74_0000;
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [0xa1, 0xa2, 0xa3, 0xa4, 0xa5],
    };

    let add_x0_1: u32 = 0x9100_0400; // add x0, x0, #1
    let subs_x2_1: u32 = 0xf100_0442; // subs x2, x2, #1
    let cbz_x2 = |from: u64, to: u64| -> u32 {
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x7_ffff;
        0xb400_0002 | (off << 5)
    };

    // Two disjoint 2-block loops on BASE:
    //   loop_hot  at +0x000 -> +0x040 -> +0x000, exit +0x080
    //   loop_cold at +0x400 -> +0x440 -> +0x400, exit +0x480
    let mut page = Box::new(Page([0; 4096]));
    let mut put = |off: usize, insns: &[u32]| {
        for (i, w) in insns.iter().enumerate() {
            page.0[off + 4 * i..off + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
    };
    put(
        0x000,
        &[
            cbz_x2(BASE, BASE + 0x080),
            add_x0_1,
            b(BASE + 0x008, BASE + 0x040),
        ],
    );
    put(0x040, &[subs_x2_1, b(BASE + 0x044, BASE)]);
    put(0x080, &[SVC]);

    put(
        0x400,
        &[
            cbz_x2(BASE + 0x400, BASE + 0x480),
            add_x0_1,
            b(BASE + 0x408, BASE + 0x440),
        ],
    );
    put(0x440, &[subs_x2_1, b(BASE + 0x444, BASE + 0x400)]);
    put(0x480, &[SVC]);

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    // Seed `.dbt`: loop_hot promotes to a trace (RECORD_FLAG_TRACE_HEAD); loop_cold stays plain.
    trim_dbt_pool();
    let img = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert!(dbt.stats().traces >= 1, "loop_hot must compile a trace");

        cpu.state_mut().pc = BASE + 0x400;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 3;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 3);
        let n = space.source_block_count(&src);
        assert_eq!(n, 6);
        space.export_source(&src, None, n, 0).unwrap()
    };

    let tmp_dir = std::env::temp_dir().join(format!("appine-w5a-hints-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join("hints.dbt");
    std::fs::write(&path, img.as_bytes()).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let mapped =
        unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), img.as_bytes().len()) }
            .unwrap();

    trim_dbt_pool();
    assert!(matches!(
        import_dbt_mapped_templates(mapped, &src, DbtRegs::Default, None),
        Ok(MappedTemplateImport::Loaded { entries: 6, .. })
    ));

    // 1. Alone mode with untainted immutable source: loop_cold skips trampoline creation even at
    //    5,000 iterations, while hinted loop_hot still compiles a trace.
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };

        cpu.state_mut().pc = BASE + 0x400;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert_eq!(
            dbt.stats().traces,
            0,
            "unhinted loop_cold must skip profiling inside a hinted mapped image"
        );

        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert!(
            dbt.stats().traces >= 1,
            "hinted loop_hot must still promote to a trace"
        );
    }

    // 2. Multithreaded (!alone) mode exercises lock-free dbt_mapped_trace_hint_allows() in
    //    dbt_trace_maybe_trampoline() as well as staging.
    {
        let space = Arc::new(DbtSpace::new(0, DbtRegs::Default).unwrap());
        space.set_immutable_sources(&[src]);
        let _peer = Dbt::attach(&space, 0).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };

        cpu.state_mut().pc = BASE + 0x400;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert_eq!(
            dbt.stats().traces,
            0,
            "unhinted loop_cold must skip profiling in !alone mode too"
        );

        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert!(
            dbt.stats().traces >= 1,
            "hinted loop_hot must promote to a trace in !alone mode"
        );

        // Revoking immutable trust fails open: loop_cold is now profiled normally.
        space.set_immutable_sources(&[]);
        dbt.flush();
        let traces_before = dbt.stats().traces;
        cpu.state_mut().pc = BASE + 0x400;
        cpu.state_mut().x[0] = 0;
        cpu.state_mut().x[2] = 5_000;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 5_000);
        assert!(
            dbt.stats().traces > traces_before,
            "revoking immutable source must re-enable profiling for unhinted loops"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn flushed_page_index_invalidation_cross_page_revival_and_shared_filters() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
    }

    const NOP: u32 = 0xd503_201f;
    let put_word = |page: &mut Page, off: usize, w: u32| {
        page.0[off..off + 4].copy_from_slice(&w.to_le_bytes());
    };
    let fill_svcs = |page: &mut Page, n: usize, base_val: u16| {
        for i in 0..n {
            put_word(page, 8 * i, movz_x0(base_val + i as u16));
            put_word(page, 8 * i + 4, SVC);
        }
    };
    let make_src = |start: u64, len: u64, tag: u64, idx: u64| DbtSource {
        start,
        len,
        id: [tag, idx, 0, 1, len],
    };
    let map_exec = |mmu: &mut Mmu, addr: u64, page: &mut Page| unsafe {
        mmu.map(
            addr,
            NonNull::from(page).cast(),
            4096,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    };
    let run_svc = |dbt: &mut Dbt, cpu: &mut Cpu, pc: u64, expect: u64| {
        cpu.state_mut().pc = pc;
        assert_eq!(dbt.run(cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], expect);
    };

    // Part 1: Cross-page flushed block invalidation via page 1 only, plus revival where a
    // previously single-page block grows across a 4 KiB page boundary on the second flush.
    {
        const BASE: u64 = 0x90_0000;
        let src0 = make_src(BASE, 4096, 90, 1);
        let src1 = make_src(BASE + 4096, 4096, 90, 2);
        let src_both = make_src(BASE, 2 * 4096, 90, 3);

        let mut page0 = Box::new(Page([0; 4096]));
        let mut page1 = Box::new(Page([0; 4096]));
        put_word(&mut page0, 0, movz_x0(11));
        put_word(&mut page0, 4, SVC);
        put_word(&mut page0, 64, movz_x0(44));
        put_word(&mut page0, 68, SVC);
        put_word(&mut page0, 128, movz_x0(55));
        put_word(&mut page0, 132, SVC);
        // Block at page0 + 4088 starts as 2 insns on page0; overwritten below to cross into page1.
        put_word(&mut page0, 4088, movz_x0(22));
        put_word(&mut page0, 4092, SVC);
        put_word(&mut page1, 0, SVC);
        put_word(&mut page1, 64, movz_x0(33));
        put_word(&mut page1, 68, SVC);

        let mut mmu = Mmu::new();
        map_exec(&mut mmu, src0.start, page0.as_mut());
        map_exec(&mut mmu, src1.start, page1.as_mut());
        let mut cpu = unsafe { Cpu::new(&mmu) };
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();

        run_svc(&mut dbt, &mut cpu, BASE, 11);
        run_svc(&mut dbt, &mut cpu, BASE + 4088, 22);
        run_svc(&mut dbt, &mut cpu, BASE + 4096 + 64, 33);

        // Capacity flush #1: all blocks are single-page (flushed_has_cross_page == false).
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_svc(&mut dbt, &mut cpu, BASE + 64, 44);
        assert_eq!(dbt.stats().flushes, 1);
        assert_eq!(space.source_block_counts(&[src0, src1]), vec![3, 1]);

        // Invalidate page0: flushed blocks (BASE, BASE+4088) drop; live unchanged BASE+64 stays.
        // Then grow BASE+4088 across the 4 KiB boundary into page1 (3 insns).
        dbt.invalidate(&cpu, src0.start, 4096);
        assert_eq!(space.source_block_counts(&[src0, src1]), vec![1, 1]);
        put_word(&mut page0, 4092, NOP);
        run_svc(&mut dbt, &mut cpu, BASE, 11);
        run_svc(&mut dbt, &mut cpu, BASE + 4088, 22);

        // Capacity flush #2 revives BASE+4088 with bl == page1 > bf, setting flushed_has_cross_page.
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_svc(&mut dbt, &mut cpu, BASE + 128, 55);
        assert_eq!(dbt.stats().flushes, 2);
        assert_eq!(space.source_block_counts(&[src0, src1]), vec![3, 1]);
        assert_eq!(space.source_block_counts(&[src_both]), vec![5]);
        assert!(space.has_source_blocks(&src1));

        // Invalidating ONLY page1 must drop both BASE+4096+64 AND the cross-page flushed block
        // starting at BASE+4088, while keeping single-page blocks on page0 intact.
        dbt.invalidate(&cpu, src1.start, 4096);
        assert_eq!(space.source_block_counts(&[src0, src1]), vec![3, 0]);
        assert_eq!(space.source_block_counts(&[src_both]), vec![3]);
        assert!(!space.has_source_blocks(&src1));
        assert!(space.has_source_blocks(&src0));
    }

    // Part 2: CodeGroup `flushed_shared` fast path, disjoint private JIT invalidations (small and
    // >= INVALIDATE_MAX_PAGES) between min/max flushed pages, `unshare`, and large overlapping
    // invalidations.
    {
        const LOW: u64 = 0xA0_0000;
        const JIT: u64 = 0xB0_0000; // 256+ pages gap between LOW and HIGH
        const MID: u64 = 0xC8_0000;
        const HIGH: u64 = 0xD0_0000;
        let src_low = make_src(LOW, 4096, 91, 1);
        let src_mid = make_src(MID, 4096, 91, 2);
        let src_high = make_src(HIGH, 4096, 91, 3);
        let src_jit = make_src(JIT, 4096, 91, 4);

        let mut p_low = Box::new(Page([0; 4096]));
        let mut p_jit = Box::new(Page([0; 4096]));
        let mut p_mid = Box::new(Page([0; 4096]));
        let mut p_high = Box::new(Page([0; 4096]));
        fill_svcs(&mut p_low, 6, 10);
        fill_svcs(&mut p_jit, 4, 50);
        fill_svcs(&mut p_mid, 5, 100);
        fill_svcs(&mut p_high, 4, 200);

        let mut mmu = Mmu::new();
        map_exec(&mut mmu, LOW, p_low.as_mut());
        map_exec(&mut mmu, JIT, p_jit.as_mut());
        map_exec(&mut mmu, MID, p_mid.as_mut());
        map_exec(&mut mmu, HIGH, p_high.as_mut());
        let mut cpu = unsafe { Cpu::new(&mmu) };
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let tag = space.new_tag().unwrap();
        space.share(&[src_low, src_mid, src_high]);
        let mut dbt = Dbt::attach(&space, tag).unwrap();

        for i in 0..5 {
            run_svc(&mut dbt, &mut cpu, LOW + 8 * i as u64, 10 + i as u64);
        }
        for i in 0..4 {
            run_svc(&mut dbt, &mut cpu, JIT + 8 * i as u64, 50 + i as u64);
        }
        for i in 0..5 {
            run_svc(&mut dbt, &mut cpu, MID + 8 * i as u64, 100 + i as u64);
        }
        for i in 0..4 {
            run_svc(&mut dbt, &mut cpu, HIGH + 8 * i as u64, 200 + i as u64);
        }

        // Capacity flush: only tag-0 shared blocks (LOW, MID, HIGH) are saved; private JIT blocks
        // are tag != 0, so flushed_shared stays bound to d->shared.
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_svc(&mut dbt, &mut cpu, LOW + 8 * 5, 15);
        assert_eq!(dbt.stats().flushes, 1);
        assert_eq!(
            space.source_block_counts(&[src_low, src_mid, src_high]),
            vec![6, 5, 4]
        );
        assert!(!space.has_source_blocks(&src_jit));
        assert!(space.has_source_blocks(&src_mid));

        // Disjoint small invalidations on JIT (strictly between flushed_min_page and
        // flushed_max_page) and a >= 256-page disjoint invalidation must preserve all shared
        // flushed blocks.
        for k in 0..64u64 {
            dbt.invalidate(&cpu, JIT + k * 4096, 4096);
        }
        dbt.invalidate(&cpu, JIT, 300 * 4096); // >= INVALIDATE_MAX_PAGES (256), disjoint from shared
        assert_eq!(
            space.source_block_counts(&[src_low, src_mid, src_high]),
            vec![6, 5, 4]
        );

        // `unshare` removes src_mid and rebinds flushed_shared to the shrunk shared_ranges.
        assert_eq!(
            space.unshare(&[src_low, src_high]),
            appine_engine::UnshareResult::Ok
        );
        assert_eq!(
            space.source_block_counts(&[src_low, src_mid, src_high]),
            vec![6, 0, 4]
        );
        assert!(!space.has_source_blocks(&src_mid));

        // Overlapping small invalidation on src_high must still invalidate src_high.
        dbt.invalidate(&cpu, HIGH, 4096);
        assert_eq!(
            space.source_block_counts(&[src_low, src_mid, src_high]),
            vec![6, 0, 0]
        );

        // Large overlapping invalidation (>= INVALIDATE_MAX_PAGES = 256 pages) covering src_low
        // drops all 5 flushed blocks on src_low (leaving only the live unchanged trigger at +40).
        dbt.invalidate(&cpu, LOW, 260 * 4096);
        assert_eq!(
            space.source_block_counts(&[src_low, src_mid, src_high]),
            vec![1, 0, 0]
        );
        put_word(&mut p_low, 40, movz_x0(99));
        dbt.invalidate(&cpu, LOW, 260 * 4096);
        assert_eq!(
            space.source_block_counts(&[src_low, src_mid, src_high]),
            vec![0, 0, 0]
        );
        assert!(!space.has_source_blocks(&src_low));
    }

    // Part 3: Ungrouped (`d->shared == NULL`) Bloom + page-bucket invalidation parity across many
    // pages with disjoint in-range probes and exact per-page hits.
    {
        const BASE: u64 = 0xE0_0000;
        const NPAGES: usize = 32;
        const PER_PAGE: usize = 64;
        let mut pages: Vec<Box<Page>> = (0..NPAGES).map(|_| Box::new(Page([0; 4096]))).collect();
        let mut mmu = Mmu::new();
        for (p, page) in pages.iter_mut().enumerate() {
            fill_svcs(page, PER_PAGE, (p * PER_PAGE) as u16);
            // Stride 2 leaves every odd page as an unpopulated hole inside [min_page, max_page].
            map_exec(&mut mmu, BASE + (p as u64) * 2 * 4096, page.as_mut());
        }
        let mut cpu = unsafe { Cpu::new(&mmu) };
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();

        for p in 0..NPAGES {
            let page_va = BASE + (p as u64) * 2 * 4096;
            let n = if p + 1 == NPAGES {
                PER_PAGE - 1
            } else {
                PER_PAGE
            };
            for i in 0..n {
                run_svc(
                    &mut dbt,
                    &mut cpu,
                    page_va + 8 * i as u64,
                    (p * PER_PAGE + i) as u64,
                );
            }
        }
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        let last_pc = BASE + ((NPAGES - 1) as u64) * 2 * 4096 + 8 * (PER_PAGE - 1) as u64;
        run_svc(&mut dbt, &mut cpu, last_pc, (NPAGES * PER_PAGE - 1) as u64);
        assert_eq!(dbt.stats().flushes, 1);
        assert_eq!(space.block_count(), NPAGES * PER_PAGE);

        // Invalidate every odd hole page 10 times: must drop zero flushed blocks.
        for _ in 0..10 {
            for p in 0..(NPAGES - 1) {
                dbt.invalidate(&cpu, BASE + (p as u64 * 2 + 1) * 4096, 4096);
            }
        }
        assert_eq!(space.block_count(), NPAGES * PER_PAGE);

        // Invalidate specific populated pages (single page + 3-page span covering 2 populated pages).
        let p3 = BASE + 3 * 2 * 4096;
        dbt.invalidate(&cpu, p3, 4096);
        assert_eq!(space.block_count(), (NPAGES - 1) * PER_PAGE);

        let p10 = BASE + 10 * 2 * 4096;
        dbt.invalidate(&cpu, p10, 3 * 4096); // covers p10, hole, p11
        assert_eq!(space.block_count(), (NPAGES - 3) * PER_PAGE);

        // Large-source (> 256 pages) and single-page has_source_blocks across flushed items.
        assert!(space.has_source_blocks(&make_src(BASE, 300 * 4096, 92, 1)));
        assert!(!space.has_source_blocks(&make_src(p3, 4096, 92, 2)));
        assert!(space.has_source_blocks(&make_src(BASE, 4096, 92, 3)));
    }

    trim_dbt_pool();
}

#[test]
fn rodata_folded_blocks_persist_across_disk_cache_and_validate_ro_sources() {
    use appine_engine::{MappedTemplateImport, UnshareResult, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn appine_dbt_disk_checksum_for_test(buf: *const u8, len: usize) -> u64;
    }
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();

    let adrp = |rd: u32, pc: u64, target: u64| -> u32 {
        let delta = ((target & !0xfff) as i64 - (pc & !0xfff) as i64) >> 12;
        let imm = (delta as u32) & 0x1f_ffff;
        0x9000_0000 | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5) | rd
    };

    let tmp_dir = std::env::temp_dir().join(format!("appine-ro-disk-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);

    // Layout A (libxul.so-style): separate offset-0 R segment at RO_VA, RX segment at TEXT_VA
    // with p_vaddr - p_offset = 0x10000 (16-page gap).
    const RO_VA: u64 = 0x6000_0000;
    const TEXT_VA: u64 = 0x6002_0000; // id[2] = 0x10000, gap = 0x10000 (16 pages)
    const RO_SRC: DbtSource = DbtSource {
        start: RO_VA,
        len: 2 * 4096,
        id: [0x7c, 0x10, 0, 0xabcd_ef01, 0x40000],
    };
    const TEXT_SRC: DbtSource = DbtSource {
        start: TEXT_VA,
        len: 4096,
        id: [0x7c, 0x10, 0x10000, 0xabcd_ef01, 0x40000],
    };
    // Layout B (ld-musl-style): self-contained R E segment (id[2] == 0, ro == text).
    const SELF_VA: u64 = 0x6100_0000;
    const SELF_SRC: DbtSource = DbtSource {
        start: SELF_VA,
        len: 4096,
        id: [0x7c, 0x20, 0, 0x1122_3344, 4096],
    };

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        trim_dbt_pool();
        let mut ro_p0 = Box::new(Page([0; 4096]));
        let mut ro_p1 = Box::new(Page([0; 4096]));
        let mut text_p = Box::new(Page([0; 4096]));
        let mut self_p = Box::new(Page([0; 4096]));

        ro_p1.0[0x40..0x50]
            .copy_from_slice(&0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10u128.to_le_bytes());
        let prog_a = [
            adrp(0, TEXT_VA, RO_VA + 4096),
            0x3dc0_1000, // ldr q0, [x0, #0x40] (reads from page 1 -> ro_req_pages = 2)
            SVC,
        ];
        for (i, w) in prog_a.iter().enumerate() {
            text_p.0[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        // Layout B: literal constant at SELF_VA + 0x100 inside the same R E page.
        self_p.0[0x100..0x108].copy_from_slice(&0xfedc_ba98_7654_3210u64.to_le_bytes());
        let prog_b = [
            adrp(0, SELF_VA, SELF_VA),
            0xf940_8001, // ldr x1, [x0, #0x100]
            SVC,
        ];
        for (i, w) in prog_b.iter().enumerate() {
            self_p.0[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }

        let mut mmu = Mmu::new();
        unsafe {
            mmu.map(
                RO_VA,
                NonNull::new(ro_p0.0.as_mut_ptr()).unwrap(),
                4096,
                prot::READ,
            )
            .unwrap();
            mmu.map(
                RO_VA + 4096,
                NonNull::new(ro_p1.0.as_mut_ptr()).unwrap(),
                4096,
                prot::READ,
            )
            .unwrap();
            mmu.map(
                TEXT_VA,
                NonNull::new(text_p.0.as_mut_ptr()).unwrap(),
                4096,
                prot::READ | prot::EXEC,
            )
            .unwrap();
            mmu.map(
                SELF_VA,
                NonNull::new(self_p.0.as_mut_ptr()).unwrap(),
                4096,
                prot::READ | prot::EXEC,
            )
            .unwrap();
        }
        let mut cpu = unsafe { Cpu::new(&mmu) };

        // 1. Produce folded blocks for both Layout A and Layout B and export `.dbt` images.
        let space = DbtSpace::new(0, regs).unwrap();
        space.set_immutable_sources(&[TEXT_SRC, SELF_SRC]);
        assert_eq!(space.set_ro_sources(&[RO_SRC, SELF_SRC]), UnshareResult::Ok);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(
            cpu.state().v[0],
            [0x090a_0b0c_0d0e_0f10, 0x0102_0304_0506_0708],
            "{regs:?} layout A"
        );

        cpu.state_mut().pc = SELF_VA;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0xfedc_ba98_7654_3210, "{regs:?} layout B");

        let img_a = space
            .export_source(&TEXT_SRC, None, 1, 0)
            .expect("export layout A");
        let img_b = space
            .export_source(&SELF_SRC, None, 1, 0)
            .expect("export layout B");
        let flags_a = u32::from_le_bytes(img_a.as_bytes()[20..24].try_into().unwrap());
        let flags_b = u32::from_le_bytes(img_b.as_bytes()[20..24].try_into().unwrap());
        // Layout A: gap=16 pages (<<23), req_pages=2. Layout B: HEADER_FLAG_RO_SELF (1<<31).
        assert_eq!(flags_a, (16u32 << 23) | 2, "{regs:?} layout A header flags");
        assert_eq!(flags_b, 1u32 << 31, "{regs:?} layout B header flags");

        // Merging img_a with itself preserves flags and validates.
        let merged_a = img_a
            .merge(&img_a, &TEXT_SRC, regs)
            .expect("merge layout A");
        assert_eq!(merged_a.as_bytes(), img_a.as_bytes());

        // Corrupted flags (e.g. zeroing flags on an image with RO_FOLDED records) must fail validate().
        let mut bad_bytes = img_a.as_bytes().to_vec();
        bad_bytes[20..24].copy_from_slice(&0u32.to_le_bytes());
        let sum = unsafe { appine_dbt_disk_checksum_for_test(bad_bytes.as_ptr(), bad_bytes.len()) };
        bad_bytes[152..160].copy_from_slice(&sum.to_le_bytes());
        let bad_img = unsafe { DbtCacheImage::from_trusted_storage(bad_bytes) };
        assert!(bad_img.validate(TEXT_SRC, regs).is_err());

        // 2. Fresh space WITHOUT ro_sources: prewarm must cleanly skip the RO_FOLDED record.
        drop(dbt);
        drop(space);
        trim_dbt_pool();
        let val_a = img_a.validate(TEXT_SRC, regs).ok().unwrap();
        let val_b = img_b.validate(SELF_SRC, regs).ok().unwrap();

        let no_ro_space = DbtSpace::new(0, regs).unwrap();
        assert_eq!(no_ro_space.prewarm_validated_source(&mmu, &val_a), Ok(0));
        assert_eq!(no_ro_space.prewarm_validated_source(&mmu, &val_b), Ok(0));

        // 3. Fresh space with TOO SHORT ro_sources (1 page instead of 2): must also skip Layout A.
        let short_ro = DbtSource {
            len: 4096,
            ..RO_SRC
        };
        let short_space = DbtSpace::new(0, regs).unwrap();
        assert_eq!(short_space.set_ro_sources(&[short_ro]), UnshareResult::Ok);
        assert_eq!(short_space.prewarm_validated_source(&mmu, &val_a), Ok(0));

        // 4. Fresh space WITH matching ro_sources: prewarm installs both Layout A & B directly.
        let warm_space = DbtSpace::new(0, regs).unwrap();
        assert_eq!(
            warm_space.set_ro_sources(&[RO_SRC, SELF_SRC]),
            UnshareResult::Ok
        );
        assert_eq!(warm_space.prewarm_validated_source(&mmu, &val_a), Ok(1));
        assert_eq!(warm_space.prewarm_validated_source(&mmu, &val_b), Ok(1));
        let mut warm_dbt = Dbt::attach(&warm_space, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(warm_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(
            warm_dbt.stats().blocks,
            0,
            "{regs:?}: prewarmed folded block ran directly"
        );
        assert_eq!(
            cpu.state().v[0],
            [0x090a_0b0c_0d0e_0f10, 0x0102_0304_0506_0708]
        );

        // Revoking RO_SRC on a prewarmed space surgically retires ONLY Layout A's folded block
        // while keeping Layout B's folded block intact (zero full flush!).
        assert_eq!(warm_space.set_ro_sources(&[SELF_SRC]), UnshareResult::Ok);
        assert_eq!(
            warm_space.block_count(),
            1,
            "{regs:?}: Layout B survives surgical retire"
        );
        ro_p1.0[0x40..0x48].copy_from_slice(&0x5555_4444_3333_2222u64.to_le_bytes());
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(warm_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(warm_dbt.stats().flushes, 0);
        assert_eq!(cpu.state().v[0][0], 0x5555_4444_3333_2222);
        // Restore ro_p1 for mapped direct staging below.
        ro_p1.0[0x40..0x50]
            .copy_from_slice(&0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10u128.to_le_bytes());

        // 5. Mapped zero-copy `.dbt` direct staging.
        drop(warm_dbt);
        drop(warm_space);
        trim_dbt_pool();
        let path = tmp_dir.join(format!("ro-{regs:?}.dbt"));
        std::fs::write(&path, val_a.as_bytes()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mapped =
            unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), val_a.as_bytes().len()) }
                .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(mapped, &TEXT_SRC, regs, None),
            Ok(MappedTemplateImport::Loaded { entries: 1, .. })
        ));
        // Mapped direct staging WITH matching ro_sources hits directly.
        let m_space = DbtSpace::new(0, regs).unwrap();
        m_space.set_immutable_sources(&[TEXT_SRC]);
        assert_eq!(m_space.set_ro_sources(&[RO_SRC]), UnshareResult::Ok);
        let mut m_dbt = Dbt::attach(&m_space, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(m_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(
            m_dbt.stats().blocks_shared,
            1,
            "{regs:?}: mapped ro-folded direct stage hit"
        );
        assert_eq!(
            cpu.state().v[0],
            [0x090a_0b0c_0d0e_0f10, 0x0102_0304_0506_0708]
        );

        // Mapped direct staging WITHOUT ro_sources skips the RO_FOLDED record cleanly and falls
        // back to live non-folded translation.
        let m_space2 = DbtSpace::new(0, regs).unwrap();
        m_space2.set_immutable_sources(&[TEXT_SRC]);
        let mut m_dbt2 = Dbt::attach(&m_space2, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(m_dbt2.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(
            m_dbt2.stats().blocks_shared,
            0,
            "{regs:?}: skipped ro-folded without ro_sources"
        );
        assert_eq!(
            cpu.state().v[0],
            [0x090a_0b0c_0d0e_0f10, 0x0102_0304_0506_0708]
        );
    }
    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

/// Parse `(pc, flags)` in on-disk record order from a serialized `.dbt` image.
fn parse_disk_records(buf: &[u8]) -> Vec<(u64, u32)> {
    assert!(buf.len() >= 160);
    let entries = u32::from_le_bytes(buf[144..148].try_into().unwrap()) as usize;
    let mut off = 160usize;
    let mut out = Vec::with_capacity(entries);
    for _ in 0..entries {
        let pc = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
        let nguest = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap()) as usize;
        let nhost = u32::from_le_bytes(buf[off + 12..off + 16].try_into().unwrap()) as usize;
        let nrelocs = u32::from_le_bytes(buf[off + 16..off + 20].try_into().unwrap()) as usize;
        let nlinks = u32::from_le_bytes(buf[off + 20..off + 24].try_into().unwrap()) as usize;
        let flags = u32::from_le_bytes(buf[off + 44..off + 48].try_into().unwrap());
        out.push((pc, flags));
        off += 48 + 4 * (nguest + nhost + nrelocs) + 16 * nlinks;
    }
    assert_eq!(off, buf.len());
    out
}

#[test]
fn startup_tagging_priority_merge_and_idempotence() {
    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
    }
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const RECORD_FLAG_STARTUP: u32 = 1 << 3;
    const BASE: u64 = 0x90_0000;
    const N: usize = 24;
    let mut page = Box::new(Page([0; 4096]));
    for i in 0..N {
        let off = i * 8;
        page.0[off..off + 4].copy_from_slice(&movz_x0(i as u16).to_le_bytes());
        page.0[off + 4..off + 8].copy_from_slice(&SVC.to_le_bytes());
    }
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [0xa1, 0xa2, 0, 0xa4, PAGE_SIZE],
    };
    let pc_of = |i: usize| BASE + (i as u64) * 8;
    let run_indices = |dbt: &mut Dbt, cpu: &mut Cpu, indices: std::ops::Range<usize>| {
        for i in indices {
            cpu.state_mut().pc = pc_of(i);
            assert_eq!(dbt.run(cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], i as u64);
        }
    };

    // Process A (larger startup set: 0..10 startup, then capacity flush, then 10..14 post-flush
    // non-startup). Verify flushed startup blocks retain RECORD_FLAG_STARTUP and sort first.
    let img_a = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_indices(&mut dbt, &mut cpu, 0..10);
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_indices(&mut dbt, &mut cpu, 10..14);
        space.export_source(&src, None, 1, 0).unwrap()
    };
    let recs_a = parse_disk_records(img_a.as_bytes());
    assert_eq!(recs_a.len(), 14);
    for (idx, &(pc, flags)) in recs_a.iter().enumerate() {
        let i = ((pc - BASE) / 8) as usize;
        if idx < 10 {
            assert!(i < 10 && (flags & RECORD_FLAG_STARTUP) != 0);
        } else {
            assert!((10..14).contains(&i) && (flags & RECORD_FLAG_STARTUP) == 0);
        }
    }

    // Reusing a pooled DbtSpace resets `startup_gen = generation`, so Process B's initial blocks
    // (0..4 overlapping with A, plus 14..18 unique to B) are tagged as startup too.
    let img_b = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_indices(&mut dbt, &mut cpu, 0..4);
        run_indices(&mut dbt, &mut cpu, 14..18);
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_indices(&mut dbt, &mut cpu, 18..22);
        space.export_source(&src, None, 1, 0).unwrap()
    };
    let recs_b = parse_disk_records(img_b.as_bytes());
    assert_eq!(recs_b.len(), 12);
    assert_eq!(
        recs_b
            .iter()
            .filter(|&&(_, f)| (f & RECORD_FLAG_STARTUP) != 0)
            .count(),
        8
    );

    // 4-tier merge ordering:
    //   Tier 0 (common startup):       0..4   (4 blocks)
    //   Tier 1 (primary startup, A):   4..10  (6 blocks; A has 10 startup > B's 8)
    //   Tier 2 (secondary startup, B): 14..18 (4 blocks)
    //   Tier 3 (non-startup):          10..14 & 18..22 (8 blocks)
    for (lhs, rhs) in [(&img_a, &img_b), (&img_b, &img_a)] {
        let merged = lhs.merge(rhs, &src, DbtRegs::Default).unwrap();
        let recs = parse_disk_records(merged.as_bytes());
        assert_eq!(recs.len(), 22);
        let tier = |range: std::ops::Range<usize>| -> Vec<usize> {
            let mut v: Vec<usize> = recs[range]
                .iter()
                .map(|&(pc, _)| ((pc - BASE) / 8) as usize)
                .collect();
            v.sort_unstable();
            v
        };
        assert_eq!(tier(0..4), (0..4).collect::<Vec<_>>());
        assert_eq!(tier(4..10), (4..10).collect::<Vec<_>>());
        assert_eq!(tier(10..14), (14..18).collect::<Vec<_>>());
        assert_eq!(tier(14..22), [10, 11, 12, 13, 18, 19, 20, 21].to_vec());
        assert!(
            recs[0..14]
                .iter()
                .all(|&(_, f)| (f & RECORD_FLAG_STARTUP) != 0)
        );
        assert!(
            recs[14..22]
                .iter()
                .all(|&(_, f)| (f & RECORD_FLAG_STARTUP) == 0)
        );

        // Self-merge must be byte-for-byte idempotent.
        let self_merged = merged.merge(&merged, &src, DbtRegs::Default).unwrap();
        assert_eq!(self_merged.as_bytes(), merged.as_bytes());
    }

    // export_source(..., Some(base)) must produce the same 4-tier ordering too.
    let exported_with_base = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_indices(&mut dbt, &mut cpu, 0..4);
        run_indices(&mut dbt, &mut cpu, 14..18);
        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        run_indices(&mut dbt, &mut cpu, 18..22);
        space.export_source(&src, Some(&img_a), 1, 0).unwrap()
    };
    let recs_eb = parse_disk_records(exported_with_base.as_bytes());
    assert_eq!(recs_eb.len(), 22);
    let mut t0: Vec<usize> = recs_eb[0..4]
        .iter()
        .map(|&(pc, _)| ((pc - BASE) / 8) as usize)
        .collect();
    t0.sort_unstable();
    assert_eq!(t0, vec![0, 1, 2, 3]);
    assert!(
        recs_eb[0..14]
            .iter()
            .all(|&(_, f)| (f & RECORD_FLAG_STARTUP) != 0)
    );
    assert!(
        recs_eb[14..22]
            .iter()
            .all(|&(_, f)| (f & RECORD_FLAG_STARTUP) == 0)
    );

    trim_dbt_pool();
}

#[test]
fn bg_prewarm_mapped_budget_eof_ro_collisions_cancel_and_races() {
    use appine_engine::{MappedTemplateImport, UnshareResult, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
    }

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const RO_VA: u64 = 0x98_0000;
    const BASE: u64 = 0x9a_0000;
    const N_CHAIN: usize = 8;
    // Page 0: chained startup blocks 0..N_CHAIN (b0 -> b1 -> ... -> b7 -> svc), plus post-flush
    // non-startup block at +0x200, plus a .rodata-folded block at +0x300.
    // Page 1 (+0x1000): startup block at BASE + 0x1000 to verify EOF file-size clamping.
    let mut page0 = Box::new(Page([0; 4096]));
    let mut page1 = Box::new(Page([0; 4096]));
    let mut ro_page = Box::new(Page([0; 4096]));
    ro_page.0[0x20..0x28].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());

    let add_x0_1: u32 = 0x9100_0400; // add x0, x0, #1
    for i in 0..N_CHAIN {
        let off = i * 8;
        page0.0[off..off + 4].copy_from_slice(&add_x0_1.to_le_bytes());
        let w1 = if i + 1 < N_CHAIN {
            b(BASE + off as u64 + 4, BASE + ((i + 1) * 8) as u64)
        } else {
            SVC
        };
        page0.0[off + 4..off + 8].copy_from_slice(&w1.to_le_bytes());
    }
    // Non-startup block at +0x200.
    page0.0[0x200..0x204].copy_from_slice(&movz_x0(77).to_le_bytes());
    page0.0[0x204..0x208].copy_from_slice(&SVC.to_le_bytes());
    // RO-folded block at +0x300: adrp x2, RO_VA; ldr x0, [x2, #0x20]; svc #0
    let ro_pc = BASE + 0x300;
    let delta_pages = ((RO_VA >> 12) as i64) - ((ro_pc >> 12) as i64);
    let immlo = (delta_pages as u32) & 0x3;
    let immhi = ((delta_pages as u32) >> 2) & 0x7_ffff;
    let adrp_x2 = 0x9000_0002 | (immlo << 29) | (immhi << 5);
    let ldr_x0_x2_20 = 0xf940_0040 | ((0x20u32 / 8) << 10);
    page0.0[0x300..0x304].copy_from_slice(&adrp_x2.to_le_bytes());
    page0.0[0x304..0x308].copy_from_slice(&ldr_x0_x2_20.to_le_bytes());
    page0.0[0x308..0x30c].copy_from_slice(&SVC.to_le_bytes());
    // Page 1 block at BASE + 0x1000.
    page1.0[0..4].copy_from_slice(&movz_x0(55).to_le_bytes());
    page1.0[4..8].copy_from_slice(&SVC.to_le_bytes());

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page0).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            BASE + PAGE_SIZE,
            NonNull::from(&mut *page1).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            RO_VA,
            NonNull::from(&mut *ro_page).cast(),
            PAGE_SIZE,
            prot::READ,
        )
        .unwrap();
    }

    let src_full = DbtSource {
        start: BASE,
        len: 2 * PAGE_SIZE,
        id: [0xb1, 0xb2, 0x10000, 0xb4, 0x40000],
    };
    let ro_src = DbtSource {
        start: RO_VA,
        len: PAGE_SIZE,
        id: [0xb1, 0xb2, 0, 0xb4, 0x40000],
    };

    // Export an image containing:
    //   - 8 startup chain blocks + 1 startup ro-folded block + 1 startup page-1 block (10 startup)
    //   - 1 post-flush non-startup block at +0x200
    let img = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src_full]);
        assert_eq!(space.set_ro_sources(&[ro_src]), UnshareResult::Ok);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], N_CHAIN as u64);

        cpu.state_mut().pc = ro_pc;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 0x1122_3344_5566_7788);

        cpu.state_mut().pc = BASE + PAGE_SIZE;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 55);

        unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
        cpu.state_mut().pc = BASE + 0x200;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 77);

        space.export_source(&src_full, None, 1, 0).unwrap()
    };
    assert_eq!(img.entry_count(), 11);

    let tmp_dir = std::env::temp_dir().join(format!("appine-bg-prewarm-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join("bg.dbt");
    std::fs::write(&path, img.as_bytes()).unwrap();
    let map_img = || -> DbtCacheImage {
        let file = std::fs::File::open(&path).unwrap();
        unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), img.as_bytes().len()) }.unwrap()
    };

    trim_dbt_pool();
    assert!(matches!(
        import_dbt_mapped_templates(map_img(), &src_full, DbtRegs::Default, None),
        Ok(MappedTemplateImport::Loaded { entries: 11, .. })
    ));

    // 1. Happy path with ro_sources: installs all 10 startup blocks (skips the 1 non-startup
    //    block), marks them from_disk=true, links the chain with 0 chain exits, and executes
    //    with 0 on-demand translations.
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src_full]);
        assert_eq!(space.set_ro_sources(&[ro_src]), UnshareResult::Ok);
        assert_eq!(space.prewarm_mapped_source(&src_full, 16 << 20), Ok(10));
        assert_eq!(
            space.source_persist_counts(&[src_full]),
            (vec![10], vec![0])
        );

        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], N_CHAIN as u64);
        assert_eq!(dbt.stats().blocks, 0);
        assert_eq!(dbt.stats().blocks_shared, 0);
        assert_eq!(dbt.stats().exits_chain, 0);

        cpu.state_mut().pc = ro_pc;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 0x1122_3344_5566_7788);
        assert_eq!(dbt.stats().blocks, 0);

        // Surgical RO revoke retires only the RO-folded block without full flush.
        assert_eq!(space.set_ro_sources(&[]), UnshareResult::Ok);
        assert_eq!(space.block_count(), 9);
        assert_eq!(dbt.stats().flushes, 0);
    }

    // 2. Without ro_sources: skips the 1 RO-folded block and installs the other 9 startup blocks.
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src_full]);
        assert_eq!(space.prewarm_mapped_source(&src_full, 16 << 20), Ok(9));
    }

    // 3. Budget cap (`max_host_bytes`) is cumulative per DbtSpace across libraries and resets on
    //    flush.
    {
        const LIB2_BASE: u64 = 0x5200_0000;
        let mut p_lib2 = Box::new(Page([0; 4096]));
        for i in 0..8usize {
            let off = i * 8;
            p_lib2.0[off..off + 4].copy_from_slice(&movz_x0(100 + i as u16).to_le_bytes());
            p_lib2.0[off + 4..off + 8].copy_from_slice(&SVC.to_le_bytes());
        }
        let mut mmu2 = Mmu::new();
        unsafe {
            mmu2.map(
                LIB2_BASE,
                NonNull::from(&mut *p_lib2).cast(),
                PAGE_SIZE,
                prot::READ | prot::EXEC,
            )
            .unwrap();
        }
        let src_lib2 = DbtSource {
            start: LIB2_BASE,
            len: PAGE_SIZE,
            id: [0x88, 0x20, 0, 0x2222_3333, PAGE_SIZE],
        };
        let img_lib2 = {
            let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu2) };
            for i in 0..8usize {
                cpu.state_mut().pc = LIB2_BASE + (i * 8) as u64;
                assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
                assert_eq!(cpu.state().x[0], 100 + i as u64);
            }
            space.export_source(&src_lib2, None, 1, 0).unwrap()
        };
        let path_lib2 = tmp_dir.join("bg-lib2.dbt");
        std::fs::write(&path_lib2, img_lib2.as_bytes()).unwrap();
        let f2 = std::fs::File::open(&path_lib2).unwrap();
        let m2 =
            unsafe { DbtCacheImage::from_trusted_file(f2.as_raw_fd(), img_lib2.as_bytes().len()) }
                .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(m2, &src_lib2, DbtRegs::Default, None),
            Ok(MappedTemplateImport::Loaded { entries: 8, .. })
        ));

        // First call consumes up to 256 B of host code on src_full; a second call against src_lib2
        // under the same 256 B per-space ceiling only receives the remaining budget.
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src_full, src_lib2]);
        assert_eq!(space.set_ro_sources(&[ro_src]), UnshareResult::Ok);
        let n1 = space.prewarm_mapped_source(&src_full, 256).unwrap();
        assert!((1..10).contains(&n1), "budget cap installed {n1} blocks");
        let n2 = space.prewarm_mapped_source(&src_lib2, 256).unwrap();
        assert!(
            n2 < 8,
            "second library should be bounded by remaining per-space budget, got {n2}"
        );

        // Once src_full exceeds a smaller ceiling, src_lib2 must exit in O(1) with Ok(0) until a
        // real flush resets bg_prewarm_words.
        let space2 = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space2.set_immutable_sources(&[src_full, src_lib2]);
        assert_eq!(space2.prewarm_mapped_source(&src_full, 16 << 20), Ok(9));
        assert_eq!(space2.prewarm_mapped_source(&src_lib2, 256), Ok(0));

        let mut dbt2 = Dbt::attach(&space2, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        dbt2.flush();
        cpu.state_mut().pc = BASE + PAGE_SIZE;
        assert_eq!(dbt2.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(dbt2.stats().flushes, 1);
        assert_eq!(space2.prewarm_mapped_source(&src_lib2, 16 << 20), Ok(8));
        assert_eq!(space2.block_count(), 9);
    }

    // 4. EOF file-size clamping & synthetic vDSO rejection.
    {
        let mut src_short_eof = src_full;
        src_short_eof.id[4] = src_short_eof.id[2] + PAGE_SIZE; // only page 0 is backed by file bytes
        let path_eof = tmp_dir.join("bg-eof.dbt");
        let img_eof = {
            let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = BASE;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            cpu.state_mut().pc = BASE + PAGE_SIZE;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            space.export_source(&src_short_eof, None, 1, 0).unwrap()
        };
        std::fs::write(&path_eof, img_eof.as_bytes()).unwrap();
        let f = std::fs::File::open(&path_eof).unwrap();
        let m =
            unsafe { DbtCacheImage::from_trusted_file(f.as_raw_fd(), img_eof.as_bytes().len()) }
                .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(m, &src_short_eof, DbtRegs::Default, None),
            Ok(MappedTemplateImport::Loaded { .. })
        ));
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src_short_eof]);
        // Only the 8 blocks on page 0 fit within id[4] == PAGE_SIZE; page 1 block is clamped out.
        assert_eq!(space.prewarm_mapped_source(&src_short_eof, 16 << 20), Ok(8));

        // Synthetic vDSO (`id[0] == u64::MAX`) is refused with Ok(0).
        let mut vdso_src = src_full;
        vdso_src.id[0] = u64::MAX;
        assert_eq!(space.prewarm_mapped_source(&vdso_src, 16 << 20), Ok(0));
    }

    // 5. Cancellation prevents prewarm and is reset when space is reused from the pool.
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src_full]);
        space.cancel_bg_prewarm();
        assert_eq!(space.prewarm_mapped_source(&src_full, 16 << 20), Ok(0));
    }

    // 6. Multithreaded race stress: concurrent prewarm_mapped_source + live execution (producing
    //    Phase 4 collisions) + capacity flush + trim_dbt_pool (refcounted mapped image safety).
    {
        let space = Arc::new(DbtSpace::new(0, DbtRegs::Default).unwrap());
        space.set_immutable_sources(&[src_full]);
        assert_eq!(space.set_ro_sources(&[ro_src]), UnshareResult::Ok);
        let done = Arc::new(AtomicBool::new(false));
        let mmu_addr = (&mmu as *const Mmu) as usize;

        let runner_space = Arc::clone(&space);
        let runner_done = Arc::clone(&done);
        let runner_thread = std::thread::spawn(move || {
            let mmu_ref = unsafe { &*(mmu_addr as *const Mmu) };
            let mut dbt = Dbt::attach(&runner_space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(mmu_ref) };
            let mut iters = 0usize;
            while !runner_done.load(Ordering::Relaxed) || iters < 30 {
                cpu.state_mut().pc = BASE;
                cpu.state_mut().x[0] = 0;
                assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
                assert_eq!(cpu.state().x[0], N_CHAIN as u64);
                cpu.state_mut().pc = ro_pc;
                assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
                assert_eq!(cpu.state().x[0], 0x1122_3344_5566_7788);
                iters += 1;
            }
        });

        let prewarm_space = Arc::clone(&space);
        let prewarm_done = Arc::clone(&done);
        let prewarm_thread = std::thread::spawn(move || {
            for round in 0..20 {
                let _ = prewarm_space.prewarm_mapped_source(&src_full, 16 << 20);
                if round % 4 == 0 {
                    unsafe { appine_dbt_force_capacity_flush_for_test(prewarm_space.as_raw_ptr()) };
                }
            }
            prewarm_done.store(true, Ordering::Relaxed);
        });

        // Concurrently trim and re-import the mapped template image to exercise refcounting.
        for _ in 0..6 {
            trim_dbt_pool();
            let _ = import_dbt_mapped_templates(map_img(), &src_full, DbtRegs::Default, None);
            std::thread::yield_now();
        }
        prewarm_thread.join().unwrap();
        runner_thread.join().unwrap();
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

fn run_isolated_disk_test(exact_name: &str) -> bool {
    if std::env::var_os("APPINE_TEST_DBT_DISK_CHILD").is_some() {
        return true;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", exact_name])
        .env("APPINE_TEST_DBT_DISK_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success());
    false
}

#[test]
fn trim_anon_templates_stats_and_mark_source_from_disk() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut core::ffi::c_void);
    }

    if !Dbt::is_supported()
        || !run_isolated_disk_test("disk::trim_anon_templates_stats_and_mark_source_from_disk")
    {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const BASE: u64 = 0x76_0000;
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [0xb1, 0xb2, 0xb3, 0xb4, 0xb5],
    };

    let add_x0_1: u32 = 0x9100_0400; // add x0, x0, #1
    let subs_x2_1: u32 = 0xf100_0442; // subs x2, x2, #1
    let cbz_x2 = |from: u64, to: u64| -> u32 {
        let off = ((to as i64 - from as i64) >> 2) as u32 & 0x7_ffff;
        0xb400_0002 | (off << 5)
    };

    // Page layout:
    //   +0x000..+0x080: 2-block hot loop (promotes to trace) -> exit +0x080
    //   +0x100..+0x140: 4 straight-line chain blocks -> exit +0x140
    //   +0x400..+0x430: 3 extra blocks compiled AFTER export (must stay unmarked)
    let mut page = Box::new(Page([0; 4096]));
    let mut put = |off: usize, insns: &[u32]| {
        for (i, w) in insns.iter().enumerate() {
            page.0[off + 4 * i..off + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
    };
    put(
        0x000,
        &[
            cbz_x2(BASE, BASE + 0x080),
            add_x0_1,
            b(BASE + 0x008, BASE + 0x040),
        ],
    );
    put(0x040, &[subs_x2_1, b(BASE + 0x044, BASE)]);
    put(0x080, &[SVC]);

    for i in 0..4usize {
        let off = 0x100 + i * 16;
        put(
            off,
            &[add_x0_1, b(BASE + off as u64 + 4, BASE + off as u64 + 16)],
        );
    }
    put(0x140, &[SVC]);

    for i in 0..3usize {
        let off = 0x400 + i * 16;
        put(
            off,
            &[add_x0_1, b(BASE + off as u64 + 4, BASE + off as u64 + 16)],
        );
    }
    put(0x430, &[SVC]);

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    let (anon0, stores0) = appine_engine::dbt_template_stats();
    assert_eq!(anon0, 0);

    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let mut dbt = Dbt::attach(&space, 0).unwrap();
    let mut cpu = unsafe { Cpu::new(&mmu) };

    // Execute loop (promotes trace) and first chain.
    cpu.state_mut().pc = BASE;
    cpu.state_mut().x[0] = 0;
    cpu.state_mut().x[2] = 5_000;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 5_000);
    assert!(dbt.stats().traces >= 1);

    cpu.state_mut().pc = BASE + 0x100;
    cpu.state_mut().x[0] = 0;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 4);

    let (anon1, stores1) = appine_engine::dbt_template_stats();
    assert!(anon1 > 0, "anonymous template arena must be non-empty");
    assert!(
        stores1 >= stores0 + 8,
        "template stores must track newly compiled blocks"
    );

    let exported_count = space.source_block_count(&src);
    assert_eq!(exported_count, 8);
    let img = space.export_source(&src, None, exported_count, 0).unwrap();

    // Publish image as zero-copy mapped template.
    let tmp_dir = std::env::temp_dir().join(format!("appine-d7-engine-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join("d7.dbt");
    std::fs::write(&path, img.as_bytes()).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let mapped =
        unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), img.as_bytes().len()) }
            .unwrap();
    assert!(matches!(
        import_dbt_mapped_templates(mapped, &src, DbtRegs::Default, None),
        Ok(MappedTemplateImport::Loaded { entries: 8, .. })
    ));

    // Compile 4 extra blocks AFTER export (simulating concurrent compilation during flush).
    cpu.state_mut().pc = BASE + 0x400;
    cpu.state_mut().x[0] = 0;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 3);

    // Mark live blocks present in the mapped image: exact 8 exported blocks become from_disk = 1
    // (including the promoted trace head), while the 4 extra blocks stay from_disk = 0.
    let marked = space.mark_source_from_disk(&src);
    assert_eq!(marked, 8);
    let (tot, new) = space.source_persist_counts(&[src]);
    assert_eq!(tot, [12]);
    assert_eq!(new, [4]);
    // Idempotent second call marks 0 additional blocks.
    assert_eq!(space.mark_source_from_disk(&src), 0);

    // Trim ONLY the anonymous arena: anon bytes drop to 0, stores stays monotonic,
    // dbt_template_generation() is unchanged, and mapped templates remain active for new spaces.
    let gen_before = appine_engine::dbt_template_generation();
    let (_, stores_before_trim) = appine_engine::dbt_template_stats();
    appine_engine::trim_anon_templates();
    let (anon_after, stores_after_trim) = appine_engine::dbt_template_stats();
    assert_eq!(anon_after, 0);
    assert_eq!(stores_after_trim, stores_before_trim);
    assert_eq!(appine_engine::dbt_template_generation(), gen_before);

    // A fresh DbtSpace still hits all blocks from the surviving zero-copy mapped image.
    {
        let space2 = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt2 = Dbt::attach(&space2, 0).unwrap();
        let mut cpu2 = unsafe { Cpu::new(&mmu) };
        cpu2.state_mut().pc = BASE + 0x100;
        cpu2.state_mut().x[0] = 0;
        assert_eq!(dbt2.run(&mut cpu2), Exit::Svc { imm: 0 });
        assert_eq!(cpu2.state().x[0], 4);
        assert!(dbt2.stats().blocks_shared >= 5);
        let (t2, n2) = space2.source_persist_counts(&[src]);
        assert_eq!(t2, [5]);
        assert_eq!(n2, [0]);
    }

    // Capacity-flushed unmarked blocks also get FLUSHED_FLAG_FROM_DISK via mark_source_from_disk.
    {
        let space3 = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt3 = Dbt::attach(&space3, 0).unwrap();
        let mut cpu3 = unsafe { Cpu::new(&mmu) };
        // Detach mapped templates temporarily so space3 compiles fresh (from_disk = 0).
        trim_dbt_pool();
        cpu3.state_mut().pc = BASE + 0x100;
        cpu3.state_mut().x[0] = 0;
        assert_eq!(dbt3.run(&mut cpu3), Exit::Svc { imm: 0 });
        assert_eq!(space3.source_persist_counts(&[src]), (vec![5], vec![5]));
        unsafe { appine_dbt_force_capacity_flush_for_test(space3.as_raw_ptr()) };
        assert_eq!(space3.source_persist_counts(&[src]), (vec![5], vec![5]));
        let file2 = std::fs::File::open(&path).unwrap();
        let mapped2 =
            unsafe { DbtCacheImage::from_trusted_file(file2.as_raw_fd(), img.as_bytes().len()) }
                .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(mapped2, &src, DbtRegs::Default, None),
            Ok(MappedTemplateImport::Loaded { entries: 8, .. })
        ));
        assert_eq!(space3.mark_source_from_disk(&src), 5);
        assert_eq!(space3.source_persist_counts(&[src]), (vec![5], vec![0]));
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn d4a_cross_half_prewarm_and_bg_prewarm_collision_forwarding() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::unix::io::AsRawFd;
    unsafe extern "C" {
        fn appine_dbt_advance_to_arena_b_for_test(dbt: *mut core::ffi::c_void);
        fn appine_dbt_veneer_count_for_test(dbt: *const core::ffi::c_void) -> usize;
    }

    if !Dbt::is_supported()
        || !run_isolated_disk_test(
            "disk::d4a_cross_half_prewarm_and_bg_prewarm_collision_forwarding",
        )
    {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const BASE: u64 = 0x5600_0000;
    const SVC: u32 = 0xd400_0001;
    let put_word = |page: &mut Page, off: usize, word: u32| {
        page.0[off..off + 4].copy_from_slice(&word.to_le_bytes());
    };
    let b_off = |from: u64, to: u64| -> u32 {
        0x1400_0000 | (((to.wrapping_sub(from) >> 2) as u32) & 0x03ff_ffff)
    };

    let mut page = Box::new(Page([0; 4096]));
    // Forward chain: Entry (BASE+0x00) -> Mid (BASE+0x40) -> Leaf (BASE+0x80) so link_batch
    // links Mid (Arena B) -> live Leaf (Arena A) eagerly as LINK_FWD via center veneer.
    put_word(&mut page, 0x00, 0x9100_0800); // add x0, x0, #2
    put_word(&mut page, 0x04, b_off(BASE + 0x04, BASE + 0x40));
    put_word(&mut page, 0x40, 0x9100_0400); // add x0, x0, #1
    put_word(&mut page, 0x44, b_off(BASE + 0x44, BASE + 0x80));
    put_word(&mut page, 0x80, 0x9100_2800); // add x0, x0, #10
    put_word(&mut page, 0x84, SVC);

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::new(page.0.as_mut_ptr()).unwrap(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [71, 72, 0, 73, PAGE_SIZE],
    };

    // Export a `.dbt` image containing Entry, Mid, Leaf (all startup-tagged).
    let img = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 0;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 13);
        space
            .export_source(&src, None, 1, 0)
            .expect("expected exported image")
    };

    // 1. Synchronous prewarm_validated_source across Arena A (Leaf) -> Arena B (Entry, Mid):
    //    `link_batch` links Mid (Arena B) -> live Leaf (Arena A) via center veneer!
    {
        let img_copy = unsafe { DbtCacheImage::from_trusted_storage(img.as_bytes().to_vec()) };
        let validated = img_copy.validate(src, DbtRegs::Default).ok().unwrap();
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        // Compile Leaf live in Arena A.
        cpu.state_mut().pc = BASE + 0x80;
        cpu.state_mut().x[0] = 5;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 15);
        // Jump into Arena B and prewarm Entry & Mid.
        unsafe { appine_dbt_advance_to_arena_b_for_test(space.as_raw_ptr()) };
        let prewarmed = space.prewarm_validated_source(&mmu, &validated).unwrap();
        assert_eq!(prewarmed, 2);
        assert!(
            unsafe { appine_dbt_veneer_count_for_test(space.as_raw_ptr()) } >= 1,
            "link_batch from Arena B to Arena A live block must emit a center veneer"
        );
        // Execute Entry -> Mid -> veneer -> Leaf with zero exits_chain!
        let chains_before = dbt.stats().exits_chain;
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 100;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 113);
        assert_eq!(dbt.stats().exits_chain, chains_before);
    }

    // 2. Background prewarm_mapped_source starting in Arena B: links intra-batch in Arena B
    //    and runs cleanly alongside Arena A live code with zero flushes.
    {
        let tmp_dir =
            std::env::temp_dir().join(format!("appine-d4a-bg-prewarm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path = tmp_dir.join("cross_half.dbt");
        std::fs::write(&path, img.as_bytes()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mapped =
            unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), img.as_bytes().len()) }
                .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(mapped, &src, DbtRegs::Default, None),
            Ok(MappedTemplateImport::Loaded { entries: 3, .. })
        ));

        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        // Compile Leaf in Arena A, jump to Arena B, then bg-prewarm Entry & Mid into Arena B.
        cpu.state_mut().pc = BASE + 0x80;
        cpu.state_mut().x[0] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 11);
        unsafe { appine_dbt_advance_to_arena_b_for_test(space.as_raw_ptr()) };
        let bg_installed = space.prewarm_mapped_source(&src, 16 << 20).unwrap();
        assert_eq!(bg_installed, 2);

        // Run Entry (Arena B) -> Mid (Arena B) -> R_CHAIN cross-half -> Leaf (Arena A)!
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 200;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 213);
        assert_eq!(dbt.stats().flushes, 0);
        assert!(unsafe { appine_dbt_veneer_count_for_test(space.as_raw_ptr()) } >= 1);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    trim_dbt_pool();
}

#[test]
fn d4b_disk_compact_links_validation_and_bg_prewarm_cold_rewind() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    unsafe extern "C" {
        fn appine_dbt_cold_stub_count_for_test(dbt: *const std::ffi::c_void) -> usize;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const BASE: u64 = 0x5700_0000;
    const SVC: u32 = 0xd400_0001;
    let put_word = |page: &mut Page, off: usize, word: u32| {
        page.0[off..off + 4].copy_from_slice(&word.to_le_bytes());
    };
    let b_off = |from: u64, to: u64| -> u32 {
        0x1400_0000 | (((to.wrapping_sub(from) >> 2) as u32) & 0x03ff_ffff)
    };
    let beq_off = |from: u64, to: u64| -> u32 {
        0x5400_0000 | ((((to.wrapping_sub(from) >> 2) as u32) & 0x7ffff) << 5)
    };

    let mut page = Box::new(Page([0; 4096]));
    // Entry (0x00): single-insn `b Mid` (LINK_AT_ENTRY, 7 host words = 2 kick + 1 link + 4 R_KICK,
    // 1 R_KICK reloc)
    put_word(&mut page, 0x00, b_off(BASE, BASE + 0x40));
    // Mid (0x40): subs x1, x1, #1; b.eq External (0xc0, never run during export -> unresolved); b Leaf (0x80)
    put_word(&mut page, 0x40, 0xf100_0421);
    put_word(&mut page, 0x44, beq_off(BASE + 0x44, BASE + 0xc0));
    put_word(&mut page, 0x48, b_off(BASE + 0x48, BASE + 0x80));
    // Leaf (0x80): add x0, x0, #10; svc #0
    put_word(&mut page, 0x80, 0x9100_2800);
    put_word(&mut page, 0x84, SVC);
    // External (0xc0): add x0, x0, #99; svc #0 (not exported)
    put_word(&mut page, 0xc0, 0x9101_8c00);
    put_word(&mut page, 0xc4, SVC);

    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::new(page.0.as_mut_ptr()).unwrap(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [81, 82, 0, 83, PAGE_SIZE],
    };

    let img = {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 1;
        cpu.state_mut().x[1] = 2; // b.eq External not taken -> exports Entry, Mid, Leaf only
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 11);
        space
            .export_source(&src, None, 1, 0)
            .expect("expected exported image")
    };

    // 1. Inspect serialized record for Entry (`b Mid`): 1-word R_CHAIN link -> nhost == 7,
    //    nrelocs == 1 (vs. 11 words + 2 relocs before D4-b).
    let buf = img.as_bytes();
    let entries = u32::from_le_bytes(buf[144..148].try_into().unwrap()) as usize;
    assert_eq!(entries, 3);
    let mut off = 160usize;
    let mut saw_entry = false;
    let mut entry_host_word_off = 0usize;
    for _ in 0..entries {
        let pc = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
        let nguest = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap()) as usize;
        let nhost = u32::from_le_bytes(buf[off + 12..off + 16].try_into().unwrap()) as usize;
        let nrelocs = u32::from_le_bytes(buf[off + 16..off + 20].try_into().unwrap()) as usize;
        let nlinks = u32::from_le_bytes(buf[off + 20..off + 24].try_into().unwrap()) as usize;
        if pc == BASE {
            saw_entry = true;
            assert_eq!(nguest, 1);
            assert_eq!(
                nhost, 7,
                "pure `b target` block must be 2 kick + 1 link + 4 R_KICK words (vs 11 before D4-b)"
            );
            assert_eq!(
                nrelocs, 1,
                "R_CHAIN link must emit 0 TO_EXIT relocs (only 1 reloc for R_KICK)"
            );
            assert_eq!(nlinks, 1);
            entry_host_word_off = off + 48 + 4 * nguest + 4 * 2;
        }
        off += 48 + 4 * (nguest + nhost + nrelocs) + 16 * nlinks;
    }
    assert!(saw_entry);

    // 2. Corrupting the link placeholder word from `enc_b(0)` to old `enc_b(4)` and re-signing
    //    must still be rejected by valid_entry().
    let mut bad = buf.to_vec();
    bad[entry_host_word_off..entry_host_word_off + 4]
        .copy_from_slice(&0x1400_0001u32.to_le_bytes());
    sign(&mut bad);
    let bad_img = unsafe { DbtCacheImage::from_trusted_storage(bad) };
    assert!(bad_img.validate(src, DbtRegs::Default).is_err());

    // 3. Background prewarm_mapped_source:
    //    - Fresh space (exact Phase 1 unresolved count): Entry->Mid and Mid->Leaf resolve
    //      intra-batch (0 cold stubs); only Mid->External is unresolved (1 cold stub total!).
    //    - Pre-populated space (Phase 2 fallback + Phase 4 cold rewind): Leaf already live before
    //      bg_prewarm -> Entry->Mid resolves intra-batch (0 cold stubs), Mid->Leaf & Mid->External
    //      allocate 2 cold stubs, and the unused reserved cold stub is rewound cleanly!
    let tmp_dir =
        std::env::temp_dir().join(format!("appine-d4b-bg-prewarm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let path = tmp_dir.join("compact.dbt");
    std::fs::write(&path, buf).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let mapped = unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), buf.len()) }.unwrap();
    assert!(matches!(
        import_dbt_mapped_templates(mapped, &src, DbtRegs::Default, None),
        Ok(MappedTemplateImport::Loaded { entries: 3, .. })
    ));

    // 3a. Fresh space: exact 1 unresolved cold stub (Mid -> External).
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        assert_eq!(space.prewarm_mapped_source(&src, 16 << 20).unwrap(), 3);
        assert_eq!(
            unsafe { appine_dbt_cold_stub_count_for_test(space.as_raw_ptr()) },
            1,
            "intra-batch Entry->Mid and Mid->Leaf must use 0 cold stubs; only Mid->External uses 1"
        );
        // Fast path Entry -> Mid -> Leaf: zero exits_chain!
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 5;
        cpu.state_mut().x[1] = 2;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 15);
        assert_eq!(dbt.stats().exits_chain, 0);
        // Cold stub path Entry -> Mid -> External: 1 exits_chain, then 0!
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 5;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 104);
        assert_eq!(dbt.stats().exits_chain, 1);
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 6;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 105);
        assert_eq!(dbt.stats().exits_chain, 1);
    }

    // 3b. Phase 2 fallback + Phase 4 cold rewind: pre-compile Leaf so bg_prewarm installs 2
    //     blocks (Entry, Mid) with 3 total links (reserving 3 cold stubs in Phase 2, using 2,
    //     rewinding 1 in Phase 4!).
    {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        space.set_immutable_sources(&[src]);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = BASE + 0x80; // Leaf
        cpu.state_mut().x[0] = 0;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(space.prewarm_mapped_source(&src, 16 << 20).unwrap(), 2);
        assert_eq!(
            unsafe { appine_dbt_cold_stub_count_for_test(space.as_raw_ptr()) },
            2,
            "Phase 4 must rewind unused cold stub reservation (3 reserved -> 2 used)"
        );
        cpu.state_mut().pc = BASE;
        cpu.state_mut().x[0] = 10;
        cpu.state_mut().x[1] = 1;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 109);
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn bg_prewarm_hint_bank_isolation_reject_dirty_and_exact_cold_recount() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    unsafe extern "C" {
        fn appine_dbt_cold_stub_count_for_test(dbt: *const std::ffi::c_void) -> usize;
    }
    appine_engine::install_fault_guard();
    const PG: usize = 4096;
    const SVC: u32 = 0xd400_0001;

    // Helper: 2-block loop (head = +0: cbz x0, +24; b +8; nop; body = +12: add x1, x1, #1;
    // subs x0, x0, #1; b -20; done = +24: svc #0) packed into 32 bytes.
    const CBZ_X0_DONE: u32 = 0xb400_00c0; // cbz x0, +24 (done)
    const B_BODY: u32 = 0x1400_0002; // b +8 (body at +12)
    const NOP: u32 = 0xd503_201f;
    const ADD_X1_1: u32 = 0x9100_0421; // add x1, x1, #1
    const SUBS_X0_1: u32 = 0xf100_0400; // subs x0, x0, #1
    const B_HEAD: u32 = 0x17ff_fffb; // b -20 (head from +20)
    const DMB_ISH: u32 = 0xd503_3bbf; // dmb ish (stops trace recording -> rejects loop)

    let write_words = |page: &mut Page, off: usize, words: &[u32]| {
        for (j, w) in words.iter().enumerate() {
            page.0[off + j * 4..off + (j + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
    };

    // Library A (unhinted small eager prewarm): 520 loops (> TRACE_PREWARM_SLOTS = 512), enough
    // to completely exhaust the unhinted prewarm bank.
    const UNHINTED_LOOPS: usize = 520;
    const LIB_A_BASE: u64 = 0x5800_0000;
    const LIB_A_PAGES: usize = (UNHINTED_LOOPS * 32).div_ceil(PG);
    let mut lib_a_pages: Vec<Box<Page>> =
        (0..LIB_A_PAGES).map(|_| Box::new(Page([0; PG]))).collect();
    let loop_words = [
        CBZ_X0_DONE,
        B_BODY,
        NOP,
        ADD_X1_1,
        SUBS_X0_1,
        B_HEAD,
        SVC,
        NOP,
    ];
    for k in 0..UNHINTED_LOOPS {
        let byte_off = k * 32;
        write_words(&mut lib_a_pages[byte_off / PG], byte_off % PG, &loop_words);
    }
    let src_a = DbtSource {
        start: LIB_A_BASE,
        len: (LIB_A_PAGES * PG) as u64,
        id: [0x91, 0x01, 0, 0xaaaa_1111, (LIB_A_PAGES * PG) as u64],
    };

    // Library B (mapped bg_prewarm): 16-block chain leading into a 3-block hinted hot loop at the
    // tail, plus an unrelated rejected loop in page 1 (`dmb ish`) to set `d->reject_dirty`.
    const CHAIN_LEN: usize = 16;
    const LIB_B_BASE: u64 = 0x5900_0000;
    let mut lib_b_p0 = Box::new(Page([0; PG]));
    let mut lib_b_p1 = Box::new(Page([0; PG]));
    for i in 0..CHAIN_LEN {
        // add x1, x1, #1 ; b +12 (next block at off + 16)
        write_words(&mut lib_b_p0, i * 16, &[ADD_X1_1, 0x1400_0003]);
    }
    let loop_off = CHAIN_LEN * 16;
    let loop_pc = LIB_B_BASE + loop_off as u64;
    let done_pc = loop_pc + 24;
    write_words(&mut lib_b_p0, loop_off, &loop_words[..7]);
    let rej_pc = LIB_B_BASE + PAGE_SIZE;
    write_words(
        &mut lib_b_p1,
        0,
        &[CBZ_X0_DONE, B_BODY, NOP, DMB_ISH, SUBS_X0_1, B_HEAD, SVC],
    );
    let src_b = DbtSource {
        start: LIB_B_BASE,
        len: 2 * PAGE_SIZE,
        id: [0x91, 0x02, 0, 0xbbbb_2222, 2 * PAGE_SIZE],
    };

    let mut mmu = Mmu::new();
    unsafe {
        for (i, pg) in lib_a_pages.iter_mut().enumerate() {
            mmu.map(
                LIB_A_BASE + (i as u64) * PAGE_SIZE,
                NonNull::new(pg.0.as_mut_ptr()).unwrap(),
                PAGE_SIZE,
                prot::READ | prot::EXEC,
            )
            .unwrap();
        }
        mmu.map(
            LIB_B_BASE,
            NonNull::new(lib_b_p0.0.as_mut_ptr()).unwrap(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            LIB_B_BASE + PAGE_SIZE,
            NonNull::new(lib_b_p1.0.as_mut_ptr()).unwrap(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    let tmp_dir =
        std::env::temp_dir().join(format!("appine-bg-prewarm-fixes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let map_file = |p: &std::path::Path, len: usize| -> DbtCacheImage {
        let f = std::fs::File::open(p).unwrap();
        unsafe { DbtCacheImage::from_trusted_file(f.as_raw_fd(), len) }.unwrap()
    };

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        // Export unhinted Library A image (520 cold loops, 0 trace heads).
        trim_dbt_pool();
        let img_a = {
            let space = DbtSpace::new(0, regs).unwrap();
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            for k in 0..UNHINTED_LOOPS {
                cpu.state_mut().pc = LIB_A_BASE + (k as u64) * 32;
                cpu.state_mut().x[0] = 3;
                cpu.state_mut().x[1] = 0;
                assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            }
            assert_eq!(dbt.stats().traces, 0);
            let n = space.source_block_count(&src_a);
            assert_eq!(n, UNHINTED_LOOPS * 3);
            space.export_source(&src_a, None, n, 0).unwrap()
        };

        // Export hinted Library B image (16 chain blocks + 3 loop blocks with RECORD_FLAG_TRACE_HEAD).
        trim_dbt_pool();
        let img_b_hinted = {
            let space = DbtSpace::new(0, regs).unwrap();
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = LIB_B_BASE;
            cpu.state_mut().x[0] = 4_200;
            cpu.state_mut().x[1] = 0;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[1], (CHAIN_LEN + 4_200) as u64);
            assert_eq!(dbt.stats().traces, 1);
            let n = space.source_block_count(&src_b);
            assert_eq!(n, CHAIN_LEN + 3);
            space.export_source(&src_b, None, n, 0).unwrap()
        };

        // Export unhinted Library B image (same 19 blocks, 0 trace heads).
        trim_dbt_pool();
        let img_b_unhinted = {
            let space = DbtSpace::new(0, regs).unwrap();
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = LIB_B_BASE;
            cpu.state_mut().x[0] = 3;
            cpu.state_mut().x[1] = 0;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(dbt.stats().traces, 0);
            let n = space.source_block_count(&src_b);
            assert_eq!(n, CHAIN_LEN + 3);
            space.export_source(&src_b, None, n, 0).unwrap()
        };

        // Parse exact hot host bytes & link count from img_b_hinted so Part 3 sets a tight budget
        // strictly below the old worst-case `kept_links * COLD_STUB_WORDS` fallback.
        let (total_host_bytes, done_host_bytes, total_links) = {
            let b = img_b_hinted.as_bytes();
            let entries = u32::from_le_bytes(b[144..148].try_into().unwrap()) as usize;
            let mut pos = 160usize;
            let mut sum_host = 0usize;
            let mut dh = 0usize;
            let mut sum_links = 0usize;
            for _ in 0..entries {
                let pc = u64::from_le_bytes(b[pos..pos + 8].try_into().unwrap());
                let nguest = u32::from_le_bytes(b[pos + 8..pos + 12].try_into().unwrap()) as usize;
                let nhost = u32::from_le_bytes(b[pos + 12..pos + 16].try_into().unwrap()) as usize;
                let nrelocs =
                    u32::from_le_bytes(b[pos + 16..pos + 20].try_into().unwrap()) as usize;
                let nlinks = u32::from_le_bytes(b[pos + 20..pos + 24].try_into().unwrap()) as usize;
                sum_host += nhost * 4;
                sum_links += nlinks;
                if pc == done_pc {
                    dh = nhost * 4;
                }
                pos += 48 + 4 * (nguest + nhost + nrelocs + 4 * nlinks);
            }
            (sum_host, dh, sum_links)
        };
        assert!(done_host_bytes > 0);
        assert!(total_links >= CHAIN_LEN);

        let path_h = tmp_dir.join(format!("b_hinted_{regs:?}.dbt"));
        let path_u = tmp_dir.join(format!("b_unhinted_{regs:?}.dbt"));
        std::fs::write(&path_h, img_b_hinted.as_bytes()).unwrap();
        std::fs::write(&path_u, img_b_unhinted.as_bytes()).unwrap();

        trim_dbt_pool();
        assert!(matches!(
            import_dbt_mapped_templates(
                map_file(&path_h, img_b_hinted.as_bytes().len()),
                &src_b,
                regs,
                None,
            ),
            Ok(MappedTemplateImport::Loaded { entries, .. }) if entries == CHAIN_LEN + 3
        ));

        // 1. Dedicated hinted counter bank: exhausting unhinted slots via 520 unhinted loops in
        //    Library A must NOT starve Library B's hinted bg_prewarm trampoline.
        {
            let space = DbtSpace::new(0, regs).unwrap();
            space.set_immutable_sources(&[src_a, src_b]);
            assert_eq!(
                space.prewarm_source(&mmu, &src_a, &img_a),
                Ok(UNHINTED_LOOPS * 3)
            );
            assert_eq!(
                space.prewarm_mapped_source(&src_b, 16 << 20),
                Ok(CHAIN_LEN + 3)
            );
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = loop_pc;
            cpu.state_mut().x[0] = 4_200;
            cpu.state_mut().x[1] = 0;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[1], 4_200);
            assert_eq!(
                dbt.stats().traces,
                1,
                "hinted bg_prewarm trace head must not be starved by earlier unhinted libraries ({regs:?})"
            );
            assert_eq!(dbt.stats().blocks, 0);
            assert_eq!(dbt.stats().exits_chain, 0);
        }

        // 2. Per-PC rejection check (no global `!d->reject_dirty` kill-switch): running an unrelated
        //    rejected loop before bg_prewarm must NOT disable hinted trampolines in Library B.
        {
            let space = DbtSpace::new(0, regs).unwrap();
            space.set_immutable_sources(&[src_b]);
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = rej_pc;
            cpu.state_mut().x[0] = 4_200;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(dbt.stats().traces, 0);

            assert_eq!(
                space.prewarm_mapped_source(&src_b, 16 << 20),
                Ok(CHAIN_LEN + 3)
            );
            let blocks_before = dbt.stats().blocks;
            cpu.state_mut().pc = loop_pc;
            cpu.state_mut().x[0] = 4_200;
            cpu.state_mut().x[1] = 0;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[1], 4_200);
            assert_eq!(
                dbt.stats().traces,
                1,
                "unrelated d->reject_dirty must not suppress hinted bg_prewarm trampolines ({regs:?})"
            );
            assert_eq!(dbt.stats().blocks, blocks_before);
        }

        // 3. Exact Phase 2 cold-stub recount + hinted trampoline budget preservation when Phase 2
        //    filters a pre-compiled block (`kept != b.n`). Pre-compiling `done` leaves 18 blocks
        //    with exactly 1 unresolved intra-batch link (loop_head -> done = 20 B) + 1 hinted
        //    trampoline (64 B), strictly below worst-case `total_links * 20 B`.
        {
            let space = DbtSpace::new(0, regs).unwrap();
            space.set_immutable_sources(&[src_b]);
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = done_pc;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(space.block_count(), 1);
            let blocks_after_done = dbt.stats().blocks;

            let exact_budget = (total_host_bytes - done_host_bytes) + 20 + 64;
            assert!(
                exact_budget < (total_host_bytes - done_host_bytes) + total_links * 20,
                "tight budget must be strictly below worst-case cold-stub reservation"
            );
            assert_eq!(
                space.prewarm_mapped_source(&src_b, exact_budget),
                Ok(CHAIN_LEN + 2),
                "exact Phase 2 recount must install all 18 remaining blocks without worst-case trimming ({regs:?})"
            );
            assert_eq!(
                unsafe { appine_dbt_cold_stub_count_for_test(space.as_raw_ptr()) },
                1,
                "only loop_head -> done should allocate a cold stub ({regs:?})"
            );
            cpu.state_mut().pc = LIB_B_BASE;
            cpu.state_mut().x[0] = 4_200;
            cpu.state_mut().x[1] = 0;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[1], (CHAIN_LEN + 4_200) as u64);
            assert_eq!(
                dbt.stats().traces,
                1,
                "hinted trampoline must not be starved under tight exact budget ({regs:?})"
            );
            assert_eq!(dbt.stats().blocks, blocks_after_done);
        }

        // 4. Unhinted mapped image (`!m->has_trace_hints`): best-effort unhinted prewarm
        //    trampolines promote hot loops at TRACE_PREWARM_HOT_SHIFT (16384) when budget permits.
        trim_dbt_pool();
        assert!(matches!(
            import_dbt_mapped_templates(
                map_file(&path_u, img_b_unhinted.as_bytes().len()),
                &src_b,
                regs,
                None,
            ),
            Ok(MappedTemplateImport::Loaded { entries, .. }) if entries == CHAIN_LEN + 3
        ));
        {
            let space = DbtSpace::new(0, regs).unwrap();
            space.set_immutable_sources(&[src_b]);
            assert_eq!(
                space.prewarm_mapped_source(&src_b, 16 << 20),
                Ok(CHAIN_LEN + 3)
            );
            let mut dbt = Dbt::attach(&space, 0).unwrap();
            let mut cpu = unsafe { Cpu::new(&mmu) };
            cpu.state_mut().pc = loop_pc;
            cpu.state_mut().x[0] = 16_500;
            cpu.state_mut().x[1] = 0;
            assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[1], 16_500);
            assert_eq!(
                dbt.stats().traces,
                1,
                "unhinted mapped image should emit best-effort unhinted prewarm trampolines ({regs:?})"
            );
            assert_eq!(dbt.stats().blocks, 0);
            assert_eq!(dbt.stats().exits_chain, 0);
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn same_file_base_split_merge_mapped_prewarm_and_rodata() {
    use appine_engine::{MappedTemplateImport, UnshareResult, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    // Layout matching ELF LOAD 0 (R, offset 0) + LOAD 1 (RE, offset 0x2000, gap=16 pages = 0x10000).
    // base = TEXT_START - TEXT_OFF = 0x2001_0000; ro_start = base - 0x10000 = 0x2000_0000.
    const RO_VA: u64 = 0x2000_0000;
    const TEXT_OFF: u64 = 0x2000;
    const TEXT_START: u64 = 0x2001_2000;
    const MID_START: u64 = TEXT_START + PAGE_SIZE;
    const HIGH_START: u64 = TEXT_START + 2 * PAGE_SIZE;
    const FILE_SIZE: u64 = 0x10_000;

    const RO_SRC: DbtSource = DbtSource {
        start: RO_VA,
        len: 2 * PAGE_SIZE,
        id: [7, 777, 0, 1234, FILE_SIZE],
    };
    const FULL_SRC: DbtSource = DbtSource {
        start: TEXT_START,
        len: 3 * PAGE_SIZE,
        id: [7, 777, TEXT_OFF, 1234, FILE_SIZE],
    };
    const LOW_SRC: DbtSource = DbtSource {
        start: TEXT_START,
        len: PAGE_SIZE,
        id: [7, 777, TEXT_OFF, 1234, FILE_SIZE],
    };
    const MID_SRC: DbtSource = DbtSource {
        start: MID_START,
        len: PAGE_SIZE,
        id: [7, 777, TEXT_OFF + PAGE_SIZE, 1234, FILE_SIZE],
    };
    const HIGH_SRC: DbtSource = DbtSource {
        start: HIGH_START,
        len: PAGE_SIZE,
        id: [7, 777, TEXT_OFF + 2 * PAGE_SIZE, 1234, FILE_SIZE],
    };
    const WRONG_BASE_SRC: DbtSource = DbtSource {
        start: TEXT_START + PAGE_SIZE,
        len: PAGE_SIZE,
        id: [7, 777, TEXT_OFF, 1234, FILE_SIZE],
    };

    let mut ro_p0 = Box::new(Page([0; 4096]));
    let mut ro_p1 = Box::new(Page([0; 4096]));
    ro_p0.0[0x10..0x18].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    ro_p1.0[0x20..0x28].copy_from_slice(&0x8877_6655_4433_2211u64.to_le_bytes());

    let mut low_page = Box::new(Page([0; 4096]));
    let mut mid_page = Box::new(Page([0; 4096]));
    let mut high_page = Box::new(Page([0; 4096]));

    let delta_low = (((RO_VA >> 12) as i64) - ((TEXT_START >> 12) as i64)) as u32;
    let enc_adrp = |rd: u32, imm: u32| -> u32 {
        let immlo = imm & 3;
        let immhi = (imm >> 2) & 0x7ffff;
        0x9000_0000 | (immlo << 29) | (immhi << 5) | rd
    };
    let low_code: [u32; 3] = [
        enc_adrp(0, delta_low),
        0xf940_0801, // ldr x1, [x0, #0x10]
        0xd400_0001, // svc #0
    ];
    for (i, w) in low_code.iter().enumerate() {
        low_page.0[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }

    let delta_high = (((RO_VA + PAGE_SIZE) >> 12) as i64 - (HIGH_START >> 12) as i64) as u32;
    let high_code: [u32; 4] = [
        enc_adrp(0, delta_high),
        0xf940_1001, // ldr x1, [x0, #0x20]
        0x5800_00c2, // ldr x2, [pc, #0x18] -> HIGH_START + 0x20
        0xd400_0001, // svc #0
    ];
    for (i, w) in high_code.iter().enumerate() {
        high_page.0[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    high_page.0[0x20..0x28].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());
    mid_page.0[0..4].copy_from_slice(&0xd400_0001u32.to_le_bytes());

    let mut mmu = Mmu::new();
    let mut map_page = |va: u64, page: &mut Page, p: u32| {
        unsafe {
            mmu.map(
                va,
                std::ptr::NonNull::new(page.0.as_mut_ptr()).unwrap(),
                PAGE_SIZE,
                p,
            )
        }
        .unwrap();
    };
    map_page(RO_VA, &mut ro_p0, prot::READ);
    map_page(RO_VA + PAGE_SIZE, &mut ro_p1, prot::READ);
    map_page(TEXT_START, &mut low_page, prot::READ | prot::EXEC);
    map_page(MID_START, &mut mid_page, prot::READ | prot::EXEC);
    map_page(HIGH_START, &mut high_page, prot::READ | prot::EXEC);

    let tmp_dir =
        std::env::temp_dir().join(format!("appine-same-base-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        trim_dbt_pool();
        let space = DbtSpace::new(0, regs).unwrap();
        space.set_immutable_sources(&[FULL_SRC]);
        assert_eq!(space.set_ro_sources(&[RO_SRC, FULL_SRC]), UnshareResult::Ok);
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        cpu.state_mut().pc = TEXT_START;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0x1122_3344_5566_7788);
        cpu.state_mut().pc = HIGH_START;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0x8877_6655_4433_2211);
        assert_eq!(cpu.state().x[2], 0xdead_beef_cafe_babe);

        // Export sub-ranges separately; ro_key is file-base hashed so RO_FOLDED blocks export!
        let img_low = space
            .export_source(&LOW_SRC, None, 1, 0)
            .expect("export low");
        let img_high = space
            .export_source(&HIGH_SRC, None, 1, 0)
            .expect("export high");
        assert_eq!(img_low.entry_count(), 1);
        assert_eq!(img_high.entry_count(), 1);

        // Merge disjoint sub-ranges into one unified image whose header source is FULL_SRC.
        let unified = img_low
            .merge(&img_high, &FULL_SRC, regs)
            .expect("merge disjoint sub-ranges");
        assert_eq!(unified.entry_count(), 2);

        // Unified image validates against FULL_SRC and LOW_SRC, but rejects WRONG_BASE_SRC.
        let unified = unified.validate(WRONG_BASE_SRC, regs).err().unwrap();
        let val_low = unified.validate(LOW_SRC, regs).ok().unwrap();
        let unified = val_low.into_inner();
        let val_full = unified.validate(FULL_SRC, regs).ok().unwrap();

        // Prewarming with LOW_SRC installs ONLY the block inside LOW_SRC.
        drop(dbt);
        drop(space);
        trim_dbt_pool();
        let low_only_space = DbtSpace::new(0, regs).unwrap();
        assert_eq!(
            low_only_space.set_ro_sources(&[RO_SRC, LOW_SRC, MID_SRC, HIGH_SRC]),
            UnshareResult::Ok
        );
        assert_eq!(
            low_only_space.prewarm_source(&mmu, &LOW_SRC, val_full.as_image()),
            Ok(1),
            "sub-range prewarm must install only records within LOW_SRC ({regs:?})"
        );
        assert_eq!(low_only_space.block_count(), 1);

        // Import mapped templates using LOW_SRC (sub-range); img->source keeps FULL_SRC bounds so
        // BOTH Browser (FULL_SRC) and split Renderer ([LOW_SRC, MID_SRC, HIGH_SRC]) get 100% hits!
        trim_dbt_pool();
        let path = tmp_dir.join(format!("unified-{regs:?}.dbt"));
        std::fs::write(&path, val_full.as_bytes()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mapped = unsafe {
            DbtCacheImage::from_trusted_file(file.as_raw_fd(), val_full.as_bytes().len())
        }
        .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(mapped, &LOW_SRC, regs, None),
            Ok(MappedTemplateImport::Loaded { entries: 2, .. })
        ));

        // Split Renderer space with [LOW_SRC, MID_SRC, HIGH_SRC] in both immutable and ro_sources:
        let split_space = DbtSpace::new(0, regs).unwrap();
        split_space.set_immutable_sources(&[LOW_SRC, MID_SRC, HIGH_SRC]);
        assert_eq!(
            split_space.set_ro_sources(&[RO_SRC, LOW_SRC, MID_SRC, HIGH_SRC]),
            UnshareResult::Ok
        );
        assert_eq!(
            split_space.prewarm_mapped_source(&FULL_SRC, 1 << 20),
            Ok(2),
            "bg prewarm must succeed across contiguous split immutable/ro sources ({regs:?})"
        );
        let mut split_dbt = Dbt::attach(&split_space, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_START;
        assert_eq!(split_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0x1122_3344_5566_7788);
        cpu.state_mut().pc = HIGH_START;
        assert_eq!(split_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0x8877_6655_4433_2211);
        assert_eq!(cpu.state().x[2], 0xdead_beef_cafe_babe);
        assert_eq!(
            split_dbt.stats().blocks,
            0,
            "zero live translations on split Renderer ({regs:?})"
        );

        // Browser space with FULL_SRC gets mapped direct staging + from_disk marking.
        let browser_space = DbtSpace::new(0, regs).unwrap();
        browser_space.set_immutable_sources(&[FULL_SRC]);
        assert_eq!(
            browser_space.set_ro_sources(&[RO_SRC, FULL_SRC]),
            UnshareResult::Ok
        );
        let mut browser_dbt = Dbt::attach(&browser_space, 0).unwrap();
        cpu.state_mut().pc = TEXT_START;
        assert_eq!(browser_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        cpu.state_mut().pc = HIGH_START;
        assert_eq!(browser_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(browser_dbt.stats().blocks, 2);
        assert_eq!(browser_dbt.stats().blocks_shared, 2);
        assert_eq!(
            browser_space.source_persist_counts(&[FULL_SRC]),
            (vec![2], vec![0]),
            "mapped direct hits must be marked from_disk ({regs:?})"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn relro_folded_blocks_persist_validate_prewarm_and_self_heal_on_hash_change() {
    use appine_engine::{MappedTemplateImport, UnshareResult, import_dbt_mapped_templates};
    use std::os::fd::AsRawFd;

    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();

    const TEXT_VA: u64 = 0x3100_0000;
    const RELRO_VA: u64 = 0x3102_0000; // RELRO above .text (standard ELF layout)
    const TEXT_SRC: DbtSource = DbtSource {
        start: TEXT_VA,
        len: 4096,
        id: [91, 910, 0, 1, 0x40000],
    };
    const HASH_1: u64 = 0x1122_3344_5566_7788;
    const HASH_2: u64 = 0x8877_6655_4433_2211;
    const RELRO_SRC_1: DbtSource = DbtSource {
        start: RELRO_VA,
        len: 4096,
        id: [91, 910, DbtSpace::RO_RELRO_FLAG, HASH_1, 4096],
    };
    const RELRO_SRC_2: DbtSource = DbtSource {
        start: RELRO_VA,
        len: 4096,
        id: [91, 910, DbtSpace::RO_RELRO_FLAG, HASH_2, 4096],
    };

    let tmp_dir =
        std::env::temp_dir().join(format!("appine-relro-disk-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);

    for regs in [DbtRegs::Default, DbtRegs::Go] {
        trim_dbt_pool();
        let mut text = Box::new(Page([0; 4096]));
        let mut relro = Box::new(Page([0; 4096]));

        // Block A @ TEXT_VA: reads GOT slot RELRO_VA + 0x20 (RELRO-folded).
        // Block B @ TEXT_VA + 0x40: pure ALU block (non-RELRO).
        let adrp_x8 = 0x9000_0008 | ((32u32 >> 2) << 5);
        let prog_a = [adrp_x8, 0xf940_1101, SVC]; // ldr x1, [x8, #0x20]; svc #0
        let prog_b = [0xd280_0541_u32, SVC]; // mov x1, #42; svc #0
        for (i, w) in prog_a.iter().enumerate() {
            text.0[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        for (i, w) in prog_b.iter().enumerate() {
            text.0[0x40 + i * 4..0x40 + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        relro.0[0x20..0x28].copy_from_slice(&0xaaaa_1111_bbbb_2222_u64.to_le_bytes());

        let mut mmu = Mmu::new();
        unsafe {
            mmu.map(
                TEXT_VA,
                NonNull::new(text.0.as_mut_ptr()).unwrap(),
                4096,
                prot::READ | prot::EXEC,
            )
            .unwrap();
            mmu.map(
                RELRO_VA,
                NonNull::new(relro.0.as_mut_ptr()).unwrap(),
                4096,
                prot::READ,
            )
            .unwrap();
        }
        let mut cpu = unsafe { Cpu::new(&mmu) };

        // 1. Run with RELRO_SRC_1 and export v2 `.dbt` image.
        let space1 = DbtSpace::new(0, regs).unwrap();
        space1.set_immutable_sources(&[TEXT_SRC]);
        assert_eq!(space1.set_ro_sources(&[RELRO_SRC_1]), UnshareResult::Ok);
        let mut dbt1 = Dbt::attach(&space1, 0).unwrap();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(dbt1.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0xaaaa_1111_bbbb_2222);
        cpu.state_mut().pc = TEXT_VA + 0x40;
        assert_eq!(dbt1.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 42);

        let img1 = space1
            .export_source(&TEXT_SRC, None, 1, 0)
            .expect("export RELRO image 1");
        assert_eq!(img1.entry_count(), 2);
        // Header relro_dep sits at bytes 112..136 (start, len, hash).
        let hdr_start = u64::from_le_bytes(img1.as_bytes()[112..120].try_into().unwrap());
        let hdr_len = u64::from_le_bytes(img1.as_bytes()[120..128].try_into().unwrap());
        let hdr_hash = u64::from_le_bytes(img1.as_bytes()[128..136].try_into().unwrap());
        assert_eq!((hdr_start, hdr_len, hdr_hash), (RELRO_VA, 4096, HASH_1));

        // Corrupted header relro (zeroing relro while RELRO_FOLDED record exists) must fail validate().
        let mut bad_bytes = img1.as_bytes().to_vec();
        bad_bytes[112..136].fill(0);
        sign(&mut bad_bytes);
        let bad_img = unsafe { DbtCacheImage::from_trusted_storage(bad_bytes) };
        assert!(bad_img.validate(TEXT_SRC, regs).is_err());

        let img1_for_merge =
            unsafe { DbtCacheImage::from_trusted_storage(img1.as_bytes().to_vec()) };
        let val1 = img1.validate(TEXT_SRC, regs).ok().unwrap();
        drop(dbt1);
        drop(space1);
        trim_dbt_pool();

        // 2. Prewarm without RELRO or with mismatched RELRO_SRC_2 skips Block A (installs only Block B = 1).
        let no_relro = DbtSpace::new(0, regs).unwrap();
        assert_eq!(no_relro.prewarm_validated_source(&mmu, &val1), Ok(1));

        let wrong_relro = DbtSpace::new(0, regs).unwrap();
        assert_eq!(
            wrong_relro.set_ro_sources(&[RELRO_SRC_2]),
            UnshareResult::Ok
        );
        assert_eq!(wrong_relro.prewarm_validated_source(&mmu, &val1), Ok(1));

        // 3. Prewarm with matching RELRO_SRC_1 installs BOTH blocks and runs with 0 live compiles!
        let ok_space = DbtSpace::new(0, regs).unwrap();
        assert_eq!(ok_space.set_ro_sources(&[RELRO_SRC_1]), UnshareResult::Ok);
        assert_eq!(ok_space.prewarm_validated_source(&mmu, &val1), Ok(2));
        let mut ok_dbt = Dbt::attach(&ok_space, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(ok_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0xaaaa_1111_bbbb_2222);
        assert_eq!(ok_dbt.stats().blocks, 0);

        // 4. Mapped zero-copy `.dbt` import + bg prewarm enforces RELRO hash match too.
        drop(ok_dbt);
        drop(ok_space);
        trim_dbt_pool();
        let path = tmp_dir.join(format!("relro-{regs:?}.dbt"));
        std::fs::write(&path, val1.as_bytes()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mapped =
            unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), val1.as_bytes().len()) }
                .unwrap();
        assert!(matches!(
            import_dbt_mapped_templates(mapped, &TEXT_SRC, regs, None),
            Ok(MappedTemplateImport::Loaded { entries: 2, .. })
        ));
        let m_pending = DbtSpace::new(0, regs).unwrap();
        m_pending.set_immutable_sources(&[TEXT_SRC]);
        // Before ld-musl mprotects GNU_RELRO, mapped prewarm defers so non-RELRO and RELRO
        // blocks are installed together in one unified batch once RELRO becomes read-only.
        assert_eq!(m_pending.prewarm_mapped_source(&TEXT_SRC, 1 << 20), Ok(0));
        assert_eq!(m_pending.set_ro_sources(&[RELRO_SRC_1]), UnshareResult::Ok);
        assert_eq!(m_pending.prewarm_mapped_source(&TEXT_SRC, 1 << 20), Ok(2));

        let m_wrong = DbtSpace::new(0, regs).unwrap();
        m_wrong.set_immutable_sources(&[TEXT_SRC]);
        assert_eq!(m_wrong.set_ro_sources(&[RELRO_SRC_2]), UnshareResult::Ok);
        assert_eq!(m_wrong.prewarm_mapped_source(&TEXT_SRC, 1 << 20), Ok(1));

        let m_ok = DbtSpace::new(0, regs).unwrap();
        m_ok.set_immutable_sources(&[TEXT_SRC]);
        assert_eq!(m_ok.set_ro_sources(&[RELRO_SRC_1]), UnshareResult::Ok);
        assert_eq!(m_ok.prewarm_mapped_source(&TEXT_SRC, 1 << 20), Ok(2));

        // 5. Simulate `.so` upgrade: RELRO value & hash change to HASH_2.
        //    Merging old img1 (HASH_1) with new img2 (HASH_2) must evict stale HASH_1 Block A,
        //    keep non-RELRO Block B from img1, and publish fresh HASH_2 Block A!
        drop(m_pending);
        drop(m_wrong);
        drop(m_ok);
        trim_dbt_pool();
        relro.0[0x20..0x28].copy_from_slice(&0xcccc_3333_dddd_4444_u64.to_le_bytes());
        let space2 = DbtSpace::new(0, regs).unwrap();
        space2.set_immutable_sources(&[TEXT_SRC]);
        assert_eq!(space2.set_ro_sources(&[RELRO_SRC_2]), UnshareResult::Ok);
        let mut dbt2 = Dbt::attach(&space2, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA; // Only run Block A in space2!
        assert_eq!(dbt2.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0xcccc_3333_dddd_4444);

        let img2 = space2
            .export_source(&TEXT_SRC, None, 1, 0)
            .expect("export RELRO image 2");
        assert_eq!(img2.entry_count(), 1);
        let merged = img1_for_merge
            .merge(&img2, &TEXT_SRC, regs)
            .expect("merge stale HASH_1 with fresh HASH_2");
        assert_eq!(merged.entry_count(), 2);
        let m_hash = u64::from_le_bytes(merged.as_bytes()[128..136].try_into().unwrap());
        assert_eq!(m_hash, HASH_2, "merged image must adopt newer RELRO hash");
        let val_merged = merged.validate(TEXT_SRC, regs).ok().unwrap();

        let healed = DbtSpace::new(0, regs).unwrap();
        assert_eq!(healed.set_ro_sources(&[RELRO_SRC_2]), UnshareResult::Ok);
        assert_eq!(healed.prewarm_validated_source(&mmu, &val_merged), Ok(2));
        let mut healed_dbt = Dbt::attach(&healed, 0).unwrap();
        cpu.tlb_flush();
        cpu.state_mut().pc = TEXT_VA;
        assert_eq!(healed_dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[1], 0xcccc_3333_dddd_4444);
        assert_eq!(healed_dbt.stats().blocks, 0);
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    trim_dbt_pool();
}

#[test]
fn seal_startup_closes_startup_tag_window_and_resets_on_pool_reuse() {
    use appine_engine::{MappedTemplateImport, import_dbt_mapped_templates};

    if !Dbt::is_supported() {
        return;
    }
    let _pool = lock_pool();
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const RECORD_FLAG_STARTUP: u32 = 1 << 3;
    const BASE: u64 = 0x94_0000;
    const N: usize = 16;
    let mut page = Box::new(Page([0; 4096]));
    for i in 0..N {
        let off = i * 8;
        page.0[off..off + 4].copy_from_slice(&movz_x0(i as u16).to_le_bytes());
        page.0[off + 4..off + 8].copy_from_slice(&SVC.to_le_bytes());
    }
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }
    let src = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        id: [0xb1, 0xb2, 0, 0xb4, PAGE_SIZE],
    };
    let run_range = |dbt: &mut Dbt, cpu: &mut Cpu, r: std::ops::Range<usize>| {
        for i in r {
            cpu.state_mut().pc = BASE + (i as u64) * 8;
            assert_eq!(dbt.run(cpu), Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], i as u64);
        }
    };

    // Blocks before seal_startup() get RECORD_FLAG_STARTUP; blocks after go to Tier 3.
    let img = {
        let space = DbtSpace::new(0x5ea1, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 0..6);
        space.seal_startup();
        run_range(&mut dbt, &mut cpu, 6..12);
        space.export_source(&src, None, 1, 0).unwrap()
    };
    let recs = parse_disk_records(img.as_bytes());
    assert_eq!(recs.len(), 12);
    let startup_pcs: Vec<usize> = recs
        .iter()
        .filter(|&&(_, f)| (f & RECORD_FLAG_STARTUP) != 0)
        .map(|&(pc, _)| ((pc - BASE) / 8) as usize)
        .collect();
    let non_startup_pcs: Vec<usize> = recs
        .iter()
        .filter(|&&(_, f)| (f & RECORD_FLAG_STARTUP) == 0)
        .map(|&(pc, _)| ((pc - BASE) / 8) as usize)
        .collect();
    assert_eq!(startup_pcs, vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(non_startup_pcs, vec![6, 7, 8, 9, 10, 11]);

    // Mapped prewarm installs only the 6 startup blocks (packed uint64_t batch slots).
    let tmp_path =
        std::env::temp_dir().join(format!("appine-seal-startup-{}.dbt", std::process::id()));
    std::fs::write(&tmp_path, img.as_bytes()).unwrap();
    let file = std::fs::File::open(&tmp_path).unwrap();
    let mapped = unsafe {
        DbtCacheImage::from_trusted_file(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            img.as_bytes().len(),
        )
    }
    .unwrap();
    let _ = std::fs::remove_file(&tmp_path);
    assert!(matches!(
        import_dbt_mapped_templates(mapped, &src, DbtRegs::Default, None),
        Ok(MappedTemplateImport::Loaded { entries: 12, .. })
    ));
    let pre = DbtSpace::new(0, DbtRegs::Default).unwrap();
    pre.set_immutable_sources(&[src]);
    assert_eq!(pre.prewarm_mapped_source(&src, 1 << 20), Ok(6));

    // Reusing the pooled space for key 0x5ea1 resets startup_sealed so fresh blocks tag startup.
    let img_reused = {
        let space = DbtSpace::new(0x5ea1, DbtRegs::Default).unwrap();
        let mut dbt = Dbt::attach(&space, 0).unwrap();
        let mut cpu = unsafe { Cpu::new(&mmu) };
        run_range(&mut dbt, &mut cpu, 12..16);
        space.export_source(&src, None, 1, 0).unwrap()
    };
    let recs_reused = parse_disk_records(img_reused.as_bytes());
    let new_startup = recs_reused
        .iter()
        .filter(|&&(pc, f)| pc >= BASE + 12 * 8 && (f & RECORD_FLAG_STARTUP) != 0)
        .count();
    assert_eq!(new_startup, 4);

    trim_dbt_pool();
}

#[test]
fn has_blocks_tracks_live_and_capacity_flushed_blocks() {
    unsafe extern "C" {
        fn appine_dbt_force_capacity_flush_for_test(dbt: *mut core::ffi::c_void);
    }
    if !Dbt::is_supported() {
        return;
    }
    let _pool = lock_pool();
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const BASE: u64 = 0x1000_0000;
    const BASE2: u64 = BASE + PAGE_SIZE;
    let mut page = Box::new(Page([0; 4096]));
    for i in 0..4usize {
        let off = i * 8;
        page.0[off..off + 4].copy_from_slice(&movz_x0(10 + i as u16).to_le_bytes());
        page.0[off + 4..off + 8].copy_from_slice(&SVC.to_le_bytes());
    }
    let mut page2 = Box::new(Page([0; 4096]));
    page2.0[0..4].copy_from_slice(&movz_x0(77).to_le_bytes());
    page2.0[4..8].copy_from_slice(&SVC.to_le_bytes());
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            BASE,
            NonNull::from(&mut *page).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
        mmu.map(
            BASE2,
            NonNull::from(&mut *page2).cast(),
            PAGE_SIZE,
            prot::READ | prot::EXEC,
        )
        .unwrap();
    }

    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    assert!(!space.has_blocks());
    assert_eq!(space.block_count(), 0);

    let mut dbt = Dbt::attach(&space, 0).unwrap();
    let mut cpu = unsafe { Cpu::new(&mmu) };
    for i in 0..4u64 {
        cpu.state_mut().pc = BASE + i * 8;
        assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], 10 + i);
    }
    assert!(space.has_blocks());
    assert_eq!(space.block_count(), 4);

    // Trigger a real capacity flush by running a fresh block on BASE2: the 4 blocks on BASE
    // move into flushed_items (flushed_live == 4) while BASE2 is the sole live block.
    unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
    cpu.state_mut().pc = BASE2;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 77);
    assert!(space.has_blocks());
    assert_eq!(space.block_count(), 5);

    // Retiring the sole live block on BASE2 leaves live == 0, flushed_live == 4.
    page2.0[0..4].copy_from_slice(&movz_x0(88).to_le_bytes());
    dbt.invalidate(&cpu, BASE2, PAGE_SIZE);
    assert!(space.has_blocks());
    assert_eq!(space.block_count(), 4);

    // Invalidating BASE clears flushed_live back to 0.
    for i in 0..4usize {
        let off = i * 8;
        page.0[off..off + 4].copy_from_slice(&movz_x0(99).to_le_bytes());
    }
    dbt.invalidate(&cpu, BASE, PAGE_SIZE);
    assert!(!space.has_blocks());
    assert_eq!(space.block_count(), 0);

    trim_dbt_pool();
}

#[test]
fn writable_exec_pages_skip_anon_template_arena() {
    if !Dbt::is_supported()
        || !run_isolated_disk_test("disk::writable_exec_pages_skip_anon_template_arena")
    {
        return;
    }
    appine_engine::install_fault_guard();
    trim_dbt_pool();

    const PAGE0: u64 = 0x78_0000; // rwxp
    const PAGE1: u64 = 0x78_1000; // r-xp
    const PAGE2: u64 = 0x78_2000; // rwxp
    const ADD_X0_1: u32 = 0x9100_0400; // add x0, x0, #1
    const RWX: u32 = prot::READ | prot::WRITE | prot::EXEC;
    const RX: u32 = prot::READ | prot::EXEC;

    let mut p0 = Box::new(Page([0; 4096]));
    let mut p1 = Box::new(Page([0; 4096]));
    let mut p2 = Box::new(Page([0; 4096]));
    // Pure rwxp block on PAGE0.
    write_page_words(&mut p0, 0x000, &[movz_x0(11), ADD_X0_1, SVC]);
    // Pure r-xp block on PAGE1.
    write_page_words(&mut p1, 0x100, &[movz_x0(22), ADD_X0_1, SVC]);
    // Cross-page block: starts at PAGE1 + 0xffc (r-xp), falls straight through into PAGE2 (rwxp).
    write_page_words(&mut p1, 0xffc, &[movz_x0(33)]);
    write_page_words(&mut p2, 0x000, &[ADD_X0_1, SVC]);

    let mut mmu = Mmu::new();
    unsafe {
        for (va, page, perms) in [
            (PAGE0, &mut p0, RWX),
            (PAGE1, &mut p1, RX),
            (PAGE2, &mut p2, RWX),
        ] {
            mmu.map(va, NonNull::from(&mut **page).cast(), PAGE_SIZE, perms)
                .unwrap();
        }
    }

    assert_eq!(appine_engine::dbt_template_stats(), (0, 0));

    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let mut dbt = Dbt::attach(&space, 0).unwrap();
    let mut cpu = unsafe { Cpu::new(&mmu) };

    // 1. Pure rwxp block executes normally without touching templates.arena.
    cpu.state_mut().pc = PAGE0;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 12);
    assert_eq!(appine_engine::dbt_template_stats(), (0, 0));

    // 2. Cross-page r-xp -> rwxp block executes normally without storing into templates.arena.
    cpu.state_mut().pc = PAGE1 + 0xffc;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 34);
    assert_eq!(appine_engine::dbt_template_stats(), (0, 0));

    // 3. Pure r-xp block still populates templates.arena as before.
    cpu.state_mut().pc = PAGE1 + 0x100;
    assert_eq!(dbt.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 23);
    let (anon_rx, stores_rx) = appine_engine::dbt_template_stats();
    assert!(anon_rx > 0);
    assert_eq!(stores_rx, 1);

    // 4. Making PAGE1 writable translates modified code accurately without storing into
    // templates.arena.
    mmu.protect(PAGE1, PAGE_SIZE, RWX).unwrap();
    write_page_words(&mut p1, 0x100, &[movz_x0(44), ADD_X0_1, SVC]);
    let space2 = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let mut dbt2 = Dbt::attach(&space2, 0).unwrap();
    cpu.state_mut().pc = PAGE1 + 0x100;
    assert_eq!(dbt2.run(&mut cpu), Exit::Svc { imm: 0 });
    assert_eq!(cpu.state().x[0], 45);
    assert_eq!(appine_engine::dbt_template_stats(), (anon_rx, stores_rx));

    trim_dbt_pool();
}
