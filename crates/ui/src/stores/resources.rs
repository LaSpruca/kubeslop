use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use futures::StreamExt as _;
use gpui::{AppContext as _, Context, Entity, Task, WeakEntity};
use services_api::{
    Column, Connection, ContextId, Event, KindId, ResourceQuery, Row, ServiceError, ServicesHandle,
    Topic,
};
use web_time::Instant;

use super::contexts::ContextStore;

pub const WORKLOADS: [(&str, &str); 5] = [
    ("apps", "deployments"),
    ("apps", "statefulsets"),
    ("apps", "daemonsets"),
    ("batch", "jobs"),
    ("batch", "cronjobs"),
];

/// What a table shows across every selected cluster. Versions are left out because clusters
/// can serve the same kind at different ones.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ListKey {
    Workloads,
    Kind { group: Arc<str>, plural: Arc<str> },
}

impl ListKey {
    pub fn kind(group: &str, plural: &str) -> Self {
        Self::Kind {
            group: group.into(),
            plural: plural.into(),
        }
    }

    fn includes(&self, kind: &KindId) -> bool {
        match self {
            Self::Workloads => WORKLOADS
                .iter()
                .any(|(group, plural)| kind.is(group, plural)),
            Self::Kind { group, plural } => kind.is(group, plural),
        }
    }
}

/// Hands out one live list per table, however many views show it.
pub struct ResourceStore {
    services: ServicesHandle,
    contexts: Entity<ContextStore>,
    lists: HashMap<ListKey, WeakEntity<ResourceList>>,
}

impl ResourceStore {
    pub fn new(services: ServicesHandle, contexts: Entity<ContextStore>) -> Self {
        Self {
            services,
            contexts,
            lists: HashMap::new(),
        }
    }

    pub fn list(&mut self, key: &ListKey, cx: &mut Context<Self>) -> Entity<ResourceList> {
        if let Some(list) = self.lists.get(key).and_then(WeakEntity::upgrade) {
            return list;
        }
        let list = cx.new(|cx| {
            ResourceList::following(
                key.clone(),
                self.services.clone(),
                self.contexts.clone(),
                cx,
            )
        });
        self.lists.insert(key.clone(), list.downgrade());
        // Let the sidebar pick up counts as they arrive, and drop them when the list closes.
        cx.observe(&list, |_, _, cx| cx.notify()).detach();
        cx.observe_release(&list, |_, _, cx| cx.notify()).detach();
        list
    }

    /// A list somebody is already watching. Never starts one.
    pub fn open_list(&self, key: &ListKey) -> Option<Entity<ResourceList>> {
        self.lists.get(key)?.upgrade()
    }

    pub fn open_lists(&self) -> impl Iterator<Item = Entity<ResourceList>> {
        self.lists.values().filter_map(WeakEntity::upgrade)
    }

    /// One query against one cluster, as for the pods of a deployment.
    pub fn query(&self, query: ResourceQuery, cx: &mut Context<Self>) -> Entity<ResourceList> {
        let services = self.services.clone();
        cx.new(|cx| ResourceList::fixed(query, services, cx))
    }
}

pub enum FeedState {
    Loading,
    Live,
    Failed(ServiceError),
}

struct Feed {
    columns: Arc<[Column]>,
    rows: HashMap<Arc<str>, Arc<Row>>,
    state: FeedState,
    _task: Task<()>,
}

/// A row and the columns its cells line up with, which can differ between clusters.
#[derive(Clone)]
pub struct Entry {
    pub row: Arc<Row>,
    pub columns: Arc<[Column]>,
}

impl Entry {
    pub fn cell(&self, column: &str) -> &str {
        self.columns
            .iter()
            .position(|candidate| candidate.name == column)
            .and_then(|index| self.row.cells.get(index))
            .map_or("", String::as_str)
    }
}

pub struct ResourceList {
    services: ServicesHandle,
    feeds: HashMap<ResourceQuery, Feed>,
    /// Rows that changed a moment ago, to highlight them.
    changed: HashMap<Arc<str>, Instant>,
    fade: Option<Task<()>>,
    /// Moves on whenever the rows or feeds change, but not when highlights fade.
    version: usize,
}

pub const HIGHLIGHT: Duration = Duration::from_millis(1800);

impl ResourceList {
    fn empty(services: ServicesHandle) -> Self {
        Self {
            services,
            feeds: HashMap::new(),
            changed: HashMap::new(),
            fade: None,
            version: 0,
        }
    }

    fn fixed(query: ResourceQuery, services: ServicesHandle, cx: &mut Context<Self>) -> Self {
        let mut list = Self::empty(services);
        list.watch(query, cx);
        list
    }

    fn following(
        key: ListKey,
        services: ServicesHandle,
        contexts: Entity<ContextStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut list = Self::empty(services);
        list.follow(&key, &contexts, cx);
        cx.observe(&contexts, move |this, contexts, cx| {
            this.follow(&key, &contexts, cx);
        })
        .detach();
        list
    }

    fn follow(&mut self, key: &ListKey, contexts: &Entity<ContextStore>, cx: &mut Context<Self>) {
        let store = contexts.read(cx);
        let wanted: Vec<_> = store
            .selected(cx)
            .into_iter()
            // While reconnecting, keep showing what was there.
            .filter(|id| store.connection(id) != Connection::Disconnected)
            .flat_map(|id| {
                let kinds = store.kinds(&id);
                kinds
                    .iter()
                    .filter(|kind| key.includes(&kind.id))
                    .map(|kind| ResourceQuery::all(id.clone(), kind.id.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let before = self.feeds.len();
        self.feeds.retain(|query, _| wanted.contains(query));
        let mut changed = self.feeds.len() != before;
        for query in wanted {
            if !self.feeds.contains_key(&query) {
                self.watch(query, cx);
                changed = true;
            }
        }
        if changed {
            self.version += 1;
            cx.notify();
        }
    }

    fn watch(&mut self, query: ResourceQuery, cx: &mut Context<Self>) {
        let mut events = self.services.subscribe(Topic::Resources(query.clone()));
        let key = query.clone();
        let task = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let updated = this.update(cx, |this, cx| this.receive(&key, event, cx));
                if updated.is_err() {
                    break;
                }
            }
        });
        self.feeds.insert(
            query,
            Feed {
                columns: Arc::default(),
                rows: HashMap::new(),
                state: FeedState::Loading,
                _task: task,
            },
        );
    }

    fn receive(&mut self, query: &ResourceQuery, event: Event, cx: &mut Context<Self>) {
        let Some(feed) = self.feeds.get_mut(query) else {
            return;
        };
        match event {
            Event::Snapshot { columns, rows } => {
                feed.columns = columns.into();
                feed.rows = rows.into_iter().map(|row| (row.uid.clone(), row)).collect();
                feed.state = FeedState::Live;
            }
            Event::Changes { upserted, removed } => {
                feed.state = FeedState::Live;
                for uid in removed {
                    feed.rows.remove(uid.as_str());
                }
                let now = Instant::now();
                for row in upserted {
                    self.changed.insert(row.uid.clone(), now);
                    feed.rows.insert(row.uid.clone(), row);
                }
                self.fade_highlights(cx);
            }
            Event::Failed(error) => feed.state = FeedState::Failed(error),
            _ => return,
        }
        self.version += 1;
        cx.notify();
    }

    /// Changes whenever the rows do. Highlights fading notify without changing it, so views
    /// that only lay out rows can skip that work.
    pub fn version(&self) -> usize {
        self.version
    }

    fn fade_highlights(&mut self, cx: &mut Context<Self>) {
        if self.fade.is_some() {
            return;
        }
        // Until the oldest highlight is due to go, but not so often that a stream of changes
        // redraws the list over and over.
        let Some(oldest) = self.changed.values().min() else {
            return;
        };
        let wait = HIGHLIGHT
            .saturating_sub(oldest.elapsed())
            .max(Duration::from_millis(250));
        self.fade = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                this.fade = None;
                this.changed.retain(|_, at| at.elapsed() < HIGHLIGHT);
                this.fade_highlights(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    pub fn recently_changed(&self, uid: &str) -> bool {
        self.changed
            .get(uid)
            .is_some_and(|at| at.elapsed() < HIGHLIGHT)
    }

    /// When the newest row was created.
    pub fn newest(&self) -> Option<i64> {
        self.feeds
            .values()
            .flat_map(|feed| feed.rows.values())
            .map(|row| row.created)
            .max()
    }

    pub fn uids(&self) -> impl Iterator<Item = &Arc<str>> {
        self.feeds.values().flat_map(|feed| feed.rows.keys())
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.feeds
            .values()
            .flat_map(|feed| {
                feed.rows.values().map(|row| Entry {
                    row: row.clone(),
                    columns: feed.columns.clone(),
                })
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.feeds.values().map(|feed| feed.rows.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every column any cluster has, in the order first seen.
    pub fn columns(&self) -> Vec<Column> {
        let mut queries: Vec<_> = self.feeds.iter().collect();
        queries.sort_by(|(a, _), (b, _)| (&a.kind, &a.context).cmp(&(&b.kind, &b.context)));
        let mut columns: Vec<Column> = Vec::new();
        for (_, feed) in queries {
            for column in feed.columns.iter() {
                if !columns.iter().any(|known| known.name == column.name) {
                    columns.push(column.clone());
                }
            }
        }
        columns
    }

    pub fn namespaces(&self) -> BTreeSet<Arc<str>> {
        self.feeds
            .values()
            .flat_map(|feed| feed.rows.values())
            .map(|row| row.object.namespace.clone())
            .filter(|namespace| !namespace.is_empty())
            .collect()
    }

    pub fn is_loading(&self) -> bool {
        self.feeds
            .values()
            .any(|feed| matches!(feed.state, FeedState::Loading))
    }

    pub fn has_feeds(&self) -> bool {
        !self.feeds.is_empty()
    }

    pub fn errors(&self) -> Vec<(ContextId, ServiceError)> {
        self.feeds
            .iter()
            .filter_map(|(query, feed)| match &feed.state {
                FeedState::Failed(error) => Some((query.context.clone(), error.clone())),
                _ => None,
            })
            .collect()
    }
}
