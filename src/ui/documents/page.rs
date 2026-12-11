//! The open document: its header, the editor, and beside it its history and the tickets that link it.

use gpui::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::{Detail, Documents, DocumentsEvent};
use crate::clock::now;
use crate::ui::copy_button::CopyFeedback;
use crate::ui::empty::empty_state;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_tasks::Actor;
use ar_tasks::documents::{DocState, DocVersion};

/// The widest the document's column is, as the design keeps every column of reading.
const COLUMN: f32 = 720.;
/// How wide the pane of history and links is.
const SIDE: f32 = 272.;

/// Who wrote a version, as a person would say it.
fn author(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "You".to_owned(),
        Actor::Bot { id } => id.clone(),
        Actor::Agent { .. } => "Agent".to_owned(),
        Actor::App => "The app".to_owned(),
    }
}

impl Documents {
    /// The title bar's header: where the document is.
    pub fn render_header(&self, cx: &gpui::App) -> AnyElement {
        let theme = cx.theme();
        let open = self.detail.as_ref().map(|detail| (detail.doc.id.key(), detail.doc.title.clone()));
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::FileText, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().flex_none().text_color(theme.muted_foreground).child("Documents"))
            .when_some(open, |bar, (key, title)| {
                bar.child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(key)))
                    .child(
                        div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title)),
                    )
            })
            .into_any_element()
    }

    /// The main area: the open document, or what to do to open one.
    pub fn render_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(detail) = self.detail.clone() else {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(empty_state(
                    IconName::FileText,
                    "No document open",
                    "Pick one in the sidebar, or make one with +.",
                    None,
                    cx,
                ))
                .into_any_element();
        };
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.render_document(&detail, cx))
            .child(self.render_side(&detail, cx))
            .into_any_element()
    }

    fn render_document(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let doc = &detail.doc;
        let archived = doc.state == DocState::Archived;
        let title = match &self.title {
            Some((input, _)) => div()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.cancel_title(window, cx);
                    }
                }))
                .child(Input::new(input).large())
                .into_any_element(),
            None => div()
                .id("document-title")
                .h_9()
                .truncate()
                .text(Text::Xl, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_text()
                .on_click(cx.listener(|this, _, window, cx| this.start_title(window, cx)))
                .child(SharedString::from(doc.title.clone()))
                .into_any_element(),
        };
        let place = doc.folder.map_or_else(|| "Library".to_owned(), |folder| self.folder_path(folder));
        let unsaved = self.unsaved();
        let saved = div()
            .id("document-saved")
            .flex_none()
            .role(gpui::Role::Image)
            .aria_label(if unsaved { "Unsaved changes" } else { "Saved" })
            .tooltip(move |window, cx| {
                Tooltip::new(if unsaved { "Unsaved changes" } else { "Saved" }).build(window, cx)
            })
            .child(icon(IconName::CloudCheck, IconSize::Sm).text_color(if unsaved {
                theme.primary
            } else {
                theme.muted_foreground
            }));
        let (key, state) = (doc.id, doc.state);
        let meta = h_flex()
            .h_7()
            .gap_2()
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .child(SharedString::from(key.key()))
            .child(CopyFeedback::button(
                &self.copy,
                ElementId::from(("document-key-copy", usize::try_from(key.0).unwrap_or_default())),
                key.key(),
                cx,
            ))
            .child(icon(IconName::Folder, IconSize::Sm))
            .child(div().min_w_0().truncate().child(SharedString::from(place)))
            .when(archived, |meta| meta.child(div().flex_none().text_color(theme.warning).child("Archived")))
            .child(div().flex_1())
            .child(saved)
            .child(
                Button::new("document-archive")
                    .ghost()
                    .small()
                    .icon(icon(if archived { IconName::ArchiveRestore } else { IconName::Archive }, IconSize::Sm))
                    .label(if archived { "Restore" } else { "Archive" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if state == DocState::Archived {
                            this.restore(cx);
                        } else {
                            this.archive(cx);
                        }
                    })),
            );
        let past = self.viewing.and_then(|n| detail.versions.iter().find(|version| version.n == n));
        let strip = past.map(|version| {
            h_flex()
                .h_10()
                .mt_2()
                .px_3()
                .gap_2()
                .rounded_md()
                .bg(theme.secondary)
                .text(Text::Sm, cx)
                .child(icon(IconName::RotateCcw, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(format!(
                    "Version {} of {}, by {}, {} ago",
                    version.n,
                    doc.id,
                    author(&version.author),
                    relative_time(now(), version.written),
                ))))
                .child(
                    Button::new("document-back")
                        .ghost()
                        .small()
                        .label("Back to current")
                        .on_click(cx.listener(|this, _, _, cx| this.back_to_current(cx))),
                )
                .when(!archived, |strip| {
                    strip.child(
                        Button::new("document-restore-version")
                            .primary()
                            .small()
                            .label("Restore this version")
                            .on_click(cx.listener(|this, _, _, cx| this.restore_version(cx))),
                    )
                })
        });
        div()
            .id("document-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(COLUMN))
                    .mx_auto()
                    .px_8()
                    .py_8()
                    .gap_1()
                    .child(title)
                    .child(meta)
                    .children(strip)
                    .child(div().pt_4().min_h_64().child(self.editor.clone())),
            )
            .into_any_element()
    }

    fn render_side(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let heading = |label: &'static str| {
            div().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child(label)
        };
        let latest = detail.doc.latest;
        let versions: Vec<AnyElement> =
            detail.versions.iter().rev().map(|version| self.render_version(version, latest, cx)).collect();
        let links: Vec<AnyElement> = detail
            .backlinks
            .iter()
            .map(|link| {
                let id = link.id;
                h_flex()
                    .id(ElementId::from(("document-link", usize::try_from(id.0).unwrap_or_default())))
                    .role(gpui::Role::Link)
                    .aria_label(SharedString::from(format!("{id} {}", link.title)))
                    .min_h_8()
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(DocumentsEvent::OpenTicket(id))))
                    .child(
                        div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(id.to_string())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(link.deleted, |title| title.line_through().text_color(theme.muted_foreground))
                            .child(SharedString::from(link.title.clone())),
                    )
                    .into_any_element()
            })
            .collect();
        v_flex()
            .id("document-side")
            .w(px(SIDE))
            .h_full()
            .flex_none()
            .overflow_y_scroll()
            .px_3()
            .py_4()
            .gap_5()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .text(Text::Sm, cx)
            .child(v_flex().gap_1().child(heading("History")).children(versions))
            .child(v_flex().gap_1().child(heading("Referenced by")).child(if links.is_empty() {
                div().px_2().text_color(theme.muted_foreground).child("No ticket links it").into_any_element()
            } else {
                v_flex().gap_0p5().children(links).into_any_element()
            }))
            .into_any_element()
    }

    fn render_version(&self, version: &DocVersion, latest: u32, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let n = version.n;
        let shown = self.viewing.unwrap_or(latest) == n;
        v_flex()
            .id(ElementId::from(("document-version", n as usize)))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("Version {n}")))
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .when(shown, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| this.view_version(n, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(format!("Version {n}"))))
                    .when(n == latest, |row| {
                        row.child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child("current"))
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(relative_time(now(), version.written))),
                    ),
            )
            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).truncate().child(SharedString::from(
                match &version.note {
                    Some(note) => format!("{} · {note}", author(&version.author)),
                    None => author(&version.author),
                },
            )))
            .into_any_element()
    }
}
