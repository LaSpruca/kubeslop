//! One browser tab.

use std::{collections::HashMap, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use futures::{SinkExt as _, StreamExt as _};
use services_api::{
    ErrorKind, Request, ServiceError, ServicesHandle, Topic,
    remote::{ClientMessage, ServerMessage},
};
use tokio::{
    sync::mpsc,
    task::{AbortHandle, JoinSet},
    time::{interval, timeout},
};

const MOST_SUBSCRIPTIONS: usize = 256;
const MOST_REQUESTS: usize = 64;
/// Proxies close sockets that look idle.
const PING_EVERY: Duration = Duration::from_secs(25);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// Everything the tab started ends with it, because the tasks live in sets owned here. It ends at
/// `ends` too, when what signed its person in runs out.
pub async fn run(
    socket: WebSocket,
    services: ServicesHandle,
    session: u64,
    ends: Option<tokio::time::Instant>,
) {
    let (mut sink, mut incoming) = socket.split();
    // Bounded, so a slow browser holds back its own subscriptions and nobody else's.
    let (sender, mut outgoing) = mpsc::channel::<ServerMessage>(64);

    let send = async move {
        let mut ping = interval(PING_EVERY);
        loop {
            let message = tokio::select! {
                message = outgoing.recv() => match message {
                    Some(message) => match serde_json::to_string(&message) {
                        Ok(text) => Message::Text(text.into()),
                        Err(error) => {
                            log::error!("an answer could not be encoded: {error}");
                            continue;
                        }
                    },
                    None => return,
                },
                _ = ping.tick() => Message::Ping(Vec::new().into()),
            };
            match timeout(SEND_TIMEOUT, sink.send(message)).await {
                Ok(Ok(())) => {}
                _ => return,
            }
        }
    };

    let receive = async move {
        let mut requests = JoinSet::new();
        let mut topics = JoinSet::new();
        let mut subscriptions: HashMap<u64, AbortHandle> = HashMap::new();
        while let Some(Ok(message)) = incoming.next().await {
            let text = match message {
                Message::Text(text) => text,
                Message::Close(_) => return,
                _ => continue,
            };
            while requests.try_join_next().is_some() {}
            while topics.try_join_next().is_some() {}
            let message = match serde_json::from_str::<ClientMessage>(&text) {
                Ok(message) => message,
                Err(error) => {
                    // The page and the server are of different versions.
                    log::warn!("closing a connection that sent something unknown: {error}");
                    return;
                }
            };
            match message {
                ClientMessage::Request { id, request } => {
                    let busy = requests.len() >= MOST_REQUESTS;
                    let request = private(request, session);
                    // Called here rather than in the task, so that keystrokes stay in order.
                    let answer = (!busy).then(|| services.request(request));
                    let sender = sender.clone();
                    let send = async move {
                        let result = match answer {
                            Some(answer) => answer.await,
                            None => Err(ServiceError::new(
                                ErrorKind::Other,
                                "Too many requests at once",
                            )),
                        };
                        sender
                            .send(ServerMessage::Response { id, result })
                            .await
                            .ok();
                    };
                    if busy {
                        send.await
                    } else {
                        requests.spawn(send);
                    }
                }
                ClientMessage::Subscribe { id, topic } => {
                    subscriptions.retain(|_, task| !task.is_finished());
                    if subscriptions.len() >= MOST_SUBSCRIPTIONS {
                        let error =
                            ServiceError::new(ErrorKind::Other, "Too many things open at once");
                        let event = services_api::Event::Failed(error);
                        sender.send(ServerMessage::Event { id, event }).await.ok();
                        continue;
                    }
                    let mut events = services.subscribe(private_topic(topic, session));
                    let sender = sender.clone();
                    let task = topics.spawn(async move {
                        while let Some(event) = events.next().await {
                            if sender
                                .send(ServerMessage::Event { id, event })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        sender.send(ServerMessage::End { id }).await.ok();
                    });
                    if let Some(replaced) = subscriptions.insert(id, task) {
                        replaced.abort();
                    }
                }
                ClientMessage::Cancel { id } => {
                    if let Some(task) = subscriptions.remove(&id) {
                        task.abort();
                    }
                }
            }
        }
    };

    let ended = async {
        match ends {
            Some(ends) => tokio::time::sleep_until(ends).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        () = send => {}
        () = receive => {}
        () = ended => log::info!("closed session {session}: its sign-in ran out"),
    }
}

/// Browsers choose the names of their shells. This keeps one from typing into another's.
fn private_name(name: String, session: u64) -> String {
    format!("{session}/{name}")
}

fn private(request: Request, owner: u64) -> Request {
    match request {
        Request::ShellInput { session, data } => Request::ShellInput {
            session: private_name(session, owner),
            data,
        },
        Request::ShellResize {
            session,
            columns,
            rows,
        } => Request::ShellResize {
            session: private_name(session, owner),
            columns,
            rows,
        },
        other => other,
    }
}

fn private_topic(topic: Topic, owner: u64) -> Topic {
    match topic {
        Topic::Shell {
            session,
            context,
            namespace,
            pod,
            container,
        } => Topic::Shell {
            session: private_name(session, owner),
            context,
            namespace,
            pod,
            container,
        },
        other => other,
    }
}
