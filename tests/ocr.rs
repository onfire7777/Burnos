#[path = "ocr/fixtures.rs"]
mod fixtures;

use burnos::ocr::{
    Access, Bounds, Config, Control, Engine, Error, GrayImage, Language, Ocr, OcrResult, Region,
};
use fixtures::{HI, TinyFont, bmp, png};
use std::{
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

fn run(ocr: &Ocr, bytes: &[u8]) -> Result<OcrResult, Error> {
    ocr.submit(Access::RequestedNonSensitive, bytes, Config::default())?
        .wait()
}

#[test]
fn reads_distinct_pixels_from_transparent_png_on_a_worker() {
    let ocr = Ocr::new(TinyFont).unwrap();
    for (rows, expected) in [
        (HI, "HI"),
        (
            ["###.#.#", ".#..#.#", ".#..###", ".#..#.#", "###.#.#"],
            "IH",
        ),
        (["......."; 5], ""),
    ] {
        let job = ocr
            .submit(
                Access::RequestedNonSensitive,
                &png(&rows),
                Config::default(),
            )
            .unwrap();
        let id = job.id();
        let result = job.wait().unwrap();
        assert_eq!(result.job_id, id);
        assert_eq!(result.text, expected);
        assert_eq!((result.width, result.height), (7, 5));
        if expected.is_empty() {
            assert!(result.regions.is_empty());
        } else {
            assert_eq!(result.regions[0].text, expected);
            assert_eq!(result.regions[0].confidence, Some(1.0));
            assert_eq!(result.regions[0].bounds.unwrap().width, 7);
        }
    }
}

#[test]
fn reads_padded_bmp_and_rejects_invalid_storage() {
    let ocr = Ocr::new(TinyFont).unwrap();
    for top_down in [true, false] {
        let image = bmp(top_down);
        assert_eq!(run(&ocr, &image).unwrap().text, "FI");
        for (index, value) in [(2, 1), (10, 20), (14, 0), (18, 0), (26, 2), (34, 1)] {
            let mut bad = image.clone();
            bad[index] = value;
            assert_eq!(run(&ocr, &bad).err(), Some(Error::InvalidImage));
        }
        for (index, value) in [(28, 8), (30, 1)] {
            let mut bad = image.clone();
            bad[index] = value;
            assert_eq!(run(&ocr, &bad).err(), Some(Error::UnsupportedFormat));
        }
    }
}

#[test]
fn rejects_short_corrupt_and_unsupported_images() {
    let ocr = Ocr::new(TinyFont).unwrap();
    for data in [b"<svg/>".as_slice(), b"\xff\xd8\xff", b"%PDF"] {
        assert_eq!(run(&ocr, data).err(), Some(Error::UnsupportedFormat));
    }
    for image in [png(&HI), bmp(true)] {
        for length in 0..image.len() {
            assert!(
                matches!(
                    run(&ocr, &image[..length]),
                    Err(Error::InvalidImage | Error::UnsupportedFormat)
                ),
                "length {length}"
            );
        }
    }
    let mut bad_crc = png(&HI);
    bad_crc[29] ^= 1;
    assert_eq!(run(&ocr, &bad_crc).err(), Some(Error::InvalidImage));
}

#[test]
fn rejects_huge_headers_before_trying_to_read_pixels() {
    let ocr = Ocr::new(TinyFont).unwrap();
    for (w, h) in [(8193u32, 1u32), (4096, 4096)] {
        let mut png_header = Vec::new();
        png::Encoder::new(&mut png_header, w, h)
            .write_header()
            .unwrap();
        let mut bmp_header = bmp(false);
        bmp_header[18..22].copy_from_slice(&w.to_le_bytes());
        bmp_header[22..26].copy_from_slice(&h.to_le_bytes());
        for image in [png_header, bmp_header] {
            assert_eq!(run(&ocr, &image).err(), Some(Error::TooLarge));
        }
    }
}

#[test]
fn denies_before_decode_or_admission() {
    let ocr = Ocr::new(TinyFont).unwrap();
    for access in [Access::default(), Access::Sensitive, Access::NotRequested] {
        assert_eq!(
            ocr.submit(access, &[], Config::default()).err(),
            Some(Error::Denied)
        );
    }
    assert_eq!(run(&ocr, &[]).err(), Some(Error::InvalidImage));
    assert_eq!(
        ocr.submit(
            Access::RequestedNonSensitive,
            &vec![0; 8 * 1024 * 1024 + 1],
            Config::default()
        )
        .err(),
        Some(Error::TooLarge)
    );
}

struct Lines(Vec<Region>);
impl Engine for Lines {
    fn recognize(
        &mut self,
        _: &GrayImage,
        _: &Language,
        _: &Control,
    ) -> Result<Vec<Region>, Error> {
        Ok(std::mem::take(&mut self.0))
    }
}

fn line(text: &str) -> Region {
    Region {
        text: text.into(),
        bounds: None,
        confidence: None,
    }
}

#[test]
fn joins_nonblank_lines_in_engine_order_without_fabricating_confidence() {
    let ocr = Ocr::new(Lines(vec![line("日本語"), line("  "), line("second")])).unwrap();
    let result = run(&ocr, &png(&HI)).unwrap();
    assert_eq!(result.text, "日本語\nsecond");
    assert_eq!(result.regions.len(), 2);
    assert!(result.regions[0].confidence.is_none());
}

#[test]
fn suppresses_sensitive_results_including_credential_like_lines() {
    let ocr = Ocr::new(Lines(vec![line("password: fictional fixture")])).unwrap();
    assert_eq!(run(&ocr, &png(&HI)).err(), Some(Error::Denied));
}

#[test]
fn rejects_invalid_regions_instead_of_releasing_partial_text() {
    let valid = Bounds {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let invalid = [
        Region {
            confidence: Some(f32::NAN),
            ..line("bad")
        },
        Region {
            confidence: Some(1.01),
            ..line("bad")
        },
        Region {
            confidence: Some(-0.1),
            ..line("bad")
        },
        Region {
            bounds: Some(Bounds {
                x: u32::MAX,
                ..valid
            }),
            ..line("bad")
        },
        Region {
            bounds: Some(Bounds { height: 0, ..valid }),
            ..line("bad")
        },
        Region {
            bounds: Some(Bounds { y: 5, ..valid }),
            ..line("bad")
        },
        line("bad\0data"),
    ];
    for region in invalid {
        let ocr = Ocr::new(Lines(vec![line("first"), region])).unwrap();
        assert_eq!(run(&ocr, &png(&HI)).err(), Some(Error::EngineFailed));
    }
}

#[test]
fn caps_lines_and_utf8_bytes_including_separators() {
    for regions in [
        (0..1025).map(|_| line("a")).collect(),
        vec![line(&"é".repeat(32_767)), line("bc")],
        vec![line(&" ".repeat(65_536)), line("x")],
    ] {
        let ocr = Ocr::new(Lines(regions)).unwrap();
        assert_eq!(run(&ocr, &png(&HI)).err(), Some(Error::TooLarge));
    }
}

fn config(tag: &str) -> Config {
    Config {
        language: Language::Tag(tag.into()),
        ..Config::default()
    }
}

#[test]
fn explicit_language_reaches_the_engine_or_fails_without_fallback() {
    struct Japanese;
    impl Engine for Japanese {
        fn supports_language(&self, tag: &str) -> bool {
            tag.eq_ignore_ascii_case("ja-JP")
        }
        fn recognize(
            &mut self,
            _: &GrayImage,
            language: &Language,
            _: &Control,
        ) -> Result<Vec<Region>, Error> {
            let Language::Tag(tag) = language else {
                return Err(Error::EngineFailed);
            };
            Ok(vec![line(tag)])
        }
    }
    let ocr = Ocr::new(Japanese).unwrap();
    let submit = |tag| ocr.submit(Access::RequestedNonSensitive, &png(&HI), config(tag));
    assert_eq!(submit("ja-JP").unwrap().wait().unwrap().text, "ja-JP");
    assert_eq!(
        submit("en").unwrap().wait().err(),
        Some(Error::LanguageUnavailable)
    );
    for bad in [
        "",
        "en-",
        "ja_JP",
        "1a",
        "en--gb",
        "en-abcdefghi",
        "en/path",
        "fr\n",
    ] {
        assert_eq!(submit(bad).err(), Some(Error::InvalidConfig));
    }
}

#[test]
fn rejects_invalid_time_budgets_before_queueing() {
    let ocr = Ocr::new(TinyFont).unwrap();
    for timeout in [Duration::ZERO, Duration::MAX] {
        let config = Config {
            timeout,
            ..Config::default()
        };
        assert_eq!(
            ocr.submit(Access::RequestedNonSensitive, &png(&HI), config)
                .err(),
            Some(Error::InvalidConfig)
        );
    }
}

#[test]
fn engine_failure_does_not_poison_next_job() {
    let ocr = Ocr::new(TinyFont).unwrap();
    assert_eq!(
        run(&ocr, &png(&["###"; 5])).err(),
        Some(Error::EngineFailed)
    );
    assert_eq!(run(&ocr, &png(&HI)).unwrap().text, "HI");
}

// A non-cooperative recognizer: hold exactly one invocation until released.
// Entry is signalled, never inferred from an arbitrary sleep.
struct Gate {
    block_call: usize,
    calls: usize,
    entered: Sender<()>,
    release: Receiver<()>,
}

impl Engine for Gate {
    fn recognize(
        &mut self,
        _: &GrayImage,
        _: &Language,
        _: &Control,
    ) -> Result<Vec<Region>, Error> {
        self.calls += 1;
        if self.calls == self.block_call {
            self.entered.send(()).unwrap();
            self.release
                .recv_timeout(Duration::from_secs(15))
                .map_err(|_| Error::EngineFailed)?;
        }
        Ok(vec![line(&self.calls.to_string())])
    }
}

fn gated(block_call: usize) -> (Ocr, Receiver<()>, Sender<()>) {
    let (entered, start) = mpsc::channel();
    let (end, release) = mpsc::channel();
    let ocr = Ocr::new(Gate {
        block_call,
        calls: 0,
        entered,
        release,
    })
    .unwrap();
    (ocr, start, end)
}

#[test]
fn bounded_queue_cancels_running_and_skips_abandoned_work() {
    let (ocr, entered, release) = gated(1);
    let submit = || ocr.submit(Access::RequestedNonSensitive, &png(&HI), Config::default());
    let active = submit().unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(active.try_take().is_none());
    let abandoned = submit().unwrap();
    let next = submit().unwrap();
    assert_eq!(submit().err(), Some(Error::Busy));
    drop(abandoned);
    active.cancel();
    assert_eq!(active.try_take().unwrap().err(), Some(Error::Cancelled));
    release.send(()).unwrap();
    assert_eq!(next.wait().unwrap().text, "2");
}

#[test]
fn stop_invalidates_even_a_completed_but_undelivered_result() {
    let (ocr, entered, release) = gated(2);
    let submit = || {
        ocr.submit(Access::RequestedNonSensitive, &png(&HI), Config::default())
            .unwrap()
    };
    let ready = submit();
    let active = submit();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let pending = submit();
    ocr.stop();
    for job in [ready, active, pending] {
        assert_eq!(job.wait().err(), Some(Error::Cancelled));
    }
    release.send(()).unwrap();
    assert_eq!(submit().wait().unwrap().text, "3");
}

#[test]
fn deadlines_include_queue_time_and_do_not_wait_for_a_blocked_engine() {
    let (ocr, entered, release) = gated(1);
    let submit = |timeout| {
        ocr.submit(
            Access::RequestedNonSensitive,
            &png(&HI),
            Config {
                timeout,
                ..Config::default()
            },
        )
        .unwrap()
    };
    let active = submit(Duration::from_secs(1));
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let queued = submit(Duration::from_millis(10));
    assert_eq!(queued.wait().err(), Some(Error::TimedOut));
    assert_eq!(active.wait().err(), Some(Error::TimedOut));
    release.send(()).unwrap();
    assert_eq!(submit(Duration::from_secs(5)).wait().unwrap().text, "2");
}
#[test]
fn polling_receives_a_ready_result_and_shutdown_cancels_the_rest() {
    let (ocr, entered, release) = gated(2);
    let ready = ocr
        .submit(Access::RequestedNonSensitive, &png(&HI), Config::default())
        .unwrap();
    let active = ocr
        .submit(Access::RequestedNonSensitive, &png(&HI), Config::default())
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let result = ready.try_take().unwrap().unwrap();
    assert_eq!(result.job_id, ready.id());
    assert_eq!(result.text, "1");
    drop(ocr);
    assert_eq!(active.wait().err(), Some(Error::Cancelled));
    release.send(()).unwrap();
}
