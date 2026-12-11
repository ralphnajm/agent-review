//! The open document: its header, the editor, and beside it its history and the tickets that link it.

use gpui::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use super::pane::{Detail, author};
use super::{Documents, DocumentsEvent};
use crate::clock::now;
use crate::ui::empty::empty_state;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_tasks::documents::DocVersion;

/// How wide the pane of history and links is.
const SIDE: f32 = 272.;

impl Documents {
    /// The title bar's header: where the document is.
    pub fn render_header(&self, cx: &gpui::App) -> AnyElement {
        let theme = cx.theme();
        let open = self
            .pane
            .read(cx)
            .detail
            .as_ref()
            .map(|detail| (detail.doc.id.key(), detail.doc.title.clone(), detail.doc.remote.clone()));
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::FileText, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().flex_none().text_color(theme.muted_foreground).child("Documents"))
            .when_some(open, |bar, (key, title, remote)| {
                bar.child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(match remote {
                        Some(remote) => {
                            crate::ui::host_mark::host_chip("document-host".into(), &remote, &key).into_any_element()
                        }
                        None => div()
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(key))
                            .into_any_element(),
                    })
                    .child(
                        div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title)),
                    )
            })
            .into_any_element()
    }

    /// The main area: the open document, or what to do to open one.
    pub fn render_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(detail) = self.pane.read(cx).detail.clone() else {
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
            .child(self.pane.clone())
            .child(self.render_side(&detail, cx))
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
        let shown = self.pane.read(cx).viewing.unwrap_or(latest) == n;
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
            .on_click(cx.listener(move |this, _, _, cx| this.pane.update(cx, |pane, cx| pane.view_version(n, cx))))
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
