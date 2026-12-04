#![cfg(feature = "ghostty-vt")]

use octoii_term::PtySize;
use octoii_term::vt::{Vt, VtBackendKind};

const SIZE: PtySize = PtySize { cols: 24, rows: 6 };

fn pair() -> (Vt, Vt) {
    (
        Vt::with_backend(SIZE, VtBackendKind::Rust).unwrap(),
        Vt::with_backend(SIZE, VtBackendKind::Ghostty).unwrap(),
    )
}

fn visible(vt: &Vt) -> String {
    vt.read_screen(0)
        .visible_text
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end_matches('\n')
        .to_owned()
}

#[test]
fn ghostty_oracle_agrees_on_ground_rendering_and_continuous_restore() {
    let samples: &[&[u8]] = &[
        b"head\r\n\x1b[31mred\x1b[0m\r\nend",
        "CJK 世界 e\u{301}\r\nwide".as_bytes(),
        b"main\x1b[?1049h\x1b[2J\x1b[Halternate\x1b[?1049l!",
        b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight",
    ];
    for sample in samples {
        let (mut rust, mut ghostty) = pair();
        for fragment in sample.chunks(5) {
            let left = rust.feed(fragment);
            let right = ghostty.feed(fragment);
            assert_eq!(
                left.filtered, right.filtered,
                "filtered bytes for {sample:?}"
            );
            assert_eq!(left.stream_offset, right.stream_offset);
            assert_eq!(rust.at_ground(), ghostty.at_ground());
        }
        assert_eq!(
            visible(&rust),
            visible(&ghostty),
            "visible screen for {sample:?}"
        );
        let left = rust.snapshot().unwrap();
        let right = ghostty.snapshot().unwrap();
        assert_eq!(left.alt_screen, right.alt_screen);
        assert_eq!(
            (left.cursor.row, left.cursor.col),
            (right.cursor.row, right.cursor.col)
        );
        for vt in [rust, ghostty] {
            let restored = Vt::restore(vt.checkpoint().unwrap()).unwrap();
            assert_eq!(restored.backend(), vt.backend());
            assert_eq!(restored.snapshot(), vt.snapshot());
        }
    }
}

#[test]
fn ghostty_oracle_agrees_on_fragmented_security_and_cursor_queries() {
    let input = b"before\x1b]52;c;DENIED\x1b\\\x1b]7501;working;busy\x07\x1b]7577;never run;/tmp\x07\x1b[2;3H\x1b[6n";
    let expected = b"before\x1b[2;3H";
    for split in 0..=input.len() {
        let (mut rust, mut ghostty) = pair();
        let (first, second) = input.split_at(split);
        for vt in [&mut rust, &mut ghostty] {
            let a = vt.feed(first);
            let b = vt.feed(second);
            assert_eq!([a.filtered, b.filtered].concat(), expected, "split {split}");
            assert_eq!([a.responses, b.responses].concat(), [b"\x1b[2;3R".to_vec()]);
            let hint = vt.meta().resume_hint.as_ref().unwrap();
            assert_eq!(hint.command_line, "never run");
            assert_eq!(hint.cwd.as_deref(), Some("/tmp"));
        }
        assert_eq!(visible(&rust), visible(&ghostty));
        assert_eq!(rust.meta(), ghostty.meta());
        assert_eq!(rust.stream_offset(), expected.len() as u64);
    }
}

#[test]
fn ghostty_oracle_agrees_on_synchronized_render_and_application_cursor_keys() {
    use octoii_term::vt::{KeyCode, KeyEvent, VtInput};

    let (mut rust, mut ghostty) = pair();
    for vt in [&mut rust, &mut ghostty] {
        vt.render_update().unwrap();
        vt.feed(b"\x1b[?1h\x1b[?2026h\x1b[2;1Hfirst");
        assert!(vt.render_update().unwrap().is_none());
        vt.feed(b"\x1b[2;1Hlast!\x1b[?2026l");
        let frame = vt.render_update().unwrap().unwrap();
        assert!(!frame.rows.is_empty());
        assert!(vt.render_update().unwrap().is_none());
        assert_eq!(
            vt.encode_input(&[VtInput::Key(KeyEvent::press(KeyCode::Up))])
                .unwrap(),
            b"\x1bOA"
        );
    }
    assert_eq!(visible(&rust), visible(&ghostty));
}
