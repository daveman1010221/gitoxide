use gix_pack::data::delta;

/// Lines of text, `len` bytes or a little more, the same for the same `seed`.
fn text(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut text = Vec::with_capacity(len + 80);
    let mut line = 0;
    while text.len() < len {
        line += 1;
        let words: Vec<String> = (0..rng.usize(3..12))
            .map(|_| format!("w{:x}", rng.u32(..0x1_0000)))
            .collect();
        text.extend_from_slice(format!("{line}: {}\n", words.join(" ")).as_bytes());
    }
    text
}

/// A signed record as JSON, like the ones an evidence store keeps: a payload that differs from record to record,
/// and a signature carrying the same certificate chain each time.
fn signed_record(n: u32) -> Vec<u8> {
    let mut rng = fastrand::Rng::with_seed(u64::from(n));
    let mut noise = |len: usize| -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        std::iter::repeat_with(|| char::from(ALPHABET[rng.usize(..ALPHABET.len())]))
            .take(len)
            .collect()
    };
    let certificate = |seed: u64| -> String {
        let mut rng = fastrand::Rng::with_seed(seed);
        let mut body = String::new();
        for _ in 0..9 {
            body.extend(std::iter::repeat_with(|| char::from(b'A' + rng.u8(..26))).take(64));
            body.push_str("\\n");
        }
        format!("-----BEGIN CERTIFICATE-----\\n{body}-----END CERTIFICATE-----\\n")
    };
    let checked = (n * 7) % 31;
    format!(
        r#"{{
  "payload": {{
    "subject": {{
      "target": "cluster-{}"
    }},
    "verdicts": [
      {{
        "id": "workloads-genuine",
        "statement": "every workload is what its owner made",
        "verdict": "holds",
        "witness": [
          "judged {checked} workloads, condemned 0"
        ]
      }},
      {{
        "id": "deployments-match-record",
        "statement": "what is deployed is what the signed record says",
        "verdict": "{}",
        "witness": []
      }}
    ],
    "judged_at_unix_secs": {},
    "type": "attestation"
  }},
  "signature": {{
    "algorithm": "ecdsa-p256-sha256",
    "value": "{}",
    "certificate_chain": [
      "{}",
      "{}"
    ]
  }}
}}
"#,
        n % 3,
        if n.is_multiple_of(5) { "fails" } else { "holds" },
        1_795_677_783 + u64::from(n) * 60,
        noise(88),
        certificate(u64::from(n / 60)),
        certificate(1),
    )
    .into_bytes()
}

#[test]
fn a_small_edit_gives_a_small_delta() {
    let base = text(1, 8 * 1024);
    let mut target = base.clone();
    target.splice(4000..4010, *b"an edit made in the middle of the text");
    target.splice(100..100, *b"and an insertion near its start");

    let mut out = Vec::new();
    let written = delta::encode(&base, &target, target.len(), &mut out).expect("an edit of a large base fits");
    assert!(
        written <= 100,
        "two copies, two insertions and the header: {written} bytes for a target of {}",
        target.len()
    );

    out.clear();
    let written = delta::encode(&base, &base, base.len(), &mut out).expect("an identical target fits");
    assert!(
        written <= 8,
        "an identical target is one copy and the header: {written} bytes"
    );
}

#[test]
fn a_delta_never_exceeds_its_bound_nor_its_target() {
    let base = text(1, 4 * 1024);
    let unrelated = text(2, 4 * 1024);
    let mut out = Vec::new();
    assert_eq!(
        delta::encode(&base, &unrelated, usize::MAX, &mut out),
        None,
        "a delta of unrelated text is larger than the text, so none is kept"
    );
    assert!(out.is_empty(), "nothing is appended when no delta is kept");

    let edited = [&base[..2000], b"a change".as_slice(), &base[2000..]].concat();
    let written = delta::encode(&base, &edited, usize::MAX, &mut out).expect("a related target fits");
    assert_eq!(written, out.len(), "the size returned is the size appended");
    for max_size in 0..written + 4 {
        let mut bounded = vec![b'x'];
        match delta::encode(&base, &edited, max_size, &mut bounded) {
            Some(n) => assert!(
                n <= max_size && bounded[1..] == out[..],
                "within the bound of {max_size} bytes, the same delta is kept"
            ),
            None => assert!(
                max_size < written && bounded == b"x",
                "a delta of {written} bytes is refused only by a bound below it, here {max_size}"
            ),
        }
    }
    assert_eq!(
        delta::encode(&base, b"", usize::MAX, &mut out),
        None,
        "an empty target is never worth a delta"
    );
}

#[test]
fn one_index_serves_many_targets() {
    let base = text(3, 16 * 1024);
    let index = delta::Index::new(&base);
    assert_eq!(index.base(), base.as_slice(), "the index names its base");
    for (n, at) in [10usize, 5000, 9000, 16_000].into_iter().enumerate() {
        let mut target = base.clone();
        target.insert(at, b'!');
        let (mut reused, mut fresh) = (Vec::new(), Vec::new());
        let reused_len = index.encode(&target, usize::MAX, &mut reused);
        let fresh_len = delta::encode(&base, &target, usize::MAX, &mut fresh);
        assert_eq!(
            (reused_len, &reused),
            (fresh_len, &fresh),
            "target {n}: a reused index encodes as one built for the target alone"
        );
        assert!(
            reused_len.is_some_and(|n| n < 40),
            "target {n}: one inserted byte is a small delta"
        );
    }
}

#[test]
fn records_of_one_shape_are_small_deltas_of_each_other() {
    let records: Vec<_> = (0..200).map(signed_record).collect();
    let (mut targets, mut deltas) = (0, 0);
    let mut out = Vec::new();
    for pair in records.windows(2) {
        let [base, target] = pair else {
            unreachable!("windows of two")
        };
        out.clear();
        let written = delta::encode(base, target, target.len(), &mut out).expect("records of one shape fit");
        targets += target.len();
        deltas += written;
    }
    assert!(
        deltas * 4 < targets,
        "a record's delta against the one before it is under a quarter of the record: {deltas} of {targets} bytes"
    );
}

mod git_reads_the_deltas {
    use std::io::Write;

    use gix_pack::data::{delta, output};

    use super::{signed_record, text};

    /// Pack each base whole and each target as an `OFS_DELTA` against its base, as made by the encoder.
    fn pack_of(pairs: &[(Vec<u8>, Vec<u8>)], object_hash: gix_hash::Kind) -> gix_testtools::Result<Vec<u8>> {
        let deflate = |data: &[u8]| -> std::io::Result<Vec<u8>> {
            let mut out = gix_zlib::stream::deflate::Write::new(Vec::new(), gix_zlib::Compression::DEFAULT);
            out.write_all(data)?;
            out.flush()?;
            Ok(out.into_inner())
        };
        let mut entries = Vec::new();
        for (base, target) in pairs {
            let base_index = entries.len();
            entries.push(output::Entry {
                id: gix_object::compute_hash(object_hash, gix_object::Kind::Blob, base)?,
                kind: output::entry::Kind::Base(gix_object::Kind::Blob),
                decompressed_size: base.len(),
                compressed_data: deflate(base)?,
            });
            let mut delta = Vec::new();
            delta::encode(base, target, target.len(), &mut delta).expect("each target is related to its base");
            entries.push(output::Entry {
                id: gix_object::compute_hash(object_hash, gix_object::Kind::Blob, target)?,
                kind: output::entry::Kind::DeltaRef {
                    object_index: base_index,
                },
                decompressed_size: delta.len(),
                compressed_data: deflate(&delta)?,
            });
        }
        let num_entries = u32::try_from(entries.len())?;
        let mut writer = output::bytes::FromEntriesIter::new(
            std::iter::once(Ok(entries)),
            Vec::new(),
            num_entries,
            gix_pack::data::Version::V2,
            object_hash,
        );
        for written in writer.by_ref() {
            written?;
        }
        Ok(writer.into_write())
    }

    #[test]
    fn with_index_pack_verify_pack_cat_file_and_fsck() -> gix_testtools::Result {
        let object_hash = gix_testtools::object_hash();
        let large = text(4, 200 * 1024);
        let pairs = vec![
            (signed_record(1), signed_record(2)),
            (text(5, 8 * 1024), {
                let mut target = text(5, 8 * 1024);
                target.splice(3000..3100, *b"replaced");
                target
            }),
            // Copies longer than one copy instruction holds, and a block moved to the front.
            (large.clone(), [&large[150_000..150_500], &large[..]].concat()),
        ];
        let pack = pack_of(&pairs, object_hash)?;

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
        index_pack.stdin.take().expect("stdin is piped").write_all(&pack)?;
        let index_pack = index_pack.wait_with_output()?;
        assert!(
            index_pack.status.success(),
            "git index-pack accepts the pack: {}",
            String::from_utf8_lossy(&index_pack.stderr)
        );
        let pack_hash = String::from_utf8(index_pack.stdout)?;
        let pack_hash = pack_hash
            .trim()
            .strip_prefix("pack\t")
            .expect("index-pack names the pack it wrote");
        let index_path = repo.join("objects/pack").join(format!("pack-{pack_hash}.idx"));

        let verified = gix_testtools::git(&repo, &format!("verify-pack -v {}", index_path.display()))?;
        for (base, target) in &pairs {
            let base_id = gix_object::compute_hash(object_hash, gix_object::Kind::Blob, base)?;
            let target_id = gix_object::compute_hash(object_hash, gix_object::Kind::Blob, target)?;
            let line = verified
                .lines()
                .find(|line| line.starts_with(&target_id.to_string()))
                .expect("verify-pack lists every object");
            let fields: Vec<_> = line.split_whitespace().collect();
            let base_hex = base_id.to_string();
            assert_eq!(
                fields.get(5..7),
                Some(["1", base_hex.as_str()].as_slice()),
                "git sees the target as a delta of depth 1 against its base: {line}"
            );

            let blob = gix_testtools::git_command(&repo)
                .args(["cat-file", "blob", &target_id.to_string()])
                .output()?;
            assert!(blob.status.success(), "git reads the delta object");
            assert!(blob.stdout == *target, "git recreates the target from the delta");
        }
        gix_testtools::git(&repo, "fsck --strict --no-dangling")?;

        let bundle = gix_pack::Bundle::at(&index_path, object_hash)?;
        let mut buf = Vec::new();
        for (_base, target) in &pairs {
            let target_id = gix_object::compute_hash(object_hash, gix_object::Kind::Blob, target)?;
            let (object, _location) = bundle
                .find(
                    &target_id,
                    &mut buf,
                    &mut gix_zlib::Inflate::default(),
                    &mut gix_pack::cache::Never,
                )?
                .expect("the target is in the pack");
            assert!(object.data == target.as_slice(), "gitoxide recreates the target too");
        }
        Ok(())
    }
}
