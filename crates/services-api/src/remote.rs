//! Carries [`Services`] over any ordered, message-based connection.
//!
//! The socket itself belongs to the caller: this module turns requests and subscriptions into
//! [`ClientMessage`]s and routes [`ServerMessage`]s back. When a connection is replaced, live
//! subscriptions are sent again; because every topic starts with a full snapshot, the UI needs no
//! special handling for a reconnect.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use futures::{
    FutureExt, Stream, StreamExt,
    channel::{mpsc, oneshot},
    future::BoxFuture,
};
use serde::{Deserialize, Serialize};

use crate::{Event, EventStream, Request, Response, ServiceError, Services, Topic};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    Request { id: u64, request: Request },
    Subscribe { id: u64, topic: Topic },
    Cancel { id: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    Response {
        id: u64,
        result: Result<Response, ServiceError>,
    },
    Event {
        id: u64,
        event: Event,
    },
    End {
        id: u64,
    },
}

#[derive(Clone, Default)]
pub struct RemoteServices {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    outgoing: Option<mpsc::UnboundedSender<ClientMessage>>,
    requests: HashMap<u64, oneshot::Sender<Result<Response, ServiceError>>>,
    subscriptions: HashMap<u64, (Topic, mpsc::UnboundedSender<Event>)>,
}

impl RemoteServices {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts using a new connection. Send everything the returned stream yields.
    pub fn connected(&self) -> mpsc::UnboundedReceiver<ClientMessage> {
        let (sender, receiver) = mpsc::unbounded();
        let mut state = self.lock();
        let mut ids: Vec<_> = state.subscriptions.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let topic = state.subscriptions[&id].0.clone();
            // The receiver is still in scope, so this can't fail.
            sender
                .unbounded_send(ClientMessage::Subscribe { id, topic })
                .ok();
        }
        state.outgoing = Some(sender);
        receiver
    }

    /// Fails what can't be retried safely. Subscriptions wait for the next connection.
    pub fn disconnected(&self) {
        let mut state = self.lock();
        state.outgoing = None;
        for (_, reply) in state.requests.drain() {
            reply.send(Err(ServiceError::disconnected())).ok();
        }
        for (topic, events) in state.subscriptions.values() {
            let error = ServiceError::disconnected();
            let event = match topic {
                Topic::Connection { .. } => {
                    Event::Connection(crate::Connection::Error(error.message))
                }
                _ => Event::Failed(error),
            };
            events.unbounded_send(event).ok();
        }
    }

    pub fn receive(&self, message: ServerMessage) {
        let mut state = self.lock();
        match message {
            ServerMessage::Response { id, result } => {
                if let Some(reply) = state.requests.remove(&id) {
                    reply.send(result).ok();
                }
            }
            ServerMessage::Event { id, event } => {
                if let Some((_, events)) = state.subscriptions.get(&id) {
                    events.unbounded_send(event).ok();
                }
            }
            ServerMessage::End { id } => {
                state.subscriptions.remove(&id);
            }
        }
    }
}

impl Services for RemoteServices {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        let mut state = self.lock();
        let Some(outgoing) = state.outgoing.clone() else {
            return async { Err(ServiceError::disconnected()) }.boxed();
        };
        let id = state.next_id;
        state.next_id += 1;
        let (sender, receiver) = oneshot::channel();
        state.requests.insert(id, sender);
        drop(state);
        outgoing
            .unbounded_send(ClientMessage::Request { id, request })
            .ok();
        async move {
            receiver
                .await
                .unwrap_or_else(|_| Err(ServiceError::disconnected()))
        }
        .boxed()
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        let (sender, events) = mpsc::unbounded();
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        state.subscriptions.insert(id, (topic.clone(), sender));
        if let Some(outgoing) = &state.outgoing {
            outgoing
                .unbounded_send(ClientMessage::Subscribe { id, topic })
                .ok();
        }
        drop(state);
        Box::pin(RemoteStream {
            id,
            events,
            services: self.clone(),
        })
    }
}

struct RemoteStream {
    id: u64,
    events: mpsc::UnboundedReceiver<Event>,
    services: RemoteServices,
}

impl Stream for RemoteStream {
    type Item = Event;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        self.events.poll_next_unpin(cx)
    }
}

impl Drop for RemoteStream {
    fn drop(&mut self) {
        let mut state = self.services.lock();
        if state.subscriptions.remove(&self.id).is_some()
            && let Some(outgoing) = &state.outgoing
        {
            outgoing
                .unbounded_send(ClientMessage::Cancel { id: self.id })
                .ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Connection;
    use futures::executor::block_on;

    fn topic() -> Topic {
        Topic::Connection {
            context: "dev".into(),
        }
    }

    #[test]
    fn routes_replies_and_events_by_id() {
        let services = RemoteServices::default();
        let mut sent = services.connected();
        let reply = services.request(Request::ListContexts);
        let mut events = services.subscribe(topic());

        let Some(ClientMessage::Request { id, .. }) = block_on(sent.next()) else {
            panic!("expected a request");
        };
        services.receive(ServerMessage::Response {
            id,
            result: Ok(Response::Done),
        });
        assert_eq!(block_on(reply), Ok(Response::Done));

        let Some(ClientMessage::Subscribe { id, .. }) = block_on(sent.next()) else {
            panic!("expected a subscription");
        };
        services.receive(ServerMessage::Event {
            id,
            event: Event::Connection(Connection::Connecting),
        });
        assert_eq!(
            block_on(events.next()),
            Some(Event::Connection(Connection::Connecting))
        );
        drop(events);
        assert_eq!(block_on(sent.next()), Some(ClientMessage::Cancel { id }));
    }

    #[test]
    fn reconnecting_resubscribes_and_fails_pending_requests() {
        let services = RemoteServices::default();
        let _first = services.connected();
        let reply = services.request(Request::ListContexts);
        let mut events = services.subscribe(topic());
        services.disconnected();
        assert_eq!(block_on(reply), Err(ServiceError::disconnected()));
        assert!(matches!(
            block_on(events.next()),
            Some(Event::Connection(Connection::Error(_)))
        ));
        assert_eq!(
            block_on(services.request(Request::ListContexts)),
            Err(ServiceError::disconnected())
        );

        let mut second = services.connected();
        assert!(matches!(
            block_on(second.next()),
            Some(ClientMessage::Subscribe { topic: again, .. }) if again == topic()
        ));
    }

    #[test]
    fn messages_survive_json() {
        let message = ServerMessage::Event {
            id: 3,
            event: Event::ShellOutput(vec![0, 27, 255]),
        };
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            message
        );
    }
}
