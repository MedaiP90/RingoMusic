// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RingoMusic contributors

//! Row of a song list: artwork or track number, title, artist, duration, and
//! a context menu.

use std::cell::RefCell;
use std::rc::Rc;

use gettextrs::gettext;
use relm4::gtk;
use relm4::gtk::gdk::{Key, ModifierType, Rectangle};
use relm4::gtk::gio::{Menu, MenuItem, SimpleAction, SimpleActionGroup};
use relm4::gtk::glib::{self, Propagation, Variant, VariantTy};
use relm4::gtk::pango::EllipsizeMode;
use relm4::gtk::prelude::*;
use relm4::typed_view::list::RelmListItem;
use ringo_am_api::write::CatalogItem;

use crate::add_to_library;
use crate::add_to_playlist;
use crate::detail::is_library_id;
use crate::dislike::{self, DislikeControl};
use crate::favorite::FavoriteButton;
use crate::item::SongItem;
use crate::item_actions::{ADD_TO_QUEUE, OPEN_ALBUM, OPEN_ARTIST, PLAY_ITEM, PLAY_NEXT};
use crate::name_filter::NameFilter;
use crate::widgets::artwork_image::ArtworkImage;
use crate::widgets::now_playing_mark::NowPlayingMark;
use crate::widgets::player_bar::format_time;

/// Size of the artwork in pixels.
const ARTWORK_SIZE: i32 = 40;

/// Name of the action group of a row, and of its menu action.
const ROW_GROUP: &str = "row";
const POPUP_ACTION: &str = "popup";
const ADD_TO_PLAYLIST_ACTION: &str = "add-to-playlist";
const ADD_TO_LIBRARY_ACTION: &str = "add-to-library";

/// What a row shows before the title.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Lead {
    Artwork,
    /// The number of the track in its album. A song without number shows a dash.
    TrackNumber(Option<u32>),
}

/// An item of a song list.
#[derive(Debug)]
pub struct SongRow {
    item: SongItem,
}

impl SongRow {
    pub fn new(item: SongItem) -> Self {
        Self { item }
    }

    /// Tells if the song matches `filter`.
    pub fn matches(&self, filter: &NameFilter) -> bool {
        self.item.matches(filter)
    }
}

/// The widgets of one row. A list reuses them for other songs.
pub struct SongRowWidgets {
    /// Rounded square that holds the track number.
    badge: gtk::Box,
    number: gtk::Label,
    artwork: ArtworkImage,
    title: gtk::Label,
    artist: gtk::Label,
    duration: gtk::Label,
    explicit: gtk::Label,
    menu: gtk::PopoverMenu,
    /// The star before the duration. It shows for a favorite, and while the pointer is over the row.
    favorite: FavoriteButton,
    /// The "Suggest Less" item of the menu. It reads its status when the menu opens.
    dislike: DislikeControl,
    /// The bars over the lead and the accent title while the song of the row plays.
    now_playing: NowPlayingMark,
}

impl RelmListItem for SongRow {
    type Root = gtk::Box;
    type Widgets = SongRowWidgets;

    fn setup(list_item: &gtk::ListItem) -> (Self::Root, Self::Widgets) {
        SongRowWidgets::build(Some(list_item))
    }

    fn bind(&mut self, widgets: &mut Self::Widgets, _root: &mut Self::Root) {
        widgets.show(&self.item, Lead::Artwork);
    }
}

impl SongRowWidgets {
    /// Builds an empty row. Call [`Self::show`] to fill it. Pass the list
    /// item if the row is in a list view: the play button needs it.
    pub fn build(list_item: Option<&gtk::ListItem>) -> (gtk::Box, Self) {
        let root = row_root();
        let number = gtk::Label::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .css_classes(["dim-label", "numeric"])
            .build();
        let badge = gtk::Box::builder()
            .width_request(ARTWORK_SIZE)
            .height_request(ARTWORK_SIZE)
            .hexpand(false)
            .css_classes(["card", "track-badge"])
            .build();
        badge.append(&number);
        let artwork = ArtworkImage::shared();
        let lead = gtk::Box::builder()
            .width_request(ARTWORK_SIZE)
            .halign(gtk::Align::Center)
            .hexpand(false)
            .build();
        lead.append(&badge);
        lead.append(artwork.widget());
        let (texts, title, artist) = title_artist_texts();
        let now_playing = NowPlayingMark::new(&title, ARTWORK_SIZE);
        root.append(&build_play_overlay(
            &root,
            &lead,
            now_playing.widget(),
            list_item,
        ));
        root.append(&texts);

        let explicit = gtk::Label::builder()
            .label("E")
            .tooltip_text(gettext("Explicit"))
            .css_classes(["dim-label", "caption-heading"])
            .visible(false)
            .build();
        let duration = gtk::Label::builder()
            .css_classes(["dim-label", "numeric"])
            .build();
        root.append(&explicit);
        root.append(&duration);
        let more = build_more_button();
        root.append(&more);

        let menu = gtk::PopoverMenu::from_model(None::<&Menu>);
        menu.set_parent(&root);
        menu.set_has_arrow(false);
        menu.set_halign(gtk::Align::Start);
        let favorite = FavoriteButton::new();
        favorite.show_on_hover_of(&root);
        root.insert_child_after(favorite.widget(), Some(&explicit));
        let dislike = DislikeControl::new(&root, favorite.control());
        let weak_root = root.downgrade();
        dislike.connect_change(move |disliked| {
            if let Some(root) = weak_root.upgrade() {
                if disliked {
                    root.add_css_class("disliked-song");
                } else {
                    root.remove_css_class("disliked-song");
                }
            }
        });
        let on_open = dislike.clone();
        menu.connect_map(move |_| on_open.load_status());
        connect_menu_triggers(&root, &menu, &more, dislike.action());
        let widgets = Self {
            badge,
            number,
            artwork,
            title,
            artist,
            duration,
            explicit,
            menu,
            favorite,
            dislike,
            now_playing,
        };
        (root, widgets)
    }

    /// Shows `item` in the row.
    pub fn show(&self, item: &SongItem, lead: Lead) {
        let queue = &item.queue;
        self.title.set_label(&queue.title);
        self.title.set_tooltip_text(Some(&queue.title));
        self.artist.set_label(&queue.artist);
        self.duration.set_label(&format_time(queue.duration));
        self.explicit.set_visible(item.explicit);
        self.show_lead(queue.artwork_template.as_deref(), lead);
        self.menu.set_menu_model(Some(&build_menu(item)));
        let control = self.favorite.control();
        control.set_item(item.catalog_item());
        control.queue_status();
        self.dislike.set_item(item.catalog_item());
        self.dislike.queue_status();
        self.now_playing.set_song(item);
    }

    fn show_lead(&self, artwork_template: Option<&str>, lead: Lead) {
        let number = match lead {
            Lead::Artwork => None,
            Lead::TrackNumber(number) => Some(number),
        };
        self.badge.set_visible(number.is_some());
        self.artwork.widget().set_visible(number.is_none());
        if let Some(number) = number {
            let text = number.map_or_else(|| "–".to_owned(), |number| number.to_string());
            self.number.set_label(&text);
        } else {
            self.artwork.set_artwork(artwork_template, ARTWORK_SIZE);
        }
    }
}

/// Puts `mark` and a play button over `lead`. The button shows while the pointer is over `row`.
/// A press on it activates the row, like a double click does.
fn build_play_overlay(
    row: &gtk::Box,
    lead: &gtk::Box,
    mark: &gtk::Box,
    list_item: Option<&gtk::ListItem>,
) -> gtk::Overlay {
    let button = gtk::Button::builder()
        .icon_name("media-playback-start-symbolic")
        .tooltip_text(gettext("Play"))
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["circular", "osd"])
        .visible(false)
        .build();
    let item = list_item.map(ObjectExt::downgrade);
    button.connect_clicked(move |button| activate_row(button, item.as_ref()));
    let hover = gtk::EventControllerMotion::new();
    let shown = button.downgrade();
    hover.connect_enter(move |_, _, _| set_visible(&shown, true));
    let hidden = button.downgrade();
    hover.connect_leave(move |_| set_visible(&hidden, false));
    row.add_controller(hover);
    let overlay = gtk::Overlay::new();
    // The number label expands inside the badge. The lead must not take the
    // free space of the row: the title does.
    overlay.set_hexpand(false);
    overlay.set_child(Some(lead));
    overlay.add_overlay(mark);
    overlay.add_overlay(&button);
    overlay
}

fn set_visible(button: &glib::WeakRef<gtk::Button>, visible: bool) {
    if let Some(button) = button.upgrade() {
        button.set_visible(visible);
    }
}

/// Activates the row of `button`: the item of a list view, or the row of a
/// list box.
fn activate_row(button: &gtk::Button, item: Option<&glib::WeakRef<gtk::ListItem>>) {
    if let Some(item) = item.and_then(glib::WeakRef::upgrade) {
        let _ = button.activate_action("list.activate-item", Some(&item.position().to_variant()));
    } else if let Some(row) = button.ancestor(gtk::ListBoxRow::static_type()) {
        row.activate();
    }
}

/// Lets the Menu key and Shift+F10 open the menu of the focused row of
/// `view`, a list view or a list box. The row widgets cannot do it: the focus
/// is on the list item or on the list box row.
pub fn connect_menu_key(view: &impl IsA<gtk::Widget>) {
    let keys = gtk::EventControllerKey::new();
    let view_ref = view.as_ref().downgrade();
    keys.connect_key_pressed(move |_, key, _, state| {
        let wants_menu =
            key == Key::Menu || (key == Key::F10 && state.contains(ModifierType::SHIFT_MASK));
        let opened = wants_menu
            && view_ref
                .upgrade()
                .is_some_and(|view| popup_focused_row(&view));
        if opened {
            Propagation::Stop
        } else {
            Propagation::Proceed
        }
    });
    view.as_ref().add_controller(keys);
}

/// Runs the menu action of the focused row. Returns `false` if no row has
/// the focus.
fn popup_focused_row(view: &gtk::Widget) -> bool {
    // The focus is on the list item or the list box row. The row is its child.
    let row = view
        .root()
        .and_then(|root| root.focus())
        .and_then(|item| item.first_child());
    row.is_some_and(|row| {
        row.activate_action(&format!("{ROW_GROUP}.{POPUP_ACTION}"), None)
            .is_ok()
    })
}

/// Makes the root box of a song or queue row.
pub fn row_root() -> gtk::Box {
    gtk::Box::builder()
        .spacing(12)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .build()
}

/// Makes the column with the title label over the artist label. Returns the
/// column, the title label, and the artist label.
pub fn title_artist_texts() -> (gtk::Box, gtk::Label, gtk::Label) {
    let texts = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    let title = text_label(&[]);
    let artist = text_label(&["dim-label", "caption"]);
    texts.append(&title);
    texts.append(&artist);
    (texts, title, artist)
}

fn text_label(css_classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(EllipsizeMode::End)
        .css_classes(css_classes)
        .build()
}

/// Opens the menu with a right click, a long press, and the row action. The row action of the
/// add to playlist item opens its popover at the place of the menu.
fn connect_menu_triggers(
    root: &gtk::Box,
    menu: &gtk::PopoverMenu,
    more: &gtk::Button,
    dislike: &SimpleAction,
) {
    let point: Rc<RefCell<Option<Rectangle>>> = Rc::default();
    let click = gtk::GestureClick::builder().button(3).build();
    let (at_point, last_point) = (menu.clone(), Rc::clone(&point));
    click.connect_pressed(move |_, _, x, y| popup_at(&at_point, &last_point, x, y));
    root.add_controller(click);

    let press = gtk::GestureLongPress::builder().touch_only(true).build();
    let (at_point, last_point) = (menu.clone(), Rc::clone(&point));
    press.connect_pressed(move |_, x, y| popup_at(&at_point, &last_point, x, y));
    root.add_controller(press);

    let group = SimpleActionGroup::new();
    let action = SimpleAction::new(POPUP_ACTION, None);
    let (whole_row, last_point) = (menu.clone(), Rc::clone(&point));
    action.connect_activate(move |_, _| {
        *last_point.borrow_mut() = None;
        whole_row.set_pointing_to(None::<&Rectangle>);
        whole_row.popup();
    });
    group.add_action(&action);
    connect_more_button(root, menu, more, &point);
    group.add_action(&add_to_playlist_action(root, &point));
    group.add_action(&add_to_library_action(root));
    group.add_action(dislike);
    root.insert_action_group(ROW_GROUP, Some(&group));

    // The popover is a child of the row. It must go before the row does.
    let menu = menu.clone();
    root.connect_destroy(move |_| menu.unparent());
}

/// Builds the button that opens the menu.
fn build_more_button() -> gtk::Button {
    gtk::Button::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text(gettext("More"))
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .build()
}

/// Makes `more` open `menu` below the button. The add to playlist popover uses the same place.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a widget position fits in i32"
)]
fn connect_more_button(
    root: &gtk::Box,
    menu: &gtk::PopoverMenu,
    more: &gtk::Button,
    point: &Rc<RefCell<Option<Rectangle>>>,
) {
    let (row, menu, point) = (root.downgrade(), menu.clone(), Rc::clone(point));
    more.connect_clicked(move |button| {
        let Some(bounds) = row.upgrade().and_then(|row| button.compute_bounds(&row)) else {
            return;
        };
        let place = Rectangle::new(
            bounds.x() as i32,
            bounds.y() as i32,
            bounds.width() as i32,
            bounds.height() as i32,
        );
        *point.borrow_mut() = Some(place);
        menu.set_pointing_to(Some(&place));
        menu.popup();
    });
}

/// Creates the row action that opens the add to playlist popover for the song of the ID. The
/// popover points to `point`, where the menu was.
fn add_to_playlist_action(root: &gtk::Box, point: &Rc<RefCell<Option<Rectangle>>>) -> SimpleAction {
    let action = SimpleAction::new(ADD_TO_PLAYLIST_ACTION, Some(VariantTy::STRING));
    let (row, point) = (root.downgrade(), Rc::clone(point));
    action.connect_activate(move |_, parameter| {
        let (Some(row), Some(id)) = (row.upgrade(), parameter.and_then(Variant::str)) else {
            return;
        };
        add_to_playlist::present(&row, point.borrow().as_ref(), vec![id.to_owned()]);
    });
    action
}

/// Creates the row action that adds the catalog song of the ID to the library.
fn add_to_library_action(root: &gtk::Box) -> SimpleAction {
    let action = SimpleAction::new(ADD_TO_LIBRARY_ACTION, Some(VariantTy::STRING));
    let row = root.downgrade();
    action.connect_activate(move |_, parameter| {
        let (Some(row), Some(id)) = (row.upgrade(), parameter.and_then(Variant::str)) else {
            return;
        };
        add_to_library::add(&row, CatalogItem::Song(id.to_owned().into()));
    });
    action
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a pointer position fits in i32"
)]
fn popup_at(menu: &gtk::PopoverMenu, last_point: &RefCell<Option<Rectangle>>, x: f64, y: f64) {
    let point = Rectangle::new(x as i32, y as i32, 1, 1);
    *last_point.borrow_mut() = Some(point);
    menu.set_pointing_to(Some(&point));
    menu.popup();
}

/// Builds the context menu of `item`. The go-to entries have no target when
/// the ID is not known. GTK then turns them off.
fn build_menu(item: &SongItem) -> Menu {
    let id = item.id().to_variant();
    let playback = Menu::new();
    playback.append_item(&entry(&gettext("Play"), PLAY_ITEM, Some(&id)));
    playback.append_item(&entry(&gettext("Play Next"), PLAY_NEXT, Some(&id)));
    playback.append_item(&entry(&gettext("Add to Queue"), ADD_TO_QUEUE, Some(&id)));
    let links = Menu::new();
    let album = item.album_id.as_deref().map(ToVariant::to_variant);
    let artist = item.artist_id.as_deref().map(ToVariant::to_variant);
    links.append_item(&entry(&gettext("Go to Album"), OPEN_ALBUM, album.as_ref()));
    links.append_item(&entry(
        &gettext("Go to Artist"),
        OPEN_ARTIST,
        artist.as_ref(),
    ));
    let library = Menu::new();
    library.append_item(&entry(
        &gettext("Add to Playlist…"),
        &format!("{ROW_GROUP}.{ADD_TO_PLAYLIST_ACTION}"),
        Some(&id),
    ));
    // Apple ignores a duplicate, so a catalog song always shows the item (decision L17).
    if !is_library_id(item.id()) {
        library.append_item(&entry(
            &gettext("Add to Library"),
            &format!("{ROW_GROUP}.{ADD_TO_LIBRARY_ACTION}"),
            Some(&id),
        ));
    }
    let rating = Menu::new();
    rating.append_item(&entry(
        &gettext("Suggest Less"),
        &format!("{ROW_GROUP}.{}", dislike::ACTION_NAME),
        None,
    ));
    let menu = Menu::new();
    menu.append_section(None, &playback);
    menu.append_section(None, &library);
    menu.append_section(None, &rating);
    menu.append_section(None, &links);
    menu
}

fn entry(label: &str, action: &str, target: Option<&Variant>) -> MenuItem {
    let item = MenuItem::new(Some(label), None);
    item.set_action_and_target_value(Some(action), target);
    item
}
