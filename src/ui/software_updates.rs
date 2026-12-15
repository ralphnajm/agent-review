//! Cached updates in the status bar and the dialog that installs them.

use std::time::Duration;

use ar_data::Entity as _;
use gpui::{
    App, AppContext as _, Context, Div, ElementId, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Window,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::notification::{Notification, NotificationType};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::data::{self, Live};
use crate::ui::assets::{agent_icon, app_mark};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::update::{self, Installed, Product, Update};

pub(super) struct SoftwareUpdates {
    offers: Entity<Live<Vec<Update>>>,
    busy: Option<Product>,
}

impl SoftwareUpdates {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let offers = Live::new(&[Update::KIND, ar_data::settings::KIND], update::available, cx);
        cx.observe(&offers, |_, _, cx| cx.notify()).detach();
        Self { offers, busy: None }
    }

    pub fn trigger(view: &Entity<Self>, cx: &App) -> Option<Button> {
        if view.read(cx).offers.read(cx).get().is_empty() {
            return None;
        }
        let view = view.clone();
        let size = px(super::status_bar::HEIGHT);
        Some(
            Button::new("software-updates")
                .ghost()
                .with_size(size)
                .h_full()
                .px_2()
                .child(icon(IconName::Download, IconSize::Sm))
                .accessibility_label("Software updates")
                .tooltip("Software updates")
                .on_click(move |_, window, cx| {
                    let rows = view.read(cx).offers.read(cx).get().clone();
                    if !rows.is_empty() {
                        let dialog_view = cx.new(|cx: &mut Context<UpdateDialog>| {
                            cx.observe(&view, |_, _, cx| cx.notify()).detach();
                            UpdateDialog { updates: view.clone(), rows }
                        });
                        window.open_dialog(cx, move |dialog, _, _| {
                            dialog.title("Updates").centered().w(px(520.)).child(dialog_view.clone())
                        });
                    }
                }),
        )
    }

    fn install(&mut self, offer: Update, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let product = offer.product;
        self.busy = Some(product);
        cx.notify();
        let hub = data::hub(cx);
        let finish = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let result = cx.background_spawn(async move { update::install(&offer, &hub) }).await;
                let restart = matches!(result, Ok(Installed::Restart));
                let _ = cx.update(|window, cx| {
                    if !restart {
                        let _ = finish.update(cx, |view, cx| {
                            view.busy = None;
                            cx.notify();
                        });
                    }
                    let (kind, message) = match result {
                        Ok(Installed::Restart) => (NotificationType::Success, "Agent Hub updated. Restarting…".into()),
                        Ok(Installed::Updated) => (NotificationType::Success, format!("{} updated", product.name())),
                        Ok(Installed::AlreadyCurrent) => {
                            (NotificationType::Success, format!("{} is up to date", product.name()))
                        }
                        Err(err) => (NotificationType::Error, format!("Could not update {}. {err:#}", product.name())),
                    };
                    let message = SharedString::from(message);
                    let notification = Notification::new().with_type(kind).content(move |_, _, cx| {
                        div()
                            .id("software-update-outcome")
                            .role(if matches!(kind, NotificationType::Error) { Role::Alert } else { Role::Status })
                            .aria_label(message.clone())
                            .text(Text::Sm, cx)
                            .child(message.clone())
                            .into_any_element()
                    });
                    window.push_notification(notification, cx);
                });
                if restart {
                    cx.background_executor().timer(Duration::from_millis(1500)).await;
                    let _ = cx.update(|_, cx| cx.quit());
                }
            })
            .detach();
    }
}

struct UpdateDialog {
    updates: Entity<SoftwareUpdates>,
    /// Keep rows in place while this dialog is open, including after an update.
    rows: Vec<Update>,
}

impl Render for UpdateDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let updates = self.updates.read(cx);
        let available = updates.offers.read(cx).get();
        let busy = updates.busy;
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .text(Text::Sm, cx)
            .child(v_flex().children(self.rows.iter().enumerate().map(|(index, offer)| {
                let product = offer.product;
                let mark = product.agent().map_or_else(app_mark, agent_icon).size(IconSize::Md.px());
                let action = offer.automatic.then(|| {
                    let updates = self.updates.clone();
                    let loading = busy == Some(product);
                    let enabled = busy.is_none() && available.contains(offer);
                    let offer = offer.clone();
                    Button::new(("install-update", index))
                        .small()
                        .primary()
                        .w(px(96.))
                        .label("Update")
                        .accessibility_label(format!(
                            "{} {}",
                            if loading { "Updating" } else { "Update" },
                            product.name()
                        ))
                        .loading(loading)
                        .disabled(!enabled && !loading)
                        .on_click(move |_, window, cx| {
                            updates.update(cx, |updates, cx| updates.install(offer.clone(), window, cx));
                        })
                });
                h_flex()
                    .gap_3()
                    .min_h(px(60.))
                    .py_2()
                    .when(index > 0, |row| row.border_t_1().border_color(theme.border))
                    .child(mark)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(label(("update-product", index), product.name()).font_weight(FontWeight::MEDIUM))
                            .child(
                                label(("update-version", index), format!("{} → {}", offer.installed, offer.latest))
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground),
                            ),
                    )
                    .when(!offer.automatic, |row| {
                        row.child(
                            label(("manual-update", index), "Update it the way you installed it")
                                .text_color(theme.muted_foreground),
                        )
                    })
                    .children(action)
            })))
            .when(self.rows.iter().any(|offer| offer.product.agent().is_some()), |dialog| {
                dialog.child(
                    label("running-sessions-note", "Running agent sessions use the old version until they restart.")
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground),
                )
            })
    }
}

fn label(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    div().id(id).role(Role::Label).aria_value(text.clone()).child(text)
}
