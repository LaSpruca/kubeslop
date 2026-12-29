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

mod signed_in_by_an_extension {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use services::{
        Authenticator, Extensions, Identity, Loaded,
        kubeslop_extension::{
            ActionResult, AuthenticateAnswer, AuthenticateRequest, AuthenticatorContribution,
            Contribution, Error as ExtensionError, Extension, ExtensionInfo, Host, Target, UiNode,
            Value, Verdict,
        },
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// Lets in whoever sends `x-token: good`, until `expires`.
    struct Tokens {
        expires: Option<i64>,
    }

    impl Extension for Tokens {
        fn info(&self) -> ExtensionInfo {
            ExtensionInfo {
                id: "nz.example.tokens".into(),
                name: "Tokens".into(),
                version: "1.0.0".into(),
                contributions: vec![Contribution::Authenticator(AuthenticatorContribution {
                    name: "Tokens".into(),
                })],
            }
        }

        fn render(
            &self,
            _: &dyn Host,
            _: &Target,
            _: &str,
            _: &Value,
        ) -> Result<UiNode, ExtensionError> {
            Ok(UiNode::text(""))
        }

        fn invoke(
            &self,
            _: &dyn Host,
            _: &Target,
            _: &str,
            _: &Value,
        ) -> Result<ActionResult, ExtensionError> {
            Ok(ActionResult::default())
        }

        fn authenticate(
            &self,
            _: &dyn Host,
            request: &AuthenticateRequest,
        ) -> Result<AuthenticateAnswer, ExtensionError> {
            Ok(AuthenticateAnswer::new(match request.header("x-token") {
                Some("good") => Verdict::SignedIn {
                    user: "ana@example.com".into(),
                    groups: vec!["admin".into(), "system:masters".into(), "others".into()],
                    expires: self.expires,
                },
                Some("stranger") => Verdict::Forbidden {
                    reason: "bob@example.com <b>isn't</b> let in".into(),
                },
                _ => Verdict::Unauthenticated {
                    reason: "There is no token".into(),
                },
            }))
        }
    }

    /// Serves with `Tokens` signing people in, recording who the backend is made for.
    async fn serve(expires: Option<i64>) -> (u16, Arc<Mutex<Vec<Option<Identity>>>>) {
        let extensions = Extensions::default();
        extensions.set(vec![Loaded::new(Tokens { expires }, Value::Null)]);
        let made = Arc::new(Mutex::new(Vec::new()));
        let recorded = made.clone();
        let app = router(Options {
            web: "www".into(),
            hosts: vec!["localhost".into()],
            sign_in: SignIn::Extension {
                authenticator: Authenticator::new(
                    extensions,
                    "nz.example.tokens",
                    tokio::runtime::Handle::current(),
                ),
                prefix: "cf:".into(),
                allowed_groups: vec!["cf:admin".into()],
            },
            connect: Box::new(move |identity| {
                recorded.lock().unwrap().push(identity);
                Arc::new(Recorder::default())
            }),
        });
        let listener = TcpListener::bind("localhost:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(axum::serve(listener, app).into_future());
        (port, made)
    }

    async fn connect_with(port: u16, token: Option<&str>) -> Result<Socket, Error> {
        let mut request = format!("ws://localhost:{port}/api/connect").into_client_request()?;
        let headers = request.headers_mut();
        headers.insert(
            "origin",
            format!("http://localhost:{port}").parse().unwrap(),
        );
        if let Some(token) = token {
            headers.insert("x-token", token.parse().unwrap());
        }
        Ok(connect_async(request).await?.0)
    }

    /// The status and body of a plain request for `path`.
    async fn get(port: u16, path: &str, token: Option<&str>) -> (u16, String) {
        let mut stream = TcpStream::connect(("localhost", port)).await.unwrap();
        let token = token.map_or(String::new(), |token| format!("x-token: {token}\r\n"));
        let request =
            format!("GET {path} HTTP/1.1\r\nhost: localhost\r\n{token}connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        let status = answer[9..12].parse().unwrap();
        (status, answer)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nobody_gets_in_without_what_the_extension_trusts() {
        let (port, made) = serve(None).await;
        let refused = connect_with(port, None).await;
        assert!(matches!(refused, Err(Error::Http(response)) if response.status() == 401));
        let refused = connect_with(port, Some("forged")).await;
        assert!(matches!(refused, Err(Error::Http(response)) if response.status() == 401));
        let refused = connect_with(port, Some("stranger")).await;
        assert!(matches!(refused, Err(Error::Http(response)) if response.status() == 403));
        assert!(
            made.lock().unwrap().is_empty(),
            "no backend for anybody refused"
        );

        // The page itself says why, escaped.
        let (status, page) = get(port, "/", None).await;
        assert_eq!(status, 401);
        assert!(page.contains("There is no token"));
        let (status, page) = get(port, "/index.html", Some("stranger")).await;
        assert_eq!(status, 403);
        assert!(page.contains("&lt;b&gt;isn&#39;t&lt;/b&gt;"));
        // Let in, it gets on to the files, which this test has none of.
        assert_eq!(get(port, "/", Some("good")).await.0, 404);
        // The cluster checks health without signing in.
        assert_eq!(get(port, "/healthz", None).await.0, 200);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn whoever_it_signs_in_is_acted_as() {
        let (port, made) = serve(None).await;
        let mut socket = connect_with(port, Some("good")).await.unwrap();
        let request = Request::ShellInput {
            session: "a".into(),
            data: Vec::new(),
        };
        let answer = exchange(&mut socket, ClientMessage::Request { id: 1, request }).await;
        assert!(matches!(
            answer,
            ServerMessage::Response { result: Ok(_), .. }
        ));
        assert_eq!(
            *made.lock().unwrap(),
            vec![Some(Identity {
                user: "cf:ana@example.com".into(),
                // Prefixed, and only those it may act as.
                groups: vec!["cf:admin".into()],
            })]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_ends_when_its_sign_in_runs_out() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let (port, _) = serve(Some(now + 1)).await;
        let mut socket = connect_with(port, Some("good")).await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match socket.next().await {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the server closed it");
    }
}
