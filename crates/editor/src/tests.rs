use std::{cell::Cell, rc::Rc};

use gpui::{App, Focusable as _, Modifiers, Task, TestAppContext, VisualTestContext, point, px};
use ropey::Rope;

use crate::{
    Editor, Selection,
    assist::{Assist, Completion, Diagnostic, Hover, Severity},
    bind_keys,
};

fn open<'a>(
    text: &str,
    cx: &'a mut TestAppContext,
) -> (gpui::Entity<Editor>, &'a mut VisualTestContext) {
    cx.update(bind_keys);
    let text = text.to_string();
    let (editor, cx) = cx.add_window_view(|window, cx| Editor::yaml(&text, window, cx));
    cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
    cx.run_until_parked();
    (editor, cx)
}

fn text(editor: &gpui::Entity<Editor>, cx: &mut VisualTestContext) -> String {
    editor.read_with(cx, |editor, _| editor.text())
}

#[gpui::test]
fn typing_indents_and_undoes(cx: &mut TestAppContext) {
    let (editor, cx) = open("", cx);
    cx.simulate_input("spec:");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("replicas: 3");
    assert_eq!(text(&editor, cx), "spec:\n  replicas: 3");
    cx.simulate_keystrokes("backspace backspace backspace");
    assert_eq!(text(&editor, cx), "spec:\n  replicas");
    cx.update(|window, cx| window.dispatch_action(Box::new(crate::Undo), cx));
    cx.run_until_parked();
    cx.update(|window, cx| window.dispatch_action(Box::new(crate::SelectAll), cx));
    cx.simulate_input("x");
    assert_eq!(text(&editor, cx), "x");
}

#[gpui::test]
fn lines_indent_comment_and_move(cx: &mut TestAppContext) {
    let (editor, cx) = open("a: 1\nb: 2\nc: 3", cx);
    editor.update(cx, |editor, cx| editor.go_to(0..7, cx));
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&editor, cx), "  a: 1\n  b: 2\nc: 3");
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(text(&editor, cx), "a: 1\nb: 2\nc: 3");
    cx.update(|window, cx| window.dispatch_action(Box::new(crate::ToggleComment), cx));
    cx.run_until_parked();
    assert_eq!(text(&editor, cx), "# a: 1\n# b: 2\nc: 3");
    cx.update(|window, cx| window.dispatch_action(Box::new(crate::ToggleComment), cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-down");
    assert_eq!(text(&editor, cx), "c: 3\na: 1\nb: 2");
}

#[gpui::test]
fn caret_skips_folds_and_edits_stay_visible(cx: &mut TestAppContext) {
    let (editor, cx) = open("a:\n  b: 1\n  c: 2\nd: 3", cx);
    cx.simulate_keystrokes("secondary-alt-shift-[");
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.display_map.row_count(), 2)
    });
    cx.simulate_keystrokes("down");
    editor.read_with(cx, |editor, _| assert_eq!(editor.caret(), 17));
    cx.simulate_keystrokes("up end right");
    editor.read_with(cx, |editor, _| assert_eq!(editor.caret(), 17));
    editor.update(cx, |editor, cx| editor.go_to(6..6, cx));
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.display_map.row_count(), 4)
    });
}

#[gpui::test]
fn fold_arrows_work_without_hovering_first(cx: &mut TestAppContext) {
    let (editor, cx) = open("a:\n  b: 1\nc:\n  d: 2", cx);
    let rows = |editor: &gpui::Entity<Editor>, cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, _| editor.display_map.row_count())
    };
    cx.simulate_keystrokes("secondary-alt-shift-[");
    assert_eq!(rows(&editor, cx), 2);
    cx.simulate_keystrokes("secondary-alt-shift-]");
    assert_eq!(rows(&editor, cx), 4);
    // The arrow sits just left of the text, on the line that folds.
    let arrow = editor.read_with(cx, |editor, _| {
        let caret = editor
            .positions
            .as_ref()
            .unwrap()
            .caret_bounds(editor, 0)
            .unwrap();
        point(caret.left() - px(12.), caret.center().y)
    });
    cx.simulate_click(arrow, Modifiers::none());
    assert_eq!(rows(&editor, cx), 3);
}

#[gpui::test]
fn clicking_places_the_caret(cx: &mut TestAppContext) {
    let (editor, cx) = open("first: 1\nsecond: 2", cx);
    let (bounds, caret) = editor.read_with(cx, |editor, _| {
        let positions = editor.positions.as_ref().unwrap();
        (
            positions.bounds,
            positions.caret_bounds(editor, 12).unwrap(),
        )
    });
    assert!(bounds.contains(&caret.center()));
    cx.simulate_click(caret.center(), Modifiers::none());
    editor.read_with(cx, |editor, _| assert_eq!(editor.caret(), 12));
    cx.simulate_click(
        point(bounds.left() + px(3.), caret.center().y),
        Modifiers::none(),
    );
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.selection(), Selection { tail: 9, head: 18 });
    });
}

#[gpui::test]
fn read_only_text_does_not_change(cx: &mut TestAppContext) {
    let (editor, cx) = open("a: 1", cx);
    editor.update(cx, |editor, cx| editor.set_read_only(true, cx));
    cx.simulate_input("x");
    cx.simulate_keystrokes("backspace enter");
    assert_eq!(text(&editor, cx), "a: 1");
}

struct TestAssist(Rc<Cell<usize>>);

impl Assist for TestAssist {
    fn completions(&self, _: &Rope, offset: usize, _: bool, _: &mut App) -> Task<Vec<Completion>> {
        self.0.set(self.0.get() + 1);
        let item = |label: &str| Completion {
            label: label.to_string().into(),
            detail: "".into(),
            documentation: "".into(),
            replace: 0..offset,
            insert: format!("{label}: "),
        };
        Task::ready(if offset < 3 {
            vec![item("replicas"), item("revision")]
        } else {
            vec![]
        })
    }

    fn hover(&self, _: &Rope, _: usize, _: &mut App) -> Option<Hover> {
        None
    }
}

#[gpui::test]
fn completes_with_the_keyboard(cx: &mut TestAppContext) {
    let (editor, cx) = open("", cx);
    let requests = Rc::new(Cell::new(0));
    editor.update(cx, |editor, _| {
        editor.set_assist(Rc::new(TestAssist(requests.clone())))
    });
    cx.simulate_input("re");
    assert_eq!(requests.get(), 2);
    cx.simulate_keystrokes("down enter");
    assert_eq!(text(&editor, cx), "revision: ");
    editor.read_with(cx, |editor, _| assert!(editor.completions.is_none()));
}

#[gpui::test]
fn diagnostics_follow_the_text(cx: &mut TestAppContext) {
    let (editor, cx) = open("a: 1\nb: x", cx);
    editor.update(cx, |editor, cx| {
        let diagnostic = Diagnostic {
            range: 8..9,
            severity: Severity::Error,
            message: "expected a number".into(),
        };
        editor.set_diagnostics(vec![diagnostic], cx);
    });
    cx.simulate_input("# top");
    cx.simulate_keystrokes("enter");
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.diagnostics()[0].range, 14..15)
    });
}

#[gpui::test]
fn composing_text_undoes_as_one_step(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler as _;
    let (editor, cx) = open("", cx);
    cx.update(|window, cx| {
        editor.update(cx, |editor, cx| {
            for step in ["に", "にほ", "日本"] {
                editor.replace_and_mark_text_in_range(None, step, None, window, cx);
            }
            assert_eq!(editor.marked_text_range(window, cx), Some(0..2));
            editor.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(editor.text(), "日本");
        });
    });
}

#[gpui::test]
fn find_steps_through_matches(cx: &mut TestAppContext) {
    let (editor, cx) = open("name: web\nimage: web\nName: api", cx);
    cx.update(|window, cx| window.dispatch_action(Box::new(crate::Find), cx));
    cx.run_until_parked();
    cx.simulate_input("name");
    cx.run_until_parked();
    let selected =
        |cx: &mut VisualTestContext| editor.read_with(cx, |editor, _| editor.selection().range());
    assert_eq!(selected(cx), 0..4);
    cx.simulate_keystrokes("enter");
    assert_eq!(selected(cx), 21..25);
    cx.simulate_keystrokes("enter escape");
    assert_eq!(selected(cx), 0..4);
    editor.read_with(cx, |editor, _| assert!(editor.find.is_none()));
}

fn open_code<'a>(
    text: &str,
    language: crate::Language,
    cx: &'a mut TestAppContext,
) -> (gpui::Entity<Editor>, &'a mut VisualTestContext) {
    let (editor, cx) = open(text, cx);
    editor.update(cx, |editor, cx| editor.set_language(language, cx));
    cx.run_until_parked();
    (editor, cx)
}

#[gpui::test]
fn tabs_are_kept_and_drawn_to_the_next_stop(cx: &mut TestAppContext) {
    let (editor, cx) = open_code("a\tbc\n\tc", crate::Language::Shell, cx);
    let (before, after, next_line) = editor.read_with(cx, |editor, _| {
        let positions = editor.positions.as_ref().unwrap();
        (
            positions.caret_bounds(editor, 1).unwrap(),
            positions.caret_bounds(editor, 2).unwrap(),
            positions.caret_bounds(editor, 6).unwrap(),
        )
    });
    // `a` takes one cell and the tab the other three up to the stop at four.
    let cell = (after.left() - before.left()) / 3.;
    assert!(cell > px(4.), "the tab is wider than one cell");
    assert_eq!(
        next_line.left() - after.left(),
        px(0.),
        "both stop at four cells"
    );
    cx.simulate_click(after.center(), Modifiers::none());
    editor.read_with(cx, |editor, _| assert_eq!(editor.caret(), 2));
    // Clicking on the left part of a tab puts the caret before it.
    let early = point(before.left() + cell * 0.4, before.center().y);
    cx.simulate_click(early, Modifiers::none());
    editor.read_with(cx, |editor, _| assert_eq!(editor.caret(), 1));

    editor.update(cx, |editor, cx| editor.go_to(7..7, cx));
    cx.simulate_input("\tx");
    assert_eq!(
        text(&editor, cx),
        "a\tbc\n\tc\tx",
        "tabs stay tabs outside YAML"
    );
    cx.simulate_keystrokes("enter tab");
    assert_eq!(
        text(&editor, cx),
        "a\tbc\n\tc\tx\n\t\t",
        "indenting follows the file"
    );
}

#[gpui::test]
fn comments_follow_the_language(cx: &mut TestAppContext) {
    let (editor, cx) = open_code("a = 1", crate::Language::Ini, cx);
    cx.simulate_keystrokes("secondary-/");
    assert_eq!(text(&editor, cx), "; a = 1");
    cx.simulate_keystrokes("secondary-/");
    assert_eq!(text(&editor, cx), "a = 1");
}

#[gpui::test]
fn json_has_no_comments(cx: &mut TestAppContext) {
    let (editor, cx) = open_code("{\"a\": 1}", crate::Language::Json, cx);
    cx.simulate_keystrokes("secondary-/");
    assert_eq!(text(&editor, cx), "{\"a\": 1}");
}

/// The labels a right click at `offset` offers, with whether each can be used.
fn menu_at(
    editor: &gpui::Entity<Editor>,
    offset: usize,
    cx: &mut VisualTestContext,
) -> Vec<(String, bool)> {
    let shown: Rc<std::cell::RefCell<Vec<(String, bool)>>> = Rc::default();
    let record = shown.clone();
    cx.update(|_, cx| {
        crate::set_context_menu_handler(cx, move |request, _, _| {
            *record.borrow_mut() = request
                .entries
                .into_iter()
                .filter_map(|entry| match entry {
                    crate::ContextMenuEntry::Command { label, enabled, .. } => {
                        Some((label.to_string(), enabled))
                    }
                    crate::ContextMenuEntry::Separator => None,
                })
                .collect();
        })
    });
    let at = editor.read_with(cx, |editor, _| {
        let positions = editor.positions.as_ref().unwrap();
        positions.caret_bounds(editor, offset).unwrap().center()
    });
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    shown.take()
}

fn offered(menu: &[(String, bool)]) -> Vec<&str> {
    menu.iter().map(|(label, _)| label.as_str()).collect()
}

fn enabled(menu: &[(String, bool)], label: &str) -> bool {
    menu.iter().any(|(item, on)| item == label && *on)
}

#[gpui::test]
fn right_clicks_offer_what_fits(cx: &mut TestAppContext) {
    let (editor, cx) = open("name: web\nport: 80", cx);
    let menu = menu_at(&editor, 3, cx);
    assert_eq!(
        offered(&menu),
        [
            "Undo",
            "Redo",
            "Cut",
            "Copy",
            "Paste",
            "Select all",
            "Find…",
            "Toggle comment",
            "Fold all",
            "Unfold all"
        ]
    );
    assert!(!enabled(&menu, "Copy"), "nothing is selected");
    assert!(!enabled(&menu, "Undo"), "nothing to undo yet");
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.caret(), 3, "the caret moves to the click")
    });

    // A click inside the selection keeps it, for the commands to act on.
    editor.update(cx, |editor, cx| editor.go_to(0..4, cx));
    let menu = menu_at(&editor, 2, cx);
    assert!(enabled(&menu, "Copy") && enabled(&menu, "Cut"));
    editor.read_with(cx, |editor, _| {
        assert_eq!(editor.selection(), Selection { tail: 0, head: 4 })
    });

    cx.simulate_input("x");
    let menu = menu_at(&editor, 0, cx);
    assert!(enabled(&menu, "Undo"));

    editor.update(cx, |editor, cx| editor.set_read_only(true, cx));
    let menu = menu_at(&editor, 0, cx);
    assert_eq!(
        offered(&menu),
        ["Copy", "Select all", "Find…", "Fold all", "Unfold all"],
        "nothing that would change the text"
    );
}

#[gpui::test]
fn text_fields_offer_editing_only(cx: &mut TestAppContext) {
    cx.update(bind_keys);
    let (editor, cx) = cx.add_window_view(|window, cx| Editor::single_line("", window, cx));
    cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
    cx.simulate_input("hello");
    let menu = menu_at(&editor, 1, cx);
    assert_eq!(
        offered(&menu),
        ["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"]
    );
}
