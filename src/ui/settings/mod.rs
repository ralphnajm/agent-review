//! The app's settings: the page that changes them, and what changing them
//! does at once (the theme, text size, shortcuts and so on). The settings
//! themselves, what each is and where it's kept, are in
//! [`ar_store::settings::schema`].

mod controls;
pub(crate) use controls::keys_element;
mod page;
mod sections;
mod usage;

use gpui::{App, AppContext as _, Entity, EventEmitter, Global};

pub use ar_store::settings::store::Change;
use ar_store::settings::store::{self, Store};
use ar_store::settings::{Density, Settings};
pub use page::{PageEvent, SettingsPage};

use crate::ui::theme;

/// Whether opening a review shows its first file (the Tasks and reviews setting).
pub fn open_reviews_on_first_file() -> bool {
    store().read(|settings| settings.reviews.open_first_file)
}

/// The app's settings store.
pub fn store() -> &'static Store {
    store::global()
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
pub struct Changes;

impl EventEmitter<Change> for Changes {}

struct GlobalChanges(Entity<Changes>);

impl Global for GlobalChanges {}

/// What views subscribe to for the settings' changes.
pub fn changes(cx: &App) -> Option<Entity<Changes>> {
    cx.try_global::<GlobalChanges>().map(|changes| changes.0.clone())
}

/// Starts following the settings: each change takes effect, then the app's views hear of it.
pub fn init(cx: &mut App) {
    cx.set_global(store().read(|settings| Prefs::from(settings)));
    let changes = cx.new(|_| Changes);
    cx.set_global(GlobalChanges(changes.clone()));
    let (sender, receiver) = async_channel::unbounded::<Change>();
    // The store may change on any thread; the changes are applied on the UI's.
    store().subscribe(move |change| {
        let _ = sender.try_send(change.clone());
    });
    cx.spawn(async move |cx| {
        while let Ok(change) = receiver.recv().await {
            cx.update(|cx| {
                apply(&change, cx);
                changes.update(cx, |_, cx| cx.emit(change));
            });
        }
    })
    .detach();
}

/// Makes `change` take effect.
fn apply(change: &Change, cx: &mut App) {
    let Change::Setting(id) = change else { return };
    if id.starts_with("appearance.") {
        cx.set_global(store().read(|settings| Prefs::from(settings)));
        if id == "appearance.theme" || id == "appearance.text_scale" {
            theme::apply(cx);
        }
        cx.refresh_windows();
    } else if id.starts_with("shortcuts.") {
        crate::ui::apply_key_bindings(cx);
    }
}
