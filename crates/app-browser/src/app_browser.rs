#![cfg(target_family = "wasm")]
use gpui::*;
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    gpui_platform::single_threaded_web().run(|cx: &mut App| {
        assert!(editor::probe());
        cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| editor::Probe)).detach();
    });
}
