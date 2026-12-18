//! Encoding of deltas, after git's [`diff-delta.c`](https://github.com/git/git/blob/master/diff-delta.c).
//!
//! The base is cut into blocks of [`WINDOW`] bytes, and each block is indexed by a rolling hash of its bytes.
//! The target is then scanned with the same hash over a window that moves one byte at a time: where the window's
//! hash names blocks of the base, the longest match among them is extended forward, and backward into the bytes
//! not yet written, and becomes a copy instruction; the bytes no match covers become insert instructions.

/// The bytes hashed together, as a block of the base and as the window over the target: git's `RABIN_WINDOW`.
const WINDOW: usize = 16;
/// The most base positions a hash bucket keeps: git's `HASH_LIMIT`. Beyond it, a bucket keeps positions spread
/// evenly over the base, so that a base with many equal blocks costs bounded time per target byte.
const MAX_BUCKET_LEN: usize = 64;
/// A match at least this long ends the search among a bucket's candidates, as git does.
const GOOD_ENOUGH_MATCH: usize = 4096;
/// The most bytes one copy instruction copies.
const MAX_COPY_LEN: usize = 0x10000;
/// The most bytes one insert instruction carries.
const MAX_INSERT_LEN: usize = 0x7f;
/// How far a match is extended backward over bytes not yet written: as far as one insert instruction reaches,
/// as git does. Bytes pending insertion beyond this reach are sure to be inserted, so they count toward the
/// size of the delta as soon as the scan passes them.
const MAX_BACKWARD_EXTENSION: usize = MAX_INSERT_LEN;

/// The rolling hash: a Rabin fingerprint of the window's bytes, with git's polynomial and tables.
mod rabin {
    use super::WINDOW;

    /// The polynomial `x^31 + …` the bytes are reduced by, as git uses it.
    const POLYNOMIAL: u64 = 0xab59_b4d1;
    const SHIFT: u32 = 23;
    /// `T[top]` reduces the bits `top` that a shift by one byte moves past bit 30.
    const T: [u32; 256] = {
        let mut table = [0; 256];
        let mut top = 0;
        while top < 256 {
            let mut reduced = (top as u64) << 31;
            let mut bit = 38;
            while bit >= 31 {
                if reduced & (1 << bit) != 0 {
                    reduced ^= POLYNOMIAL << (bit - 31);
                }
                bit -= 1;
            }
            table[top] = (reduced as u32) ^ ((top as u32) << 31);
            top += 1;
        }
        table
    };
    /// `U[byte]` is what `byte` contributes to the hash once `WINDOW - 1` bytes have followed it, to take it out
    /// of the hash as it leaves the window.
    const U: [u32; 256] = {
        let mut table = [0; 256];
        let mut byte = 0;
        while byte < 256 {
            let mut hash = push(0, byte as u8);
            let mut followed = 1;
            while followed < WINDOW {
                hash = push(hash, 0);
                followed += 1;
            }
            table[byte] = hash;
            byte += 1;
        }
        table
    };

    /// The hash of the bytes hashed into `hash`, followed by `byte`.
    const fn push(hash: u32, byte: u8) -> u32 {
        ((hash << 8) | byte as u32) ^ T[(hash >> SHIFT) as usize]
    }

    /// The hash of `window`.
    pub(super) fn of(window: &[u8]) -> u32 {
        window.iter().fold(0, |hash, &byte| push(hash, byte))
    }

    /// The hash of the window that `hash` was taken over, moved by one byte: `leaving` drops out at its start,
    /// and `entering` comes in at its end.
    pub(super) fn roll(hash: u32, leaving: u8, entering: u8) -> u32 {
        push(hash ^ U[leaving as usize], entering)
    }

    #[cfg(test)]
    pub(super) fn tables() -> (&'static [u32; 256], &'static [u32; 256]) {
        (&T, &U)
    }
}

/// A block of the base, as the index keeps it.
#[derive(Debug, Clone, Copy)]
struct Block {
    /// The hash of the block's bytes.
    hash: u32,
    /// Where the block starts in the base.
    offset: u32,
}

/// An index of the blocks of a base object, built once to encode any number of targets as deltas against it.
///
/// It is git's `delta_index`: every 16-byte block of the base, by the hash of its bytes, except that of a run
/// of blocks with the same hash only the first is kept, and a bucket of the hash table keeps at most 64 blocks.
/// Only the first 4 GiB of a base are indexed, as a copy instruction can't address beyond them.
#[derive(Debug, Clone)]
pub struct Index<'a> {
    base: &'a [u8],
    tables: std::borrow::Cow<'a, Tables>,
}

/// What an [`Index`] knows of its base, kept apart from the base so that whoever owns the base can keep its tables
/// beside it, as the delta search keeps those of the objects in its window.
#[derive(Debug, Clone)]
pub(crate) struct Tables {
    /// The length of the base the tables were built from.
    base_len: usize,
    /// The bucket of a hash is `hash & mask`.
    mask: u32,
    /// The blocks of bucket `b` are `blocks[buckets[b]..buckets[b + 1]]`, in the order they appear in the base.
    buckets: Vec<u32>,
    blocks: Vec<Block>,
}

impl Tables {
    /// Index the blocks of `base`.
    pub(crate) fn new(base: &[u8]) -> Self {
        let indexed = Index::addressable(base);
        let (whole_blocks, _rest) = indexed.as_chunks::<WINDOW>();
        let num_blocks = whole_blocks.len();
        let num_buckets = (num_blocks / 4).max(16).next_power_of_two();
        let mask = u32::try_from(num_buckets - 1).expect("at most 2^28 blocks in 4 GiB");

        let mut blocks = Vec::with_capacity(num_blocks);
        let mut previous_hash = None;
        for (offset, block) in (0..).step_by(WINDOW).zip(whole_blocks) {
            let hash = rabin::of(block);
            if previous_hash != Some(hash) {
                blocks.push(Block { hash, offset });
            }
            previous_hash = Some(hash);
        }
        // A stable sort keeps the blocks of each bucket in base order.
        blocks.sort_by_key(|block| block.hash & mask);

        let mut buckets = Vec::with_capacity(num_buckets + 1);
        let mut kept = Vec::with_capacity(blocks.len());
        let mut rest = blocks.as_slice();
        for bucket in 0..=mask {
            buckets.push(u32::try_from(kept.len()).expect("at most 2^28 blocks in 4 GiB"));
            let len = rest.iter().take_while(|block| block.hash & mask == bucket).count();
            let (all, after) = rest.split_at(len);
            rest = after;
            if all.len() <= MAX_BUCKET_LEN {
                kept.extend_from_slice(all);
            } else {
                kept.extend((0..MAX_BUCKET_LEN).map(|nth| all[nth * all.len() / MAX_BUCKET_LEN]));
            }
        }
        buckets.push(u32::try_from(kept.len()).expect("at most 2^28 blocks in 4 GiB"));
        kept.shrink_to_fit();

        Tables {
            base_len: base.len(),
            mask,
            buckets,
            blocks: kept,
        }
    }

    /// The bytes these tables hold on the heap.
    pub(crate) fn heap_size(&self) -> usize {
        self.buckets.capacity() * std::mem::size_of::<u32>() + self.blocks.capacity() * std::mem::size_of::<Block>()
    }
}

impl<'a> Index<'a> {
    /// Index the blocks of `base`.
    pub fn new(base: &'a [u8]) -> Self {
        Index {
            base,
            tables: std::borrow::Cow::Owned(Tables::new(base)),
        }
    }

    /// An index of `base` from `tables` built by [`Tables::new()`] from that same `base`.
    pub(crate) fn from_tables(base: &'a [u8], tables: &'a Tables) -> Self {
        assert_eq!(
            base.len(),
            tables.base_len,
            "tables are used with the base they were built from"
        );
        Index {
            base,
            tables: std::borrow::Cow::Borrowed(tables),
        }
    }

    /// The base object this index was built from.
    pub fn base(&self) -> &'a [u8] {
        self.base
    }

    /// The bytes this index holds on the heap, besides the base it borrows, to account for when many are kept.
    pub fn heap_size(&self) -> usize {
        self.tables.heap_size()
    }

    /// Append to `out` a delta that recreates `target` from the base, and return its size in bytes, or return `None`
    /// and leave `out` as it was if the delta would be larger than `max_size` or than `target` itself.
    ///
    /// The delta is in git's format: the base's size and the target's size, then copy and insert instructions,
    /// readable by git and by this crate wherever a pack entry holds a delta. The encoding stops as soon as the delta
    /// is known to exceed its bound, so a tight `max_size` makes a hopeless pair cheap.
    pub fn encode(&self, target: &[u8], max_size: usize, out: &mut Vec<u8>) -> Option<usize> {
        self.encode_within(target, max_size.min(target.len()), out)
    }

    /// Like [`encode()`](Self::encode()), bounded by `limit` alone.
    fn encode_within(&self, target: &[u8], limit: usize, out: &mut Vec<u8>) -> Option<usize> {
        let start = out.len();
        let written = self.write_delta(target, limit, start, out);
        if written.is_none() {
            out.truncate(start);
        }
        written
    }

    fn write_delta(&self, target: &[u8], limit: usize, start: usize, out: &mut Vec<u8>) -> Option<usize> {
        // The least the delta can come to with `pending` bytes waiting to be inserted, of which a later match can
        // take back no more than `MAX_BACKWARD_EXTENSION`: a lower bound, so that stopping when it exceeds the limit
        // never refuses a delta that would have fit.
        let exceeds_limit = |out: &Vec<u8>, pending: usize| {
            let inserted = pending.saturating_sub(MAX_BACKWARD_EXTENSION);
            out.len() - start + inserted + inserted.div_ceil(MAX_INSERT_LEN) > limit
        };
        write_size(out, self.base.len() as u64);
        write_size(out, target.len() as u64);
        if exceeds_limit(out, 0) {
            return None;
        }

        // `target[..insert_from]` is written; `target[insert_from..pos]` is to be inserted unless a match extends
        // backward over it; `hash` is that of the window `target[pos..pos + WINDOW]`, if the target holds one.
        let mut insert_from = 0;
        let mut pos = 0;
        let mut hash = if self.tables.blocks.is_empty() {
            None
        } else {
            target.get(..WINDOW).map(rabin::of)
        };
        while let Some(window_hash) = hash {
            if let Some(copy) = self.copy_at(window_hash, target, pos, insert_from) {
                write_inserts(out, &target[insert_from..copy.target_offset]);
                write_copies(out, copy.base_offset, copy.len);
                pos = copy.target_offset + copy.len;
                insert_from = pos;
                hash = target.get(pos..pos + WINDOW).map(rabin::of);
            } else {
                hash = target
                    .get(pos + WINDOW)
                    .map(|&entering| rabin::roll(window_hash, target[pos], entering));
                pos += 1;
            }
            if exceeds_limit(out, pos - insert_from) {
                return None;
            }
        }
        write_inserts(out, &target[insert_from..]);

        let written = out.len() - start;
        (written <= limit).then_some(written)
    }

    /// The longest match for the window at `target[pos..]`, whose hash is `hash`, extended backward over the bytes
    /// pending insertion, `target[insert_from..pos]`, by at most [`MAX_BACKWARD_EXTENSION`] bytes, if it is worth
    /// a copy instruction.
    fn copy_at(&self, hash: u32, target: &[u8], pos: usize, insert_from: usize) -> Option<Match> {
        let base = Self::addressable(self.base);
        let Tables {
            mask, buckets, blocks, ..
        } = &*self.tables;
        let bucket = (hash & mask) as usize;
        let candidates = &blocks[buckets[bucket] as usize..buckets[bucket + 1] as usize];

        let mut longest: Option<(usize, usize)> = None;
        for block in candidates.iter().filter(|block| block.hash == hash) {
            let base_offset = block.offset as usize;
            let len = common_prefix_len(&base[base_offset..], &target[pos..]);
            if longest.is_none_or(|(_, longest_len)| len > longest_len) {
                longest = Some((base_offset, len));
                if len >= GOOD_ENOUGH_MATCH {
                    break;
                }
            }
        }

        let (mut base_offset, mut len) = longest?;
        let reach = pos.saturating_sub(MAX_BACKWARD_EXTENSION).max(insert_from);
        let mut target_offset = pos;
        while target_offset > reach && base_offset > 0 && base[base_offset - 1] == target[target_offset - 1] {
            target_offset -= 1;
            base_offset -= 1;
            len += 1;
        }
        (copies_len(base_offset, len) < len).then_some(Match {
            target_offset,
            base_offset,
            len,
        })
    }

    /// The part of `base` that copy instructions, with their 32-bit offsets, can address.
    fn addressable(base: &[u8]) -> &[u8] {
        &base[..base.len().min(u32::MAX as usize)]
    }
}

/// Append to `out` a delta that recreates `target` from `base`, as [`Index::encode()`] does with an index built for
/// this one target.
pub fn encode(base: &[u8], target: &[u8], max_size: usize, out: &mut Vec<u8>) -> Option<usize> {
    Index::new(base).encode(target, max_size, out)
}

/// A range of the base that the target repeats at `target_offset`.
struct Match {
    target_offset: usize,
    base_offset: usize,
    len: usize,
}

/// The longest `n` for which `a[..n] == b[..n]`.
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    const CHUNK: usize = 32;
    let len = a.len().min(b.len());
    let mut equal = 0;
    while equal + CHUNK <= len && a[equal..equal + CHUNK] == b[equal..equal + CHUNK] {
        equal += CHUNK;
    }
    equal
        + a[equal..len]
            .iter()
            .zip(&b[equal..len])
            .take_while(|(a, b)| a == b)
            .count()
}

/// Write `size` as the delta header does: seven bits at a time, least significant first, the high bit set on all
/// bytes but the last.
fn write_size(out: &mut Vec<u8>, mut size: u64) {
    loop {
        let byte = (size & 0x7f) as u8;
        size >>= 7;
        if size == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Write instructions that insert `bytes`.
fn write_inserts(out: &mut Vec<u8>, bytes: &[u8]) {
    for chunk in bytes.chunks(MAX_INSERT_LEN) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
}

/// Write instructions that copy `len` bytes from `base_offset` in the base: one per [`MAX_COPY_LEN`] bytes, each
/// naming only the nonzero bytes of its offset and size, a size of `MAX_COPY_LEN` written as no size at all.
fn write_copies(out: &mut Vec<u8>, base_offset: usize, len: usize) {
    for (offset, len) in copies(base_offset, len) {
        let instruction = out.len();
        out.push(0);
        let mut flags = 0x80;
        for (nth, byte) in offset.to_le_bytes().into_iter().enumerate() {
            if byte != 0 {
                flags |= 1 << nth;
                out.push(byte);
            }
        }
        if len != MAX_COPY_LEN as u32 {
            for (nth, byte) in len.to_le_bytes().into_iter().take(3).enumerate() {
                if byte != 0 {
                    flags |= 0x10 << nth;
                    out.push(byte);
                }
            }
        }
        out[instruction] = flags;
    }
}

/// The size of the instructions [`write_copies()`] writes.
fn copies_len(base_offset: usize, len: usize) -> usize {
    let nonzero = |bytes: &[u8]| bytes.iter().filter(|byte| **byte != 0).count();
    copies(base_offset, len)
        .map(|(offset, len)| {
            let size_len = if len == MAX_COPY_LEN as u32 {
                0
            } else {
                nonzero(&len.to_le_bytes()[..3])
            };
            1 + nonzero(&offset.to_le_bytes()) + size_len
        })
        .sum()
}

/// The `(offset, len)` of each copy instruction that copies `len` bytes from `base_offset`.
fn copies(base_offset: usize, len: usize) -> impl Iterator<Item = (u32, u32)> {
    (0..len).step_by(MAX_COPY_LEN).map(move |done| {
        let offset = u32::try_from(base_offset + done).expect("copies stay within the addressable base");
        let len = u32::try_from((len - done).min(MAX_COPY_LEN)).expect("at most `MAX_COPY_LEN`");
        (offset, len)
    })
}

#[cfg(test)]
mod tests {
    use super::Index;

    /// Apply `delta` to `base` with the decoder packs are read with, checking the sizes its header declares.
    fn apply(base: &[u8], delta: &[u8]) -> Vec<u8> {
        let (base_size, base_size_len) = super::super::decode_header_size(delta).expect("a base size");
        let (result_size, result_size_len) =
            super::super::decode_header_size(&delta[base_size_len..]).expect("a result size");
        assert_eq!(base_size, base.len() as u64, "the header names the base's size");
        let mut result = vec![0; usize::try_from(result_size).expect("a result that fits in memory")];
        super::super::apply(base, &mut result, &delta[base_size_len + result_size_len..])
            .expect("the decoder accepts every delta the encoder writes");
        result
    }

    /// Some bytes in one of the shapes deltas meet: noise, a two-letter alphabet (many equal blocks),
    /// a run of one byte, or text made of a few words.
    fn bytes(rng: &mut fastrand::Rng) -> Vec<u8> {
        let len = match rng.u8(0..20) {
            0 => 0,
            1..=12 => rng.usize(0..512),
            13..=17 => rng.usize(512..8 * 1024),
            _ => rng.usize(8 * 1024..80 * 1024),
        };
        match rng.u8(0..4) {
            0 => std::iter::repeat_with(|| rng.u8(..)).take(len).collect(),
            1 => std::iter::repeat_with(|| if rng.bool() { b'a' } else { b'b' })
                .take(len)
                .collect(),
            2 => vec![rng.u8(..); len],
            _ => {
                const WORDS: &[&[u8]] = &[b"\"cert\": ", b"{", b"}", b"\n", b"sha256:", b"0f3a", b"polar", b", "];
                let mut text = Vec::with_capacity(len);
                while text.len() < len {
                    text.extend_from_slice(WORDS[rng.usize(..WORDS.len())]);
                }
                text.truncate(len);
                text
            }
        }
    }

    /// `base` changed by a few insertions, deletions, replacements and moved or duplicated ranges.
    fn edited(rng: &mut fastrand::Rng, base: &[u8]) -> Vec<u8> {
        let mut target = base.to_vec();
        for _ in 0..rng.usize(1..8) {
            let at = rng.usize(..=target.len());
            let longest = rng.usize(1..300);
            let len = rng.usize(..=(target.len() - at).min(longest));
            match rng.u8(0..4) {
                0 => {
                    let inserted = bytes(rng);
                    target.splice(at..at, inserted.into_iter().take(len.max(1)));
                }
                1 => {
                    target.drain(at..at + len);
                }
                2 => {
                    let replacement: Vec<u8> = std::iter::repeat_with(|| rng.u8(..)).take(len).collect();
                    target.splice(at..at + len, replacement);
                }
                _ => {
                    let moved: Vec<u8> = target.drain(at..at + len).collect();
                    let to = rng.usize(..=target.len());
                    if rng.bool() {
                        target.splice(to..to, moved.iter().copied());
                        target.splice(to..to, moved);
                    } else {
                        target.splice(to..to, moved);
                    }
                }
            }
        }
        target
    }

    /// A base and a target, and what makes them related.
    fn arbitrary_pair(rng: &mut fastrand::Rng) -> (&'static str, Vec<u8>, Vec<u8>) {
        let base = bytes(rng);
        match rng.u8(0..8) {
            0 => ("empty target", base, Vec::new()),
            1 => ("identical", base.clone(), base),
            2 => ("unrelated", base, bytes(rng)),
            3 => ("empty base", Vec::new(), bytes(rng)),
            4 => {
                let target = base.repeat(rng.usize(2..5));
                ("base repeated", base, target)
            }
            5 => {
                let start = rng.usize(..=base.len());
                let end = rng.usize(start..=base.len());
                let target = base[start..end].to_vec();
                ("a slice of the base", base, target)
            }
            _ => {
                let target = edited(rng, &base);
                ("edited", base, target)
            }
        }
    }

    /// The seeds the property tests run under: fixed, so a failure can be reproduced, and many, so that
    /// each property meets thousands of inputs.
    fn seeds() -> impl Iterator<Item = u64> {
        0..3000
    }

    #[test]
    fn applying_a_delta_to_its_base_gives_back_the_target() {
        let mut out = Vec::new();
        for seed in seeds() {
            let mut rng = fastrand::Rng::with_seed(seed);
            let (what, base, target) = arbitrary_pair(&mut rng);
            out.clear();
            let written = Index::new(&base)
                .encode_within(&target, usize::MAX, &mut out)
                .expect("without a limit, there is always a delta");
            assert_eq!(written, out.len(), "the size returned is the size written");
            assert!(
                apply(&base, &out) == target,
                "seed {seed} ({what}): the delta recreates the target (base {} bytes, target {} bytes)",
                base.len(),
                target.len()
            );
        }
    }

    #[test]
    fn a_delta_is_kept_exactly_when_it_fits_its_bound() {
        let mut unbounded = Vec::new();
        for seed in seeds() {
            let mut rng = fastrand::Rng::with_seed(seed);
            let (what, base, target) = arbitrary_pair(&mut rng);
            let index = Index::new(&base);
            unbounded.clear();
            index
                .encode_within(&target, usize::MAX, &mut unbounded)
                .expect("without a limit, there is always a delta");

            let max_size = match rng.u8(0..3) {
                0 => rng.usize(..=unbounded.len() + 8),
                1 => unbounded.len(),
                _ => usize::MAX,
            };
            let prefix_len = rng.usize(..4);
            let prefix: Vec<u8> = std::iter::repeat_with(|| rng.u8(..)).take(prefix_len).collect();
            let mut out = prefix.clone();
            let bound = max_size.min(target.len());
            match index.encode(&target, max_size, &mut out) {
                Some(written) => {
                    assert!(
                        written <= bound,
                        "seed {seed} ({what}): a delta of {written} bytes is within its bound of {bound}"
                    );
                    assert!(
                        out[..prefix.len()] == prefix[..] && out[prefix.len()..] == unbounded[..],
                        "seed {seed} ({what}): the bounded delta is appended, and is the one written without a bound"
                    );
                }
                None => {
                    assert!(
                        unbounded.len() > bound,
                        "seed {seed} ({what}): a delta of {} bytes fits within {bound}, so it is kept",
                        unbounded.len()
                    );
                    assert_eq!(
                        out, prefix,
                        "seed {seed} ({what}): nothing is appended when no delta is kept"
                    );
                }
            }
        }
    }

    #[test]
    fn rolling_the_hash_is_hashing_the_window_afresh() {
        let mut rng = fastrand::Rng::with_seed(0);
        let bytes: Vec<u8> = std::iter::repeat_with(|| rng.u8(..)).take(4096).collect();
        let mut hash = super::rabin::of(&bytes[..super::WINDOW]);
        for (pos, window) in bytes.windows(super::WINDOW + 1).enumerate() {
            hash = super::rabin::roll(hash, window[0], window[super::WINDOW]);
            assert_eq!(
                hash,
                super::rabin::of(&window[1..]),
                "at {pos}, the rolled hash is the hash of the window"
            );
        }
    }

    #[test]
    fn the_hash_tables_are_gits() {
        let (t, u) = super::rabin::tables();
        assert_eq!(
            t[..6],
            [
                0x0000_0000,
                0xab59_b4d1,
                0x56b3_69a2,
                0xfdea_dd73,
                0x063f_6795,
                0xad66_d344
            ],
            "the reduction table begins as git's `T` does"
        );
        assert_eq!(
            u[..6],
            [
                0x0000_0000,
                0x7eb5_200d,
                0x5633_f4cb,
                0x2886_d4c6,
                0x073e_5d47,
                0x798b_7d4a
            ],
            "the table that takes a byte out of the window begins as git's `U` does"
        );
    }

    #[test]
    fn copies_longer_than_one_instruction_are_split() {
        let base: Vec<u8> = (0..200_000u32)
            .map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let mut target = base.clone();
        target[150_000] ^= 0xff;
        let mut out = Vec::new();
        let written = Index::new(&base)
            .encode(&target, target.len(), &mut out)
            .expect("one changed byte in 200 KB is a small delta");
        assert!(written < 64, "a few copies and one insertion: {written} bytes");
        assert!(apply(&base, &out) == target, "the delta recreates the target");
    }
}
