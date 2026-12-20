//! State that outlives any one view. Views observe these and never talk to the backend for
//! shared data themselves.

pub mod contexts;
pub mod extensions;
pub mod forwards;
pub mod notifications;
pub mod resources;
pub mod settings;

use std::rc::Rc;

use gpui::{App, AppContext as _, Entity, Global};
use services_api::{Capabilities, Request, Response, ServicesHandle};

use contexts::{ContextEvent, ContextStore};
use extensions::ExtensionStore;
use forwards::ForwardStore;
use notifications::NotificationStore;
use resources::ResourceStore;
use settings::{Host, SettingsStore};

#[derive(Clone)]
pub struct AppState {
    pub services: ServicesHandle,
    pub host: Rc<dyn Host>,
    pub capabilities: Entity<Capabilities>,
    pub settings: Entity<SettingsStore>,
    pub contexts: Entity<ContextStore>,
    pub resources: Entity<ResourceStore>,
    pub notifications: Entity<NotificationStore>,
    pub forwards: Entity<ForwardStore>,
    pub extensions: Entity<ExtensionStore>,
}

impl Global for AppState {}

impl AppState {
    pub fn init(services: ServicesHandle, host: Rc<dyn Host>, cx: &mut App) -> Self {
        let settings = cx.new(|_| SettingsStore::load(host.clone()));
        let capabilities = cx.new(|_| Capabilities::default());
        let contexts = cx.new(|cx| ContextStore::new(services.clone(), settings.clone(), cx));
        let resources = cx.new(|_| ResourceStore::new(services.clone(), contexts.clone()));
        let notifications = cx.new(|_| NotificationStore::default());
        let forwards = cx.new(|cx| ForwardStore::new(services.clone(), cx));
        let extensions = cx.new(|cx| ExtensionStore::new(services.clone(), cx));

        cx.subscribe(&contexts, {
            let notifications = notifications.clone();
            move |contexts, event, cx| {
                let ContextEvent::Connection { context, previous } = event;
                let store = contexts.read(cx);
                let label = store.label(context, cx);
                let connection = store.connection(context);
                notifications.update(cx, |notifications, cx| {
                    notifications.connection_changed(&label, previous, &connection, cx)
                });
            }
        })
        .detach();

        let request = services.request(Request::Capabilities);
        cx.spawn({
            let capabilities = capabilities.clone();
            async move |cx| match request.await {
                Ok(Response::Capabilities(value)) => {
                    capabilities.update(cx, |capabilities, cx| {
                        *capabilities = value;
                        cx.notify();
                    });
                }
                Ok(_) => log::error!("the backend answered a different question"),
                Err(error) => log::error!("could not read capabilities: {error}"),
            }
        })
        .detach();

        let state = Self {
            services,
            host,
            capabilities,
            settings,
            contexts,
            resources,
            notifications,
            forwards,
            extensions,
        };
        cx.set_global(state.clone());
        state
    }

    pub fn get(cx: &App) -> &Self {
        cx.global::<Self>()
    }
}
