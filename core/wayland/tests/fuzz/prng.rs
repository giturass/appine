//! Deterministic SplitMix64 PRNG and fuzz-input generators (zero external dependencies).

/// Fast, deterministic 64-bit SplitMix64 PRNG.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    pub fn next_u16(&mut self) -> u16 {
        (self.next_u64() >> 48) as u16
    }

    pub fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    pub fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }

    /// Returns `true` with probability `num / den`.
    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        debug_assert!(den > 0);
        (self.next_u64() % den) < num
    }

    /// Uniform integer in `0..upper` (panics if `upper == 0`).
    pub fn gen_usize(&mut self, upper: usize) -> usize {
        assert!(upper > 0);
        (self.next_u64() % (upper as u64)) as usize
    }

    /// Uniform integer in `lo..=hi`.
    pub fn gen_i32_range(&mut self, lo: i32, hi: i32) -> i32 {
        assert!(lo <= hi);
        let span = (hi as i64 - lo as i64) as u64;
        if span == u64::MAX {
            return self.next_u32() as i32;
        }
        (lo as i64 + (self.next_u64() % (span + 1)) as i64) as i32
    }

    pub fn choose<'a, T>(&mut self, slice: &'a [T]) -> Option<&'a T> {
        (!slice.is_empty()).then(|| &slice[self.gen_usize(slice.len())])
    }

    /// Picks a copyable element from a non-empty slice.
    pub fn pick<T: Copy>(&mut self, slice: &[T]) -> T {
        slice[self.gen_usize(slice.len())]
    }

    /// Returns an `i32` biased toward boundary values (`0`, `±1`, small, `i32::MIN`/`MAX`).
    pub fn boundary_i32(&mut self) -> i32 {
        match self.gen_usize(12) {
            0 => 0,
            1 => 1,
            2 => -1,
            3 => i32::MIN,
            4 => i32::MAX,
            5 => i32::MIN + 1,
            6 => i32::MAX - 1,
            7 => self.gen_i32_range(-32, 32),
            8 => self.gen_i32_range(0, 640),
            9 => self.gen_i32_range(-2000, 2000),
            10 => 0x4000_0000,
            _ => self.next_u32() as i32,
        }
    }

    /// Returns a `u32` biased toward boundary values.
    pub fn boundary_u32(&mut self) -> u32 {
        match self.gen_usize(10) {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => u32::MAX,
            4 => u32::MAX - 1,
            5 => 0xfeff_ffff,
            6 => 0xff00_0000,
            7 => self.gen_usize(64) as u32,
            8 => self.gen_usize(4096) as u32,
            _ => self.next_u32(),
        }
    }

    /// Returns an `f64` biased toward coordinates and non-finite edge values.
    pub fn boundary_f64(&mut self) -> f64 {
        match self.gen_usize(10) {
            0 => 0.0,
            1 => -0.0,
            2 => -1000.0,
            3 => 10_000.0,
            4 => f64::NAN,
            5 => f64::INFINITY,
            6 => f64::NEG_INFINITY,
            7 => (self.gen_i32_range(-64, 1280) as f64) + 0.25,
            8 => (self.gen_i32_range(0, 600) as f64) + 0.5,
            _ => (self.boundary_i32() as f64) / 256.0,
        }
    }

    pub fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let word = self.next_u64().to_ne_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }

    pub fn gen_bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = if max_len == 0 {
            0
        } else {
            self.gen_usize(max_len + 1)
        };
        let mut out = vec![0u8; len];
        self.fill_bytes(&mut out);
        out
    }

    /// Generates UTF-8 strings covering empty, ASCII, CJK/emoji, control chars, and long strings.
    pub fn gen_string(&mut self, max_len: usize) -> String {
        match self.gen_usize(8) {
            0 => String::new(),
            1 => "a".to_owned(),
            2 => "hello world\n\r\t".to_owned(),
            3 => "中文测试🦀🚀éàü".to_owned(),
            4 => "text/plain;charset=utf-8".to_owned(),
            5 => "UTF8_STRING".to_owned(),
            6 => {
                let len = self.gen_usize(max_len.clamp(1, 256));
                (0..len)
                    .map(|_| (b' ' + (self.next_u8() % 95)) as char)
                    .collect()
            }
            _ => {
                let len = self.gen_usize(max_len.max(1));
                let ch = self.pick(&['x', '中', '🦀', '\n']);
                let repeats = (len / ch.len_utf8()).max(1);
                ch.to_string().repeat(repeats)
            }
        }
    }

    /// Applies 1..=4 random byte/header mutations to a wire message buffer.
    pub fn mutate_bytes(&mut self, buf: &mut Vec<u8>) {
        let ops = 1 + self.gen_usize(4);
        for _ in 0..ops {
            if buf.is_empty() {
                let extra = self.gen_usize(16) + 1;
                buf.resize(extra, 0);
                self.fill_bytes(buf);
                continue;
            }
            match self.gen_usize(6) {
                0 => {
                    let idx = self.gen_usize(buf.len());
                    buf[idx] ^= 1u8 << self.gen_usize(8);
                }
                1 => {
                    let idx = self.gen_usize(buf.len());
                    buf[idx] = match self.gen_usize(5) {
                        0 => 0x00,
                        1 => 0xff,
                        2 => 0x7f,
                        3 => 0x80,
                        _ => self.next_u8(),
                    };
                }
                2 if buf.len() >= 8 => {
                    let widx = self.gen_usize(buf.len() / 4) * 4;
                    buf[widx..widx + 4].copy_from_slice(&self.boundary_u32().to_ne_bytes());
                }
                3 if buf.len() > 1 => {
                    let new_len = self.gen_usize(buf.len());
                    buf.truncate(new_len);
                }
                4 => {
                    let extra = 1 + self.gen_usize(24);
                    let start = buf.len();
                    buf.resize(start + extra, 0);
                    self.fill_bytes(&mut buf[start..]);
                }
                _ if buf.len() >= 4 => {
                    let a = self.gen_usize(buf.len());
                    let b = self.gen_usize(buf.len());
                    buf.swap(a, b);
                }
                _ => {}
            }
        }
    }
}
