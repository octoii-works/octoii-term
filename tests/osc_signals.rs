use octoii_term::PtySize;
use octoii_term::vt::{
    ProgressState, ProgressUpdate, ShellBoundary, TermEvent, TermNotification, Vt,
};

fn osc(body: &[u8], terminator: &[u8]) -> Vec<u8> {
    [b"\x1b]".as_slice(), body, terminator].concat()
}

fn notification(title: Option<&str>, body: &str) -> TermEvent {
    TermEvent::Notification(TermNotification {
        title: title.map(str::to_owned),
        body: body.to_owned(),
    })
}

fn progress(state: ProgressState, progress: Option<u8>) -> TermEvent {
    TermEvent::Progress(ProgressUpdate { state, progress })
}

#[test]
fn standard_signals_support_both_terminators_and_every_split() {
    let cases: &[(&[u8], TermEvent)] = &[
        ("9;完了;次へ".as_bytes(), notification(None, "完了;次へ")),
        (b"9;4;0", progress(ProgressState::Clear, None)),
        (b"9;4;1;0", progress(ProgressState::Normal, Some(0))),
        (b"9;4;1;100", progress(ProgressState::Normal, Some(100))),
        (b"9;4;2;24", progress(ProgressState::Error, Some(24))),
        (b"9;4;3", progress(ProgressState::Indeterminate, None)),
        (b"9;4;4;42", progress(ProgressState::Paused, Some(42))),
        (b"9;4;4", progress(ProgressState::Paused, None)),
        (
            "777;notify;Build 🧪;Everything; passed".as_bytes(),
            notification(Some("Build 🧪"), "Everything; passed"),
        ),
        (
            b"133;A",
            TermEvent::ShellBoundary(ShellBoundary::PromptStart),
        ),
        (
            b"133;B",
            TermEvent::ShellBoundary(ShellBoundary::CommandStart),
        ),
        (
            b"133;C",
            TermEvent::ShellBoundary(ShellBoundary::CommandExecuted),
        ),
        (
            b"133;D",
            TermEvent::ShellBoundary(ShellBoundary::CommandFinished { exit_code: None }),
        ),
        (
            b"133;D;42",
            TermEvent::ShellBoundary(ShellBoundary::CommandFinished {
                exit_code: Some(42),
            }),
        ),
        (
            b"133;D;-1",
            TermEvent::ShellBoundary(ShellBoundary::CommandFinished {
                exit_code: Some(-1),
            }),
        ),
    ];
    let expected: Vec<_> = cases.iter().map(|(_, event)| event.clone()).collect();
    for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
        let mut input = b"before".to_vec();
        for (body, _) in cases {
            input.extend(osc(body, terminator));
        }
        input.extend_from_slice(b"after");
        for split in 0..=input.len() {
            let mut vt = Vt::new(PtySize::default());
            let first = vt.feed(&input[..split]);
            let second = vt.feed(&input[split..]);
            assert_eq!([first.filtered, second.filtered].concat(), b"beforeafter");
            assert_eq!(
                [first.events, second.events].concat(),
                expected,
                "cut {split}"
            );
            assert!(first.responses.is_empty() && second.responses.is_empty());
            assert!(vt.at_ground());
            assert_eq!(vt.raw_offset(), input.len() as u64);
            assert_eq!(vt.stream_offset(), b"beforeafter".len() as u64);
        }
        let mut vt = Vt::new(PtySize::default());
        let mut events = Vec::new();
        for fragment in input.chunks(1) {
            events.extend(vt.feed(fragment).events);
        }
        assert_eq!(events, expected);
        assert_eq!(vt.read_screen(0).visible_text, "beforeafter");
    }
}

#[test]
fn progress_metadata_replays_and_an_unfinished_boundary_resumes() {
    let mut vt = Vt::new(PtySize::default());
    let input = "before\x1b]9;old notice\x07\x1b]133;A\x07\x1b]9;4;2;75\x07\x1b]133;D;4\x1b";
    assert_eq!(vt.feed(input.as_bytes()).events.len(), 3);
    assert!(!vt.at_ground());

    let data = postcard::to_stdvec(&vt.checkpoint().unwrap()).unwrap();
    let mut restored = Vt::restore(postcard::from_bytes(&data).unwrap()).unwrap();
    assert_eq!(restored.meta(), vt.meta());
    assert_eq!(
        restored.meta().progress,
        Some(ProgressUpdate {
            state: ProgressState::Error,
            progress: Some(75),
        })
    );
    assert!(!restored.at_ground());
    let update = restored.feed(b"\\after");
    assert_eq!(update.filtered, b"after");
    assert_eq!(
        update.events,
        [TermEvent::ShellBoundary(ShellBoundary::CommandFinished {
            exit_code: Some(4),
        })]
    );
    assert_eq!(
        restored.feed(b"\x1b]9;4;0\x07").events,
        [progress(ProgressState::Clear, None)]
    );
    assert_eq!(restored.meta().progress, None);
}

#[test]
fn malformed_frames_are_ignored_and_never_fall_back_to_notifications() {
    let mut vt = Vt::new(PtySize::default());
    for body in [
        b"9;4".as_slice(),
        b"9;4;",
        b"9;4;5;20",
        b"9;4;1;",
        b"9;4;1;101",
        b"9;4;1;65536",
        b"9;4;1;+1",
        b"9;4;1;10;20",
        b"9;4;\t1;22",
        b"9;4;1;2\x083",
        b"9;\x09",
        b"777;other;title;body",
        b"777;n\x01otify;title;body",
        b"777;notify;title",
        b"777;notify;;",
        b"133;B;unexpected",
        b"133;D;",
        b"133;D;+1",
        b"133;D;--1",
        b"133;D;2147483648",
        b"133;D;1;2",
        b"13\x013;A",
        b"133;\xc2\x85A",
    ] {
        let update = vt.feed(&osc(body, b"\x07"));
        assert!(update.events.is_empty(), "unexpected event for {body:?}");
        assert!(update.filtered.is_empty() && update.responses.is_empty());
        assert!(vt.at_ground());
    }
    assert_eq!(vt.meta().progress, None);
    assert_eq!(
        vt.feed(b"\x1b]9;4 requests complete\x07").events,
        [notification(None, "4 requests complete"),]
    );
}

#[test]
fn notification_text_is_cleaned_and_truncated_on_scalar_boundaries() {
    let mut vt = Vt::new(PtySize::default());
    let title = "界".repeat(300);
    let body = "é".repeat(1100);
    let payload = format!("777;notify;\t\u{202e}{title}\u{0085};\u{2066}{body}\r");
    let update = vt.feed(&osc(payload.as_bytes(), b"\x1b\\"));
    assert_eq!(
        update.events,
        [notification(Some(&"界".repeat(256)), &"é".repeat(1024))]
    );
    let update = vt.feed(b"\x1b]9;line\r\n still\x7f here\x07");
    assert_eq!(update.events, [notification(None, "line still here")]);
    assert!(update.filtered.is_empty());
}

#[test]
fn frame_budget_counts_controls_and_discards_overflow_until_the_terminator() {
    let mut vt = Vt::new(PtySize::default());
    let mut at_limit = b"9;".to_vec();
    at_limit.resize(16 * 1024, b'x');
    assert_eq!(
        vt.feed(&osc(&at_limit, b"\x1b\\")).events,
        [notification(None, &"x".repeat(1024)),]
    );
    for byte in [b'x', b'\r', 0x7f, 0x81] {
        let prefix = vt.feed(b"\x1b]9;discard");
        assert!(prefix.events.is_empty() && prefix.filtered.is_empty());
        for _ in 0..34 {
            let part = vt.feed(&[byte; 509]);
            assert!(part.events.is_empty() && part.filtered.is_empty());
            assert!(!vt.at_ground());
        }
        let escape = vt.feed(b"\x1b[6n\x1b");
        assert!(escape.responses.is_empty() && escape.filtered.is_empty());
        let end = vt.feed(b"\\ok\x1b]133;B\x07");
        assert_eq!(end.filtered, b"ok");
        assert_eq!(
            end.events,
            [TermEvent::ShellBoundary(ShellBoundary::CommandStart)]
        );
        assert!(vt.at_ground());
    }
}

#[test]
fn visual_oscs_pass_through_and_extension_oscs_surface_as_events_only() {
    let mut vt = Vt::new(PtySize::default());
    let hyperlink = b"\x1b]8;;https://example.com\x07click\x1b]8;;\x07";
    let pointer = b"\x1b]22;pointer\x1b\\";
    let sizing = b"\x1b]66;s=2;Big\x1b\\";
    let out = vt.feed(&[hyperlink.as_slice(), pointer, sizing].concat());
    assert!(out.events.is_empty());
    assert_eq!(
        out.filtered,
        b"\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\\x1b]22;pointer\x1b\\\x1b]66;s=2;Big\x1b\\"
    );

    // Control characters inside visual OSCs are rejected.
    let smuggled = vt.feed(b"\x1b]8;;https://bad\x01host\x07");
    assert!(smuggled.filtered.is_empty());

    // Extension & authenticated OSCs emit TermEvent::Osc and never leak into filtered Viewer bytes.
    let ext = vt.feed(concat!(
        "\x1b]7900;v=1;t=badge;k=git;v=main\x1b\\",
        "\x1b]7901;v=1;id=m1;op=upsert;mac=deadbeef\x1b\\",
        "\x1b]7577;v=1;cmd=claude;mac=cafebabe\x1b\\",
        "\x1b]7501;id=sub;state=working\x1b\\",
        "\x1b]3008;start=abc;user=dev\x1b\\",
        "visible",
    ).as_bytes());
    assert_eq!(ext.filtered, b"visible");
    assert_eq!(
        ext.events,
        vec![
            TermEvent::Osc {
                code: 7900,
                payload: b"v=1;t=badge;k=git;v=main".to_vec(),
            },
            TermEvent::Osc {
                code: 7901,
                payload: b"v=1;id=m1;op=upsert;mac=deadbeef".to_vec(),
            },
            TermEvent::Osc {
                code: 7577,
                payload: b"v=1;cmd=claude;mac=cafebabe".to_vec(),
            },
            TermEvent::Osc {
                code: 7501,
                payload: b"id=sub;state=working".to_vec(),
            },
            TermEvent::Osc {
                code: 3008,
                payload: b"start=abc;user=dev".to_vec(),
            },
        ]
    );
    assert_eq!(vt.meta().resume_hint, None);
}

#[test]
fn standard_events_and_progress_metadata_round_trip_with_postcard() {
    let mut vt = Vt::new(PtySize::default());
    let update = vt.feed(b"\x1b]9;4;1;42\x07\x1b]777;notify;Title;Body\x07\x1b]133;D;0\x07");
    let encoded = postcard::to_stdvec(&update.events).unwrap();
    assert_eq!(
        postcard::from_bytes::<Vec<TermEvent>>(&encoded).unwrap(),
        update.events
    );
    let encoded = postcard::to_stdvec(vt.meta()).unwrap();
    assert_eq!(postcard::from_bytes(&encoded), Ok(vt.meta().clone()));
}
