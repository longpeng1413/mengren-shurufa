//! 零外部依赖的确定性伪随机数生成器（SplitMix64），支持按固定种子位级复现任意轮次。

pub(super) struct Prng {
    state: u64,
}

impl Prng {
    pub fn from_seed(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn derive(base_seed: u64, round: u64) -> (u64, Self) {
        let mut mixer = Self::from_seed(base_seed ^ round.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let seed = mixer.next_u64();
        (seed, Self::from_seed(seed))
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn range(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper_exclusive
    }

    pub fn between(&mut self, low: usize, high_inclusive: usize) -> usize {
        if high_inclusive <= low {
            return low;
        }
        low + self.range(high_inclusive - low + 1)
    }

    pub fn chance(&mut self, numerator: u32, denominator: u32) -> bool {
        if denominator == 0 {
            return false;
        }
        (self.next_u64() % u64::from(denominator)) < u64::from(numerator)
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for idx in (1..items.len()).rev() {
            let pick = self.range(idx + 1);
            items.swap(idx, pick);
        }
    }
}
