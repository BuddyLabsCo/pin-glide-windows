use std::{fs, path::Path};

use slint::{
    ComponentHandle, Window,
    platform::{Key, WindowEvent},
};
use windows_app::{NamePaste, ReceiverWindow};

pub(super) fn type_text(window: &ReceiverWindow, text: &str) {
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
}

pub(super) fn type_long_name(window: &ReceiverWindow, text: &str) {
    window.set_sender_name("".into());
    window.invoke_focus_name();
    for character in text.chars() {
        type_text(window, character.encode_utf8(&mut [0; 4]));
    }
    assert_eq!(window.get_sender_name(), text);
}

pub(super) fn preset_long_name(window: &ReceiverWindow, text: &str) {
    window.set_sender_name(text.into());
    if window.get_name_focused() {
        for key in [Key::Home, Key::Tab] {
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        }
    }
    assert!(!window.get_name_focused());

    let prefix = || {
        let frame = window.window().take_snapshot().unwrap();
        let physical =
            |coordinate: f32| (coordinate * window.window().scale_factor()).round() as usize;
        let width = frame.width() as usize;
        // Sample the first glyph inside the field without including the border.
        (physical(353.0)..physical(372.0))
            .flat_map(|y| &frame.as_slice()[y * width + physical(79.0)..y * width + physical(93.0)])
            .copied()
            .collect::<Vec<_>>()
    };
    let preset = prefix();
    window.set_sender_name(text.chars().take(3).collect::<String>().into());
    assert!(
        preset == prefix(),
        "the unfocused field must show the start of the long name"
    );
    window.set_sender_name(text.into());
    assert!(preset == prefix());
}

pub(super) fn assert_long_name_end(window: &ReceiverWindow) {
    assert!(window.get_name_focused());
    let frame = window.window().take_snapshot().unwrap();
    let scale = window.window().scale_factor();
    let physical = |coordinate: f32| (coordinate * scale).round() as usize;
    // Sample the text viewport interior, where an end caret is flush with the right edge.
    let rows = physical(353.0)..physical(372.0);
    let right = physical(361.0);
    let width = frame.width() as usize;
    let pixels = frame.as_slice();
    assert!(
        (physical(358.0)..right).any(|x| {
            let solid_rows = rows
                .clone()
                .filter(|y| {
                    let pixel = pixels[y * width + x];
                    pixel.r.max(pixel.g).max(pixel.b) < 110
                })
                .count();
            solid_rows > rows.len() * 4 / 5
        }),
        "the long name must show the caret at the right edge"
    );
}

pub(super) fn saved_name(path: &Path) -> String {
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    stored["active_pairings"]["pairing-1"]["name"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn control(window: &ReceiverWindow, key: &str) {
    with_modifier(window.window(), Key::Control, || type_text(window, key));
}

pub(super) fn with_modifier(window: &Window, modifier: Key, send: impl FnOnce()) {
    window.dispatch_event(WindowEvent::KeyPressed {
        text: modifier.into(),
    });
    send();
    window.dispatch_event(WindowEvent::KeyReleased {
        text: modifier.into(),
    });
}

pub(super) fn verify_paste(window: &ReceiverWindow) {
    window.on_read_name_paste(|| NamePaste {
        text: "办🚀e\u{301}".into(),
        ..Default::default()
    });
    window.set_sender_name("Draft".into());
    window.invoke_focus_name();
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::End.into(),
    });
    control(window, "v");
    assert_eq!(window.get_sender_name(), "Draft办🚀e\u{301}");
    control(window, "z");
    assert_eq!(window.get_sender_name(), "Draft");

    control(window, "a");
    control(window, "v");
    assert_eq!(window.get_sender_name(), "办🚀e\u{301}");
    control(window, "z");
    assert_eq!(window.get_sender_name(), "");
    control(window, "z");
    assert_eq!(window.get_sender_name(), "Draft");
    control(window, "y");
    control(window, "y");
    assert_eq!(window.get_sender_name(), "办🚀e\u{301}");

    window.on_read_name_paste(|| NamePaste {
        error: "无法读取剪贴板，请重试。".into(),
        ..Default::default()
    });
    control(window, "v");
    assert_eq!(window.get_name_error(), "无法读取剪贴板，请重试。");
    assert_eq!(window.get_sender_name(), "办🚀e\u{301}");

    window.on_read_name_paste(|| NamePaste {
        error: "名称包含无效字符，请重新输入。".into(),
        invalid_text: true,
        ..Default::default()
    });
    window.set_sender_name("".into());
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    assert!(!window.get_name_focused());
    window.invoke_paste_name();
    assert!(window.get_name_focused());
    assert_eq!(window.get_name_error(), "名称包含无效字符，请重新输入。");
}
