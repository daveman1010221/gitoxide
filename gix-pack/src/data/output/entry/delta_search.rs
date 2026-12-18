//! The delta search of [`Mode::DeltaCompression`](super::iter_from_counts::Mode::DeltaCompression), after `git`'s
//! [`builtin/pack-objects.c`](https://github.com/git/git/blob/master/builtin/pack-objects.c): its sort, its window,
//! its depth limit and its rules for when a delta is worth it, without its reuse of deltas from existing packs.
use std::{
    collections::VecDeque,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use gix_error::{Result, ResultExt, message};
use gix_hash::ObjectId;
use gix_parallel as parallel;

use crate::data::{
    delta::{Index, Tables},
    output,
};

/// Objects smaller than this are stored whole and are no base either, as `git` does.
const MIN_SIZE: usize = 50;
/// Objects larger than this are stored whole and are no base either: `git`'s default `core.bigFileThreshold`.
const BIG_FILE_THRESHOLD: usize = 512 * 1024 * 1024;
/// A segment, searched on its own, holds at least this many window lengths of objects, so that the objects at its
/// start, which have fewer objects before them to try, are few.
const SEGMENT_WINDOWS: usize = 64;
/// The fewest objects a segment holds.
const MIN_SEGMENT_LEN: usize = 1024;

/// What the search knows of each counted object before it starts.
#[derive(Debug, Default, Clone, Copy)]
struct Meta {
    /// `None` if the object is missing.
    kind: Option<gix_object::Kind>,
    size: u64,
    name_hash: u32,
}

/// The order in which objects are searched and written, and the segments that are searched independently.
pub(crate) struct Plan {
    /// Indices into the counts, in the order their entries are produced.
    order: Vec<u32>,
    /// What is known of each count, by its index.
    metas: Vec<Meta>,
    /// Ranges of `order`, each searched on its own.
    pub segments: Vec<Range<usize>>,
}

/// The last sixteen characters of a name or a path that aren't whitespace.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tail {
    bytes: [u8; 16],
    len: u8,
}

impl Tail {
    fn of(name: &[u8]) -> Self {
        let mut tail = Tail::default();
        tail.extend(name);
        tail
    }

    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    fn extend(&mut self, name: &[u8]) {
        for &c in name.iter().filter(|c| !c.is_ascii_whitespace()) {
            if self.len as usize == self.bytes.len() {
                self.bytes.copy_within(1.., 0);
                self.len -= 1;
            }
            self.bytes[self.len as usize] = c;
            self.len += 1;
        }
    }

    /// The path of `name` in the tree whose path this is, or `name` alone if this is the path of a root.
    fn joined(&self, name: &Tail) -> Tail {
        let mut path = *self;
        if path.len != 0 {
            path.extend(b"/");
        }
        path.extend(name.bytes());
        path
    }
}

/// `git`'s `pack_name_hash()` of an object's path: a number that sorts paths by their last sixteen characters that
/// aren't whitespace, the last counting most, so that versions of a file sort together, and files ending in `.json`.
fn name_hash(name: &[u8]) -> u32 {
    name.iter()
        .filter(|c| !c.is_ascii_whitespace())
        .fold(0u32, |hash, &c| (hash >> 2).wrapping_add(u32::from(c) << 24))
}

/// The number `git` gives an object's kind, which its sort is by.
fn type_number(kind: gix_object::Kind) -> u8 {
    match kind {
        gix_object::Kind::Commit => 1,
        gix_object::Kind::Tree => 2,
        gix_object::Kind::Blob => 3,
        gix_object::Kind::Tag => 4,
    }
}

impl Plan {
    /// Read each of `counts` from `db` to learn its kind and size, and give each object the path it has through the
    /// first tree among `counts` that names it, then sort and segment them for a search with `window`.
    ///
    /// This reads every object once, and the search reads each again: the trees are needed for the paths, and
    /// [`Find`](crate::Find) has no way to learn an object's size without reading it. Besides what the search
    /// needs, this holds some 80 bytes per object, and the ids of all objects.
    pub fn new<Find>(counts: &[output::Count], db: &Find, thread_limit: Option<usize>, window: u32) -> Result<Self>
    where
        Find: crate::Find + Send + Clone,
    {
        let index_by_id: gix_hashtable::HashMap<ObjectId, u32> = counts
            .iter()
            .enumerate()
            .map(|(index, count)| {
                (
                    count.id,
                    u32::try_from(index).expect("a pack holds at most 2^32 objects"),
                )
            })
            .collect();
        // Each object's place: the first tree in `counts` that names it, and the first of its entries that does,
        // as `(tree index << 32) | entry index`, whatever the order in which the threads read the trees.
        let places: Vec<AtomicU64> = counts.iter().map(|_| AtomicU64::new(u64::MAX)).collect();
        // The names of entries that were the first place of their object when read, by place.
        let names = parking_lot::Mutex::new(Vec::<(u32, u64, Tail)>::new());
        let mut metas = vec![Meta::default(); counts.len()];

        let chunk_size = 1000;
        parallel::in_parallel_if(
            || counts.len() > 4_000,
            counts.chunks(chunk_size).zip(metas.chunks_mut(chunk_size)).enumerate(),
            thread_limit,
            |_n| (Vec::<u8>::new(), Vec::<(u32, u64, Tail)>::new()),
            {
                let (index_by_id, places, names, db) = (&index_by_id, &places, &names, db.clone());
                move |(chunk_index, (counts, metas)), (buf, found): &mut (Vec<u8>, Vec<(u32, u64, Tail)>)| {
                    for (offset, (count, meta)) in counts.iter().zip(metas.iter_mut()).enumerate() {
                        let Some((object, _location)) = db
                            .try_find(&count.id, buf)
                            .or_raise(|| message("Could not find object while generating pack"))?
                        else {
                            continue;
                        };
                        meta.kind = Some(object.kind);
                        meta.size = object.data.len() as u64;
                        if object.kind != gix_object::Kind::Tree {
                            continue;
                        }
                        let tree_index = (chunk_index * chunk_size + offset) as u64;
                        // A tree that can't be read names nothing further: names only order the search.
                        let entries = gix_object::TreeRefIter::from_bytes(object.data, count.id.kind());
                        for (entry_index, entry) in (0u64..).zip(entries.map_while(Result::ok)) {
                            if let Some(&child) = index_by_id.get(entry.oid) {
                                let place = (tree_index << 32) | entry_index;
                                if places[child as usize].fetch_min(place, Ordering::Relaxed) > place {
                                    found.push((child, place, Tail::of(entry.filename.as_ref())));
                                }
                            }
                        }
                    }
                    names.lock().append(found);
                    Ok::<_, gix_error::Error>(())
                }
            },
            parallel::IdentityWithResult::<(), gix_error::Error>::default(),
        )?;
        drop(index_by_id);

        // Each object's name, and the tree it has it in, if any.
        let places: Vec<u64> = places.into_iter().map(AtomicU64::into_inner).collect();
        let mut tails = vec![Tail::default(); counts.len()];
        for (child, place, name) in names.into_inner() {
            if places[child as usize] == place {
                tails[child as usize] = name;
            }
        }
        // Each object's path, as git names it when it lists objects: the names of the trees down to it, joined
        // by `/`, but for the trees no tree names, which have no path. Of a path, the last sixteen characters
        // that aren't whitespace are kept, as only those count for the name hash.
        let parent = |index: usize| (places[index] != u64::MAX).then(|| (places[index] >> 32) as usize);
        let mut paths: Vec<Option<Tail>> = vec![None; counts.len()];
        let mut unresolved = Vec::new();
        for index in 0..counts.len() {
            let mut next = Some(index);
            while let Some(index) = next.filter(|&index| paths[index].is_none()) {
                if unresolved.len() > counts.len() {
                    // Trees that name each other, which a database can only hold with ids that aren't their hashes.
                    break;
                }
                unresolved.push(index);
                next = parent(index);
            }
            while let Some(index) = unresolved.pop() {
                let path = match parent(index).and_then(|parent| paths[parent]) {
                    Some(parent) => parent.joined(&tails[index]),
                    None => Tail::default(),
                };
                paths[index] = Some(path);
            }
        }
        drop(tails);
        for (meta, path) in metas.iter_mut().zip(paths) {
            meta.name_hash = name_hash(path.expect("all resolved").bytes());
        }

        // `git`'s `type_size_sort()`: by kind, name hash and size, each descending, then in the order of the input.
        // Missing objects go last.
        let mut order: Vec<u32> = (0..u32::try_from(counts.len()).expect("checked above")).collect();
        order.sort_unstable_by(|&a, &b| {
            let (ma, mb) = (&metas[a as usize], &metas[b as usize]);
            mb.kind
                .is_some()
                .cmp(&ma.kind.is_some())
                .then_with(|| mb.kind.map(type_number).cmp(&ma.kind.map(type_number)))
                .then_with(|| mb.name_hash.cmp(&ma.name_hash))
                .then_with(|| mb.size.cmp(&ma.size))
                .then_with(|| a.cmp(&b))
        });

        // Segments of a length that depends on the window only, so the pack doesn't depend on the amount of threads,
        // each ending where the kind or name changes if that is near.
        let len = (window as usize).saturating_mul(SEGMENT_WINDOWS).max(MIN_SEGMENT_LEN);
        let group = |position: usize| {
            let meta = &metas[order[position] as usize];
            (meta.kind, meta.name_hash)
        };
        let mut segments = Vec::new();
        let mut start = 0;
        while start < order.len() {
            let mut end = start.saturating_add(len).min(order.len());
            let longest = start.saturating_add(2 * len).min(order.len());
            while end < longest && group(end) == group(end - 1) {
                end += 1;
            }
            segments.push(start..end);
            start = end;
        }

        Ok(Plan { order, metas, segments })
    }
}

/// An object in the window, which those after it are tried against.
struct Candidate {
    /// Where its entry is in the pack.
    position: usize,
    kind: gix_object::Kind,
    data: Vec<u8>,
    /// Built when it is first tried as a base.
    tables: Option<Tables>,
    /// How many deltas deep it is, 0 if it is stored whole.
    depth: u32,
}

impl Candidate {
    fn memory(&self) -> u64 {
        (self.data.len() + self.tables.as_ref().map_or(0, Tables::heap_size)) as u64
    }
}

/// How to search.
#[derive(Clone, Copy)]
pub(crate) struct Search {
    pub window: u32,
    pub depth: u32,
    pub window_memory: Option<u64>,
    pub compression: gix_zlib::Compression,
}

impl Search {
    /// Produce the entries of the objects of `segment` of `plan`, each a delta against an object before it in the
    /// same segment, or whole.
    pub fn segment<Find, P>(
        &self,
        plan: &Plan,
        counts: &[output::Count],
        segment: Range<usize>,
        db: &Find,
        buf: &mut Vec<u8>,
        progress: &P,
    ) -> Result<(Vec<output::Entry>, super::iter_from_counts::Outcome)>
    where
        Find: crate::Find,
        P: gix_utils::progress::Count + ?Sized,
    {
        let Search {
            window,
            depth,
            window_memory,
            compression,
        } = *self;
        let mut stats = super::iter_from_counts::Outcome::default();
        let mut out = Vec::with_capacity(segment.len());
        let window_len = window as usize;
        let mut candidates = VecDeque::<Candidate>::with_capacity(window_len + 1);
        let mut memory = 0u64;
        let (mut delta, mut best_delta) = (Vec::new(), Vec::new());

        for position in segment {
            progress.inc();
            let index = plan.order[position] as usize;
            let count = &counts[index];
            let found = match plan.metas[index].kind {
                Some(_) => db
                    .try_find(&count.id, buf)
                    .or_raise(|| message("Could not find object while generating pack"))?,
                None => None,
            };
            let Some((object, _location)) = found else {
                stats.missing_objects += 1;
                out.push(output::Entry::invalid());
                continue;
            };
            stats.decoded_and_recompressed_objects += 1;
            let (kind, size) = (object.kind, object.data.len());
            let searched = window_len > 0 && depth > 0 && (MIN_SIZE..=BIG_FILE_THRESHOLD).contains(&size);
            if !searched {
                out.push(output::Entry::from_data(count, &object, compression)?);
                continue;
            }

            // `git`'s `try_delta()` against each object of the window, the most recent first: a delta must be smaller
            // than half the object, less a hash, and than the best delta so far, and the bound shrinks with the base's
            // depth, to prefer shallow bases. Unlike git, the first bound doesn't wrap around for objects smaller
            // than two hashes, which git, computing it unsigned, then takes any delta of (with SHA-256 only, as
            // smaller objects aren't searched): here, no delta of them is worth it, as git means it.
            let mut best: Option<(usize, u32)> = None;
            let mut max_size = (size / 2).saturating_sub(count.id.kind().len_in_bytes()) as u64;
            for (window_index, candidate) in candidates.iter_mut().enumerate().rev() {
                if candidate.kind != kind {
                    break;
                }
                if candidate.depth >= depth {
                    continue;
                }
                let ref_depth = best.map_or(1, |(_, depth)| depth);
                let bound = max_size * u64::from(depth - candidate.depth) / u64::from(depth - ref_depth + 1);
                let base_size = candidate.data.len();
                if bound == 0 || size.saturating_sub(base_size) as u64 >= bound || size < base_size / 32 {
                    continue;
                }
                let tables = candidate.tables.get_or_insert_with(|| {
                    let tables = Tables::new(&candidate.data);
                    memory += tables.heap_size() as u64;
                    tables
                });
                delta.clear();
                let Some(delta_size) = Index::from_tables(&candidate.data, tables).encode(
                    object.data,
                    usize::try_from(bound).unwrap_or(usize::MAX),
                    &mut delta,
                ) else {
                    continue;
                };
                if best.is_some() && delta_size as u64 == max_size && candidate.depth + 1 >= ref_depth {
                    // Of deltas of the same size, keep the shallower.
                    continue;
                }
                std::mem::swap(&mut delta, &mut best_delta);
                best = Some((window_index, candidate.depth + 1));
                max_size = delta_size as u64;
            }

            let object_depth = match best {
                Some((window_index, object_depth)) => {
                    let base = candidates[window_index].position;
                    out.push(output::Entry::from_delta(count, base, &best_delta, compression)?);
                    object_depth
                }
                None => {
                    out.push(output::Entry::from_data(count, &object, compression)?);
                    0
                }
            };

            // An object at the deepest a base may be is no base: leave it out. Otherwise it joins the window,
            // and the base it was stored against moves past it, to stay longest, and be tried first.
            if object_depth < depth {
                let candidate = Candidate {
                    position,
                    kind,
                    data: object.data.to_vec(),
                    tables: None,
                    depth: object_depth,
                };
                memory += candidate.memory();
                candidates.push_back(candidate);
                if let Some((window_index, _)) = best {
                    let base = candidates.remove(window_index).expect("in the window");
                    candidates.push_back(base);
                }
            }
            while candidates.len() > window_len
                || window_memory.is_some_and(|limit| memory > limit && candidates.len() > 1)
            {
                let oldest = candidates.pop_front().expect("not empty");
                memory -= oldest.memory();
            }
        }
        Ok((out, stats))
    }
}

#[cfg(test)]
mod tests {
    use super::{Tail, name_hash};

    #[test]
    fn name_hash_is_gits() {
        assert_eq!(name_hash(b""), 0);
        assert_eq!(name_hash(b"a"), u32::from(b'a') << 24);
        assert_eq!(name_hash(b"a b"), name_hash(b"ab"), "whitespace doesn't count");
        assert_eq!(name_hash(b"ab"), (u32::from(b'a') << 22) + (u32::from(b'b') << 24));
    }

    #[test]
    fn paths_keep_their_last_sixteen_characters() {
        let root = Tail::default();
        let folder = root.joined(&Tail::of(b"build action"));
        assert_eq!(
            folder.bytes(),
            b"buildaction",
            "a root's entries have their name as path"
        );
        let record = folder.joined(&Tail::of(b"01234.json"));
        assert_eq!(
            record.bytes(),
            b"ction/01234.json",
            "the last sixteen characters of the path"
        );
        assert_eq!(Tail::of(b"a-name-longer-than-sixteen").bytes(), b"ger-than-sixteen");
    }
}
