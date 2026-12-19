//! Keeps a live copy of the rows of one query, shared by everyone who looks at it.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::StreamExt as _;
use http_body_util::BodyExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ListMeta;
use kube::{
    Api, Client,
    api::{DynamicObject, ListParams, WatchEvent, WatchParams},
    client::Body,
    core::{Request, Status},
};
use parking_lot::Mutex;
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use services_api::{Column, ErrorKind, Event, Kind, ResourceQuery, Row, ServiceError};
use tokio::{
    sync::{Notify, broadcast, mpsc},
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

/// An object as listed or watched, without its `managedFields`: they are often the largest
/// part of it and nothing here reads them.
#[derive(Clone, Debug)]
pub struct Object(Map<String, Value>);

impl Object {
    /// The API server leaves the type out of the items of a list.
    fn into_value(mut self, kind: &Kind) -> Value {
        self.0["apiVersion"] = kind.id.api_version().into();
        self.0["kind"] = kind.name.as_ref().into();
        Value::Object(self.0)
    }

    fn resource_version(&self) -> Option<&str> {
        self.0.get("metadata")?.get("resourceVersion")?.as_str()
    }
}

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(Fields {
            level: Level::Object,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Object,
    Metadata,
}

struct Fields {
    level: Level,
}

impl<'de> Visitor<'de> for Fields {
    type Value = Object;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a Kubernetes object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object, A::Error> {
        let mut fields = Map::new();
        if self.level == Level::Object {
            // Placed first, as every manifest has them.
            fields.insert("apiVersion".into(), Value::Null);
            fields.insert("kind".into(), Value::Null);
        }
        while let Some(key) = map.next_key::<String>()? {
            match (self.level, key.as_str()) {
                (Level::Object, "metadata") => {
                    let metadata = map.next_value_seed(Fields {
                        level: Level::Metadata,
                    })?;
                    fields.insert(key, Value::Object(metadata.0));
                }
                (Level::Metadata, "managedFields") => {
                    map.next_value::<IgnoredAny>()?;
                }
                _ => {
                    let value = map.next_value()?;
                    fields.insert(key, value);
                }
            }
        }
        Ok(Object(fields))
    }
}

impl<'de> DeserializeSeed<'de> for Fields {
    type Value = Object;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Object, D::Error> {
        deserializer.deserialize_map(self)
    }
}

/// Reads a page of a list, handing over each item as soon as it is read. Building the whole page
/// first would hold hundreds of objects at once, which is most of what a large list costs.
struct Page<'a> {
    each: &'a mut dyn FnMut(Object),
}

impl<'de> Visitor<'de> for Page<'_> {
    type Value = ListMeta;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a Kubernetes list")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ListMeta, A::Error> {
        let mut metadata = ListMeta::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "metadata" => metadata = map.next_value()?,
                "items" => map.next_value_seed(Items { each: self.each })?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(metadata)
    }
}

struct Items<'a> {
    each: &'a mut dyn FnMut(Object),
}

impl<'de> DeserializeSeed<'de> for Items<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Items<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a list of objects")
    }

    // Some aggregated APIs send null for no items.
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        while let Some(object) = items.next_element::<Object>()? {
            (self.each)(object);
        }
        Ok(())
    }
}

/// The body of one page, as it came: the client's own text requests copy it once more.
async fn list_page(
    client: &Client,
    request: &Request,
    params: &ListParams,
) -> Result<Bytes, kube::Error> {
    let request = request.list(params).map_err(kube::Error::BuildRequest)?;
    let response = client.send(request.map(Body::from)).await?;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes();
    if status.is_client_error() || status.is_server_error() {
        let failure = serde_json::from_slice::<Status>(&body).unwrap_or_else(|_| {
            let text = String::from_utf8_lossy(&body);
            Status::failure(text.trim(), "").with_code(status.as_u16())
        });
        return Err(kube::Error::Api(failure.boxed()));
    }
    Ok(body)
}

fn read_page(body: &[u8], each: &mut dyn FnMut(Object)) -> Result<ListMeta, kube::Error> {
    let mut parser = serde_json::Deserializer::from_slice(body);
    parser
        .deserialize_map(Page { each })
        .map_err(kube::Error::SerdeError)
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
    let request = Request::new(api.resource_url());
    let client = api.into_client();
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
            if !started {
                on_change(Change::ListStarted);
                started = true;
            }
            let page = list_page(&client, &request, &params).await;
            let page = page.and_then(|body| {
                read_page(&body, &mut |object| {
                    on_change(Change::Listed(object.into_value(kind)));
                })
            });
            match page {
                Ok(page) => {
                    version = page.resource_version.unwrap_or_default();
                    match page.continue_.filter(|token| !token.is_empty()) {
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
            let watch = async {
                let request = request
                    .watch(&params, &version)
                    .map_err(kube::Error::BuildRequest)?;
                client.request_events::<Object>(request).await
            };
            let mut stream = match watch.await {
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
                let mut seen = |object: &Object| {
                    if let Some(latest) = object.resource_version() {
                        latest.clone_into(&mut version);
                    }
                };
                match event {
                    Ok(WatchEvent::Added(object) | WatchEvent::Modified(object)) => {
                        seen(&object);
                        on_change(Change::Applied(object.into_value(kind)));
                    }
                    Ok(WatchEvent::Deleted(object)) => {
                        seen(&object);
                        on_change(Change::Deleted(object.into_value(kind)));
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
    rows: HashMap<Arc<str>, Arc<Row>>,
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
pub async fn subscribe(cluster: Arc<Cluster>, query: ResourceQuery, events: mpsc::Sender<Event>) {
    let lists = &cluster.lists;
    'join: loop {
        let joined = {
            let mut open = lists.lock();
            let list = open.entry(query.clone()).or_insert_with(|| {
                let list = Arc::new(SharedList::new());
                tokio::spawn(run(list.clone(), cluster.clone(), query.clone()));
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

async fn run(list: Arc<SharedList>, cluster: Arc<Cluster>, query: ResourceQuery) {
    tokio::select! {
        () = keep_current(&list, &cluster, &query) => {}
        _ = cluster.replaced() => {}
        () = abandoned(&list) => {
            let mut open = cluster.lists.lock();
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

    let pending: Mutex<HashMap<Arc<str>, Option<Arc<Row>>>> = Mutex::default();
    // Wakes the flushing below, which otherwise sleeps: an idle list shouldn't keep waking up.
    let arrived = Notify::new();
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
                listing.insert(row.uid.clone(), Arc::new(row));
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
                pending.lock().insert(row.uid.clone(), Some(Arc::new(row)));
                arrived.notify_one();
            }
            Change::Deleted(object) => {
                let uid = object["metadata"]["uid"]
                    .as_str()
                    .unwrap_or_default()
                    .into();
                pending.lock().insert(uid, None);
                arrived.notify_one();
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
            // A change that arrives while flushing leaves a permit, so none is missed.
            arrived.notified().await;
            // Then wait a little, so changes arriving together go out together.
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

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use kube::client::Body;
    use services_api::KindId;

    use super::*;
    use crate::{cluster::resource, project};

    fn deployment(name: &str, version: u32) -> Value {
        serde_json::json!({
            "metadata": {
                "name": name, "namespace": "shop", "resourceVersion": version.to_string(),
                "managedFields": [{"manager": "kubectl", "fieldsV1": {"f:spec": {}}}],
            },
            "spec": {"replicas": 2},
        })
    }

    /// Answers as the API server would: a list in two pages, then a watch with one change.
    async fn answer(request: http::Request<Body>) -> Result<http::Response<Body>, Infallible> {
        let query = request.uri().query().unwrap_or_default().to_string();
        let body = if query.contains("watch=true") {
            assert!(query.contains("resourceVersion=20"), "{query}");
            let mut changed = deployment("b", 21);
            changed["apiVersion"] = "apps/v1".into();
            changed["kind"] = "Deployment".into();
            serde_json::json!({"type": "MODIFIED", "object": changed}).to_string() + "\n"
        } else if query.contains("continue=next") {
            serde_json::json!({"metadata": {"resourceVersion": "20"}, "items": [deployment("b", 2)]})
                .to_string()
        } else {
            serde_json::json!({
                "kind": "DeploymentList",
                "items": [deployment("a", 1)],
                "metadata": {"resourceVersion": "10", "continue": "next"},
            })
            .to_string()
        };
        Ok(http::Response::new(Body::from(body.into_bytes())))
    }

    #[tokio::test]
    async fn lists_page_by_page_then_watches() {
        let client = Client::new(tower::service_fn(answer), "default");
        let kind = project::kind(KindId::new("apps", "v1", "deployments"), "Deployment", true);
        let api = Api::all_with(client, &resource(&kind));
        let (_recover, recoveries) = tokio::sync::watch::channel(0);
        let mut seen = Vec::new();
        let following = follow(api, &kind, None, None, recoveries, |change| {
            seen.push(match change {
                Change::ListStarted => "started".to_string(),
                Change::Listed(object) => {
                    // Placed first, as the editor shows them, and without managedFields.
                    let keys: Vec<_> = object.as_object().unwrap().keys().cloned().collect();
                    assert_eq!(keys, ["apiVersion", "kind", "metadata", "spec"]);
                    assert_eq!(object["apiVersion"], "apps/v1");
                    assert!(object["metadata"].get("managedFields").is_none());
                    format!("listed {}", object["metadata"]["name"].as_str().unwrap())
                }
                Change::ListFinished => "finished".to_string(),
                Change::Applied(object) => {
                    assert!(object["metadata"].get("managedFields").is_none());
                    format!(
                        "applied {}",
                        object["metadata"]["resourceVersion"].as_str().unwrap()
                    )
                }
                Change::Deleted(_) => "deleted".to_string(),
                Change::Failed(error) => format!("failed {}", error.message),
                Change::Recovered => "recovered".to_string(),
            });
        });
        tokio::time::timeout(Duration::from_millis(300), following)
            .await
            .ok();
        assert_eq!(
            seen[..5],
            ["started", "listed a", "listed b", "finished", "applied 21"]
        );
    }

    #[tokio::test]
    async fn says_why_a_list_was_refused() {
        let refuse = |_: http::Request<Body>| async {
            let status = serde_json::json!({"kind": "Status", "status": "Failure", "code": 403,
                "reason": "Forbidden", "message": "deployments is forbidden"});
            let mut response = http::Response::new(Body::from(status.to_string().into_bytes()));
            *response.status_mut() = http::StatusCode::FORBIDDEN;
            Ok::<_, Infallible>(response)
        };
        let client = Client::new(tower::service_fn(refuse), "default");
        let kind = project::kind(KindId::new("apps", "v1", "deployments"), "Deployment", true);
        let api = Api::all_with(client, &resource(&kind));
        let (_recover, recoveries) = tokio::sync::watch::channel(0);
        let mut failure = None;
        let following = follow(api, &kind, None, None, recoveries, |change| {
            if let Change::Failed(error) = change {
                failure.get_or_insert(error);
            }
        });
        tokio::time::timeout(Duration::from_millis(100), following)
            .await
            .ok();
        let failure = failure.expect("the refusal is reported");
        assert_eq!(failure.kind, ErrorKind::Forbidden);
        assert_eq!(failure.message, "deployments is forbidden");
    }

    #[test]
    fn reads_a_list_without_items() {
        let mut count = 0;
        let meta = read_page(
            br#"{"items": null, "metadata": {"resourceVersion": "5"}}"#,
            &mut |_| count += 1,
        )
        .unwrap();
        assert_eq!((count, meta.resource_version.as_deref()), (0, Some("5")));
    }
}
