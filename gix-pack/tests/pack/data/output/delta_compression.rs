use std::{
    io::{BufRead, Read, Write},
    sync::atomic::AtomicBool,
};

use gix_hash::ObjectId;
use gix_pack::data::output::{
    self,
    count::objects::ObjectExpansion,
    entry::iter_from_counts::{Mode, Options},
};
use gix_parallel::InOrderIter;
use gix_utils::progress;

use crate::{
    data::output::{DbKind, db},
    object_hash,
};

const GIT_DEFAULTS: Mode = Mode::DeltaCompression {
    window: 10,
    depth: 50,
    window_memory: None,
};

fn mode(window: u32, depth: u32) -> Mode {
    Mode::DeltaCompression {
        window,
        depth,
        window_memory: None,
    }
}

/// Write the pack of `counts`, read from `db`, in `mode`.
fn pack_of(
    counts: Vec<output::Count>,
    db: impl gix_pack::Find + Send + Clone + 'static,
    mode: Mode,
    thread_limit: Option<usize>,
) -> crate::Result<Vec<u8>> {
    let num_entries = u32::try_from(counts.len())?;
    let entries = InOrderIter::from(output::entry::iter_from_counts(
        counts,
        db,
        Box::new(progress::Discard),
        Options {
            thread_limit,
            mode,
            ..Default::default()
        },
    )?);
    let mut writer = output::bytes::FromEntriesIter::new(
        entries,
        Vec::new(),
        num_entries,
        gix_pack::data::Version::V2,
        object_hash(),
    );
    for written in writer.by_ref() {
        written?;
    }
    Ok(writer.into_write())
}

/// Count all objects of `commits`, newest first, and of their trees.
fn counts_of(db: &(impl gix_pack::Find + Clone), commits: &[ObjectId]) -> crate::Result<Vec<output::Count>> {
    let mut input = commits.iter().copied().map(Ok::<_, gix_error::Error>);
    let (counts, _stats) = output::count::objects_unthreaded(
        db,
        &mut input,
        &progress::Discard,
        &AtomicBool::new(false),
        ObjectExpansion::TreeContents,
    )?;
    Ok(counts)
}

/// What real git saw in a pack.
#[derive(Debug)]
struct Verified {
    objects: usize,
    deltas: usize,
    tree_deltas: usize,
    max_depth: usize,
    /// A repository holding the pack, and nothing else.
    repo: std::path::PathBuf,
    _dir: gix_testtools::tempfile::TempDir,
}

/// The size of the pack real git writes of `commits` and their trees, read from `repo`, with deltas searched with
/// `window` and `depth`, as `git repack -f` would write it. On one thread, as git's threads each search a part of the
/// objects, which makes its packs larger the more threads it has.
fn git_pack_size(repo: &std::path::Path, commits: &[ObjectId], window: u32, depth: u32) -> crate::Result<usize> {
    let mut rev_list = gix_testtools::git_command(repo)
        .args(["rev-list", "--objects", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut stdin = rev_list.stdin.take().expect("stdin is piped");
    let tips = lines_of(commits);
    let writer = std::thread::spawn(move || stdin.write_all(tips.as_bytes()));
    let pack = gix_testtools::git_command(repo)
        .args([
            "pack-objects",
            "--stdout",
            "-q",
            "--no-reuse-object",
            "--delta-base-offset",
            "--threads=1",
        ])
        .arg(format!("--window={window}"))
        .arg(format!("--depth={depth}"))
        .stdin(rev_list.stdout.take().expect("stdout is piped"))
        .output()?;
    writer.join().expect("no panic")?;
    assert!(
        rev_list.wait()?.success() && pack.status.success(),
        "git packs the objects"
    );
    Ok(pack.stdout.len())
}

/// Have real git index, verify and fsck `pack`, and check that git and gitoxide read every object of `ids` from it
/// as `db` holds it.
fn verify_with_git(pack: &[u8], ids: &[ObjectId], db: &impl gix_pack::Find) -> crate::Result<Verified> {
    let object_hash = object_hash();
    let dir = gix_testtools::tempfile::tempdir()?;
    gix_testtools::git(
        dir.path(),
        &format!("init --bare --object-format={object_hash} repo.git"),
    )?;
    let repo = dir.path().join("repo.git");
    let mut index_pack = gix_testtools::git_command(&repo)
        .args(["index-pack", "--stdin", "--strict"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    index_pack.stdin.take().expect("stdin is piped").write_all(pack)?;
    let index_pack = index_pack.wait_with_output()?;
    assert!(
        index_pack.status.success(),
        "git index-pack --strict accepts the pack: {}",
        String::from_utf8_lossy(&index_pack.stderr)
    );
    let pack_hash = String::from_utf8(index_pack.stdout)?;
    let pack_hash = pack_hash
        .trim()
        .strip_prefix("pack\t")
        .expect("index-pack names the pack it wrote");
    let index_path = repo.join("objects/pack").join(format!("pack-{pack_hash}.idx"));

    let mut verified = Verified {
        objects: 0,
        deltas: 0,
        tree_deltas: 0,
        max_depth: 0,
        repo: repo.clone(),
        _dir: dir,
    };
    for line in gix_testtools::git(&repo, &format!("verify-pack -v {}", index_path.display()))?.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields
            .first()
            .and_then(|hex| ObjectId::from_hex(hex.as_bytes()).ok())
            .is_none()
        {
            continue;
        }
        verified.objects += 1;
        if fields.len() == 7 {
            verified.deltas += 1;
            verified.tree_deltas += usize::from(fields[1] == "tree");
            verified.max_depth = verified.max_depth.max(fields[5].parse()?);
        }
    }
    assert_eq!(verified.objects, ids.len(), "the pack holds each object once");
    gix_testtools::git(&repo, "fsck --strict --no-dangling --no-progress")?;

    let mut cat_file = gix_testtools::git_command(&repo)
        .args(["cat-file", "--batch"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut stdin = cat_file.stdin.take().expect("stdin is piped");
    let names = lines_of(ids);
    let writer = std::thread::spawn(move || stdin.write_all(names.as_bytes()));
    let mut stdout = std::io::BufReader::new(cat_file.stdout.take().expect("stdout is piped"));
    let bundle = gix_pack::Bundle::at(&index_path, object_hash)?;
    let (mut buf, mut expected_buf, mut line) = (Vec::new(), Vec::new(), String::new());
    for id in ids {
        let (expected, _location) = db.try_find(id, &mut expected_buf)?.expect("the source has the object");

        line.clear();
        stdout.read_line(&mut line)?;
        let size: usize = line
            .split_whitespace()
            .nth(2)
            .unwrap_or_else(|| panic!("git reads {id}: {line}"))
            .parse()?;
        let mut data = vec![0; size + 1];
        stdout.read_exact(&mut data)?;
        data.pop();
        assert!(data == expected.data, "git reads {id} as it was written");

        let (object, _location) = bundle
            .find(
                id,
                &mut buf,
                &mut gix_zlib::Inflate::default(),
                &mut gix_pack::cache::Never,
            )?
            .expect("gitoxide finds every object in the pack");
        assert_eq!(object.kind, expected.kind);
        assert!(object.data == expected.data, "gitoxide reads {id} as it was written");
    }
    writer.join().expect("no panic")?;
    drop(stdout);
    assert!(cat_file.wait()?.success());
    Ok(verified)
}

/// Each of `ids` on a line of its own.
fn lines_of(ids: &[ObjectId]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .fold(String::new(), |lines, id| lines + &id + "\n")
}

fn ids_of(counts: &[output::Count]) -> Vec<ObjectId> {
    counts.iter().map(|count| count.id).collect()
}

/// A history shaped like polar-evidence's: one folder of records, flat, named by their hash, which each commit adds one
/// record to. Returns the database and its commits, newest first.
fn records_in_one_folder(num_commits: usize) -> crate::Result<(gix_pack::testing::Memory, Vec<ObjectId>)> {
    use gix_object::Write as _;
    let object_hash = object_hash();
    let mut db = gix_odb::memory::Proxy::new(gix_odb::sink(object_hash), object_hash);
    let readme = db.write_buf(gix_object::Kind::Blob, b"Records of what was built, one per file.\n")?;
    let mut records = Vec::new();
    let mut commits: Vec<ObjectId> = Vec::new();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random_hex = |len: usize| {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(b"0123456789abcdef"[(state % 16) as usize])
            })
            .collect::<String>()
    };
    for n in 0..num_commits {
        let record = format!(
            "{{\"kind\":\"build-action\",\"build\":\"build-runner-{}\",\"step\":{n},\"action\":\"compile\",\
             \"inputs\":[\"{}\",\"{}\"],\"outputs\":[\"{}\"],\"started\":\"2026-12-17T10:{:02}:00Z\",\
             \"policy\":\"default deny, then the floor, then cedar overrides both ways\",\
             \"signature\":\"{}\"}}\n",
            random_hex(8),
            random_hex(64),
            random_hex(64),
            random_hex(64),
            n % 60,
            random_hex(1200),
        );
        let id = db.write_buf(gix_object::Kind::Blob, record.as_bytes())?;
        records.push(gix_object::tree::Entry {
            mode: gix_object::tree::EntryKind::Blob.into(),
            filename: format!("{}.json", random_hex(64)).into(),
            oid: id,
        });
        records.sort_by(|a, b| a.filename.cmp(&b.filename));
        let folder = db.write(&gix_object::Tree {
            entries: records.clone(),
        })?;
        let root = db.write(&gix_object::Tree {
            entries: vec![
                gix_object::tree::Entry {
                    mode: gix_object::tree::EntryKind::Blob.into(),
                    filename: "README.md".into(),
                    oid: readme,
                },
                gix_object::tree::Entry {
                    mode: gix_object::tree::EntryKind::Tree.into(),
                    filename: "build-action".into(),
                    oid: folder,
                },
            ],
        })?;
        commits.push(db.write(&gix_object::Commit {
            tree: root,
            parents: commits.last().copied().into_iter().collect(),
            author: Default::default(),
            committer: Default::default(),
            encoding: None,
            message: format!("record {n}").into(),
            extra_headers: Vec::new(),
        })?);
    }
    let mut objects = db
        .take_object_memory()
        .expect("in-memory object storage is still enabled");
    commits.reverse();
    Ok((gix_pack::testing::Memory::new(objects.drain()), commits))
}

/// The fixture's database, the counts of its history, and its commits.
fn fixture_counts() -> crate::Result<(gix_odb::HandleArc, Vec<output::Count>, Vec<ObjectId>)> {
    let db = db(DbKind::DeterministicGeneratedContent, object_hash())?;
    let head = crate::hex_to_id_for_hash(
        object_hash(),
        "dfcb5e39ac6eb30179808bbab721e8a28ce1b52e",
        "ad454f92f046c2873aebac2686d30d5b100ee10fae1a28e2994df52a0c097cae",
    );
    let commits = gix_traverse::commit::Simple::new(Some(head), db.clone())
        .map(|info| info.map(|info| info.id))
        .collect::<Result<Vec<_>, _>>()?;
    let counts = counts_of(&db, &commits)?;
    Ok((db, counts, commits))
}

#[test]
fn a_fixture_repository_packs_with_deltas_that_git_accepts() -> crate::Result {
    let (db, counts, commits) = fixture_counts()?;
    let ids = ids_of(&counts);
    let without_deltas = pack_of(counts.clone(), db.clone(), mode(0, 50), None)?;
    let pack = pack_of(counts, db.clone(), GIT_DEFAULTS, None)?;

    let verified = verify_with_git(&pack, &ids, &db)?;
    assert!(
        verified.deltas > ids.len() / 3,
        "many of the fixture's files are versions of each other: {verified:?}"
    );
    assert!(verified.max_depth <= 50, "{verified:?}");
    assert!(
        pack.len() < without_deltas.len() * 2 / 3,
        "deltas make the pack smaller: {} with deltas, {} without",
        pack.len(),
        without_deltas.len()
    );
    // Most of the fixture's files are smaller than 64 bytes. git means a delta to save at least the size of a hash
    // (`trg_size/2 - rawsz`), but computes that unsigned, so with SHA-256 it wraps for objects of 50 to 63 bytes and
    // takes any delta of them. That makes its SHA-256 pack of the fixture smaller; the rule as meant doesn't wrap.
    if object_hash() == gix_hash::Kind::Sha1 {
        let git = git_pack_size(&verified.repo, &commits, 10, 50)?;
        assert!(
            pack.len() * 100 <= git * 102,
            "as small as git makes it: {} bytes, git {git}",
            pack.len()
        );
    }
    Ok(())
}

#[test]
fn versions_of_a_folder_of_records_are_deltas_of_each_other() -> crate::Result {
    let (db, commits) = records_in_one_folder(200)?;
    let counts = counts_of(&db, &commits)?;
    let ids = ids_of(&counts);
    let without_deltas = pack_of(counts.clone(), db.clone(), mode(0, 50), None)?;
    let pack = pack_of(counts, db.clone(), GIT_DEFAULTS, None)?;

    let verified = verify_with_git(&pack, &ids, &db)?;
    assert!(
        verified.tree_deltas >= 200 - 200 / 50,
        "every version of the folder is a delta, but those that start a chain, at most one in each 50: {verified:?}"
    );
    assert!(verified.max_depth <= 50, "{verified:?}");
    assert!(
        pack.len() * 4 < without_deltas.len(),
        "the folder's versions are mostly the same: {} with deltas, {} without",
        pack.len(),
        without_deltas.len()
    );
    let git = git_pack_size(&verified.repo, &commits, 10, 50)?;
    assert!(
        pack.len() * 100 <= git * 102,
        "as small as git makes it: {} bytes, git {git}",
        pack.len()
    );
    Ok(())
}

#[test]
fn the_depth_of_delta_chains_is_capped() -> crate::Result {
    let (db, commits) = records_in_one_folder(120)?;
    let counts = counts_of(&db, &commits)?;
    let ids = ids_of(&counts);
    for depth in [1, 3, 10] {
        let pack = pack_of(counts.clone(), db.clone(), mode(10, depth), None)?;
        let verified = verify_with_git(&pack, &ids, &db)?;
        assert!(verified.deltas > 0, "depth {depth}: {verified:?}");
        assert_eq!(
            verified.max_depth, depth as usize,
            "depth {depth}: chains grow up to the cap, never beyond: {verified:?}"
        );
    }

    let pack = pack_of(counts, db.clone(), mode(10, 0), None)?;
    let verified = verify_with_git(&pack, &ids, &db)?;
    assert_eq!(verified.deltas, 0, "depth 0 allows no delta at all");
    Ok(())
}

#[test]
fn a_window_of_zero_stores_every_object_whole_and_of_one_tries_the_object_before() -> crate::Result {
    let (db, commits) = records_in_one_folder(30)?;
    let counts = counts_of(&db, &commits)?;
    let ids = ids_of(&counts);
    let pack = pack_of(counts.clone(), db.clone(), mode(0, 50), None)?;
    let verified = verify_with_git(&pack, &ids, &db)?;
    assert_eq!(verified.deltas, 0, "there is no other object to try");

    let pack = pack_of(counts, db.clone(), mode(1, 50), None)?;
    let verified = verify_with_git(&pack, &ids, &db)?;
    assert_eq!(
        verified.deltas,
        30 - 1,
        "each version of the folder but the largest is a delta: {verified:?}"
    );
    assert_eq!(
        verified.max_depth, 1,
        "each is a delta of the largest, which stays in the window as the base that served last"
    );
    Ok(())
}

#[test]
fn window_memory_bounds_the_window_without_breaking_the_pack() -> crate::Result {
    let (db, commits) = records_in_one_folder(120)?;
    let counts = counts_of(&db, &commits)?;
    let ids = ids_of(&counts);
    let unbounded = pack_of(counts.clone(), db.clone(), mode(50, 50), None)?;
    let bounded = pack_of(
        counts,
        db.clone(),
        Mode::DeltaCompression {
            window: 50,
            depth: 50,
            window_memory: Some(1),
        },
        None,
    )?;
    let verified = verify_with_git(&bounded, &ids, &db)?;
    assert!(
        verified.deltas > 0,
        "the last object stays in the window, however small its memory: {verified:?}"
    );
    assert!(unbounded != bounded, "a window of one object finds other deltas");
    Ok(())
}

#[test]
fn the_same_input_gives_the_same_pack_whatever_the_threads() -> crate::Result {
    let (db, commits) = records_in_one_folder(1100)?;
    let counts = counts_of(&db, &commits)?;
    assert!(
        counts.len() > 4_000,
        "enough objects to read them on many threads, and to search them in many segments"
    );
    let first = pack_of(counts.clone(), db.clone(), GIT_DEFAULTS, Some(1))?;
    let again = pack_of(counts.clone(), db.clone(), GIT_DEFAULTS, Some(1))?;
    let threaded = pack_of(counts.clone(), db.clone(), GIT_DEFAULTS, Some(4))?;
    assert!(first == again, "the same input gives the same bytes");
    assert!(first == threaded, "the amount of threads doesn't change the pack");
    let verified = verify_with_git(&threaded, &ids_of(&counts), &db)?;
    assert!(verified.deltas > 1000, "each segment finds its deltas: {verified:?}");

    let (db, counts, _commits) = fixture_counts()?;
    let first = pack_of(counts.clone(), db.clone(), GIT_DEFAULTS, Some(1))?;
    let threaded = pack_of(counts, db, GIT_DEFAULTS, Some(4))?;
    assert!(first == threaded, "the amount of threads doesn't change the pack");
    Ok(())
}

/// Pack a copy of a real repository, at the path in `GIX_PACK_DELTA_SAMPLE`, and have git check it.
/// The repository itself is only read, by cloning it.
#[test]
#[ignore = "needs a real repository named by GIX_PACK_DELTA_SAMPLE"]
fn a_real_repository_packs_with_deltas_that_git_accepts() -> crate::Result {
    let source = std::env::var_os("GIX_PACK_DELTA_SAMPLE").expect("GIX_PACK_DELTA_SAMPLE names a repository");
    let dir = gix_testtools::tempfile::tempdir()?;
    let copy = dir.path().join("sample.git");
    let status = gix_testtools::git_command(dir.path())
        .args(["clone", "--quiet", "--bare", "--no-local"])
        .arg(&source)
        .arg(&copy)
        .status()?;
    assert!(status.success(), "the sample can be copied");
    let commits: Vec<ObjectId> = gix_testtools::git(&copy, "rev-list --all")?
        .lines()
        .map(|hex| ObjectId::from_hex(hex.as_bytes()))
        .collect::<Result<_, _>>()?;
    let object_hash = ObjectId::from_hex(gix_testtools::git(&copy, "rev-parse HEAD")?.trim().as_bytes())?.kind();
    assert_eq!(object_hash, crate::object_hash(), "run with the sample's object hash");
    let db = {
        let store = gix_odb::Store::at_opts(
            copy.join("objects"),
            object_hash,
            &mut None.into_iter(),
            gix_odb::store::init::Options::default(),
        )?;
        let mut cache = std::sync::Arc::new(store).to_cache_arc();
        cache.prevent_pack_unload();
        cache
    };
    let counts = counts_of(&db, &commits)?;
    let ids = ids_of(&counts);
    for (window, depth) in [(10, 50), (10, 10), (250, 50)] {
        let pack = pack_of(counts.clone(), db.clone(), mode(window, depth), None)?;
        let verified = verify_with_git(&pack, &ids, &db)?;
        assert!(verified.deltas > 0, "{verified:?}");
        assert!(verified.max_depth <= depth as usize, "depth {depth}: {verified:?}");
        let git = git_pack_size(&copy, &commits, window, depth)?;
        eprintln!(
            "window {window}, depth {depth}: {} bytes, git {git}; {} objects, {} deltas, {} deep at most",
            pack.len(),
            verified.objects,
            verified.deltas,
            verified.max_depth
        );
    }
    Ok(())
}
