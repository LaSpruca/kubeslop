//! The interface compiled to WebAssembly, talking to `services-server` over a WebSocket.
//! Adding `?demo` to the address uses made-up clusters instead. Built with the `demo` feature,
//! it always does, so the page needs no server and can be hosted as static files.

#![cfg(target_family = "wasm")]

use std::{rc::Rc, sync::Arc, time::Duration};

use futures::{SinkExt as _, StreamExt as _, future::poll_fn, select};
use gloo_net::websocket::{Message, futures::WebSocket};
use gpui::{App, Task};
use services_api::{
    ServicesHandle,
    remote::{RemoteServices, ServerMessage},
};
use ui::{
    demo::{self, DemoServices},
    shell,
    stores::settings::Host,
};
use wasm_bindgen::{JsCast as _, JsValue, prelude::wasm_bindgen};

const SETTINGS_KEY: &str = "kubeslop.settings";
/// Kept apart, so that trying the demo on a real server leaves its settings alone.
const DEMO_SETTINGS_KEY: &str = "kubeslop.demo.settings";
const SHORTEST_DELAY: Duration = Duration::from_millis(500);
const LONGEST_DELAY: Duration = Duration::from_secs(15);

struct Browser {
    demo: bool,
}

impl Browser {
    fn settings_key(&self) -> &'static str {
        if self.demo {
            DEMO_SETTINGS_KEY
        } else {
            SETTINGS_KEY
        }
    }
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

impl Host for Browser {
    /// The demo starts out the way its screenshots look, with some contexts connected.
    fn load_settings(&self) -> Option<String> {
        let stored = storage().and_then(|storage| storage.get_item(self.settings_key()).ok()?);
        if self.demo {
            stored.or_else(|| Some(demo::SETTINGS.into()))
        } else {
            stored
        }
    }

    fn save_settings(&self, settings: &str) -> anyhow::Result<()> {
        storage()
            .and_then(|storage| storage.set_item(self.settings_key(), settings).ok())
            .ok_or_else(|| anyhow::anyhow!("the browser refused to store settings"))
    }

    /// A page can't choose where a file goes, so the browser downloads it as it does others.
    fn save_file(
        &self,
        name: &str,
        contents: String,
        _: &mut App,
    ) -> Task<anyhow::Result<Option<String>>> {
        let downloaded = download(name, &contents)
            .map(|()| Some(format!("{name}, in your downloads")))
            .map_err(|error| anyhow::anyhow!("the browser refused the download: {error:?}"));
        Task::ready(downloaded)
    }
}

fn download(name: &str, contents: &str) -> Result<(), JsValue> {
    let document = web_sys::window()
        .and_then(|window| window.document())
        .ok_or_else(|| JsValue::from_str("no document"))?;
    let options = web_sys::BlobPropertyBag::new();
    options.set_type("text/plain;charset=utf-8");
    let parts = js_sys::Array::of1(&JsValue::from_str(contents));
    let blob = web_sys::Blob::new_with_str_sequence_and_options(&parts, &options)?;
    let url = web_sys::Url::create_object_url_with_blob(&blob)?;
    let link: web_sys::HtmlAnchorElement = document.create_element("a")?.unchecked_into();
    link.set_href(&url);
    link.set_download(name);
    link.click();
    // Some browsers read the file after the click returns, so it is kept for a while.
    let revoke = wasm_bindgen::closure::Closure::once_into_js(move || {
        web_sys::Url::revoke_object_url(&url).ok();
    });
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
    window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 60_000)?;
    Ok(())
}

#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
    console_log::init_with_level(log::Level::Warn).ok();
    gpui_platform::web_init();
    let location = web_sys::window().map(|window| window.location());
    let query = location
        .as_ref()
        .and_then(|location| location.search().ok())
        .unwrap_or_default();
    let asks_for_demo = query
        .trim_start_matches('?')
        .split('&')
        .any(|part| part == "demo");
    if cfg!(feature = "demo") || asks_for_demo {
        run(true, |cx| {
            Arc::new(DemoServices::new(cx.background_executor().clone(), true))
        });
        return;
    }
    let Some(url) = location.and_then(|location| {
        let scheme = if location.protocol().ok()? == "https:" {
            "wss"
        } else {
            "ws"
        };
        Some(format!("{scheme}://{}/api/connect", location.host().ok()?))
    }) else {
        return show_status("This page has no address to connect to");
    };
    wasm_bindgen_futures::spawn_local(connect(url));
}

fn run(demo: bool, services: impl FnOnce(&mut App) -> ServicesHandle + 'static) {
    if let Some(status) = status_element() {
        status.remove();
    }
    gpui_platform::single_threaded_web()
        .with_assets(ui::assets::Assets)
        .run(move |cx: &mut App| {
            let services = services(cx);
            shell::init(services, Rc::new(Browser { demo }), cx);
            shell::run(cx);
        });
}

fn status_element() -> Option<web_sys::Element> {
    web_sys::window()?.document()?.get_element_by_id("status")
}

fn show_status(text: &str) {
    if let Some(status) = status_element() {
        status.set_text_content(Some(text));
    }
}

/// Keeps a connection open for as long as the page is. The interface starts with the first one,
/// so it never has to draw a state in which nothing is known.
async fn connect(url: String) {
    let services = RemoteServices::default();
    let mut started = false;
    let mut delay = SHORTEST_DELAY;
    loop {
        match WebSocket::open(&url) {
            Ok(socket) => {
                let (mut sink, stream) = socket.split();
                let mut stream = stream.fuse();
                // Ready to send means the socket is open.
                if poll_fn(|cx| sink.poll_ready_unpin(cx)).await.is_ok() {
                    let mut outgoing = services.connected();
                    if !started {
                        started = true;
                        let services: ServicesHandle = Arc::new(services.clone());
                        run(false, move |_| services);
                    }
                    loop {
                        select! {
                            message = stream.next() => match message {
                                Some(Ok(Message::Text(text))) => {
                                    match serde_json::from_str::<ServerMessage>(&text) {
                                        Ok(message) => services.receive(message),
                                        Err(error) => log::error!("unreadable message: {error}"),
                                    }
                                    delay = SHORTEST_DELAY;
                                }
                                Some(Ok(Message::Bytes(_))) => {}
                                Some(Err(_)) | None => break,
                            },
                            message = outgoing.next() => {
                                let Some(message) = message else { break };
                                let Ok(text) = serde_json::to_string(&message) else { continue };
                                if sink.send(Message::Text(text)).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                services.disconnected();
            }
            Err(error) => log::error!("could not open a connection: {error}"),
        }
        if !started {
            show_status("Can't reach the kubeslop server. Trying again…");
        }
        gloo_timers::future::sleep(delay).await;
        delay = (delay * 2).min(LONGEST_DELAY);
    }
}
