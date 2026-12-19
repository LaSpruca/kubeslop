//! Reading the clipboard to paste. The desktop hands it over at once; a browser only in its own
//! time, and may ask the person first or refuse, so a paste there finishes later or not at all.

use std::rc::Rc;

use gpui::{App, ClipboardReadError, Global};

struct RefusedHandler(Rc<dyn Fn(ClipboardReadError, &mut App)>);

impl Global for RefusedHandler {}

/// Tells the person when the clipboard could not be read. Without it a refused paste does nothing.
pub fn set_clipboard_refused_handler(
    cx: &mut App,
    handler: impl Fn(ClipboardReadError, &mut App) + 'static,
) {
    cx.set_global(RefusedHandler(Rc::new(handler)));
}

/// Whether Paste could have something to paste. A browser won't say until it is read.
pub fn may_paste(cx: &App) -> bool {
    cfg!(target_family = "wasm")
        || cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|text| !text.is_empty())
}

/// The clipboard's text, if it can be read at once. When it can't, `later` gets it once the
/// platform hands it over, outside whatever is being updated now.
pub fn read_clipboard_text(
    cx: &mut App,
    later: impl FnOnce(String, &mut App) + 'static,
) -> Option<String> {
    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
        return Some(text);
    }
    let read = cx.read_from_clipboard_async();
    cx.spawn(async move |cx| {
        let read = read.await;
        cx.update(|cx| match read {
            Ok(item) => {
                if let Some(text) = item.and_then(|item| item.text()) {
                    later(text, cx);
                }
            }
            Err(error) => {
                if let Some(handler) = cx.try_global::<RefusedHandler>().map(|it| it.0.clone()) {
                    handler(error, cx);
                }
            }
        })
    })
    .detach();
    None
}
