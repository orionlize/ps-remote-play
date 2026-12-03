// SPDX-License-Identifier: AGPL-3.0-only
//! Packet-level forward error correction: a systematic Reed-Solomon erasure
//! code over GF(2^8) built from a Cauchy matrix.
//!
//! A block has `k` data shards (indices `0..k`) and any number of parity
//! shards (indices `k..`, up to [`MAX_SHARDS`] in all), all the same length.
//! Any `k` of them rebuild the data. Parity shard `k + p` depends only on
//! `k` and `p`, never on how many parity shards there are, so the sender can
//! make more of them later (a retransmission asked for after a loss) and
//! each new one is as good as a missing data shard.
//!
//! Row `p` of the parity matrix is `1 / (x_p + y_j)` with `x_p = k + p` and
//! `y_j = j`: all distinct, so every square submatrix is a Cauchy matrix and
//! invertible, which is what makes any `k` shards enough.

use std::sync::OnceLock;

/// Data plus parity shards in one block: GF(2^8) has 256 distinct points.
pub const MAX_SHARDS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecError {
    /// Fewer than `k` shards: the block can't be rebuilt.
    TooFew { have: usize, need: usize },
    /// Shards of different lengths, or a shard index out of range.
    Malformed,
}

impl std::fmt::Display for FecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FecError::TooFew { have, need } => write!(f, "{have} shards of the {need} needed"),
            FecError::Malformed => f.write_str("malformed shards"),
        }
    }
}

impl std::error::Error for FecError {}

struct Tables {
    exp: [u8; 512],
    log: [u8; 256],
    /// `mul[a][b] = a * b`: one row per factor, so multiplying a whole shard
    /// by a constant is a lookup per byte.
    mul: Box<[[u8; 256]; 256]>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        // x^8 + x^4 + x^3 + x^2 + 1, the usual primitive polynomial.
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255 {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        let mut mul = Box::new([[0u8; 256]; 256]);
        for a in 1..256 {
            for b in 1..256 {
                mul[a][b] = exp[log[a] as usize + log[b] as usize];
            }
        }
        Tables { exp, log, mul }
    })
}

fn mul(a: u8, b: u8) -> u8 {
    tables().mul[a as usize][b as usize]
}

fn inv(a: u8) -> u8 {
    debug_assert_ne!(a, 0);
    let t = tables();
    t.exp[255 - t.log[a as usize] as usize]
}

/// The parity matrix entry for parity row `p` and data column `j`.
fn coefficient(k: usize, p: usize, j: usize) -> u8 {
    inv(((k + p) as u8) ^ (j as u8))
}

/// `dst ^= c * src`, byte by byte.
fn mul_add(dst: &mut [u8], src: &[u8], c: u8) {
    match c {
        0 => {}
        1 => dst.iter_mut().zip(src).for_each(|(d, s)| *d ^= s),
        _ => {
            let row = &tables().mul[c as usize];
            dst.iter_mut()
                .zip(src)
                .for_each(|(d, s)| *d ^= row[*s as usize]);
        }
    }
}

/// Writes parity shard `k + p` of the block `data` (`k = data.len()` shards
/// of `out.len()` bytes each) into `out`.
pub fn encode_parity(data: &[&[u8]], p: usize, out: &mut [u8]) -> Result<(), FecError> {
    let k = data.len();
    if k == 0 || k + p >= MAX_SHARDS || data.iter().any(|d| d.len() != out.len()) {
        return Err(FecError::Malformed);
    }
    out.fill(0);
    for (j, d) in data.iter().enumerate() {
        mul_add(out, d, coefficient(k, p, j));
    }
    Ok(())
}

/// Rebuilds the missing data shards of a block in place. `shards[i]` is
/// shard `i` (data below `k`, parity from `k`) if it arrived. Parity shards
/// are left as they are.
pub fn reconstruct(k: usize, shards: &mut [Option<Vec<u8>>]) -> Result<(), FecError> {
    if k == 0 || k > shards.len() || shards.len() > MAX_SHARDS {
        return Err(FecError::Malformed);
    }
    let len = shards
        .iter()
        .flatten()
        .map(Vec::len)
        .next()
        .ok_or(FecError::TooFew { have: 0, need: k })?;
    if shards.iter().flatten().any(|s| s.len() != len) {
        return Err(FecError::Malformed);
    }
    let missing: Vec<usize> = (0..k).filter(|&j| shards[j].is_none()).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let parity: Vec<usize> = (k..shards.len())
        .filter(|&i| shards[i].is_some())
        .take(missing.len())
        .collect();
    if parity.len() < missing.len() {
        let have = shards.iter().flatten().count();
        return Err(FecError::TooFew { have, need: k });
    }

    // Syndromes: each parity shard minus what the data we have put into it
    // leaves exactly the missing data's share.
    let mut syndromes: Vec<Vec<u8>> = parity
        .iter()
        .map(|&i| {
            let p = i - k;
            let mut s = shards[i].clone().unwrap();
            for j in 0..k {
                if let Some(d) = &shards[j] {
                    mul_add(&mut s, d, coefficient(k, p, j));
                }
            }
            s
        })
        .collect();

    // Solve A x = s, A[r][c] = coefficient(parity r, missing c): invert A.
    let e = missing.len();
    let mut a: Vec<Vec<u8>> = parity
        .iter()
        .map(|&i| missing.iter().map(|&j| coefficient(k, i - k, j)).collect())
        .collect();
    let a_inv = invert(&mut a).ok_or(FecError::Malformed)?;
    for (c, &j) in missing.iter().enumerate() {
        let mut out = vec![0u8; len];
        for r in 0..e {
            mul_add(&mut out, &syndromes[r], a_inv[c][r]);
        }
        shards[j] = Some(out);
    }
    syndromes.clear();
    Ok(())
}

/// Gauss-Jordan inversion over GF(2^8); None if singular (never for a
/// Cauchy matrix).
fn invert(a: &mut [Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    let n = a.len();
    let mut inv_m: Vec<Vec<u8>> = (0..n)
        .map(|i| (0..n).map(|j| u8::from(i == j)).collect())
        .collect();
    for col in 0..n {
        let pivot = (col..n).find(|&r| a[r][col] != 0)?;
        a.swap(col, pivot);
        inv_m.swap(col, pivot);
        let f = inv(a[col][col]);
        for j in 0..n {
            a[col][j] = mul(a[col][j], f);
            inv_m[col][j] = mul(inv_m[col][j], f);
        }
        for r in 0..n {
            if r != col && a[r][col] != 0 {
                let f = a[r][col];
                for j in 0..n {
                    let (x, y) = (a[col][j], inv_m[col][j]);
                    a[r][j] ^= mul(f, x);
                    inv_m[r][j] ^= mul(f, y);
                }
            }
        }
    }
    Some(inv_m)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small xorshift, so the tests need no crates and repeat exactly.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn block(rng: &mut Rng, k: usize, m: usize, len: usize) -> Vec<Vec<u8>> {
        let data: Vec<Vec<u8>> = (0..k)
            .map(|_| (0..len).map(|_| rng.next() as u8).collect())
            .collect();
        let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
        let mut all = data.clone();
        for p in 0..m {
            let mut out = vec![0u8; len];
            encode_parity(&refs, p, &mut out).unwrap();
            all.push(out);
        }
        all
    }

    #[test]
    fn field_arithmetic() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1, "{a}");
            assert_eq!(mul(a, 1), a);
            assert_eq!(mul(a, 0), 0);
        }
        // Distributive over XOR (addition).
        assert_eq!(mul(7, 3 ^ 9), mul(7, 3) ^ mul(7, 9));
    }

    #[test]
    fn any_k_shards_rebuild_the_data() {
        let mut rng = Rng(0x9e3779b97f4a7c15);
        for &(k, m) in &[
            (1, 1),
            (1, 3),
            (2, 1),
            (5, 3),
            (16, 4),
            (48, 16),
            (64, 64),
            (200, 55),
        ] {
            for _ in 0..20 {
                let all = block(&mut rng, k, m, 34);
                // Drop up to m shards, anywhere.
                let drop = rng.below(m + 1);
                let mut shards: Vec<Option<Vec<u8>>> = all.iter().cloned().map(Some).collect();
                for _ in 0..drop {
                    let i = rng.below(k + m);
                    shards[i] = None;
                }
                reconstruct(k, &mut shards).unwrap();
                for j in 0..k {
                    assert_eq!(
                        shards[j].as_ref().unwrap(),
                        &all[j],
                        "k {k} m {m} shard {j}"
                    );
                }
            }
        }
    }

    #[test]
    fn parity_made_later_matches() {
        // Parity p is the same whether the block was made with 2 parity
        // shards or 10; a late one replaces any lost shard.
        let mut rng = Rng(42);
        let all = block(&mut rng, 8, 10, 20);
        let few = &all[..10];
        let mut shards: Vec<Option<Vec<u8>>> = few.iter().cloned().map(Some).collect();
        shards.resize(18, None);
        // Lose three data shards; the two early parity shards aren't enough.
        shards[0] = None;
        shards[3] = None;
        shards[7] = None;
        assert_eq!(
            reconstruct(8, &mut shards.clone()),
            Err(FecError::TooFew { have: 7, need: 8 })
        );
        // Parity shard 9 (index 17) comes later.
        shards[17] = Some(all[17].clone());
        reconstruct(8, &mut shards).unwrap();
        assert_eq!(shards[0].as_ref().unwrap(), &all[0]);
        assert_eq!(shards[7].as_ref().unwrap(), &all[7]);
    }

    #[test]
    fn bad_input_is_refused() {
        let mut out = [0u8; 4];
        assert_eq!(encode_parity(&[], 0, &mut out), Err(FecError::Malformed));
        assert_eq!(
            encode_parity(&[&[1, 2, 3]], 0, &mut out),
            Err(FecError::Malformed)
        );
        let mut shards = vec![Some(vec![1, 2]), Some(vec![1])];
        assert_eq!(reconstruct(1, &mut shards), Err(FecError::Malformed));
        let mut none: Vec<Option<Vec<u8>>> = vec![None, None];
        assert_eq!(
            reconstruct(1, &mut none),
            Err(FecError::TooFew { have: 0, need: 1 })
        );
    }
}
