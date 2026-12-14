use gpui::{Context, SharedString};
use services_api::{Connection, Tone};

use crate::time::now;

const LIMIT: usize = 200;

pub struct Notification {
    pub tone: Tone,
    pub title: SharedString,
    pub body: SharedString,
    pub time: i64,
    pub unread: bool,
}

/// Newest first.
#[derive(Default)]
pub struct NotificationStore {
    items: Vec<Notification>,
}

impl NotificationStore {
    pub fn items(&self) -> &[Notification] {
        &self.items
    }

    pub fn unread(&self) -> usize {
        self.items.iter().filter(|item| item.unread).count()
    }

    pub fn push(
        &mut self,
        tone: Tone,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let item = Notification {
            tone,
            title: title.into(),
            body: body.into(),
            time: now(),
            unread: true,
        };
        self.items.insert(0, item);
        self.items.truncate(LIMIT);
        cx.notify();
    }

    pub fn mark_read(&mut self, cx: &mut Context<Self>) {
        for item in &mut self.items {
            item.unread = false;
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.items.clear();
        cx.notify();
    }

    /// Reports trouble and recovery. A first connection that simply works isn't news.
    pub fn connection_changed(
        &mut self,
        label: &str,
        previous: &Connection,
        current: &Connection,
        cx: &mut Context<Self>,
    ) {
        match (previous, current) {
            (Connection::Error(before), Connection::Error(after)) if before == after => {}
            (_, Connection::Error(message)) => {
                let title = match previous {
                    Connection::Connected { .. } => format!("Lost connection to {label}"),
                    _ => format!("Can't connect to {label}"),
                };
                self.push(Tone::Error, title, message.clone(), cx);
            }
            (Connection::Error(_), Connection::Connected { version, .. }) => {
                self.push(
                    Tone::Good,
                    format!("Connected to {label}"),
                    version.clone(),
                    cx,
                );
            }
            _ => {}
        }
    }
}
