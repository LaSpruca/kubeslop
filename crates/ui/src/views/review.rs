//! What the YAML and data editors share: sending an edit to the cluster, and showing what the
//! cluster says it would change before it does.

use std::{rc::Rc, sync::Arc};

use gpui::{
    AnyElement, IntoElement, ParentElement, SharedString, Styled, UniformListScrollHandle, div,
    prelude::*, px, uniform_list,
};
use services_api::{
    ErrorKind, ObjectDetail, ObjectRef, Request, Response, ServiceError, ServicesHandle,
};
use similar::{ChangeTag, TextDiff};

use crate::{
    components::{OneWayScroll as _, ScrollbarState, scrollbar},
    theme,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Same,
    Added,
    Removed,
    /// Unchanged lines left out between two changes.
    Gap,
    /// Names what the lines below belong to, such as a key of a ConfigMap.
    Heading,
}

pub struct DiffLine {
    pub kind: LineKind,
    pub old: Option<usize>,
    pub new: Option<usize>,
    pub text: SharedString,
}

impl DiffLine {
    pub fn heading(text: impl Into<SharedString>) -> Self {
        Self {
            kind: LineKind::Heading,
            old: None,
            new: None,
            text: text.into(),
        }
    }
}

/// Changed lines with three lines of context around them.
pub fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(old, new);
    let mut lines = Vec::new();
    for (index, group) in diff.grouped_ops(3).iter().enumerate() {
        if index > 0 {
            lines.push(DiffLine {
                kind: LineKind::Gap,
                old: None,
                new: None,
                text: "…".into(),
            });
        }
        for change in group
            .iter()
            .flat_map(|operation| diff.iter_changes(operation))
        {
            lines.push(DiffLine {
                kind: match change.tag() {
                    ChangeTag::Equal => LineKind::Same,
                    ChangeTag::Insert => LineKind::Added,
                    ChangeTag::Delete => LineKind::Removed,
                },
                old: change.old_index().map(|index| index + 1),
                new: change.new_index().map(|index| index + 1),
                text: change.value().trim_end_matches('\n').to_string().into(),
            });
        }
    }
    lines
}

/// Lines added and removed.
pub fn counts(diff: &[DiffLine]) -> (usize, usize) {
    let count = |kind| diff.iter().filter(|line| line.kind == kind).count();
    (count(LineKind::Added), count(LineKind::Removed))
}

pub fn summary(diff: &[DiffLine]) -> String {
    match counts(diff) {
        (0, 0) => "The cluster accepts this, but it changes nothing.".to_string(),
        (added, removed) => {
            format!("The cluster accepts this change: {added} added, {removed} removed.")
        }
    }
}

pub fn render_diff(
    diff: Rc<Vec<DiffLine>>,
    scroll: &UniformListScrollHandle,
    bar: &ScrollbarState,
) -> AnyElement {
    let count = diff.len();
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .font_family(theme::MONO)
        .text_size(px(12.))
        .child(
            uniform_list("diff", count, move |range, _, _| {
                diff.get(range)
                    .unwrap_or_default()
                    .iter()
                    .map(|line| {
                        let number = |number: Option<usize>| {
                            div()
                                .flex_none()
                                .w(px(40.))
                                .pr_2()
                                .text_right()
                                .text_color(theme::faint())
                                .children(number.map(|number| number.to_string()))
                        };
                        let row = div().h(px(19.)).flex().items_center().whitespace_nowrap();
                        if line.kind == LineKind::Heading {
                            return row
                                .px_2()
                                .bg(theme::panel())
                                .border_t_1()
                                .border_color(theme::border())
                                .text_color(theme::text())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(line.text.clone());
                        }
                        let (sign, color) = match line.kind {
                            LineKind::Added => ("+", Some(theme::good())),
                            LineKind::Removed => ("−", Some(theme::error())),
                            _ => (" ", None),
                        };
                        row.when(line.kind == LineKind::Gap, |this| {
                            this.bg(theme::panel()).text_color(theme::faint())
                        })
                        .when_some(color, |this, color| this.bg(color.opacity(0.12)))
                        .child(number(line.old))
                        .child(number(line.new))
                        .child(
                            div()
                                .flex_none()
                                .w(px(18.))
                                .text_color(color.unwrap_or_else(theme::faint))
                                .child(sign),
                        )
                        .child(line.text.clone())
                    })
                    .collect::<Vec<_>>()
            })
            .track_scroll(scroll)
            .one_way_scroll()
            .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
            .size_full(),
        )
        .child(scrollbar(
            &scroll.0.borrow().base_handle,
            bar,
            gpui::Axis::Vertical,
        ))
        .into_any_element()
}

/// Sends `manifest`, checking only when `dry_run` is set. A conflict that only comes from the
/// object's status moving on is retried, since that happens all the time on a busy object;
/// otherwise the object as it is now comes back with the error, so the edit can be compared with
/// it. `base` is the manifest the edit started from.
pub async fn apply(
    services: ServicesHandle,
    object: ObjectRef,
    manifest: String,
    base: String,
    mut resource_version: String,
    dry_run: bool,
) -> (Result<Response, ServiceError>, Option<Arc<ObjectDetail>>) {
    let mut retries = 3;
    loop {
        let result = services
            .request(Request::Apply {
                object: object.clone(),
                manifest: manifest.clone(),
                resource_version: resource_version.clone(),
                dry_run,
            })
            .await;
        if !matches!(&result, Err(error) if error.kind == ErrorKind::Conflict) {
            return (result, None);
        }
        match services
            .request(Request::GetObject {
                object: object.clone(),
            })
            .await
        {
            Ok(Response::Object(detail)) if detail.manifest == base && retries > 0 => {
                retries -= 1;
                resource_version = detail.resource_version;
            }
            Ok(Response::Object(detail)) => return (result, Some(Arc::from(detail))),
            Ok(_) => return (result, None),
            Err(error) => return (Err(error), None),
        }
    }
}
