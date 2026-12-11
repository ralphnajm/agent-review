//! Documents' sidebar: the search, what makes folders and documents, and the folder tree.

use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity,
    Window, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::Documents;
use crate::ui::icons::{IconName, icon};
use crate::ui::sidebar::{chevron, matches_query};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::documents::{DocId, DocState, Document, Folder, FolderId};

/// What a row being dragged is.
#[derive(Clone)]
enum Item {
    Document(DocId),
    Folder(FolderId),
}

/// A folder or document row being dragged to a folder.
#[derive(Clone)]
struct Dragged {
    item: Item,
    label: SharedString,
}

impl Render for Dragged {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.ring)
            .bg(theme.popover)
            .shadow_lg()
            .text(Text::Sm, cx)
            .child(self.label.clone())
    }
}

/// How far a row at `depth` is from the left.
fn indent(depth: usize) -> gpui::Pixels {
    #[allow(clippy::cast_precision_loss)]
    gpui::px(4. + depth as f32 * 14.)
}

/// One row of the tree: how deep it is, and what it shows.
enum Row {
    Folder {
        folder: Folder,
        depth: usize,
    },
    Document {
        doc: Box<Document>,
        depth: usize,
        place: Option<String>,
    },
    /// The "Archived" heading.
    Archived {
        count: usize,
    },
}

impl Documents {
    /// The title and the buttons above the tree: making a folder or a document, and the search.
    pub fn render_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (this, target) = (cx.weak_entity(), self.target);
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .pl_3()
                    .pr_2()
                    .justify_between()
                    .child(
                        div().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child("Documents"),
                    )
                    .child(
                        Button::new("documents-new")
                            .icon(icon(IconName::Plus, IconSize::Sm))
                            .ghost()
                            .small()
                            .accessibility_label("New")
                            .tooltip("New document or folder")
                            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
                                let (document, folder) = (this.clone(), this.clone());
                                menu.item(
                                    PopupMenuItem::new("New document")
                                        .icon(icon(IconName::FilePlus, IconSize::Sm))
                                        .on_click(move |_, window, cx| {
                                            let _ =
                                                document.update(cx, |this, cx| this.new_document(target, window, cx));
                                        }),
                                )
                                .item(
                                    PopupMenuItem::new("New folder")
                                        .icon(icon(IconName::FolderPlus, IconSize::Sm))
                                        .on_click(move |_, window, cx| {
                                            let _ = folder.update(cx, |this, cx| this.new_folder(target, window, cx));
                                        }),
                                )
                            }),
                    ),
            )
            .child(
                div().px_2().child(
                    Input::new(&self.search)
                        .small()
                        .cleanable(true)
                        .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                ),
            )
            .into_any_element()
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().trim().to_lowercase()
    }

    /// The rows to show: the folders opened with their documents, then Archived; or, while
    /// searching, the documents matching.
    fn rows(&self, cx: &App) -> Vec<Row> {
        let query = self.query(cx);
        let mut rows = Vec::new();
        let archived: Vec<&Document> = self
            .library
            .docs
            .iter()
            .filter(|doc| doc.state == DocState::Archived)
            .filter(|doc| query.is_empty() || matches_query(&query, &[&doc.title, &doc.id.key()]))
            .collect();
        if query.is_empty() {
            self.folder_rows(None, 0, &mut rows);
        } else {
            for doc in self.library.docs.iter().filter(|doc| doc.state == DocState::Active) {
                if matches_query(&query, &[&doc.title, &doc.id.key()]) {
                    let place = doc.folder.map(|folder| self.folder_path(folder));
                    rows.push(Row::Document { doc: Box::new(doc.clone()), depth: 0, place });
                }
            }
            rows.sort_by_key(|row| match row {
                Row::Document { doc, .. } => doc.title.to_lowercase(),
                _ => String::new(),
            });
        }
        if !archived.is_empty() {
            rows.push(Row::Archived { count: archived.len() });
            if !query.is_empty() || self.is_open(&SidebarGroup::DocsArchived) {
                rows.extend(archived.into_iter().map(|doc| Row::Document {
                    doc: Box::new(doc.clone()),
                    depth: 1,
                    place: doc.folder.map(|folder| self.folder_path(folder)),
                }));
            }
        }
        rows
    }

    /// The folders in `parent` with what they hold, then the documents there.
    fn folder_rows(&self, parent: Option<FolderId>, depth: usize, rows: &mut Vec<Row>) {
        for folder in self.library.folders.iter().filter(|folder| folder.parent == parent) {
            rows.push(Row::Folder { folder: folder.clone(), depth });
            if self.is_open(&SidebarGroup::DocFolder(folder.id.0)) {
                self.folder_rows(Some(folder.id), depth + 1, rows);
            }
        }
        let mut docs: Vec<&Document> =
            self.library.docs.iter().filter(|doc| doc.folder == parent && doc.state == DocState::Active).collect();
        docs.sort_by_key(|doc| (doc.title.to_lowercase(), doc.id));
        rows.extend(docs.into_iter().map(|doc| Row::Document { doc: Box::new(doc.clone()), depth, place: None }));
    }

    /// The folder tree.
    pub fn render_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.rows(cx);
        let searching = !self.query(cx).is_empty();
        let empty = rows.is_empty();
        let root = cx.weak_entity();
        let mut list = v_flex().gap_0p5();
        for row in rows {
            list = list.child(match row {
                Row::Folder { folder, depth } => self.render_folder(&folder, depth, cx),
                Row::Document { doc, depth, place } => self.render_document_row(&doc, depth, place, cx),
                Row::Archived { count } => self.render_archived(count, searching, cx),
            });
        }
        v_flex()
            .id("documents-tree")
            .size_full()
            .min_h_32()
            .gap_1()
            // Dropped on bare ground, a row goes back to the library's root.
            .drag_over::<Dragged>(|style, _, _, cx| style.bg(cx.theme().sidebar_accent.opacity(0.4)))
            .on_drop(move |dragged: &Dragged, _, cx| {
                let _ = root.update(cx, |this, cx| this.drop_on(&dragged.item, None, cx));
            })
            .child(list)
            .when(empty, |tree| {
                tree.child(div().px_3().py_2().text_color(cx.theme().muted_foreground).child(if searching {
                    "No documents match"
                } else {
                    "No documents yet"
                }))
            })
            .into_any_element()
    }

    fn drop_on(&mut self, item: &Item, folder: Option<FolderId>, cx: &mut Context<Self>) {
        match *item {
            Item::Document(key) => self.move_document(key, folder, cx),
            Item::Folder(id) if Some(id) != folder => self.move_folder(id, folder, cx),
            Item::Folder(_) => {}
        }
    }

    fn render_archived(&self, count: usize, searching: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let open = searching || self.is_open(&SidebarGroup::DocsArchived);
        h_flex()
            .id("documents-archived")
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("Archived, {count}")))
            .mx_1()
            .mt_2()
            .h_8()
            .px_1p5()
            .gap_1()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .text_color(theme.muted_foreground)
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(|this, _, _, cx| this.toggle(SidebarGroup::DocsArchived, cx)))
            .child(icon(chevron(open), IconSize::Sm))
            .child(icon(IconName::Archive, IconSize::Md))
            .child(div().flex_1().child("Archived"))
            .child(div().text(Text::Xs, cx).child(SharedString::from(count.to_string())))
            .into_any_element()
    }

    fn render_folder(&self, folder: &Folder, depth: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = folder.id;
        let group = SidebarGroup::DocFolder(id.0);
        let open = self.is_open(&group);
        let selected = self.target == Some(id);
        let renaming = self.renaming.as_ref().filter(|renaming| renaming.id == id).map(|r| r.input.clone());
        let view = cx.weak_entity();
        let empty = !self.library.docs.iter().any(|doc| doc.folder == Some(id))
            && !self.library.folders.iter().any(|other| other.parent == Some(id));
        let destinations = self.destinations(|dest| dest != id && !self.within(dest, id));
        let dragged = Dragged { item: Item::Folder(id), label: SharedString::from(folder.name.clone()) };
        let toggled = group.clone();
        h_flex()
            .id(ElementId::from(("doc-folder", usize::try_from(id.0).unwrap_or_default())))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("Folder {}", folder.name)))
            .mx_1()
            .h_8()
            .pl(indent(depth))
            .pr_2()
            .gap_1()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .drag_over::<Dragged>(|style, _, _, cx| {
                style.bg(cx.theme().sidebar_accent).border_1().border_color(cx.theme().ring)
            })
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .on_drop({
                let view = view.clone();
                move |dragged: &Dragged, _, cx| {
                    cx.stop_propagation();
                    let _ = view.update(cx, |this, cx| {
                        this.expanded.insert(SidebarGroup::DocFolder(id.0));
                        this.drop_on(&dragged.item, Some(id), cx);
                    });
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.target = Some(id);
                this.toggle(toggled.clone(), cx);
            }))
            .child(icon(chevron(open), IconSize::Sm).text_color(theme.muted_foreground))
            .child(
                icon(if open { IconName::FolderOpen } else { IconName::Folder }, IconSize::Md)
                    .text_color(if selected { theme.primary } else { theme.muted_foreground }),
            )
            .child(match renaming {
                Some(input) => div()
                    .flex_1()
                    .min_w_0()
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_rename(cx);
                        }
                    }))
                    .child(Input::new(&input).small())
                    .into_any_element(),
                None => div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(SharedString::from(folder.name.clone()))
                    .into_any_element(),
            })
            .context_menu({
                let name = folder.name.clone();
                move |menu, window, cx| {
                    let (rename, document, subfolder, delete) =
                        (view.clone(), view.clone(), view.clone(), view.clone());
                    let name = name.clone();
                    let menu = menu
                        .item(
                            PopupMenuItem::new("New document here")
                                .icon(icon(IconName::FilePlus, IconSize::Sm))
                                .on_click(move |_, window, cx| {
                                    let _ = document.update(cx, |this, cx| this.new_document(Some(id), window, cx));
                                }),
                        )
                        .item(
                            PopupMenuItem::new("New folder here")
                                .icon(icon(IconName::FolderPlus, IconSize::Sm))
                                .on_click(move |_, window, cx| {
                                    let _ = subfolder.update(cx, |this, cx| this.new_folder(Some(id), window, cx));
                                }),
                        )
                        .item(PopupMenuItem::new("Rename").icon(icon(IconName::Pencil, IconSize::Sm)).on_click(
                            move |_, window, cx| {
                                let _ = rename.update(cx, |this, cx| this.start_rename(id, &name, window, cx));
                            },
                        ));
                    let mover = view.clone();
                    let destinations = destinations.clone();
                    let menu = menu.submenu("Move to…", window, cx, move |menu, _, _| {
                        move_items(menu, &destinations, &[], &mover, move |this, dest, cx| {
                            this.move_folder(id, dest, cx);
                        })
                    });
                    menu.separator().item(
                        PopupMenuItem::new("Delete folder")
                            .icon(icon(IconName::Trash, IconSize::Sm))
                            .danger()
                            .disabled(!empty)
                            .on_click(move |_, _, cx| {
                                let _ = delete.update(cx, |this, cx| this.delete_folder(id, cx));
                            }),
                    )
                }
            })
            .into_any_element()
    }

    fn render_document_row(
        &self,
        doc: &Document,
        depth: usize,
        place: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let key = doc.id;
        let selected = self.open(cx) == Some(key);
        let archived = doc.state == DocState::Archived;
        let view = cx.weak_entity();
        let destinations = self.destinations(|_| true);
        let current = doc.folder;
        let dragged = Dragged { item: Item::Document(key), label: SharedString::from(doc.title.clone()) };
        h_flex()
            .id(ElementId::from(("doc-row", usize::try_from(key.0).unwrap_or_default())))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("{key} {}", doc.title)))
            .mx_1()
            .h_8()
            .pl(indent(depth))
            .pr_2()
            .gap_1()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .when(archived && !selected, |row| row.text_color(theme.muted_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .on_click(cx.listener(move |this, _, _, cx| this.open_document(key, cx)))
            .child(icon(IconName::FileText, IconSize::Md).text_color(if selected {
                theme.primary
            } else {
                theme.muted_foreground
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |name| name.font_weight(FontWeight::SEMIBOLD))
                    .child(SharedString::from(doc.title.clone())),
            )
            .when_some(place, |row, place| {
                row.child(
                    div()
                        .flex_shrink(1.)
                        .min_w_0()
                        .max_w_1_2()
                        .truncate()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(place)),
                )
            })
            .context_menu({
                move |menu, window, cx| {
                    let (rename, archive, mover) = (view.clone(), view.clone(), view.clone());
                    let destinations = destinations.clone();
                    menu.item(PopupMenuItem::new("Rename").icon(icon(IconName::Pencil, IconSize::Sm)).on_click(
                        move |_, window, cx| {
                            let _ = rename.update(cx, |this, cx| {
                                this.open_document(key, cx);
                                this.pane.update(cx, |pane, cx| pane.start_title(window, cx));
                            });
                        },
                    ))
                    .submenu("Move to…", window, cx, move |menu, _, _| {
                        move_items(menu, &destinations, &[current], &mover, move |this, dest, cx| {
                            this.move_document(key, dest, cx);
                        })
                    })
                    .separator()
                    .item(
                        PopupMenuItem::new(if archived { "Restore" } else { "Archive" })
                            .icon(icon(
                                if archived { IconName::ArchiveRestore } else { IconName::Archive },
                                IconSize::Sm,
                            ))
                            .on_click(move |_, _, cx| {
                                let _ = archive.update(cx, |this, cx| this.set_archived(key, !archived, cx));
                            }),
                    )
                }
            })
            .into_any_element()
    }

    /// Where something can be moved: the library, then each folder `allowed` says, by path.
    fn destinations(&self, allowed: impl Fn(FolderId) -> bool) -> Vec<(Option<FolderId>, SharedString)> {
        let mut folders: Vec<_> = self
            .library
            .folders
            .iter()
            .filter(|folder| allowed(folder.id))
            .map(|folder| (Some(folder.id), SharedString::from(self.folder_path(folder.id))))
            .collect();
        folders.sort_by_key(|(_, path)| path.to_lowercase());
        std::iter::once((None, SharedString::from("Library"))).chain(folders).collect()
    }
}

/// The items of a "Move to…" submenu: each destination, the current one checked.
fn move_items(
    menu: PopupMenu,
    destinations: &[(Option<FolderId>, SharedString)],
    checked: &[Option<FolderId>],
    view: &WeakEntity<Documents>,
    to: impl Fn(&mut Documents, Option<FolderId>, &mut Context<Documents>) + Clone + 'static,
) -> PopupMenu {
    destinations.iter().fold(menu, |menu, (dest, label)| {
        let (view, to, dest) = (view.clone(), to.clone(), *dest);
        menu.item(PopupMenuItem::new(label.clone()).checked(checked.contains(&dest)).on_click(move |_, _, cx| {
            let _ = view.update(cx, |this, cx| to(this, dest, cx));
        }))
    })
}
