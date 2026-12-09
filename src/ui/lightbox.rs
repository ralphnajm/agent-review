//! One window-level preview for local images and images held in memory.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    App, AppContext as _, ClipboardItem, Context, FocusHandle, Image, ImageFormat, InteractiveElement as _,
    IntoElement, MouseButton, ObjectFit, ParentElement as _, Pixels, Point, Render, RenderImage, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, SvgRenderer, Task, Window, deferred, div, img,
    point, prelude::FluentBuilder as _, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Disableable as _, h_flex};

use super::icons::{IconName, icon};
use super::sizes::{IconSize, SizeExt as _, Text};

const MARGIN: Pixels = px(48.);
const TOOLBAR: Pixels = px(48.);

#[derive(Clone)]
enum Source {
    File(PathBuf),
    Memory(Arc<Image>),
    /// A version of a file in a repository, by its blob id: from the git
    /// connector's cache, which it's read into when it isn't there yet.
    Blob {
        root: Arc<Path>,
        blob: Arc<str>,
        path: PathBuf,
    },
}

/// A preview's name and source. Only on-disk files have system actions.
#[derive(Clone)]
pub(super) struct Picture {
    name: SharedString,
    source: Source,
}

impl Picture {
    pub fn file(path: &Path) -> Self {
        Self { name: name(path), source: Source::File(path.to_path_buf()) }
    }

    pub fn named(mut self, name: String) -> Self {
        self.name = name.into();
        self
    }

    pub fn blob(root: Arc<Path>, blob: Arc<str>, path: PathBuf) -> Self {
        Self { name: name(&path), source: Source::Blob { root, blob, path } }
    }

    pub fn memory(name: SharedString, image: Arc<Image>) -> Self {
        Self { name, source: Source::Memory(image) }
    }

    fn path(&self) -> Option<&Path> {
        match &self.source {
            Source::File(path) => Some(path),
            _ => None,
        }
    }

    fn load(self, svg: SvgRenderer) -> Option<Loaded> {
        let image = match self.source {
            Source::Memory(image) => image,
            Source::File(path) => encoded(&path, std::fs::read(&path).ok()?)?,
            Source::Blob { root, blob, path } => {
                let image = encoded(&path, cached_blob(&root, &blob)?)?;
                return Self::memory(self.name, image).load(svg);
            }
        };
        let render = image.to_image_data(svg).ok()?;
        Some(Loaded { image, render })
    }
}

/// How long a preview waits for the git connector to read a file version.
const BLOB_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// File version `blob` of the repository at `root`, from the git connector's
/// cache: asked of the connector and waited for (off the UI thread) when it
/// isn't there yet.
fn cached_blob(root: &Path, blob: &str) -> Option<Vec<u8>> {
    use ar_store::git_content::{self, Content, GitContentAction};
    let cache = git_content::cache_dir();
    if let Some(bytes) = git_content::blob(&cache, blob) {
        return Some(bytes);
    }
    let content = Content::Blob { blob: blob.to_owned() };
    let hub = crate::data::database();
    let ask = GitContentAction::Ask { root: root.to_path_buf(), content: content.clone() };
    hub.apply(&ar_data::Actor::App, &ask).ok()?;
    let until = std::time::Instant::now() + BLOB_WAIT;
    while std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if let Some(bytes) = git_content::blob(&cache, blob) {
            return Some(bytes);
        }
        let request = hub.read(|read| git_content::request(read, &content)).ok().flatten();
        if request.is_none_or(|request| request.failed.is_some()) {
            return git_content::blob(&cache, blob);
        }
    }
    None
}

fn encoded(path: &Path, bytes: Vec<u8>) -> Option<Arc<Image>> {
    let format = ImageFormat::from_mime_type(ar_tasks::files::media_type(&path.to_string_lossy()))?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

fn name(path: &Path) -> SharedString {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned().into()
}

/// Find the selected file in a set. An image outside the set opens on its own.
pub(super) fn open_file(path: &Path, gallery: &[Picture], window: &mut Window, cx: &mut App) {
    if let Some(index) = gallery.iter().position(|picture| picture.path() == Some(path)) {
        open(gallery.to_vec(), index, window, cx);
    } else {
        open(vec![Picture::file(path)], 0, window, cx);
    }
}

/// Preserve the system's normal open behavior for non-image attachments.
pub(super) fn open_attachment(path: &Path, gallery: &[Picture], window: &mut Window, cx: &mut App) {
    if super::attachments::is_image(path) {
        open_file(path, gallery, window, cx);
    } else {
        cx.open_with_system(path);
    }
}

pub(super) fn open(pictures: Vec<Picture>, index: usize, window: &mut Window, cx: &mut App) {
    let Some(state) = Gallery::new(pictures, index) else { return };
    let Some(workspace) = super::hover_card::workspace(cx) else { return };
    let preview = workspace.read(cx).lightbox.clone();
    super::hover_card::dismiss(cx);
    preview.update(cx, |this, cx| {
        if this.gallery.is_none() {
            this.previous_focus = window.focused(cx);
        }
        this.gallery = Some(state);
        this.focus.focus(window, cx);
        this.load(window, cx);
    });
}

struct Gallery {
    pictures: Vec<Picture>,
    index: usize,
    actual_size: bool,
    pan: Point<Pixels>,
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
}

impl Gallery {
    fn new(pictures: Vec<Picture>, index: usize) -> Option<Self> {
        (index < pictures.len()).then_some(Self {
            pictures,
            index,
            actual_size: false,
            pan: Point::default(),
            drag: None,
        })
    }

    fn step(&mut self, by: isize) -> bool {
        let next = self.index.saturating_add_signed(by).min(self.pictures.len() - 1);
        if next == self.index {
            return false;
        }
        self.index = next;
        self.actual_size = false;
        self.pan = Point::default();
        self.drag = None;
        true
    }

    fn zoom(&mut self) {
        self.actual_size = !self.actual_size;
        self.pan = Point::default();
        self.drag = None;
    }
}

struct Loaded {
    image: Arc<Image>,
    render: Arc<RenderImage>,
}

impl Loaded {
    fn dimensions(&self) -> Size<f32> {
        // GPUI supersamples SVGs. Show their intrinsic size, as for raster images.
        let density = if self.image.format == ImageFormat::Svg { gpui::SMOOTH_SVG_SCALE_FACTOR } else { 1. };
        #[allow(clippy::cast_precision_loss)]
        self.render.size(0).map(|dimension| dimension.0 as f32 / density)
    }
}

pub(super) struct Lightbox {
    gallery: Option<Gallery>,
    loaded: Option<Loaded>,
    loading: Option<Task<()>>,
    focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    close_focus: FocusHandle,
}

impl Lightbox {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            gallery: None,
            loaded: None,
            loading: None,
            focus: cx.focus_handle(),
            previous_focus: None,
            close_focus: cx.focus_handle(),
        }
    }

    fn unload(&mut self, window: &mut Window, cx: &mut App) {
        self.loading = None;
        if let Some(loaded) = self.loaded.take() {
            cx.drop_image(loaded.render, Some(window));
        }
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.unload(window, cx);
        let Some(gallery) = &self.gallery else { return };
        let picture = gallery.pictures[gallery.index].clone();
        let svg = cx.svg_renderer();
        let work = cx.background_spawn(async move { picture.load(svg) });
        self.loading = Some(cx.spawn(async move |this, cx| {
            let loaded = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loaded = loaded;
                this.loading = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.unload(window, cx);
        self.gallery = None;
        if let Some(focus) = self.previous_focus.take().filter(|focus| focus.is_rendered(window)) {
            focus.focus(window, cx);
        } else {
            window.blur(cx);
        }
        cx.notify();
    }

    fn step(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.gallery.as_mut().is_some_and(|gallery| gallery.step(by)) {
            self.load(window, cx);
        }
    }
}

/// Fit inside the stage while preserving the original pixels at 100%.
fn fit(image: Size<Pixels>, stage: Size<Pixels>) -> Size<Pixels> {
    let scale = (stage.width / image.width).min(stage.height / image.height).min(1.);
    image.map(|dimension| dimension * scale)
}

/// Allow panning only along the part of each axis that extends offscreen.
fn clamp_pan(pan: Point<Pixels>, image: Size<Pixels>, stage: Size<Pixels>) -> Point<Pixels> {
    let extents = size((image.width - stage.width).max(px(0.)), (image.height - stage.height).max(px(0.)));
    point(pan.x.clamp(-extents.width / 2., extents.width / 2.), pan.y.clamp(-extents.height / 2., extents.height / 2.))
}

fn control(id: &'static str, glyph: IconName, label: &'static str) -> Button {
    Button::new(id).icon(icon(glyph, IconSize::Md)).ghost().tooltip(label).accessibility_label(label)
}

impl Render for Lightbox {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(gallery) = &self.gallery else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let picture = &gallery.pictures[gallery.index];
        let details = self.loaded.as_ref().map(|loaded| {
            let pixels = loaded.dimensions();
            let dimensions = format!("{:.0} × {:.0}", pixels.width, pixels.height);
            let bytes = ar_tasks::files::size_label(loaded.image.bytes.len() as u64);
            div()
                .id("preview-details")
                .role(gpui::Role::Status)
                .aria_label(dimensions.clone())
                .aria_description(bytes.clone())
                .text(Text::Xs, cx)
                .text_color(theme.muted_foreground)
                .child(format!("{dimensions} · {bytes}"))
        });
        let path = picture.path().map(Path::to_path_buf);
        let index = gallery.index;
        let count = gallery.pictures.len();
        let actual_size = gallery.actual_size;
        let viewport = window.viewport_size();
        let margin = MARGIN.min(viewport.width / 10.).min(viewport.height / 10.);
        let stage = size(viewport.width - 2. * margin, (viewport.height - 2. * margin - TOOLBAR).max(px(1.)));
        // At 100%, one image pixel uses one physical screen pixel.
        let native = self.loaded.as_ref().map_or_else(Size::default, |loaded| {
            loaded.dimensions().map(|dimension| px(dimension / window.scale_factor()))
        });
        let image = self.loaded.as_ref().map(|loaded| {
            let displayed = if actual_size { native } else { fit(native, stage) };
            let pan = clamp_pan(gallery.pan, displayed, stage);
            let origin = point((stage.width - displayed.width) / 2., (stage.height - displayed.height) / 2.) + pan;
            img(loaded.render.clone())
                .id(("preview-image", index))
                .occlude()
                .absolute()
                .left(origin.x)
                .top(origin.y)
                .w(displayed.width)
                .h(displayed.height)
                .object_fit(ObjectFit::Fill)
                .when(actual_size, gpui::Styled::cursor_grab)
                .when(!actual_size, gpui::Styled::cursor_pointer)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, _| {
                        if let Some(gallery) = &mut this.gallery {
                            gallery.drag = Some((event.position, pan));
                        }
                    }),
                )
                .on_mouse_move(cx.listener(move |this, event: &gpui::MouseMoveEvent, _, cx| {
                    if let Some(gallery) = &mut this.gallery
                        && gallery.actual_size
                        && event.pressed_button == Some(MouseButton::Left)
                        && let Some((origin, pan)) = gallery.drag
                    {
                        gallery.pan = clamp_pan(pan + event.position - origin, native, stage);
                        cx.notify();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                        if let Some(gallery) = &mut this.gallery
                            && let Some((start, _)) = gallery.drag.take()
                        {
                            let delta = event.position - start;
                            if delta.x.abs() < px(4.) && delta.y.abs() < px(4.) {
                                gallery.zoom();
                            }
                            cx.notify();
                        }
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| {
                        if let Some(gallery) = &mut this.gallery {
                            gallery.drag = None;
                        }
                    }),
                )
                .into_any_element()
        });
        let controls = h_flex()
            .id("preview-toolbar")
            .occlude()
            .absolute()
            .left(margin)
            .right(margin)
            .bottom(margin)
            .h(TOOLBAR)
            .px_2()
            .gap_2()
            .bg(theme.popover)
            .rounded(theme.radius_lg)
            .child(
                div()
                    .id("preview-name")
                    .role(gpui::Role::Status)
                    .aria_label(picture.name.clone())
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .child(picture.name.clone()),
            )
            .children(details)
            .when(count > 1, |bar| {
                bar.child(
                    control("previous-image", IconName::ChevronLeft, "Previous image")
                        .disabled(index == 0)
                        .on_click(cx.listener(|this, _, window, cx| this.step(-1, window, cx))),
                )
                .child(
                    div()
                        .id("preview-position")
                        .role(gpui::Role::Status)
                        .aria_label(format!("{} of {count}", index + 1))
                        .text(Text::Sm, cx)
                        .child(format!("{} of {count}", index + 1)),
                )
                .child(
                    control("next-image", IconName::ChevronRight, "Next image")
                        .disabled(index + 1 == count)
                        .on_click(cx.listener(|this, _, window, cx| this.step(1, window, cx))),
                )
            })
            .child(
                Button::new("preview-zoom")
                    .label(if actual_size { "100%" } else { "Fit" })
                    .ghost()
                    .tooltip(if actual_size { "Fit to window" } else { "Actual size" })
                    .disabled(self.loaded.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(gallery) = &mut this.gallery {
                            gallery.zoom();
                            cx.notify();
                        }
                    })),
            )
            .child(control("copy-image", IconName::Copy, "Copy image").disabled(self.loaded.is_none()).on_click(
                cx.listener(|this, _, _, cx| {
                    if let Some(loaded) = &this.loaded {
                        cx.write_to_clipboard(ClipboardItem::new_image(&loaded.image));
                    }
                }),
            ))
            .when_some(path, |bar, path| {
                let reveal = path.clone();
                bar.child(
                    control("open-image", IconName::ExternalLink, "Open with system app")
                        .on_click(move |_, _, cx| cx.open_with_system(&path)),
                )
                .child(
                    control("reveal-image", IconName::FolderOpen, "Reveal in folder")
                        .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                )
            })
            .child(
                control("close-image", IconName::X, "Close image")
                    .track_focus(&self.close_focus)
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            );
        deferred(
            div()
                .id("image-preview")
                .role(gpui::Role::Dialog)
                .aria_label("Image preview")
                .absolute()
                .inset_0()
                .occlude()
                .track_focus(&self.focus)
                .tab_group()
                .text(Text::Sm, cx)
                .text_color(theme.foreground)
                .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => this.close(window, cx),
                        "left" => this.step(-1, window, cx),
                        "right" => this.step(1, window, cx),
                        "tab" => {
                            if event.keystroke.modifiers.shift {
                                window.focus_prev(cx);
                                if !this.focus.contains_focused(window, cx) {
                                    this.close_focus.focus(window, cx);
                                }
                            } else {
                                window.focus_next(cx);
                                if !this.focus.contains_focused(window, cx) {
                                    this.focus.focus(window, cx);
                                    window.focus_next(cx);
                                }
                            }
                        }
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .child(
                    div()
                        .id("preview-backdrop")
                        .absolute()
                        .inset_0()
                        .bg(theme.popover.opacity(0.94).blend(theme.overlay))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.gallery.as_ref().is_some_and(|gallery| gallery.drag.is_none()) {
                                this.close(window, cx);
                            }
                        })),
                )
                .child(
                    div()
                        .absolute()
                        .left(margin)
                        .top(margin)
                        .w(stage.width)
                        .h(stage.height)
                        .overflow_hidden()
                        .when(image.is_none(), |stage| {
                            stage
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(theme.muted_foreground)
                                .child(if self.loading.is_some() { "Loading image…" } else { "Couldn't open image" })
                        })
                        .children(image),
                )
                .child(controls),
        )
        .with_priority(2)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_an_image_without_a_file() {
        let bytes =
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="8"><rect width="12" height="8"/></svg>"#;
        let picture =
            Picture::memory("Pasted image".into(), Arc::new(Image::from_bytes(ImageFormat::Svg, bytes.to_vec())));
        assert!(picture.path().is_none());
        let loaded = picture.load(SvgRenderer::new(Arc::new(()))).unwrap();
        assert_eq!(loaded.dimensions(), size(12., 8.));
        assert_eq!(loaded.image.bytes, bytes);
    }

    #[test]
    fn navigation_stays_in_the_gallery_and_resets_the_view() {
        let pictures = vec![Picture::file(Path::new("a.png")), Picture::file(Path::new("b.png"))];
        assert!(Gallery::new(vec![], 0).is_none());
        assert!(Gallery::new(pictures.clone(), 2).is_none());
        let mut gallery = Gallery::new(pictures, 0).unwrap();
        assert!(!gallery.step(-1));
        gallery.zoom();
        gallery.pan = point(px(40.), px(20.));
        assert!(gallery.step(1));
        assert_eq!(gallery.index, 1);
        assert!(!gallery.actual_size);
        assert_eq!(gallery.pan, Point::default());
        assert!(!gallery.step(1));
        assert!(gallery.step(-1));
    }

    #[test]
    fn fits_without_upscaling_and_pans_only_over_the_overflow() {
        let stage = size(px(400.), px(300.));
        let wide = size(px(800.), px(200.));
        let small = size(px(80.), px(20.));
        assert_eq!(fit(small, stage), small);
        assert_eq!(fit(wide, stage), size(px(400.), px(100.)));
        assert_eq!(clamp_pan(point(px(-500.), px(100.)), wide, stage), point(px(-200.), px(0.)));
    }
}
