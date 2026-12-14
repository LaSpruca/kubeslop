//! Talks to the server as a browser would.

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use futures::{FutureExt as _, SinkExt as _, StreamExt as _, future::BoxFuture};
use services_api::{
    Event, EventStream, Request, Response, ServiceError, Services, Topic,
    remote::{ClientMessage, ServerMessage},
};
use services_server::{Options, SignIn, router};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest as _},
};

#[derive(Default)]
struct Recorder {
    sessions: Mutex<Vec<String>>,
}

impl Services for Recorder {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        if let Request::ShellInput { session, .. } = request {
            self.sessions.lock().unwrap().push(session);
        }
        async { Ok(Response::Done) }.boxed()
    }

    fn subscribe(&self, _topic: Topic) -> EventStream {
        Box::pin(futures::stream::iter([Event::ObjectDeleted]))
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn connect(port: u16, origin: &str) -> Result<Socket, Error> {
    let mut request = format!("ws://localhost:{port}/api/connect").into_client_request()?;
    request
        .headers_mut()
        .insert("origin", origin.parse().unwrap());
    Ok(connect_async(request).await?.0)
}

async fn exchange(socket: &mut Socket, message: ClientMessage) -> ServerMessage {
    let text = serde_json::to_string(&message).unwrap();
    socket.send(Message::Text(text.into())).await.unwrap();
    receive(socket).await
}

async fn receive(socket: &mut Socket) -> ServerMessage {
    loop {
        if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

#[tokio::test]
async fn serves_browsers_without_mixing_them_up() {
    let services = Arc::new(Recorder::default());
    let shared = services.clone();
    let app = router(Options {
        web: "www".into(),
        hosts: vec!["localhost".into()],
        sign_in: SignIn::None,
        connect: Box::new(move |_| shared.clone()),
    });
    let listener = TcpListener::bind("localhost:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(axum::serve(listener, app).into_future());

    let refused = connect(port, "https://evil.example").await;
    assert!(matches!(refused, Err(Error::Http(response)) if response.status() == 403));

    let origin = format!("http://localhost:{port}");
    for id in [1, 2] {
        let mut socket = connect(port, &origin).await.unwrap();
        let request = Request::ShellInput {
            session: "shell-1".into(),
            data: vec![b'x'],
        };
        let answer = exchange(&mut socket, ClientMessage::Request { id, request }).await;
        assert_eq!(
            answer,
            ServerMessage::Response {
                id,
                result: Ok(Response::Done)
            }
        );

        let topic = Topic::Connection {
            context: "test".into(),
        };
        let event = exchange(&mut socket, ClientMessage::Subscribe { id: 9, topic }).await;
        assert_eq!(
            event,
            ServerMessage::Event {
                id: 9,
                event: Event::ObjectDeleted
            }
        );
        assert_eq!(receive(&mut socket).await, ServerMessage::End { id: 9 });
    }
    // Two tabs that picked the same name for their shells have two shells.
    let sessions = services.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions[0], sessions[1]);
}
