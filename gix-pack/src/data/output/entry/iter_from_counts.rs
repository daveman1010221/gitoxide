pub(crate) mod function {
    use gix_error::Result;
    use std::{cmp::Ordering, sync::Arc};

    use gix_error::{OptionExt, ResultExt, message, not_found};
    use gix_parallel as parallel;
    use gix_parallel::SequenceId;
    use gix_utils::progress::{
        Progress,
        prodash::{Count, DynNestedProgress},
    };

    use super::{Mode, Options, Outcome, ProgressId, reduce, util};
    use crate::data::output::{self, entry::delta_search};

    /// Given a known list of object `counts`, calculate entries ready to be put into a data pack.
    ///
    /// This allows objects to be written quite soon without having to wait for the entire pack to be built in memory.
    /// A chunk of objects is held in memory and compressed using DEFLATE, and serve the output of this iterator.
    /// That way slow writers will naturally apply back pressure, and communicate to the implementation that more time can be
    /// spent compressing objects.
    ///
    /// * `counts`
    ///   * A list of previously counted objects to add to the pack. Duplication checks are not performed, no object is expected to be duplicated.
    /// * `progress`
    ///   * a way to obtain progress information
    /// * `options`
    ///   * more configuration
    ///
    /// Returns an iterator over entry chunks, or an error if resolving pack locations fails before iteration.
    ///
    /// ## Discussion
    ///
    /// ### Advantages
    ///
    /// * Begins writing immediately and supports back-pressure.
    /// * Abstract over object databases and how input is provided.
    ///
    /// ### Disadvantages
    ///
    /// * ~~currently there is no way to easily write the pack index, even though the state here is uniquely positioned to do
    ///   so with minimal overhead (especially compared to `gix index-from-pack`)~~ Probably works now by chaining Iterators
    ///   or keeping enough state to write a pack and then generate an index with recorded data.
    ///
    pub fn iter_from_counts<Find>(
        mut counts: Vec<output::Count>,
        db: Find,
        mut progress: Box<dyn DynNestedProgress + 'static>,
        Options {
            version,
            mode,
            allow_thin_pack,
            thread_limit,
            chunk_size,
            compression,
        }: Options,
    ) -> Result<
        impl Iterator<Item = Result<(SequenceId, Vec<output::Entry>)>>
        + parallel::Finalize<Reduce = reduce::Statistics<gix_error::Error>>,
    >
    where
        Find: crate::Find + Send + Clone + 'static,
    {
        let (chunk_size, thread_limit, _) =
            parallel::optimize_chunk_size_and_thread_limit(chunk_size, Some(counts.len()), thread_limit, None);
        // Delta compression reads every object as it is, wherever it is stored.
        if mode == Mode::PackCopyAndBaseObjects {
            let progress = Arc::new(parking_lot::Mutex::new(
                progress.add_child_with_id("resolving".into(), ProgressId::ResolveCounts.into()),
            ));
            progress.lock().init(None, gix_utils::progress::count("counts"));
            let enough_counts_present = counts.len() > 4_000;
            let start = std::time::Instant::now();
            parallel::in_parallel_if(
                || enough_counts_present,
                counts.chunks_mut(chunk_size),
                thread_limit,
                |_n| Vec::<u8>::new(),
                {
                    let progress = Arc::clone(&progress);
                    let db = db.clone();
                    move |chunk, buf| {
                        let chunk_size = chunk.len();
                        for count in chunk {
                            use crate::data::output::count::PackLocation::*;
                            match count.entry_pack_location {
                                LookedUp(_) => continue,
                                NotLookedUp => {
                                    count.entry_pack_location = LookedUp(db.location_by_oid(&count.id, buf)?);
                                }
                            }
                        }
                        progress.lock().inc_by(chunk_size);
                        Ok::<_, gix_error::Error>(())
                    }
                },
                parallel::IdentityWithResult::<(), gix_error::Error>::default(),
            )?;
            progress.lock().show_throughput(start);
        }
        let counts_range_by_pack_id = match mode {
            Mode::PackCopyAndBaseObjects => {
                let mut progress = progress.add_child_with_id("sorting".into(), ProgressId::SortEntries.into());
                progress.init(Some(counts.len()), gix_utils::progress::count("counts"));
                let start = std::time::Instant::now();

                use crate::data::output::count::PackLocation::*;
                counts.sort_by(|lhs, rhs| match (&lhs.entry_pack_location, &rhs.entry_pack_location) {
                    (LookedUp(None), LookedUp(None)) => Ordering::Equal,
                    (LookedUp(Some(_)), LookedUp(None)) => Ordering::Greater,
                    (LookedUp(None), LookedUp(Some(_))) => Ordering::Less,
                    (LookedUp(Some(lhs)), LookedUp(Some(rhs))) => lhs
                        .pack_id
                        .cmp(&rhs.pack_id)
                        .then(lhs.pack_offset.cmp(&rhs.pack_offset)),
                    (_, _) => unreachable!("counts were resolved beforehand"),
                });

                let mut index: Vec<(u32, std::ops::Range<usize>)> = Vec::new();
                let mut chunks_pack_start = counts.partition_point(|e| e.entry_pack_location.is_none());
                let mut slice = &counts[chunks_pack_start..];
                while !slice.is_empty() {
                    let current_pack_id = slice[0].entry_pack_location.as_ref().expect("packed object").pack_id;
                    let pack_end = slice.partition_point(|e| {
                        e.entry_pack_location.as_ref().expect("packed object").pack_id == current_pack_id
                    });
                    index.push((current_pack_id, chunks_pack_start..chunks_pack_start + pack_end));
                    slice = &slice[pack_end..];
                    chunks_pack_start += pack_end;
                }

                progress.set(counts.len());
                progress.show_throughput(start);

                index
            }
            Mode::DeltaCompression { .. } => Vec::new(),
        };
        let delta_search = match mode {
            Mode::PackCopyAndBaseObjects => None,
            Mode::DeltaCompression {
                window,
                depth,
                window_memory,
            } => {
                let mut progress = progress.add_child_with_id("sorting".into(), ProgressId::SortEntries.into());
                progress.init(Some(counts.len()), gix_utils::progress::count("counts"));
                let start = std::time::Instant::now();
                let plan = delta_search::Plan::new(&counts, &db, thread_limit, window)?;
                progress.set(counts.len());
                progress.show_throughput(start);
                Some((
                    Arc::new(plan),
                    delta_search::Search {
                        window,
                        depth,
                        window_memory,
                        compression,
                    },
                ))
            }
        };

        let counts = Arc::new(counts);
        let progress = Arc::new(parking_lot::Mutex::new(progress));
        let chunks = match &delta_search {
            None => util::Chunks::Sized(util::ChunkRanges::new(chunk_size, counts.len())),
            Some((plan, _)) => util::Chunks::Listed(plan.segments.clone().into_iter()),
        };

        Ok(parallel::Stepwise::new(
            chunks.enumerate(),
            thread_limit,
            {
                let progress = Arc::clone(&progress);
                move |n| {
                    (
                        Vec::new(), // object data buffer
                        progress
                            .lock()
                            .add_child_with_id(format!("thread {n}"), gix_utils::progress::UNKNOWN),
                    )
                }
            },
            {
                let counts = Arc::clone(&counts);
                move |(chunk_id, chunk_range): (SequenceId, std::ops::Range<usize>), (buf, progress)| {
                    if let Some((plan, search)) = &delta_search {
                        progress.init(Some(chunk_range.len()), gix_utils::progress::count("objects"));
                        let (out, stats) = search.segment(plan, &counts, chunk_range, &db, buf, progress)?;
                        return Ok((chunk_id, out, stats));
                    }
                    let mut out = Vec::new();
                    let chunk = &counts[chunk_range];
                    let mut stats = Outcome::default();
                    let mut pack_offsets_to_id = None;
                    progress.init(Some(chunk.len()), gix_utils::progress::count("objects"));

                    for count in chunk.iter() {
                        out.push(match count
                            .entry_pack_location
                            .as_ref()
                            .and_then(|l| db.entry_by_location(l).map(|pe| (l, pe)))
                        {
                            Some((location, pack_entry)) => {
                                if let Some((cached_pack_id, _)) = &pack_offsets_to_id
                                    && *cached_pack_id != location.pack_id
                                {
                                    pack_offsets_to_id = None;
                                }
                                let pack_range = counts_range_by_pack_id[counts_range_by_pack_id
                                    .binary_search_by_key(&location.pack_id, |e| e.0)
                                    .expect("pack-id always present")]
                                .1
                                .clone();
                                let base_index_offset = pack_range.start;
                                let counts_in_pack = &counts[pack_range];
                                let entry = output::Entry::from_pack_entry(
                                    pack_entry,
                                    count,
                                    counts_in_pack,
                                    base_index_offset,
                                    allow_thin_pack.then_some({
                                        |pack_id, base_offset| {
                                            if pack_offsets_to_id.is_none() {
                                                let mut offsets =
                                                    db.pack_offsets_and_oid(pack_id)?.ok_or_raise(|| {
                                                        not_found("Pack used for counts is no longer available")
                                                    })?;
                                                offsets.sort_by_key(|e| e.0);
                                                pack_offsets_to_id = Some((pack_id, offsets));
                                            }
                                            let (cached_pack_id, cache) =
                                                pack_offsets_to_id.as_ref().expect("just set");
                                            debug_assert_eq!(*cached_pack_id, pack_id);
                                            stats.ref_delta_objects += 1;
                                            Ok(cache
                                                .binary_search_by_key(&base_offset, |e| e.0)
                                                .ok()
                                                .map(|idx| cache[idx].1))
                                        }
                                    }),
                                    version,
                                );
                                match entry {
                                    Some(entry) => {
                                        stats.objects_copied_from_pack += 1;
                                        entry
                                    }
                                    None => {
                                        match db
                                            .try_find(&count.id, buf)
                                            .or_raise(|| message("Could not find object while generating pack"))?
                                        {
                                            Some((obj, _location)) => {
                                                stats.decoded_and_recompressed_objects += 1;
                                                output::Entry::from_data(count, &obj, compression)
                                            }
                                            None => {
                                                stats.missing_objects += 1;
                                                Ok(output::Entry::invalid())
                                            }
                                        }
                                    }
                                }
                            }
                            None => match db
                                .try_find(&count.id, buf)
                                .or_raise(|| message("Could not find object while generating pack"))?
                            {
                                Some((obj, _location)) => {
                                    stats.decoded_and_recompressed_objects += 1;
                                    output::Entry::from_data(count, &obj, compression)
                                }
                                None => {
                                    stats.missing_objects += 1;
                                    Ok(output::Entry::invalid())
                                }
                            },
                        }?);
                        progress.inc();
                    }
                    Ok((chunk_id, out, stats))
                }
            },
            reduce::Statistics::default(),
        ))
    }
}

mod util {
    /// The ranges of counts each unit of work handles.
    pub enum Chunks {
        /// Of the same size.
        Sized(ChunkRanges),
        /// As listed.
        Listed(std::vec::IntoIter<std::ops::Range<usize>>),
    }

    impl Iterator for Chunks {
        type Item = std::ops::Range<usize>;

        fn next(&mut self) -> Option<Self::Item> {
            match self {
                Chunks::Sized(ranges) => ranges.next(),
                Chunks::Listed(ranges) => ranges.next(),
            }
        }
    }

    #[derive(Clone)]
    pub struct ChunkRanges {
        cursor: usize,
        size: usize,
        len: usize,
    }

    impl ChunkRanges {
        pub fn new(size: usize, total: usize) -> Self {
            ChunkRanges {
                cursor: 0,
                size,
                len: total,
            }
        }
    }

    impl Iterator for ChunkRanges {
        type Item = std::ops::Range<usize>;

        fn next(&mut self) -> Option<Self::Item> {
            if self.cursor >= self.len {
                None
            } else {
                let upper = (self.cursor + self.size).min(self.len);
                let range = self.cursor..upper;
                self.cursor = upper;
                Some(range)
            }
        }
    }
}

/// Reduction of chunks produced by [`iter_from_counts()`][crate::data::output::entry::iter_from_counts()].
pub mod reduce {
    use std::marker::PhantomData;

    use gix_parallel as parallel;
    use gix_parallel::SequenceId;

    use super::Outcome;
    use crate::data::output;

    /// Accumulate statistics while reducing chunks produced by [`iter_from_counts()`][crate::data::output::entry::iter_from_counts()].
    pub struct Statistics<E> {
        total: Outcome,
        _err: PhantomData<E>,
    }

    impl<E> Default for Statistics<E> {
        fn default() -> Self {
            Statistics {
                total: Default::default(),
                _err: PhantomData,
            }
        }
    }

    impl<Error> parallel::Reduce for Statistics<Error> {
        type Input = Result<(SequenceId, Vec<output::Entry>, Outcome), Error>;
        type FeedProduce = (SequenceId, Vec<output::Entry>);
        type Output = Outcome;
        type Error = Error;

        fn feed(&mut self, item: Self::Input) -> Result<Self::FeedProduce, Self::Error> {
            item.map(|(cid, entries, stats)| {
                self.total.aggregate(stats);
                (cid, entries)
            })
        }

        fn finalize(self) -> Result<Self::Output, Self::Error> {
            Ok(self.total)
        }
    }
}

mod types {
    /// Information gathered during the run of [`iter_from_counts()`][crate::data::output::entry::iter_from_counts()].
    #[derive(Default, PartialEq, Eq, Debug, Hash, Ord, PartialOrd, Clone, Copy)]
    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    pub struct Outcome {
        /// The amount of fully decoded objects. These are the most expensive as they are fully decoded.
        pub decoded_and_recompressed_objects: usize,
        /// The amount of objects that could not be located despite them being mentioned during iteration
        pub missing_objects: usize,
        /// The amount of base or delta objects that could be copied directly from the pack. These are cheapest as they
        /// only cost a memory copy for the most part.
        pub objects_copied_from_pack: usize,
        /// The amount of objects that ref to their base as ref-delta, an indication for a thin back being created.
        pub ref_delta_objects: usize,
    }

    impl Outcome {
        pub(in crate::data::output::entry) fn aggregate(
            &mut self,
            Outcome {
                decoded_and_recompressed_objects: decoded_objects,
                missing_objects,
                objects_copied_from_pack,
                ref_delta_objects,
            }: Self,
        ) {
            self.decoded_and_recompressed_objects += decoded_objects;
            self.missing_objects += missing_objects;
            self.objects_copied_from_pack += objects_copied_from_pack;
            self.ref_delta_objects += ref_delta_objects;
        }
    }

    /// The way the iterator operates.
    #[derive(PartialEq, Eq, Debug, Hash, Ord, PartialOrd, Clone, Copy)]
    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    pub enum Mode {
        /// Copy base objects and deltas from packs, while non-packed objects will be treated as base objects
        /// (i.e. without trying to delta compress them). This is a fast way of obtaining a back while benefiting
        /// from existing pack compression and spending the smallest possible time on compressing unpacked objects at
        /// the cost of bandwidth.
        PackCopyAndBaseObjects,
        /// Store each object as a delta against a similar object of the pack where that makes it smaller, and whole
        /// otherwise, as `git pack-objects --no-reuse-delta` does. Nothing is copied from existing packs: every object
        /// is decoded, and with it each delta already stored, so this mode costs time in proportion to the uncompressed
        /// size of all objects, and a pack written with it is as small whether its objects were loose or packed.
        ///
        /// The objects are sorted as `git` sorts them for its delta search: by kind, by `git`'s hash of their path,
        /// which places versions of a file next to each other, by size, largest first, and by their order in the input.
        /// An object's path is the one it has through the first tree among the objects that names it, and none if no
        /// tree does, so the trees of the objects should be among them, as they are when counted from commits. Each
        /// object is then tried against the `window` objects before it, and kept as the smallest delta found, if any,
        /// under `git`'s rules for when a delta is worth it. Entries are produced in that order, so the base of each
        /// delta precedes it in the pack, as an `OFS_DELTA` needs.
        ///
        /// The objects are searched in independent segments of consecutive objects, in parallel, and the output only
        /// depends on the input and this configuration, not on the amount of threads. A segment holds at least 64
        /// windows of objects. [`chunk_size`](Options::chunk_size) and [`allow_thin_pack`](Options::allow_thin_pack)
        /// are not used in this mode.
        ///
        /// Before the search, every object is read once to learn its kind, size and path, holding some 80 bytes per
        /// object. During it, each thread holds the objects of its window and their delta indices, which
        /// `window_memory` bounds, and the compressed entries of one segment, which are passed on as a chunk.
        DeltaCompression {
            /// The amount of objects before an object that it is tried against, as `git pack-objects --window`. With 0,
            /// no deltas are made. `git` uses 10 by default (`pack.window`).
            window: u32,
            /// The longest chain of deltas an object may need to be read, so an object is a delta against an object
            /// that is at most `depth - 1` deltas deep. With 0, no deltas are made. `git` uses 50 by default
            /// (`pack.depth`).
            depth: u32,
            /// If set, the most bytes the objects of a window and their delta indices may take, before objects leave
            /// the window early. The last object stays in the window in any case. `git` sets no limit by default
            /// (`pack.windowMemory`).
            window_memory: Option<u64>,
        },
    }

    /// Configuration options for the pack generation functions provided in [`iter_from_counts()`][crate::data::output::entry::iter_from_counts()].
    #[derive(PartialEq, Eq, Debug, Hash, Ord, PartialOrd, Clone, Copy)]
    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    pub struct Options {
        /// The amount of threads to use at most when resolving the pack. If `None`, all logical cores are used.
        pub thread_limit: Option<usize>,
        /// The algorithm to produce a pack
        pub mode: Mode,
        /// If set, the resulting back can have deltas that refer to an object which is not in the pack. This can happen
        /// if the initial counted objects do not contain an object that an existing packed delta refers to, for example, because
        /// it wasn't part of the iteration, for instance when the iteration was performed on tree deltas or only a part of the
        /// commit graph. Please note that thin packs are not valid packs at rest, thus they are only valid for packs in transit.
        ///
        /// If set to false, delta objects will be decompressed and recompressed as base objects.
        pub allow_thin_pack: bool,
        /// The amount of objects per chunk or unit of work to be sent to threads for processing
        /// TODO: could this become the window size?
        pub chunk_size: usize,
        /// The pack data version to produce for each entry
        pub version: crate::data::Version,
        /// The compression level to use for objects that are not copied from an existing pack,
        /// but deflated from their object data.
        ///
        /// Defaults to [`Compression::DEFAULT`](gix_zlib::Compression::DEFAULT), which is
        /// also the default that `git` uses when writing packs, unless configured otherwise
        /// with `pack.compression`.
        pub compression: gix_zlib::Compression,
    }

    impl Default for Options {
        fn default() -> Self {
            Options {
                thread_limit: None,
                mode: Mode::PackCopyAndBaseObjects,
                allow_thin_pack: false,
                chunk_size: 10,
                version: Default::default(),
                compression: gix_zlib::Compression::DEFAULT,
            }
        }
    }

    /// The progress ids used in [`write_to_directory()`][crate::Bundle::write_to_directory()].
    ///
    /// Use this information to selectively extract the progress of interest in case the parent application has custom visualization.
    #[derive(Debug, Copy, Clone)]
    pub enum ProgressId {
        /// The amount of [`Count`][crate::data::output::Count] objects which are resolved to their pack location.
        ResolveCounts,
        /// Layout pack entries for placement into a pack (by pack-id and by offset).
        SortEntries,
    }

    impl From<ProgressId> for gix_utils::progress::Id {
        fn from(v: ProgressId) -> Self {
            match v {
                ProgressId::ResolveCounts => *b"ECRC",
                ProgressId::SortEntries => *b"ECSE",
            }
        }
    }
}
pub use types::{Mode, Options, Outcome, ProgressId};
