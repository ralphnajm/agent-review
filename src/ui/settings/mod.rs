//! The app's settings: the page that changes them, and what changing them
//! does at once (the theme, text size, shortcuts and so on). The settings
//! themselves, what each is and where it's kept, are in
//! [`ar_data::settings::schema`].

mod controls;
mod integrations;
pub(crate) use controls::keys_element;
mod page;
mod sections;
mod usage;

use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Global, Subscription};

use ar_data::settings::store::{self, Store};
pub use ar_store::settings::store::Change;
use ar_store::settings::{Density, Settings};
pub(crate) use page::size_label;
pub use page::{PageEvent, SettingsPage};

use crate::ui::theme;

/// The app's settings store.
pub fn store() -> &'static Store {
    crate::data::settings()
}

/// What the interface reads from the settings as it draws, kept at hand.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prefs {
    /// The text size, as a factor of the theme's.
    pub text_scale: f32,
    pub density: Density,
    pub animations: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self::from(&Settings::default())
    }
}

impl From<&Settings> for Prefs {
    fn from(settings: &Settings) -> Self {
        let appearance = &settings.appearance;
        #[allow(clippy::cast_precision_loss)]
        let text_scale = appearance.text_scale as f32 / 100.;
        Self { text_scale: text_scale.max(1.), density: appearance.density, animations: appearance.animations }
    }
}

impl Prefs {
    pub fn compact(self) -> bool {
        self.density == Density::Compact
    }
}

impl Global for Prefs {}

/// The settings as the interface reads them now.
pub fn prefs(cx: &App) -> Prefs {
    cx.try_global::<Prefs>().copied().unwrap_or_default()
}

/// Tells the app's views that the settings changed.
pub struct Changes {
    snapshot: Settings,
    _query: Entity<crate::data::Live<Settings>>,
    _watch: Subscription,
}

impl EventEmitter<Change> for Changes {}

struct GlobalChanges(Entity<Changes>);

impl Global for GlobalChanges {}

/// What views subscribe to for the settings' changes.
pub fn changes(cx: &App) -> Option<Entity<Changes>> {
    cx.try_global::<GlobalChanges>().map(|changes| changes.0.clone())
}

/// Starts following the settings: each change takes effect, then the app's views hear of it.
pub fn init(cx: &mut App) {
    let query = crate::data::Live::new(&[ar_data::settings::KIND], ar_data::settings::read, cx);
    let snapshot = query.read(cx).get().clone();
    cx.set_global(Prefs::from(&snapshot));
    let changes = cx.new(|cx: &mut Context<Changes>| {
        let watch = cx.observe(&query, |this, live, cx| this.changed(&live, cx));
        Changes { snapshot, _query: query, _watch: watch }
    });
    cx.set_global(GlobalChanges(changes));
}

impl Changes {
    fn changed(&mut self, live: &Entity<crate::data::Live<Settings>>, cx: &mut Context<Self>) {
        let latest = live.read(cx).get().clone();
        let mut changes = store::changes(&self.snapshot, &latest);
        // The agents turned on aren't a setting of the page's own, but the workspace follows them.
        if latest.agents != self.snapshot.agents {
            changes.push(Change::State);
        }
        let prefs = Prefs::from(&latest);
        if prefs != Prefs::from(&self.snapshot)
            || latest.appearance.theme != self.snapshot.appearance.theme
            || latest.theme != self.snapshot.theme
        {
            cx.set_global(prefs);
            if latest.appearance.theme != self.snapshot.appearance.theme
                || latest.appearance.text_scale != self.snapshot.appearance.text_scale
                || latest.theme != self.snapshot.theme
            {
                theme::apply(cx);
            }
            cx.refresh_windows();
        }
        if latest.shortcuts != self.snapshot.shortcuts {
            crate::ui::apply_key_bindings(cx);
        }
        self.snapshot = latest;
        for change in changes {
            cx.emit(change);
        }
    }
}
