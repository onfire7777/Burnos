//! All captures are one-shot synthetic fixtures. No OS clipboard, files or peers.
use burnos::clipboard_history::{
    Error, Format, History, Id, Limits, Policy, Recorded, Redaction, SyncRecord,
};

#[test]
fn protected_source_is_never_invoked() {
    let mut history = History::default();
    let result = history.capture(0, Policy::default(), || panic!("must not read"));
    assert_eq!(result, Ok(Recorded::Redacted(Redaction::Protected)));
    assert_eq!(history.entries(0).count(), 0);
}

#[test]
fn screen_the_entire_input_before_clipping_for_display() {
    let mut history = History::default();
    let hidden = format!("{} API_\u{200b}KEY=fictional", "safe ".repeat(100));
    let result = history.capture(2, Policy::MayShare, || vec![Format::Text(hidden)]);
    assert_eq!(result, Ok(Recorded::Redacted(Redaction::Credential)));
    assert_eq!(history.entries(2).count(), 0);
    history
        .capture(3, Policy::LocalOnly, || {
            vec![Format::Text("A\n\u{202e}京abc".into())]
        })
        .unwrap();
    let entry = history.entries(3).next().unwrap();
    assert_eq!(entry.preview(), "A 京abc");
    assert_eq!(entry.policy(), Policy::LocalOnly);
}

#[test]
fn one_shot_text_preserves_spacing_and_normalizes_newlines() {
    let mut history = History::default();
    let result = history
        .capture(10, Policy::LocalOnly, || {
            vec![Format::Text("  First\r\nSecond\r終  ".into())]
        })
        .unwrap();
    let entry = history.entries(10).next().unwrap();
    assert_eq!(result, Recorded::Inserted(entry.id()));
    assert!(matches!(entry.formats(), [Format::Text(s)] if s == "  First\nSecond\n終  "));
}

fn put(h: &mut History, at: u64, policy: Policy, s: &str) -> Recorded {
    h.capture(at, policy, || vec![Format::Text(s.into())])
        .unwrap()
}
fn inserted(receipt: Recorded) -> Id {
    let Recorded::Inserted(id) = receipt else {
        panic!("expected insert")
    };
    id
}

#[test]
fn duplicate_refreshes_without_weakening_restrictions_or_reusing_ids() {
    let mut history = History::new(Limits {
        max_entries: 2,
        ttl_ms: 10,
        ..Limits::default()
    })
    .unwrap();
    let a = inserted(put(&mut history, 1, Policy::MayShare, "A\r\n"));
    put(&mut history, 2, Policy::LocalOnly, "B");
    assert_eq!(
        put(&mut history, 3, Policy::LocalOnly, "A\n"),
        Recorded::Refreshed(a)
    );
    assert_eq!(
        put(&mut history, 4, Policy::MayShare, "A\r"),
        Recorded::Refreshed(a)
    );
    let entry = history.entries(4).next().unwrap();
    assert_eq!(
        (entry.id(), entry.copies(), entry.policy()),
        (a, 3, Policy::LocalOnly)
    );
    let c = inserted(put(&mut history, 5, Policy::LocalOnly, "C"));
    assert_eq!(
        history.entries(11).map(|e| e.id()).collect::<Vec<_>>(),
        [c, a]
    );
    assert_eq!(history.entries(14).count(), 1);
    assert_eq!(history.entries(15).count(), 0);
    let fresh = inserted(put(&mut history, 15, Policy::LocalOnly, "A\n"));
    assert_ne!(fresh, a);
    assert!(history.remove(fresh));
    assert!(!history.remove(fresh));
    history.clear();
    assert_ne!(
        inserted(put(&mut history, 16, Policy::LocalOnly, "A\n")),
        fresh
    );
}

#[test]
fn byte_quota_rejects_oversize_atomically_and_evicts_oldest_first() {
    // v1 header (5) and field framing (5) also count against both quotas.
    let limits = Limits {
        max_entry_bytes: 14,
        max_total_bytes: 26,
        ..Limits::default()
    };
    let mut h = History::new(limits).unwrap();
    put(&mut h, 5, Policy::LocalOnly, "ab");
    let b = inserted(put(&mut h, 6, Policy::LocalOnly, "🦀"));
    assert_eq!(
        h.capture(6, Policy::LocalOnly, || vec![Format::Text("🦀a".into())]),
        Err(Error::TooLarge)
    );
    assert_eq!(h.entries(6).count(), 2);
    put(&mut h, 7, Policy::LocalOnly, "cd");
    assert_eq!(h.entries(7).last().unwrap().id(), b);
    put(&mut h, 8, Policy::LocalOnly, "1234");
    assert_eq!(h.entries(8).count(), 2);
    put(&mut h, 9, Policy::LocalOnly, "5678");
    assert_eq!(h.entries(9).count(), 1);
    assert!(
        History::new(Limits {
            max_entries: 0,
            ..limits
        })
        .is_err()
    );
    assert!(
        History::new(Limits {
            ttl_ms: 0,
            ..limits
        })
        .is_err()
    );
    h.clear();
    assert_eq!(h.entries(10).count(), 0);
}

fn rich() -> Vec<Format> {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/clipboard_history/rich.json")).unwrap();
    let string = |key: &str| f[key].as_str().unwrap().to_owned();
    vec![
        Format::Text(string("plain")),
        Format::Html(string("html")),
        Format::Rtf(string("rtf")),
        Format::Url(string("url")),
        Format::Color([15, 30, 42, 255]),
        Format::Files(serde_json::from_value(f["files"].clone()).unwrap()),
    ]
}

#[test]
fn equivalent_rich_bundles_have_one_identity_but_distinct_flavors_do_not() {
    let mut h = History::default();
    let id = inserted(h.capture(1, Policy::MayShare, rich).unwrap());
    let mut reversed = rich();
    reversed.reverse();
    assert_eq!(
        h.capture(2, Policy::MayShare, || reversed),
        Ok(Recorded::Refreshed(id))
    );
    let e = h.entries(2).next().unwrap();
    assert_eq!(e.preview(), "  Ticket 42 Café ☕  ");
    assert!(
        e.formats()
            .iter()
            .any(|f| matches!(f, Format::Files(paths) if paths[1]==r"D:\Synthetic\draft.txt"))
    );
    assert!(
        e.formats()
            .iter()
            .any(|f| matches!(f, Format::Html(s) if s.ends_with("</p>\n")))
    );
    let digest = *e.fingerprint();
    put(&mut h, 3, Policy::LocalOnly, "  Ticket 42\nCafé ☕  ");
    assert_ne!(*h.entries(3).next().unwrap().fingerprint(), digest);
    assert_eq!(h.entries(3).count(), 2);
}

#[test]
fn bad_secondary_flavor_rejects_entire_capture() {
    let mut h = History::default();
    for bad in [
        Format::Text("conflict".into()),
        Format::Html("<incomplete".into()),
        Format::Rtf(r"{\rtf1 unclosed".into()),
        Format::Rtf(r"{\rtf1 \bin4 abcd}".into()),
        Format::Url("javascript:void(0)".into()),
        Format::Files(vec![]),
        Format::Files(vec!["/tmp/../bad".into()]),
        Format::Files(vec!["f".into(); 129]),
    ] {
        assert!(
            h.capture(1, Policy::LocalOnly, || vec![
                Format::Text("OK".into()),
                bad
            ])
            .is_err()
        );
    }
    assert!(h.capture(1, Policy::LocalOnly, Vec::new).is_err());
    for part in [
        Format::Html("<b>password=example</b>".into()),
        Format::Files(vec!["/fake/token=example".into()]),
    ] {
        assert_eq!(
            h.capture(2, Policy::MayShare, || vec![
                Format::Text("safe".into()),
                part
            ]),
            Ok(Recorded::Redacted(Redaction::Credential))
        );
    }
    assert_eq!(h.entries(2).count(), 0);
}

fn png_fixture() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0, 255]).unwrap();
    }
    bytes
}

#[test]
fn png_payload_is_borrowed_with_validated_geometry() {
    let mut h = History::default();
    for bad in [
        Vec::new(),
        b"not png".to_vec(),
        png_fixture()[..25].to_vec(),
    ] {
        assert!(
            h.capture(0, Policy::LocalOnly, || vec![Format::Png(bad)])
                .is_err()
        );
    }
    h.capture(1, Policy::LocalOnly, || vec![Format::Png(png_fixture())])
        .unwrap();
    let e = h.entries(1).next().unwrap();
    let img = e.image().unwrap();
    assert_eq!((img.width, img.height), (2, 1));
    assert_eq!(img.png, png_fixture());
    assert_eq!(e.preview(), "PNG 2×1");
}

#[test]
fn canonical_wire_round_trip_cannot_grant_permission_or_bypass_screening() {
    let mut sender = History::default();
    let mut receiver = History::default();
    sender.capture(1, Policy::MayShare, rich).unwrap();
    let e = sender.entries(1).next().unwrap();
    let wire = e.encode_for_sync(4096).unwrap();
    assert_eq!(e.encode_for_sync(wire.len() - 1), Err(Error::TooLarge));
    let id = inserted(receiver.import_local(1, &wire).unwrap());
    let other = receiver.entries(1).next().unwrap();
    assert!(other.formats() == e.formats());
    assert_eq!(other.fingerprint(), e.fingerprint());
    assert_eq!(other.encode_for_sync(4096), Err(Error::LocalOnly));
    assert_eq!(
        receiver.capture(2, Policy::MayShare, rich),
        Ok(Recorded::Refreshed(id))
    );
    assert_eq!(
        receiver.entries(2).next().unwrap().policy(),
        Policy::LocalOnly
    );
    put(&mut sender, 2, Policy::MayShare, "hi");
    let encoded = sender
        .entries(2)
        .next()
        .unwrap()
        .encode_for_sync(12)
        .unwrap();
    assert_eq!(encoded, b"BCH\x01\x01\x01\0\0\0\x02hi");
    let secret = b"BCH\x01\x01\x01\0\0\0\x0btoken=dummy";
    assert_eq!(
        receiver.import_local(3, secret),
        Ok(Recorded::Redacted(Redaction::Credential))
    );
    assert_eq!(receiver.entries(3).count(), 1);
}

#[test]
fn malformed_frames_fail_without_importing_prefixes() {
    let mut h = History::default();
    for bytes in [
        b"BCH\x02\x01\x01\0\0\0\x02hi".as_slice(),
        b"BCH\x01\x01\x01\0\0\0\x01\xff",
        b"BCH\x01\x01\x01\xff\xff\xff\xff",
        b"BCH\x01\x01\x06\0\0\0\x04\xff\xff\xff\xff",
        b"BCH\x01\x01\x01\0\0\0\x01ab",
        b"BCH\x01\x01\xff\0\0\0\x01a",
        b"BCH\x01\x02\x01\0\0\0\x01a\x01\0\0\0\x01a",
    ] {
        assert!(h.import_local(0, bytes).is_err());
    }
    let mut sender = History::default();
    sender.capture(1, Policy::MayShare, rich).unwrap();
    let bytes = sender
        .entries(1)
        .next()
        .unwrap()
        .encode_for_sync(4096)
        .unwrap();
    for i in 0..bytes.len() {
        assert!(h.import_local(1, &bytes[..i]).is_err());
    }
    assert_eq!(h.entries(1).count(), 0);
}

#[test]
fn image_annotation_round_trips_without_changing_copy_identity() {
    let mut h = History::default();
    let bundle = || vec![Format::Text("caption".into()), Format::Png(png_fixture())];
    let id = inserted(h.capture(0, Policy::MayShare, bundle).unwrap());
    let original = *h.entries(0).next().unwrap().fingerprint();
    h.attach_image_text(1, id, "local\r\nnotes".into()).unwrap();
    assert_eq!(
        h.capture(2, Policy::MayShare, bundle),
        Ok(Recorded::Refreshed(id))
    );
    let e = h.entries(2).next().unwrap();
    assert_eq!(e.image_text(), Some("local\nnotes"));
    assert_eq!(*e.fingerprint(), original);
    let payload = e.encode_for_sync(1024).unwrap();
    assert_eq!(e.encode_for_sync(payload.len() - 1), Err(Error::TooLarge));
    let mut r = History::default();
    r.import_local(3, &payload).unwrap();
    let other = r.entries(3).next().unwrap();
    assert_eq!(other.image_text(), Some("local\nnotes"));
    assert_eq!(other.image().unwrap().png, png_fixture());
    assert_eq!(other.policy(), Policy::LocalOnly);
    assert_eq!(
        h.attach_image_text(4, id, "password=dummy".into()),
        Err(Error::Sensitive)
    );
    assert_eq!(h.entries(4).count(), 0);
    assert_eq!(
        h.attach_image_text(5, id, "late".into()),
        Err(Error::MissingImage)
    );
}

#[test]
fn annotation_cannot_bypass_quota_or_extend_expiry() {
    let mut h = History::new(Limits {
        max_total_bytes: png_fixture().len() + 18,
        ttl_ms: 5,
        ..Limits::default()
    })
    .unwrap();
    let id = inserted(
        h.capture(1, Policy::MayShare, || vec![Format::Png(png_fixture())])
            .unwrap(),
    );
    assert_eq!(
        h.attach_image_text(2, id, "1234".into()),
        Err(Error::TooLarge)
    );
    let id = inserted(
        h.capture(3, Policy::MayShare, || vec![Format::Png(png_fixture())])
            .unwrap(),
    );
    h.attach_image_text(4, id, "abc".into()).unwrap();
    assert_eq!(
        h.attach_image_text(8, id, "abc".into()),
        Err(Error::MissingImage)
    );
    assert_eq!(h.entries(8).count(), 0);
    let text = inserted(put(&mut h, 9, Policy::LocalOnly, "text"));
    assert_eq!(
        h.attach_image_text(10, text, "not an image".into()),
        Err(Error::MissingImage)
    );
}

#[test]
fn stale_results_do_not_cross_profile_boundaries() {
    let mut a = History::default();
    let mut b = History::default();
    let capture = || vec![Format::Png(png_fixture())];
    let id = inserted(a.capture(1, Policy::LocalOnly, capture).unwrap());
    b.capture(1, Policy::LocalOnly, capture).unwrap();
    assert_eq!(
        b.attach_image_text(2, id, "wrong session".into()),
        Err(Error::MissingImage)
    );
    assert!(!b.remove(id));
    assert!(b.entries(2).next().unwrap().image_text().is_none());
}

#[test]
fn empty_markup_and_overlarge_geometry_are_refused() {
    let mut h = History::default();
    let mut wide = Vec::new();
    png::Encoder::new(&mut wide, 8193, 1)
        .write_header()
        .unwrap();
    assert_eq!(
        h.capture(0, Policy::LocalOnly, || vec![Format::Png(wide)]),
        Err(Error::TooLarge)
    );
    assert_eq!(
        h.capture(0, Policy::LocalOnly, || vec![Format::Html("<>".into())]),
        Err(Error::Invalid)
    );
}
