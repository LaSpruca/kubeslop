//! The ports being forwarded from this computer, kept up to date for the title bar and the
//! dialogs that start them.

use futures::StreamExt as _;
use gpui::{Context, Task};
use services_api::{
    ErrorKind, Event, PortForward, PortForwardSpec, Request, Response, ServiceError,
    ServicesHandle, Topic,
};

pub struct ForwardStore {
    services: ServicesHandle,
    forwards: Vec<PortForward>,
    _updates: Task<()>,
}

impl ForwardStore {
    pub fn new(services: ServicesHandle, cx: &mut Context<Self>) -> Self {
        let mut events = services.subscribe(Topic::PortForwards);
        let updates = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if let Event::PortForwards(list) = event {
                    let updated = this.update(cx, |this, cx| {
                        this.forwards = list;
                        cx.notify();
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            services,
            forwards: Vec::new(),
            _updates: updates,
        }
    }

    pub fn list(&self) -> &[PortForward] {
        &self.forwards
    }

    /// Starts forwarding. The list catches up by itself once the backend has started it.
    pub fn start(
        &self,
        spec: PortForwardSpec,
    ) -> impl Future<Output = Result<PortForward, ServiceError>> + use<> {
        let request = self.services.request(Request::StartPortForward(spec));
        async move {
            match request.await? {
                Response::PortForward(forward) => Ok(forward),
                _ => Err(ServiceError::new(
                    ErrorKind::Other,
                    "The backend gave an unexpected answer",
                )),
            }
        }
    }

    pub fn stop(&mut self, id: &str, cx: &mut Context<Self>) {
        // Gone from the list at once; the backend confirms it shortly.
        self.forwards.retain(|forward| forward.id != id);
        cx.notify();
        let request = self
            .services
            .request(Request::StopPortForward { id: id.into() });
        cx.spawn(async move |_, _| {
            if let Err(error) = request.await {
                log::warn!("could not stop forwarding: {error}");
            }
        })
        .detach();
    }
}
