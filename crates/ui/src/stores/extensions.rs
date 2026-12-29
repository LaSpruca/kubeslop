//! The extensions the backend has, kept up to date as they are installed and taken away.

use futures::StreamExt as _;
use gpui::{Context, Task};
use services_api::{Event, ExtensionInfo, KindId, ObjectAction, ObjectTab, ServicesHandle, Topic};

pub struct ExtensionStore {
    extensions: Vec<ExtensionInfo>,
    _updates: Task<()>,
}

impl ExtensionStore {
    pub fn new(services: ServicesHandle, cx: &mut Context<Self>) -> Self {
        let mut events = services.subscribe(Topic::Extensions);
        let updates = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let Event::Extensions(list) = event else {
                    continue;
                };
                let updated = this.update(cx, |this, cx| {
                    if this.extensions != list {
                        this.extensions = list;
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        Self {
            extensions: Vec::new(),
            _updates: updates,
        }
    }

    pub fn list(&self) -> &[ExtensionInfo] {
        &self.extensions
    }

    /// Whether the extension called `id` is loaded.
    pub fn has(&self, id: &str) -> bool {
        self.extensions.iter().any(|info| info.id == id)
    }

    /// The tabs extensions add to objects of a kind, with the extension each is from.
    pub fn object_tabs(&self, kind: &KindId) -> Vec<(String, ObjectTab)> {
        self.extensions
            .iter()
            .flat_map(|info| {
                info.object_tabs(kind)
                    .map(|tab| (info.id.clone(), tab.clone()))
            })
            .collect()
    }

    /// The actions extensions add to objects of a kind, with the extension each is from.
    pub fn object_actions(&self, kind: &KindId) -> Vec<(String, ObjectAction)> {
        self.extensions
            .iter()
            .flat_map(|info| {
                info.object_actions(kind)
                    .map(|action| (info.id.clone(), action.clone()))
            })
            .collect()
    }
}
