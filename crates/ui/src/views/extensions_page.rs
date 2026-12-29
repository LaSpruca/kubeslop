//! The extensions installed, and those the stores offer: suggested where the clusters look as
//! if they want one, installed from here on the desktop, and as a snippet of Helm values for a
//! server, which installs only what its values list.

use editor::Editor;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, Styled, Task, Window, div, prelude::*, px,
};
use services_api::{
    ErrorKind, Request, Response, ServiceError, Tone,
    store::{Detect, Installed, Listing},
};

use crate::{
    components::{Button, ScrollbarState, banner, empty, scrollbar, section_title, tag},
    copy_menu::CopyMenu as _,
    overlays, shell,
    stores::AppState,
    theme,
    workspace::pane::Item,
};

pub const KEY: &str = "extensions";

pub struct ExtensionsPage {
    listings: Option<Result<Vec<Listing>, ServiceError>>,
    search: Entity<Editor>,
    /// The id being installed or uninstalled.
    busy: Option<String>,
    /// What to add to the Helm values, for the extension it is for.
    snippet: Option<(String, Entity<Editor>)>,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    scrollbar: ScrollbarState,
    _task: Option<Task<()>>,
}

impl ExtensionsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        cx.observe(&state.extensions, |_, _, cx| cx.notify())
            .detach();
        cx.observe(&state.capabilities, |_, _, cx| cx.notify())
            .detach();
        cx.observe(&state.contexts, |_, _, cx| cx.notify()).detach();
        let search = editor::text_field("Search extensions", window, cx);
        cx.observe(&search, |_, _, cx| cx.notify()).detach();
        let mut page = Self {
            listings: None,
            search,
            busy: None,
            snippet: None,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            _task: None,
        };
        page.refresh(cx);
        page
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let request = AppState::get(cx).services.request(Request::ExtensionStore);
        self._task = Some(cx.spawn(async move |this, cx| {
            let listings = request.await.and_then(|response| match response {
                Response::Listings(listings) => Ok(listings),
                _ => Err(ServiceError::new(
                    ErrorKind::Other,
                    "The backend gave an unexpected answer",
                )),
            });
            this.update(cx, |this, cx| {
                this.listings = Some(listings);
                cx.notify();
            })
            .ok();
        }));
    }

    #[doc(hidden)]
    pub fn listings(&self) -> &[Listing] {
        match &self.listings {
            Some(Ok(listings)) => listings,
            _ => &[],
        }
    }

    #[doc(hidden)]
    pub fn snippet(&self, cx: &App) -> Option<String> {
        self.snippet
            .as_ref()
            .map(|(_, editor)| editor.read(cx).text())
    }

    /// Installs the newest version, asking first when it is privileged.
    #[doc(hidden)]
    pub fn install(&mut self, listing: &Listing, window: &mut Window, cx: &mut Context<Self>) {
        let Some(version) = listing.entry.latest() else {
            return;
        };
        let request = Request::InstallExtension {
            store: listing.store.clone(),
            id: listing.entry.id.clone(),
            version: version.version.clone(),
        };
        let name = listing.entry.name.clone();
        let installs = AppState::get(cx).capabilities.read(cx).install_extensions;
        if listing.privileged() && installs {
            let this = cx.entity();
            let rules = permission_lines(listing).join("\n");
            overlays::confirm(
                format!("Install {name}?"),
                format!(
                    "{name} is privileged: it could do more than it shows. It may:\n{rules}\n\nIt acts only as far as you may yourself."
                ),
                "Install",
                window,
                cx,
                move |window, cx| {
                    let (request, name) = (request.clone(), name.clone());
                    this.update(cx, |this, cx| this.send(request, name, window, cx));
                },
            );
            return;
        }
        self.send(request, name, window, cx);
    }

    fn send(
        &mut self,
        request: Request,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = match &request {
            Request::InstallExtension { id, .. } | Request::UninstallExtension { id } => id.clone(),
            _ => return,
        };
        let installing = matches!(request, Request::InstallExtension { .. });
        let state = AppState::get(cx).clone();
        let answer = state.services.request(request);
        self.busy = Some(id.clone());
        let handle = window.window_handle();
        self._task = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let (tone, title, body) = match &answer {
                Ok(Response::Installed(Installed::Loaded)) => {
                    (Tone::Good, format!("{name} is installed"), String::new())
                }
                Ok(Response::Done) => (Tone::Good, format!("{name} is uninstalled"), String::new()),
                Ok(_) => (Tone::Neutral, String::new(), String::new()),
                Err(error) => (
                    Tone::Error,
                    match installing {
                        true => format!("{name} couldn't be installed"),
                        false => format!("{name} couldn't be uninstalled"),
                    },
                    error.message.clone(),
                ),
            };
            if !title.is_empty() {
                state.notifications.update(cx, |notifications, cx| {
                    notifications.push(tone, title, body, cx)
                });
            }
            let snippet = match answer {
                Ok(Response::Installed(Installed::AddToValues(snippet))) => Some(snippet),
                _ => None,
            };
            handle
                .update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.busy = None;
                        if let Some(snippet) = snippet {
                            let editor = cx.new(|cx| {
                                let mut editor = Editor::yaml(&snippet, window, cx);
                                editor.set_read_only(true, cx);
                                editor
                            });
                            this.snippet = Some((id.clone(), editor));
                        }
                        this.refresh(cx);
                    })
                })
                .ok();
        }));
        cx.notify();
    }

    fn uninstall(&mut self, listing: &Listing, window: &mut Window, cx: &mut Context<Self>) {
        let request = Request::UninstallExtension {
            id: listing.entry.id.clone(),
        };
        self.send(request, listing.entry.name.clone(), window, cx);
    }

    fn card(&self, listing: &Listing, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let entry = &listing.entry;
        let latest = entry.latest();
        let installs = AppState::get(cx).capabilities.read(cx).install_extensions;
        let busy = self.busy.as_deref() == Some(&entry.id);
        let outdated = matches!((&listing.installed, latest), (Some(installed), Some(latest)) if *installed != latest.version);
        let mut buttons = Vec::new();
        let label = match (&listing.installed, outdated, installs) {
            (None, _, true) => Some("Install"),
            (None, _, false) => Some("Add to values"),
            (Some(_), true, true) => Some("Update"),
            (Some(_), true, false) => Some("Update in values"),
            (Some(_), false, _) => None,
        };
        if let Some(label) = label {
            let listing = listing.clone();
            buttons.push(
                Button::new(("install", index), label)
                    .primary()
                    .busy(busy)
                    .disabled(self.busy.is_some() || latest.is_none())
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.install(&listing, window, cx)),
                    ),
            );
        }
        if listing.installed.is_some() && installs {
            let listing = listing.clone();
            buttons.push(
                Button::new(("uninstall", index), "Uninstall")
                    .danger()
                    .disabled(self.busy.is_some())
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.uninstall(&listing, window, cx)
                        }),
                    ),
            );
        }
        let version = match (&listing.installed, latest) {
            (Some(installed), Some(latest)) if *installed != latest.version => {
                format!("{installed} installed, {} available", latest.version)
            }
            (Some(installed), _) => format!("{installed} installed"),
            (None, Some(latest)) => latest.version.clone(),
            (None, None) => "no versions".into(),
        };
        let snippet = self
            .snippet
            .as_ref()
            .filter(|(id, _)| *id == entry.id)
            .map(|(_, editor)| editor.clone());
        div()
            .debug_selector({
                let id = entry.id.clone();
                move || format!("extension {id}")
            })
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(theme::border())
            .rounded_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(entry.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::muted())
                            .child(version),
                    )
                    .when(listing.privileged(), |this| {
                        this.child(tag("privileged").text_color(theme::warning()))
                    })
                    .when(listing.signed(), |this| this.child(tag("signed")))
                    .child(div().flex_1())
                    .child(div().flex().gap_2().children(buttons)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::muted())
                    .copy_menu(SharedString::from(entry.id.clone()))
                    .child(match listing.is_built_in() {
                        true => format!("{} · comes with kubeslop", entry.id),
                        false => format!(
                            "{} · by {} · from {}",
                            entry.id, entry.owner, listing.store
                        ),
                    }),
            )
            .when(
                !entry.description.is_empty() && !listing.is_built_in(),
                |this| this.child(div().text_size(px(13.)).child(entry.description.clone())),
            )
            .when(!listing.is_built_in(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .text_size(px(12.))
                        .text_color(theme::muted())
                        .children(permission_lines(listing)),
                )
            })
            .when(!entry.keywords.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .children(entry.keywords.iter().map(|keyword| tag(keyword.clone()))),
                )
            })
            .children(snippet.map(|editor| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_size(px(12.)).child(
                        "This server installs only what its Helm values list. Add this to them; it is picked up without a restart.",
                    ))
                    .child(
                        div()
                            .h(px(110.))
                            .border_1()
                            .border_color(theme::border())
                            .rounded_md()
                            .overflow_hidden()
                            .child(editor),
                    )
            }))
            .into_any_element()
    }
}

/// What a listing's newest version may do, a line to a rule.
fn permission_lines(listing: &Listing) -> Vec<String> {
    let Some(latest) = listing.entry.latest() else {
        return Vec::new();
    };
    let permissions = &latest.manifest.permissions;
    let mut lines: Vec<String> = permissions
        .kubernetes
        .iter()
        .map(|rule| {
            let groups: Vec<_> = rule
                .api_groups
                .iter()
                .map(|group| match group.as_str() {
                    "" => "core",
                    "*" => "any group",
                    group => group,
                })
                .collect();
            format!(
                "• {} {} in {}",
                rule.verbs.join(", "),
                rule.resources.join(", "),
                groups.join(", ")
            )
        })
        .collect();
    if permissions.secrets {
        lines.push("• Secrets, as the rules allow".into());
    }
    if lines.is_empty() {
        lines.push("• Nothing in the cluster".into());
    }
    if !permissions.http.is_empty() {
        lines.push(format!("• Reach {}", permissions.http.join(", ")));
    }
    for credentials in &permissions.credentials {
        let whose = match credentials.as_str() {
            services_api::GOOGLE => "Google Cloud, as you are signed in to it",
            other => other,
        };
        lines.push(format!("• Sign requests to {whose}"));
    }
    if permissions.authenticate {
        lines.push("• Decide who is signed in to a kubeslop server, and so whom it acts as".into());
    }
    lines
}

/// Whether the clusters look as if they want it.
fn suggested(listing: &Listing, kinds: &[services_api::Kind]) -> bool {
    listing.entry.detect.iter().any(|detect| match detect {
        Detect::Kind(kind) => kinds.iter().any(|served| kind.matches(&served.id)),
    })
}

fn matches_search(listing: &Listing, search: &str) -> bool {
    let entry = &listing.entry;
    search.split_whitespace().all(|word| {
        let word = word.to_lowercase();
        [&entry.name, &entry.id, &entry.description, &entry.owner]
            .iter()
            .any(|text| text.to_lowercase().contains(&word))
            || entry
                .keywords
                .iter()
                .any(|keyword| keyword.to_lowercase().contains(&word))
    })
}

impl Focusable for ExtensionsPage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ExtensionsPage {
    fn is_list(&self) -> bool {
        true
    }

    fn title(&self, _: &App) -> SharedString {
        "Extensions".into()
    }

    fn key(&self, _: &App) -> String {
        KEY.into()
    }
}

impl Render for ExtensionsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let installed = AppState::get(cx).extensions.read(cx).list().to_vec();
        let search = self.search.read(cx).text();
        let kinds = shell::kinds(cx);
        let mut sections: Vec<AnyElement> = Vec::new();
        sections.push(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(section_title("LOADED"))
                .children(match installed.is_empty() {
                    true => vec![
                        div()
                            .text_color(theme::muted())
                            .child("No extensions are loaded.")
                            .into_any_element(),
                    ],
                    false => installed
                        .iter()
                        .map(|info| {
                            div()
                                .flex()
                                .gap_2()
                                .child(info.name.clone())
                                .child(
                                    div()
                                        .text_color(theme::muted())
                                        .child(format!("{} {}", info.id, info.version)),
                                )
                                .into_any_element()
                        })
                        .collect(),
                })
                .into_any_element(),
        );
        let mut index = 0;
        match &self.listings {
            None => sections.push(empty("Reading the stores…").into_any_element()),
            Some(Err(error)) => sections.push(
                banner(
                    Tone::Error,
                    format!("The stores can't be read: {}", error.message),
                )
                .into_any_element(),
            ),
            Some(Ok(listings)) => {
                let (built_in, listings): (Vec<_>, Vec<_>) = listings
                    .iter()
                    .filter(|listing| matches_search(listing, &search))
                    .cloned()
                    .partition(Listing::is_built_in);
                if !built_in.is_empty() {
                    let mut cards = Vec::new();
                    for listing in &built_in {
                        cards.push(self.card(listing, index, cx));
                        index += 1;
                    }
                    sections.push(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(section_title("BUILT IN"))
                            .children(cards)
                            .into_any_element(),
                    );
                }
                let (suggestions, rest): (Vec<_>, Vec<_>) = listings
                    .into_iter()
                    .partition(|listing| listing.installed.is_none() && suggested(listing, &kinds));
                if !suggestions.is_empty() {
                    let mut cards = Vec::new();
                    for listing in &suggestions {
                        cards.push(self.card(listing, index, cx));
                        index += 1;
                    }
                    sections.push(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(section_title("SUGGESTED FOR YOUR CLUSTERS"))
                            .children(cards)
                            .into_any_element(),
                    );
                }
                let mut cards = Vec::new();
                for listing in &rest {
                    cards.push(self.card(listing, index, cx));
                    index += 1;
                }
                sections.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section_title("IN THE STORES"))
                        .when(cards.is_empty(), |this| {
                            this.child(div().text_color(theme::muted()).child("Nothing matches."))
                        })
                        .children(cards)
                        .into_any_element(),
                );
            }
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Extensions"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .max_w(px(360.))
                            .px_2()
                            .py_1()
                            .border_1()
                            .border_color(theme::border())
                            .rounded_md()
                            .child(self.search.clone()),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("extensions-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .p_4()
                            .flex()
                            .flex_col()
                            .gap_6()
                            .children(sections),
                    )
                    .child(scrollbar(
                        &self.scroll,
                        &self.scrollbar,
                        gpui::Axis::Vertical,
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use services_api::{
        KindId, KindMatch, Manifest,
        store::{IndexEntry, IndexVersion},
    };

    use super::*;

    fn listing() -> Listing {
        Listing {
            store: "kubeslop".into(),
            entry: IndexEntry {
                id: "nz.laspruca.kubeslop.argocd".into(),
                name: "Argo CD".into(),
                owner: "LaSpruca".into(),
                description: "Sync Applications".into(),
                homepage: String::new(),
                keywords: vec!["gitops".into()],
                detect: vec![Detect::Kind(KindMatch::new("argoproj.io", "applications"))],
                public_key: None,
                versions: vec![IndexVersion {
                    version: "0.1.0".into(),
                    package: String::new(),
                    signature: None,
                    manifest: Manifest::default(),
                }],
            },
            installed: None,
        }
    }

    #[test]
    fn extensions_are_suggested_by_the_kinds_clusters_serve() {
        let kind = |group: &str, plural: &str| services_api::Kind {
            id: KindId::new(group, "v1alpha1", plural),
            name: "Thing".into(),
            namespaced: true,
            custom: true,
        };
        assert!(suggested(
            &listing(),
            &[kind("argoproj.io", "applications")]
        ));
        assert!(!suggested(&listing(), &[kind("apps", "deployments")]));
    }

    #[test]
    fn searching_looks_at_names_and_keywords() {
        assert!(matches_search(&listing(), "argo"));
        assert!(matches_search(&listing(), "GitOps"));
        assert!(matches_search(&listing(), ""));
        assert!(!matches_search(&listing(), "helm"));
    }
}
