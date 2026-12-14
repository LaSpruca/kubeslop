use gpui::*;
use services_api::ObjectRef;
use crate::workspace::pane::Item;
pub struct ObjectView { object: ObjectRef, focus: FocusHandle }
pub fn key(object: &ObjectRef) -> String { format!("object:{}/{}/{}/{}", object.context, object.kind, object.namespace, object.name) }
impl ObjectView { pub fn new(object: ObjectRef, _: &mut Window, cx: &mut Context<Self>) -> Self { Self { object, focus: cx.focus_handle() } } }
impl Focusable for ObjectView { fn focus_handle(&self, _: &App) -> FocusHandle { self.focus.clone() } }
impl Item for ObjectView { fn title(&self, _: &App) -> SharedString { self.object.name.to_string().into() } fn key(&self, _: &App) -> String { key(&self.object) } }
impl Render for ObjectView { fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement { div().track_focus(&self.focus).child("object") } }
