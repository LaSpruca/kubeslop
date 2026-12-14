//! Keeps a live copy of the rows of one query, shared by everyone who looks at it.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use futures::StreamExt as _;
use kube::{
    Api,
    api::{DynamicObject, ListParams, WatchEvent, WatchParams},
};
use parking_lot::Mutex;
use serde_json::Value;
use services_api::{Column, ErrorKind, Event, Kind, ResourceQuery, Row, ServiceError};
use tokio::{
    sync::{broadcast, mpsc},
    time::sleep,
};

use crate::cluster::{Cluster, error};

const PAGE: u32 = 500;
const BATCH: Duration = Duration::from_millis(100);
/// Going back to a table that was just closed shouldn't start over.
const GRACE: Duration = Duration::from_secs(30);
const LONGEST_RETRY: Duration = Duration::from_secs(30);

pub enum Change {
    /// A full list follows, replacing everything.
    ListStarted,
    Listed(Value),
    ListFinished,
    Applied(Value),
    Deleted(Value),
    Failed(ServiceError),
    /// Watching works again and nothing was missed.
    Recovered,
}

/// The API server leaves the type out of the items of a list.
pub fn to_value(object: DynamicObject, kind: &Kind) -> Value {
    let mut value = serde_json::Map::new();
    value.insert("apiVersion".into(), kind.id.api_version().into());
    value.insert("kind".into(), kind.name.as_ref().into());
    if let Ok(Value::Object(fields)) = serde_json::to_value(object) {
        value.extend(fields);
    }
    Value::Object(value)
}

/// Lists, then watches from there, for ever. Only a full list is ever repeated, and only when
/// the cluster no longer remembers where the watch left off.
pub async fn follow(
    api: Api<DynamicObject>,
    kind: &Kind,
    labels: Option<&str>,
    fields: Option<&str>,
    mut recoveries: tokio::sync::watch::Receiver<u64>,
    mut on_change: impl FnMut(Change),
) {
    let mut retry = Duration::from_secs(1);
    'list: loop {
        let mut params = ListParams {
            label_selector: labels.map(String::from),
            field_selector: fields.map(String::from),
            ..ListParams::default()
        }
        .limit(PAGE);
        let mut version;
        let mut started = false;
        loop {
            match api.list(&params).await {
                Ok(page) => {
                    if !started {
                        on_change(Change::ListStarted);
                        started = true;
                    }
                    for object in page.items {
                        on_change(Change::Listed(to_value(object, kind)));
                    }
                    version = page.metadata.resource_version.unwrap_or_default();
                    match page.metadata.continue_.filter(|token| !token.is_empty()) {
                        Some(token) => params = params.continue_token(&token),
                        None => break,
                    }
                }
                Err(cause) => {
                    // A list that takes too long to page through expires and starts over.
                    if !is_gone(&cause) {
                        on_change(Change::Failed(error(&cause)));
                    }
                    sleep(retry).await;
                    retry = (retry * 2).min(LONGEST_RETRY);
                    continue 'list;
                }
            }
        }
        on_change(Change::ListFinished);
        let mut failing = false;
        retry = Duration::from_secs(1);

        let params = WatchParams {
            label_selector: labels.map(String::from),
            field_selector: fields.map(String::from),
            ..WatchParams::default()
        };
        loop {
            let opened = Instant::now();
            let mut stream = match api.watch(&params, &version).await {
                Ok(stream) => stream.boxed(),
                Err(cause) if is_gone(&cause) => continue 'list,
                Err(cause) => {
                    on_change(Change::Failed(error(&cause)));
                    failing = true;
                    sleep(retry).await;
                    retry = (retry * 2).min(LONGEST_RETRY);
                    continue;
                }
            };
            if std::mem::take(&mut failing) {
                on_change(Change::Recovered);
            }
            loop {
                let event = tokio::select! {
                    event = stream.next() => event,
                    Ok(()) = recoveries.changed() => None,
                };
                let Some(event) = event else {
                    break;
                };
                let mut seen = |object: &DynamicObject| {
                    if let Some(latest) = &object.metadata.resource_version {
                        version.clone_from(latest);
                    }
                };
                match event {
                    Ok(WatchEvent::Added(object) | WatchEvent::Modified(object)) => {
                        seen(&object);
                        on_change(Change::Applied(to_value(object, kind)));
                    }
                    Ok(WatchEvent::Deleted(object)) => {
                        seen(&object);
                        on_change(Change::Deleted(to_value(object, kind)));
                    }
                    Ok(WatchEvent::Bookmark(bookmark)) => {
                        version = bookmark.metadata.resource_version;
                    }
                    Ok(WatchEvent::Error(status)) if status.code == 410 => continue 'list,
                    Ok(WatchEvent::Error(status)) => {
                        log::warn!("watching {}: {}", kind.id, status.message);
                        break;
                    }
                    Err(cause) => {
                        log::info!("the watch of {} broke off: {cause}", kind.id);
                        break;
                    }
                }
            }
            // The server ends watches now and then. Only one that ends at once is suspicious.
            if opened.elapsed() < Duration::from_secs(1) {
                sleep(retry).await;
                retry = (retry * 2).min(LONGEST_RETRY);
            } else {
                retry = Duration::from_secs(1);
            }
        }
    }
}

fn is_gone(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status) if status.code == 410)
}

pub struct SharedList {
    state: Mutex<State>,
    updates: broadcast::Sender<Event>,
}

#[derive(Default)]
struct State {
    columns: Vec<Column>,
    rows: HashMap<Arc<str>, Row>,
    listed: bool,
    error: Option<ServiceError>,
    /// Set once the watch stopped for want of an audience; nobody may join it after that.
    closed: bool,
}

pub type Lists = Arc<Mutex<HashMap<ResourceQuery, Arc<SharedList>>>>;

impl SharedList {
    fn new() -> Self {
        Self {
            state: Mutex::default(),
            updates: broadcast::channel(64).0,
        }
    }

    /// The state now and everything after it, with no gap between them.
    fn join(&self) -> Option<(Vec<Event>, broadcast::Receiver<Event>)> {
        let state = self.state.lock();
        if state.closed {
            return None;
        }
        let mut events = Vec::new();
        if state.listed {
            events.push(state.snapshot());
        }
        events.extend(state.error.clone().map(Event::Failed));
        Some((events, self.updates.subscribe()))
    }

    fn publish(&self, event: Event) {
        // Nobody listening is fine: the next one to join gets a snapshot.
        self.updates.send(event).ok();
    }
}

impl State {
    fn snapshot(&self) -> Event {
        Event::Snapshot {
            columns: self.columns.clone(),
            rows: self.rows.values().cloned().collect(),
        }
    }
}

/// Sends a query's rows to one listener until it goes away.
pub async fn subscribe(
    lists: Lists,
    cluster: Arc<Cluster>,
    query: ResourceQuery,
    events: mpsc::Sender<Event>,
) {
    'join: loop {
        let joined = {
            let mut open = lists.lock();
            let list = open.entry(query.clone()).or_insert_with(|| {
                let list = Arc::new(SharedList::new());
                tokio::spawn(run(
                    lists.clone(),
                    list.clone(),
                    cluster.clone(),
                    query.clone(),
                ));
                list
            });
            let joined = list.join().map(|joined| (list.clone(), joined));
            if joined.is_none() {
                open.remove(&query);
            }
            joined
        };
        let Some((_list, (first, mut updates))) = joined else {
            continue;
        };
        for event in first {
            if events.send(event).await.is_err() {
                return;
            }
        }
        loop {
            match updates.recv().await {
                Ok(event) => {
                    if events.send(event).await.is_err() {
                        return;
                    }
                }
                // Too slow to keep up, so skip ahead to the present.
                Err(broadcast::error::RecvError::Lagged(_)) => continue 'join,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

async fn run(lists: Lists, list: Arc<SharedList>, cluster: Arc<Cluster>, query: ResourceQuery) {
    tokio::select! {
        () = keep_current(&list, &cluster, &query) => {}
        () = abandoned(&list) => {
            let mut open = lists.lock();
            if open.get(&query).is_some_and(|current| Arc::ptr_eq(current, &list)) {
                open.remove(&query);
            }
        }
    }
}

/// Resolves once nobody has listened for a while.
async fn abandoned(list: &SharedList) {
    let mut since = None;
    loop {
        sleep(Duration::from_secs(1)).await;
        if list.updates.receiver_count() > 0 {
            since = None;
            continue;
        }
        if since.get_or_insert_with(Instant::now).elapsed() >= GRACE {
            let mut state = list.state.lock();
            // Somebody may have joined since the check above.
            if list.updates.receiver_count() == 0 {
                state.closed = true;
                return;
            }
            since = None;
        }
    }
}

async fn keep_current(list: &SharedList, cluster: &Cluster, query: &ResourceQuery) {
    let fail = |error: ServiceError| {
        let mut state = list.state.lock();
        state.error = Some(error.clone());
        list.publish(Event::Failed(error));
    };
    let projector = loop {
        match cluster.projector(&query.kind).await {
            Ok(projector) => break projector,
            Err(error) => fail(error),
        }
        sleep(Duration::from_secs(5)).await;
    };
    let api = loop {
        match cluster
            .api(
                &projector.kind,
                query.namespace.as_deref().unwrap_or_default(),
            )
            .await
        {
            Ok(api) => break api,
            Err(error) => fail(error),
        }
        sleep(Duration::from_secs(5)).await;
    };
    list.state.lock().columns = projector.columns();

    let pending: Mutex<HashMap<Arc<str>, Option<Row>>> = Mutex::default();
    let mut listing = HashMap::new();
    let following = follow(
        api,
        &projector.kind,
        query.labels.as_deref(),
        query.fields.as_deref(),
        cluster.recoveries(),
        |change| match change {
            Change::ListStarted => listing.clear(),
            Change::Listed(object) => {
                let row = projector.row(&object);
                listing.insert(row.uid.clone(), row);
            }
            Change::ListFinished => {
                pending.lock().clear();
                let mut state = list.state.lock();
                state.rows = std::mem::take(&mut listing);
                state.listed = true;
                state.error = None;
                list.publish(state.snapshot());
            }
            Change::Applied(object) => {
                let row = projector.row(&object);
                pending.lock().insert(row.uid.clone(), Some(row));
            }
            Change::Deleted(object) => {
                let uid = object["metadata"]["uid"]
                    .as_str()
                    .unwrap_or_default()
                    .into();
                pending.lock().insert(uid, None);
            }
            Change::Failed(error) if error.kind == ErrorKind::Conflict => {}
            Change::Failed(error) => fail(error),
            Change::Recovered => {
                let mut state = list.state.lock();
                state.error = None;
                list.publish(state.snapshot());
            }
        },
    );
    let flushing = async {
        loop {
            sleep(BATCH).await;
            let changes = std::mem::take(&mut *pending.lock());
            if changes.is_empty() {
                continue;
            }
            let mut state = list.state.lock();
            let mut upserted = Vec::new();
            let mut removed = Vec::new();
            for (uid, row) in changes {
                match row {
                    // Most updates touch fields no table shows.
                    Some(row) if state.rows.get(&uid) == Some(&row) => {}
                    Some(row) => {
                        upserted.push(row.clone());
                        state.rows.insert(uid, row);
                    }
                    None => {
                        state.rows.remove(&uid);
                        removed.push(uid.to_string());
                    }
                }
            }
            if !upserted.is_empty() || !removed.is_empty() {
                list.publish(Event::Changes { upserted, removed });
            }
        }
    };
    tokio::select! {
        () = following => {}
        () = flushing => {}
    }
}

/// Sends every version of one object.
pub async fn object(
    cluster: Arc<Cluster>,
    object: services_api::ObjectRef,
    events: mpsc::Sender<Event>,
) {
    let ready = async {
        let projector = cluster.projector(&object.kind).await?;
        let api = cluster.api(&projector.kind, &object.namespace).await?;
        let kinds = cluster.kinds().await?;
        Ok::<_, ServiceError>((projector, api, kinds))
    };
    let (projector, api, kinds) = match ready.await {
        Ok(ready) => ready,
        Err(error) => {
            events.send(Event::Failed(error)).await.ok();
            return;
        }
    };
    let fields = format!("metadata.name={}", object.name);
    // Only the newest version matters, so a slow listener skips the ones in between.
    let (newest, mut changed) = tokio::sync::watch::channel(None);
    let mut found = false;
    let mut last = None;
    let following = follow(
        api,
        &projector.kind,
        None,
        Some(&fields),
        cluster.recoveries(),
        |change| {
            let event = match change {
                Change::ListStarted => {
                    found = false;
                    return;
                }
                Change::Listed(value) | Change::Applied(value) => {
                    found = true;
                    let detail = Box::new(projector.detail(&value, &kinds));
                    last = Some(detail.clone());
                    Event::Object(detail)
                }
                Change::ListFinished if found => return,
                Change::ListFinished | Change::Deleted(_) => {
                    last = None;
                    Event::ObjectDeleted
                }
                Change::Failed(error) => Event::Failed(error),
                Change::Recovered => match &last {
                    Some(detail) => Event::Object(detail.clone()),
                    None => Event::ObjectDeleted,
                },
            };
            newest.send_replace(Some(event));
        },
    );
    let forward = async {
        while changed.changed().await.is_ok() {
            let event = changed.borrow_and_update().clone();
            if let Some(event) = event
                && events.send(event).await.is_err()
            {
                return;
            }
        }
    };
    tokio::select! {
        () = following => {}
        () = forward => {}
    }
}
