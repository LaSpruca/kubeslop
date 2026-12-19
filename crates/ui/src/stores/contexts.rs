use std::{collections::HashMap, sync::Arc};

use futures::StreamExt as _;
use gpui::{App, Context, Entity, EventEmitter, Task};
use services_api::{
    Connection, ContextId, ContextInfo, Event, Kind, Request, Response, ServiceError,
    ServicesHandle, Topic,
};

use super::settings::{ContextSettings, Group, GroupIcon, SettingsStore};

#[derive(Clone, Debug)]
pub enum ContextEvent {
    Connection {
        context: ContextId,
        previous: Connection,
    },
}

/// The clusters the user can reach, which of them are in use, and how they are arranged.
///
/// Selecting a context connects to it and deselecting disconnects: nothing talks to a cluster
/// the user hasn't asked for.
pub struct ContextStore {
    services: ServicesHandle,
    settings: Entity<SettingsStore>,
    known: HashMap<ContextId, ContextState>,
    /// The settings this store serves, as last passed on to those observing it.
    seen: (Vec<Group>, Vec<ContextSettings>),
    pub error: Option<ServiceError>,
    loaded: bool,
    load: Option<Task<()>>,
}

struct ContextState {
    info: ContextInfo,
    link: Option<Link>,
    connection: Connection,
    kinds: Arc<[Kind]>,
}

/// What keeps a selected context connected. Dropping it disconnects.
struct Link {
    _connection: Task<()>,
    _discovery: Option<Task<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selected {
    None,
    Some,
    All,
}

impl EventEmitter<ContextEvent> for ContextStore {}

impl ContextStore {
    pub fn new(
        services: ServicesHandle,
        settings: Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Other settings, such as widths changed by dragging, move at mouse speed, and every open
        // list and table follows this store.
        cx.observe(&settings, |this, settings, cx| {
            let settings = settings.read(cx).get();
            if this.seen.0 != settings.groups || this.seen.1 != settings.contexts {
                this.seen = (settings.groups.clone(), settings.contexts.clone());
                cx.notify();
            }
        })
        .detach();
        let seen = {
            let settings = settings.read(cx).get();
            (settings.groups.clone(), settings.contexts.clone())
        };
        let mut store = Self {
            services,
            settings,
            known: HashMap::new(),
            seen,
            error: None,
            loaded: false,
            load: None,
        };
        store.reload(cx);
        store
    }

    /// Reads the list of contexts again, keeping the connections that still exist.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let request = self.services.request(Request::ListContexts);
        self.load = Some(cx.spawn(async move |this, cx| {
            let response = request.await;
            this.update(cx, |this, cx| {
                match response {
                    Ok(Response::Contexts(contexts)) => this.set_contexts(contexts, cx),
                    Ok(_) => log::error!("the backend answered a different question"),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn set_contexts(&mut self, contexts: Vec<ContextInfo>, cx: &mut Context<Self>) {
        let first_load = !self.loaded;
        self.loaded = true;
        self.error = None;
        self.known
            .retain(|id, _| contexts.iter().any(|info| info.id == *id));
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                for info in &contexts {
                    if !settings
                        .contexts
                        .iter()
                        .any(|context| context.id == info.id)
                    {
                        settings
                            .contexts
                            .push(ContextSettings::new(info.id.clone()));
                    }
                }
            })
        });
        let only = contexts.len() == 1;
        for info in contexts {
            match self.known.get_mut(&info.id) {
                Some(state) => state.info = info,
                None => {
                    self.known.insert(
                        info.id.clone(),
                        ContextState {
                            info,
                            link: None,
                            connection: Connection::Disconnected,
                            kinds: Arc::default(),
                        },
                    );
                }
            }
        }
        if first_load {
            let startup: Vec<_> = self
                .settings
                .read(cx)
                .get()
                .contexts
                .iter()
                // A backend that only knows one cluster leaves nothing to choose.
                .filter(|context| (context.connect_at_startup || only) && !context.hidden)
                .map(|context| context.id.clone())
                .collect();
            for id in startup {
                self.set_selected(&id, true, cx);
            }
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Contexts in display order. Those that vanished from kubeconfig keep their settings but
    /// aren't listed.
    pub fn list<'a>(&'a self, cx: &'a App) -> impl Iterator<Item = &'a ContextSettings> {
        self.settings
            .read(cx)
            .get()
            .contexts
            .iter()
            .filter(|context| self.known.contains_key(&context.id))
    }

    pub fn groups<'a>(&self, cx: &'a App) -> &'a [Group] {
        &self.settings.read(cx).get().groups
    }

    /// The group a context is in, ignoring one that has been deleted.
    pub fn group_of(&self, context: &ContextSettings, cx: &App) -> Option<String> {
        let group = context.group.as_ref()?;
        self.groups(cx)
            .iter()
            .any(|candidate| candidate.id == *group)
            .then(|| group.clone())
    }

    pub fn info(&self, id: &ContextId) -> Option<&ContextInfo> {
        self.known.get(id).map(|state| &state.info)
    }

    pub fn label(&self, id: &ContextId, cx: &App) -> String {
        self.settings
            .read(cx)
            .get()
            .contexts
            .iter()
            .find(|context| context.id == *id)
            .and_then(|context| context.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    pub fn connection(&self, id: &ContextId) -> Connection {
        self.known
            .get(id)
            .map(|state| state.connection.clone())
            .unwrap_or_default()
    }

    pub fn kinds(&self, id: &ContextId) -> Arc<[Kind]> {
        self.known
            .get(id)
            .map(|state| state.kinds.clone())
            .unwrap_or_default()
    }

    pub fn is_selected(&self, id: &ContextId) -> bool {
        self.known.get(id).is_some_and(|state| state.link.is_some())
    }

    pub fn selected(&self, cx: &App) -> Vec<ContextId> {
        self.list(cx)
            .filter(|context| self.is_selected(&context.id))
            .map(|context| context.id.clone())
            .collect()
    }

    pub fn group_selection(&self, group: &str, cx: &App) -> Selected {
        let members = self.members(Some(group), cx);
        match members.iter().filter(|id| self.is_selected(id)).count() {
            0 => Selected::None,
            count if count == members.len() => Selected::All,
            _ => Selected::Some,
        }
    }

    /// The visible contexts of a group, or every visible one.
    fn members(&self, group: Option<&str>, cx: &App) -> Vec<ContextId> {
        self.list(cx)
            .filter(|context| !context.hidden)
            .filter(|context| group.is_none() || self.group_of(context, cx).as_deref() == group)
            .map(|context| context.id.clone())
            .collect()
    }

    pub fn set_selected(&mut self, id: &ContextId, selected: bool, cx: &mut Context<Self>) {
        let Some(state) = self.known.get_mut(id) else {
            return;
        };
        if selected == state.link.is_some() {
            return;
        }
        if selected {
            state.connection = Connection::Connecting;
            let mut events = self.services.subscribe(Topic::Connection {
                context: id.clone(),
            });
            let id = id.clone();
            let connection = cx.spawn(async move |this, cx| {
                while let Some(event) = events.next().await {
                    let connection = match event {
                        Event::Connection(connection) => connection,
                        Event::Failed(error) => Connection::Error(error.message),
                        _ => continue,
                    };
                    let updated =
                        this.update(cx, |this, cx| this.set_connection(&id, connection, cx));
                    if updated.is_err() {
                        break;
                    }
                }
            });
            state.link = Some(Link {
                _connection: connection,
                _discovery: None,
            });
        } else {
            state.link = None;
            state.connection = Connection::Disconnected;
        }
        cx.notify();
    }

    fn set_connection(&mut self, id: &ContextId, connection: Connection, cx: &mut Context<Self>) {
        let Some(state) = self.known.get_mut(id) else {
            return;
        };
        let previous = std::mem::replace(&mut state.connection, connection);
        let was_connected = matches!(previous, Connection::Connected { .. });
        let connected = matches!(state.connection, Connection::Connected { .. });
        if connected && !was_connected {
            self.discover(id, cx);
        }
        cx.emit(ContextEvent::Connection {
            context: id.clone(),
            previous,
        });
        cx.notify();
    }

    fn discover(&mut self, id: &ContextId, cx: &mut Context<Self>) {
        let services = self.services.clone();
        let context = id.clone();
        let task = cx.spawn(async move |this, cx| {
            loop {
                let request = Request::Discover {
                    context: context.clone(),
                };
                match services.request(request).await {
                    Ok(Response::Kinds(kinds)) => {
                        this.update(cx, |this, cx| {
                            if let Some(state) = this.known.get_mut(&context) {
                                state.kinds = kinds.into();
                                cx.notify();
                            }
                        })
                        .ok();
                        return;
                    }
                    Ok(_) => return log::error!("the backend answered a different question"),
                    Err(error) => log::warn!("discovery failed for {context}: {error}"),
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(5))
                    .await;
            }
        });
        if let Some(link) = self.known.get_mut(id).and_then(|state| state.link.as_mut()) {
            link._discovery = Some(task);
        }
    }

    /// Works in this context alone.
    pub fn solo(&mut self, id: &ContextId, cx: &mut Context<Self>) {
        self.set_selected(id, true, cx);
        for other in self.selected(cx) {
            if other != *id {
                self.set_selected(&other, false, cx);
            }
        }
    }

    pub fn toggle_group(&mut self, group: &str, cx: &mut Context<Self>) {
        let select = self.group_selection(group, cx) != Selected::All;
        for id in self.members(Some(group), cx) {
            self.set_selected(&id, select, cx);
        }
    }

    pub fn select_all(&mut self, selected: bool, cx: &mut Context<Self>) {
        for id in self.members(None, cx) {
            self.set_selected(&id, selected, cx);
        }
    }

    fn edit(
        &mut self,
        id: &ContextId,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ContextSettings),
    ) {
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                if let Some(context) = settings.contexts.iter_mut().find(|c| c.id == *id) {
                    change(context);
                }
            })
        });
    }

    /// An empty name goes back to the one in kubeconfig.
    pub fn rename(&mut self, id: &ContextId, name: &str, cx: &mut Context<Self>) {
        let name = name.trim();
        let name = (!name.is_empty() && name != &*id.0).then(|| name.to_string());
        self.edit(id, cx, |context| context.name = name);
    }

    pub fn set_hidden(&mut self, id: &ContextId, hidden: bool, cx: &mut Context<Self>) {
        if hidden {
            self.set_selected(id, false, cx);
        }
        self.edit(id, cx, |context| context.hidden = hidden);
    }

    pub fn set_connect_at_startup(&mut self, id: &ContextId, value: bool, cx: &mut Context<Self>) {
        self.edit(id, cx, |context| context.connect_at_startup = value);
    }

    /// Puts a context in a group, above `before` or at the end.
    pub fn move_context(
        &mut self,
        id: &ContextId,
        group: Option<String>,
        before: Option<&ContextId>,
        cx: &mut Context<Self>,
    ) {
        if before == Some(id) {
            return;
        }
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                let contexts = &mut settings.contexts;
                let Some(from) = contexts.iter().position(|context| context.id == *id) else {
                    return;
                };
                let mut context = contexts.remove(from);
                context.group = group;
                let to = before
                    .and_then(|before| contexts.iter().position(|other| other.id == *before))
                    .unwrap_or(contexts.len());
                contexts.insert(to, context);
            })
        });
    }

    pub fn add_group(&mut self, name: &str, cx: &mut Context<Self>) -> String {
        let groups = self.groups(cx);
        let id = (1..)
            .map(|number| format!("group-{number}"))
            .find(|id| !groups.iter().any(|group| group.id == *id))
            .unwrap_or_default();
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                settings.groups.push(Group {
                    id: id.clone(),
                    name: name.to_string(),
                    icon: None,
                })
            })
        });
        id
    }

    pub fn edit_group(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Group),
    ) {
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                if let Some(group) = settings.groups.iter_mut().find(|group| group.id == id) {
                    change(group);
                }
            })
        });
    }

    /// Deletes a group and leaves its contexts ungrouped.
    pub fn delete_group(&mut self, id: &str, cx: &mut Context<Self>) {
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                settings.groups.retain(|group| group.id != id);
                for context in &mut settings.contexts {
                    if context.group.as_deref() == Some(id) {
                        context.group = None;
                    }
                }
            })
        });
    }

    pub fn move_group(&mut self, id: &str, before: &str, cx: &mut Context<Self>) {
        if id == before {
            return;
        }
        self.settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                let groups = &mut settings.groups;
                let Some(from) = groups.iter().position(|group| group.id == id) else {
                    return;
                };
                let group = groups.remove(from);
                let to = groups
                    .iter()
                    .position(|group| group.id == before)
                    .unwrap_or(groups.len());
                groups.insert(to, group);
            })
        });
    }
}

impl Group {
    /// The icon the user picked, or a guess from the name.
    pub fn shown_icon(&self) -> GroupIcon {
        let name = self.name.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
        self.icon.unwrap_or(if has(&["prod", "live"]) {
            GroupIcon::Globe
        } else if has(&["stag", "test", "qa", "uat"]) {
            GroupIcon::Flask
        } else if has(&["local", "dev", "home"]) {
            GroupIcon::Laptop
        } else {
            GroupIcon::Folder
        })
    }
}
