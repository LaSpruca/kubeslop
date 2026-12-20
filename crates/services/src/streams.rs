//! Logs, shells and usage.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use futures::{AsyncBufReadExt as _, StreamExt as _};
use jiff::Timestamp;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api,
    api::{AttachParams, DynamicObject, LogParams, TerminalSize},
};
use parking_lot::Mutex;
use serde_json::Value;
use services_api::{
    ErrorKind, Event, LogLine, LogQuery, MetricsSnapshot, ObjectRef, Sample, ServiceError,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::{broadcast, mpsc},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

use crate::{
    cluster::{Cluster, error},
    project::quantity,
    prometheus,
};

const MOST_LOG_STREAMS: usize = 60;
const LOG_BATCH: Duration = Duration::from_millis(80);

type Source = (Arc<str>, Arc<str>);

/// When each container last said something that was passed on.
pub type Heard = Arc<Mutex<HashMap<Source, i64>>>;

/// Follows the logs of every pod of an object, including pods that start later.
///
/// Starting again with the same `heard` carries on from there instead of repeating lines.
pub async fn logs(
    cluster: Arc<Cluster>,
    query: LogQuery,
    heard: Heard,
    events: mpsc::Sender<Event>,
) {
    let client = match cluster.client().await {
        Ok(client) => client,
        Err(error) => {
            events.send(Event::Failed(error)).await.ok();
            return;
        }
    };
    let api: Api<Pod> = Api::namespaced(client, &query.object.namespace);
    let (lines, mut incoming) = mpsc::channel::<Result<LogLine, ServiceError>>(1024);
    let discover = async {
        let mut following: HashSet<Source> = HashSet::new();
        let mut streams = JoinSet::new();
        let mut first = true;
        loop {
            match cluster.pods_of(&query.object).await {
                Ok(pods) => {
                    let mut sources = Vec::new();
                    for pod in &pods {
                        sources.extend(log_sources(pod, query.container.as_deref()));
                    }
                    // Pods that are gone may come back under the same name, as in a StatefulSet.
                    following.retain(|source| sources.contains(source));
                    let share = (query.tail / sources.len().max(1) as u32).max(10);
                    for source in sources {
                        if following.len() >= MOST_LOG_STREAMS || !following.insert(source.clone())
                        {
                            continue;
                        }
                        // Whatever a new pod said before it was noticed is all new.
                        let tail = first.then_some(share);
                        let follow = follow_container(
                            api.clone(),
                            source,
                            tail,
                            query.previous,
                            lines.clone(),
                        );
                        streams.spawn(follow);
                    }
                    first = false;
                }
                Err(error) => {
                    lines.send(Err(error)).await.ok();
                }
            }
            if query.previous {
                while streams.join_next().await.is_some() {}
                futures::future::pending::<()>().await;
            }
            sleep(Duration::from_secs(5)).await;
            while streams.try_join_next().is_some() {}
        }
    };
    let before = heard.lock().clone();
    let forward = async {
        while let Some(received) = incoming.recv().await {
            let mut batch = Vec::new();
            let mut failure = None;
            let mut take = |received: Result<LogLine, ServiceError>| match received {
                Ok(line) => {
                    if is_news(&line, &before, &mut heard.lock()) {
                        batch.push(line);
                    }
                }
                Err(error) => failure = Some(error),
            };
            take(received);
            let end = Instant::now() + LOG_BATCH;
            loop {
                tokio::select! {
                    received = incoming.recv() => match received {
                        Some(received) => take(received),
                        None => break,
                    },
                    () = sleep_until(end) => break,
                }
            }
            // Lines of different pods arrive interleaved by chance.
            batch.sort_by_key(|line| line.time);
            if !batch.is_empty() && events.send(Event::Logs(batch)).await.is_err() {
                return;
            }
            if let Some(error) = failure
                && events.send(Event::Failed(error)).await.is_err()
            {
                return;
            }
        }
    };
    tokio::select! {
        () = discover => {}
        () = forward => {}
    }
}

/// Whether a line came after those of an earlier run, taking note of it for the next one.
fn is_news(
    line: &LogLine,
    before: &HashMap<Source, i64>,
    heard: &mut HashMap<Source, i64>,
) -> bool {
    let Some(time) = line.time else {
        return true;
    };
    let source = (line.pod.clone(), line.container.clone());
    if before.get(&source).is_some_and(|last| time <= *last) {
        return false;
    }
    heard.insert(source, time);
    true
}

fn log_sources(pod: &DynamicObject, container: Option<&str>) -> Vec<Source> {
    let name: Arc<str> = pod.metadata.name.as_deref().unwrap_or_default().into();
    let started = |container: &str| {
        ["containerStatuses", "initContainerStatuses"]
            .iter()
            .any(|list| {
                pod.data["status"][list]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|status| {
                        status["name"] == container
                            && (status["state"]["waiting"].is_null()
                                || status["restartCount"].as_i64() > Some(0))
                    })
            })
    };
    ["containers", "initContainers"]
        .iter()
        .flat_map(|list| pod.data["spec"][list].as_array().into_iter().flatten())
        .filter_map(|found| found["name"].as_str())
        .filter(|found| container.is_none_or(|wanted| wanted == *found))
        .filter(|found| started(found))
        .map(|found| (name.clone(), found.into()))
        .collect()
}

/// Follows one container across restarts.
async fn follow_container(
    api: Api<Pod>,
    (pod, container): Source,
    tail: Option<u32>,
    previous: bool,
    lines: mpsc::Sender<Result<LogLine, ServiceError>>,
) {
    let mut last: Option<Timestamp> = None;
    loop {
        let params = LogParams {
            container: Some(container.to_string()),
            follow: !previous,
            previous,
            timestamps: true,
            tail_lines: tail.filter(|_| last.is_none()).map(i64::from),
            since_time: last,
            ..LogParams::default()
        };
        match api.log_stream(&pod, &params).await {
            Ok(stream) => {
                let mut stream = stream.lines();
                let resumed_at = last;
                while let Some(Ok(line)) = stream.next().await {
                    let (time, text) = split_timestamp(&line);
                    // `since_time` only counts whole seconds, so the overlap comes again.
                    if resumed_at.is_some() && time.is_some() && time <= resumed_at {
                        continue;
                    }
                    last = time.or(last);
                    let line = LogLine {
                        pod: pod.clone(),
                        container: container.clone(),
                        time: time.map(|time| time.as_millisecond()),
                        text: text.into(),
                    };
                    if lines.send(Ok(line)).await.is_err() {
                        return;
                    }
                }
            }
            Err(cause) => {
                let error = error(&cause);
                let finished = previous || error.kind == ErrorKind::NotFound;
                // "No previous run" is an answer, which the empty view already gives.
                if !previous && lines.send(Err(error)).await.is_err() || finished {
                    return;
                }
            }
        }
        if previous {
            return;
        }
        sleep(Duration::from_secs(3)).await;
    }
}

fn split_timestamp(line: &str) -> (Option<Timestamp>, &str) {
    match line.split_once(' ') {
        Some((time, text)) => match time.parse() {
            Ok(time) => (Some(time), text),
            Err(_) => (None, line),
        },
        // An empty line still has its timestamp.
        None => match line.parse() {
            Ok(time) => (Some(time), ""),
            Err(_) => (None, line),
        },
    }
}

pub enum ShellInput {
    Data(Vec<u8>),
    Resize { columns: u16, rows: u16 },
}

pub type Shells = Arc<Mutex<HashMap<String, mpsc::Sender<ShellInput>>>>;

pub const SHELL: &str = "export TERM=xterm-256color; if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi";

/// What to run in which container, and what to say when the program isn't there.
pub struct Exec {
    pub namespace: String,
    pub pod: String,
    pub container: Option<String>,
    pub command: Vec<String>,
    pub no_shell: &'static str,
}

/// Runs an interactive shell until it exits or nobody is looking at it any more.
pub async fn shell(
    cluster: Arc<Cluster>,
    namespace: String,
    pod: String,
    container: Option<String>,
    mut input: mpsc::Receiver<ShellInput>,
    events: mpsc::Sender<Event>,
) {
    let exec = Exec {
        namespace,
        pod,
        container,
        command: ["sh", "-c", SHELL].map(String::from).to_vec(),
        no_shell: "This container has no shell.",
    };
    let ended = run_shell(&cluster, exec, &mut input, &events).await;
    report_end(ended, &events).await;
}

pub async fn report_end(ended: Result<Option<String>, ServiceError>, events: &mpsc::Sender<Event>) {
    let reason = match ended {
        Ok(reason) => reason,
        Err(error) => Some(error.message),
    };
    events.send(Event::ShellExited(reason)).await.ok();
}

/// Passes input and output until the program ends, answering with why if it wasn't by itself.
pub async fn run_shell(
    cluster: &Cluster,
    exec: Exec,
    input: &mut mpsc::Receiver<ShellInput>,
    events: &mpsc::Sender<Event>,
) -> Result<Option<String>, ServiceError> {
    let api: Api<Pod> = Api::namespaced(cluster.client().await?, &exec.namespace);
    let params = AttachParams {
        container: exec.container,
        stderr: false,
        ..AttachParams::interactive_tty()
    };
    let mut process = api
        .exec(&exec.pod, exec.command, &params)
        .await
        .map_err(|cause| error(&cause))?;
    let missing = || ServiceError::new(ErrorKind::Other, "The container offered no terminal");
    let mut output = process.stdout().ok_or_else(missing)?;
    let mut stdin = process.stdin().ok_or_else(missing)?;
    let resize = process.terminal_size();
    let status = process.take_status();

    let write = async {
        while let Some(input) = input.recv().await {
            match input {
                ShellInput::Data(data) => {
                    if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
                        break;
                    }
                }
                ShellInput::Resize { columns, rows } => {
                    if let Some(resize) = &resize {
                        let size = TerminalSize {
                            width: columns,
                            height: rows,
                        };
                        resize.clone().try_send(size).ok();
                    }
                }
            }
        }
        futures::future::pending::<()>().await;
    };
    let read = async {
        let mut buffer = vec![0; 16 * 1024];
        while let Ok(length @ 1..) = output.read(&mut buffer).await {
            let data = buffer[..length].to_vec();
            if events.send(Event::ShellOutput(data)).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = write => {}
        () = read => {}
    }
    let status = match status {
        Some(status) => timeout(Duration::from_secs(2), status).await.ok().flatten(),
        None => None,
    };
    let message = status
        .and_then(|status| status.message)
        // Leaving with the status of the last command is how shells usually end.
        .filter(|message| {
            !message.is_empty() && !message.contains("terminated with non-zero exit code")
        });
    Ok(message.map(|message| {
        let missing = ["executable file not found", "no such file"];
        match missing.iter().any(|reason| message.contains(reason)) {
            true => exec.no_shell.into(),
            false => message,
        }
    }))
}

const SAMPLE_EVERY: Duration = Duration::from_secs(15);
const KEEP_SECONDS: i64 = 6 * 3600;
const KEEP_RECORDING: Duration = Duration::from_secs(600);

/// Usage recorded while somebody looks, and for a while after in case they come back.
pub struct Recording {
    latest: Mutex<Option<MetricsSnapshot>>,
    updates: broadcast::Sender<()>,
}

pub type Recordings = Arc<Mutex<HashMap<ObjectRef, Arc<Recording>>>>;

pub async fn metrics(
    cluster: Arc<Cluster>,
    object: ObjectRef,
    range: i64,
    prometheus: Option<String>,
    known: Arc<[Arc<dyn prometheus::MetricsSource>]>,
    events: mpsc::Sender<Event>,
) {
    for source in prometheus::sources(&cluster, prometheus.as_deref(), &known).await {
        if prometheus::follow(&cluster, &*source, &object, range, &events).await {
            return;
        }
    }
    let (recording, mut updates) = {
        let mut open = cluster.recordings.lock();
        let recording = open.entry(object.clone()).or_insert_with(|| {
            let recording = Arc::new(Recording {
                latest: Mutex::default(),
                updates: broadcast::channel(4).0,
            });
            let (kept, cluster) = (recording.clone(), cluster.clone());
            tokio::spawn(async move {
                tokio::select! {
                    () = record(kept, &cluster, object) => {}
                    _ = cluster.replaced() => {}
                }
            });
            recording
        });
        (recording.clone(), recording.updates.subscribe())
    };
    loop {
        let latest = recording.latest.lock().clone();
        if let Some(latest) = latest
            && events.send(Event::Metrics(latest)).await.is_err()
        {
            return;
        }
        if let Err(broadcast::error::RecvError::Closed) = updates.recv().await {
            return;
        }
    }
}

async fn record(recording: Arc<Recording>, cluster: &Cluster, object: ObjectRef) {
    let mut samples = VecDeque::new();
    let mut unwatched = Duration::ZERO;
    loop {
        let mut snapshot = match sample(cluster, &object).await {
            Ok((sample, limits)) => {
                // Metrics servers answer with the same measurement until they have a new one.
                if let Some(sample) = sample
                    && samples
                        .back()
                        .is_none_or(|last: &Sample| last.time < sample.time)
                {
                    samples.push_back(sample);
                }
                limits
            }
            Err(reason) => MetricsSnapshot {
                unavailable: Some(reason),
                ..MetricsSnapshot::default()
            },
        };
        let oldest = Timestamp::now().as_second() - KEEP_SECONDS;
        while samples.front().is_some_and(|sample| sample.time < oldest) {
            samples.pop_front();
        }
        if samples.is_empty() {
            snapshot
                .unavailable
                .get_or_insert_with(|| "No usage has been measured yet.".into());
        } else {
            // A hiccup shouldn't take the chart away.
            snapshot.unavailable = None;
        }
        snapshot.samples = samples.iter().copied().collect();
        let changed = {
            let mut latest = recording.latest.lock();
            let before = latest.clone();
            if snapshot.cpu_request.is_none()
                && snapshot.cpu_limit.is_none()
                && snapshot.memory_request.is_none()
                && snapshot.memory_limit.is_none()
                && let Some(last) = latest.take()
                && snapshot.unavailable.is_none()
                && samples
                    .back()
                    .is_some_and(|sample| last.samples.last() == Some(sample))
            {
                snapshot = MetricsSnapshot {
                    samples: snapshot.samples,
                    ..last
                };
            }
            let changed = before.as_ref() != Some(&snapshot);
            *latest = Some(snapshot);
            changed
        };
        // Metrics servers measure less often than this asks, and every viewer is sent all six
        // hours each time.
        if changed {
            recording.updates.send(()).ok();
        }
        sleep(SAMPLE_EVERY).await;
        if recording.updates.receiver_count() > 0 {
            unwatched = Duration::ZERO;
            continue;
        }
        unwatched += SAMPLE_EVERY;
        if unwatched >= KEEP_RECORDING {
            let mut open = cluster.recordings.lock();
            // Joining happens under the same lock, so nobody can slip in between.
            if recording.updates.receiver_count() == 0 {
                open.remove(&object);
                return;
            }
        }
    }
}

/// `text` as it can be written in a URL's query.
pub fn query_value(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

async fn sample(
    cluster: &Cluster,
    object: &ObjectRef,
) -> Result<(Option<Sample>, MetricsSnapshot), String> {
    let (pods, selector) = cluster
        .pods_and_selector(object)
        .await
        .map_err(|error| error.message)?;
    let running: Vec<_> = pods
        .iter()
        .filter(|pod| pod.data["status"]["phase"] == "Running")
        .collect();
    if running.is_empty() {
        return Err("No pods are running, so nothing is being used.".into());
    }
    let mut limits = requests_and_limits(&running);
    let path = match running.as_slice() {
        [pod] => format!(
            "/apis/metrics.k8s.io/v1beta1/namespaces/{}/pods/{}",
            object.namespace,
            pod.metadata.name.as_deref().unwrap_or_default()
        ),
        // Only the same pods, not every pod in the namespace.
        _ => format!(
            "/apis/metrics.k8s.io/v1beta1/namespaces/{}/pods{}",
            object.namespace,
            selector.map_or(String::new(), |selector| format!(
                "?labelSelector={}",
                query_value(&selector)
            )),
        ),
    };
    let measured = match cluster.get(&path).await {
        Ok(measured) => measured,
        Err(error) if error.kind == ErrorKind::NotFound && running.len() == 1 => {
            // Either there is no metrics server or it hasn't seen this pod yet.
            let group = cluster.get("/apis/metrics.k8s.io/v1beta1").await;
            return Err(match group {
                Ok(_) => "No usage has been measured yet.".into(),
                Err(_) => no_metrics_server(),
            });
        }
        Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Other) => {
            return Err(no_metrics_server());
        }
        Err(error) => return Err(error.message),
    };
    let names: HashSet<_> = running
        .iter()
        .filter_map(|pod| pod.metadata.name.as_deref())
        .collect();
    let items = measured["items"]
        .as_array()
        .map_or(std::slice::from_ref(&measured), Vec::as_slice);
    // Kept with each sample, so that the charts show what was allotted then as well as now.
    let mut sample = Sample {
        allotted: Some(limits.allotted()),
        ..Sample::default()
    };
    for pod in items {
        if !pod["metadata"]["name"]
            .as_str()
            .is_some_and(|name| names.contains(name))
        {
            continue;
        }
        let time = pod["timestamp"]
            .as_str()
            .and_then(|time| time.parse::<Timestamp>().ok());
        sample.time = sample.time.max(time.map_or(0, |time| time.as_second()));
        for container in pod["containers"].as_array().into_iter().flatten() {
            let usage = |name: &str| {
                container["usage"][name]
                    .as_str()
                    .and_then(quantity)
                    .unwrap_or(0.)
            };
            sample.cpu += usage("cpu");
            sample.memory += usage("memory");
        }
    }
    limits.unavailable = None;
    Ok(((sample.time > 0).then_some(sample), limits))
}

/// What the pods asked for and may use, with nothing measured yet.
pub fn requests_and_limits(running: &[&DynamicObject]) -> MetricsSnapshot {
    MetricsSnapshot {
        cpu_request: total(running, "requests", "cpu"),
        cpu_limit: total(running, "limits", "cpu"),
        memory_request: total(running, "requests", "memory"),
        memory_limit: total(running, "limits", "memory"),
        ..MetricsSnapshot::default()
    }
}

fn no_metrics_server() -> String {
    "This cluster has no metrics server, so usage isn't measured.".into()
}

/// The sum over all containers, or nothing if one has none set: then there is no total.
fn total(pods: &[&DynamicObject], which: &str, resource: &str) -> Option<f64> {
    let containers = pods.iter().flat_map(|pod| {
        pod.data["spec"]["containers"]
            .as_array()
            .into_iter()
            .flatten()
    });
    containers
        .map(|container| match &container["resources"][which][resource] {
            Value::String(text) => quantity(text),
            Value::Number(number) => number.as_f64(),
            _ => None,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_written_safely_into_urls() {
        assert_eq!(query_value("app=web,tier!=db"), "app%3Dweb%2Ctier%21%3Ddb");
        assert_eq!(
            query_value("job-name in (a,b)"),
            "job-name%20in%20%28a%2Cb%29"
        );
    }

    #[test]
    fn a_restarted_log_does_not_repeat_itself() {
        let line = |container: &str, time| LogLine {
            pod: "checkout".into(),
            container: container.into(),
            time,
            text: "".into(),
        };
        let mut heard = HashMap::new();
        assert!(is_news(&line("app", Some(5)), &HashMap::new(), &mut heard));
        // Lines of the same moment all belong to the first run.
        assert!(is_news(&line("app", Some(5)), &HashMap::new(), &mut heard));

        let before = heard.clone();
        assert!(!is_news(&line("app", Some(4)), &before, &mut heard));
        assert!(!is_news(&line("app", Some(5)), &before, &mut heard));
        assert!(is_news(&line("app", Some(6)), &before, &mut heard));
        assert!(is_news(&line("proxy", Some(1)), &before, &mut heard));
        assert!(is_news(&line("app", None), &before, &mut heard));
    }

    #[test]
    fn separates_the_time_from_the_line() {
        let (time, text) = split_timestamp("2026-01-02T03:04:05.123456789Z hello there");
        assert_eq!(time.unwrap().as_millisecond() % 1000, 123);
        assert_eq!(text, "hello there");
        assert_eq!(split_timestamp("2026-01-02T03:04:05Z ").1, "");
        assert_eq!(split_timestamp("no time here"), (None, "no time here"));
    }
}
