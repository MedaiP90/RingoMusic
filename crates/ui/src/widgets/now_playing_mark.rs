// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RingoMusic contributors

//! Marks the song rows of the song that plays: bars over the lead and the title in the accent
//! color. The bars move while the song plays and stop while it is paused.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use gettextrs::gettext;
use relm4::gtk;
use relm4::gtk::glib;
use relm4::gtk::prelude::*;
use ringo_core::runner::CoreHandle;
use ringo_core::state::AppState;
use ringo_engine::protocol::PlaybackState;

use crate::item::SongItem;

/// Number of bars in the mark.
const BAR_COUNT: usize = 3;

/// CSS class of the mark while the song is paused: the bars stop.
const PAUSED_CLASS: &str = "paused";

/// CSS class of the title of the playing song.
const TITLE_CLASS: &str = "playing-song";

/// The song that plays now, and if it moves.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Current {
    /// ID of the queue item that plays. `None` when nothing plays.
    id: Option<String>,
    paused: bool,
}

impl Current {
    fn of(state: &AppState) -> Self {
        Self {
            id: state
                .now_playing
                .as_ref()
                .map(|track| track.id.as_str().to_owned()),
            paused: state.playback.state != PlaybackState::Playing,
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Current> = RefCell::default();
    // ponytail: one linear scan of the live rows for each song or play/pause change. The views
    // keep at most a few hundred rows, so a map by ID is not necessary.
    static MARKS: RefCell<Vec<Weak<Inner>>> = const { RefCell::new(Vec::new()) };
    // The catalog ID of each library song that a row showed. The core knows only the library ID
    // of a library song that plays, so the rows of the catalog song need this link.
    // ponytail: it only grows, but one entry is a few bytes, and a library has some thousands of
    // songs at most.
    static CATALOG_LINKS: RefCell<HashMap<String, String>> = RefCell::default();
}

/// Follows the song and the playback state of the core, and updates all the marks.
/// Call it one time at the start.
pub fn watch(core: &CoreHandle) {
    let mut snapshots = core.subscribe();
    // The marks are widgets, so the updates run on the main thread.
    glib::spawn_future_local(async move {
        loop {
            set_current(Current::of(&snapshots.borrow_and_update()));
            if snapshots.changed().await.is_err() {
                return;
            }
        }
    });
}

fn set_current(current: Current) {
    let changed = CURRENT.with_borrow_mut(|old| {
        let changed = *old != current;
        *old = current;
        changed
    });
    if !changed {
        return;
    }
    // Collect the live marks first: an update must not run while the list is borrowed.
    let live: Vec<Rc<Inner>> = MARKS.with_borrow_mut(|marks| {
        marks.retain(|mark| mark.strong_count() > 0);
        marks.iter().filter_map(Weak::upgrade).collect()
    });
    for mark in live {
        mark.refresh();
    }
}

/// The mark of one song row. A list reuses it for other songs.
pub struct NowPlayingMark {
    inner: Rc<Inner>,
}

struct Inner {
    /// The square over the lead that holds the bars.
    cover: gtk::Box,
    title: gtk::Label,
    /// The IDs that match the playing song: the ID of the row, and its catalog ID if it has one.
    ids: RefCell<Vec<String>>,
}

impl NowPlayingMark {
    /// Makes a hidden mark of `size` pixels. It colors `title` while its song plays.
    pub fn new(title: &gtk::Label, size: i32) -> Self {
        let cover = gtk::Box::builder()
            .width_request(size)
            .height_request(size)
            .tooltip_text(gettext("Now Playing"))
            .css_classes(["now-playing-mark"])
            .visible(false)
            .build();
        let bars = gtk::Box::builder()
            .spacing(2)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        for _ in 0..BAR_COUNT {
            bars.append(&gtk::Box::builder().css_classes(["bar"]).build());
        }
        cover.append(&bars);
        let inner = Rc::new(Inner {
            cover,
            title: title.clone(),
            ids: RefCell::new(Vec::new()),
        });
        MARKS.with_borrow_mut(|marks| marks.push(Rc::downgrade(&inner)));
        Self { inner }
    }

    /// The widget to put over the lead of the row.
    pub fn widget(&self) -> &gtk::Box {
        &self.inner.cover
    }

    /// Shows the mark if `item` is the song that plays.
    pub fn set_song(&self, item: &SongItem) {
        if let Some(catalog_id) = &item.catalog_id
            && catalog_id != item.id()
        {
            CATALOG_LINKS.with_borrow_mut(|links| {
                links.insert(item.id().to_owned(), catalog_id.clone());
            });
        }
        let ids = std::iter::once(item.id().to_owned())
            .chain(item.catalog_id.clone())
            .collect();
        *self.inner.ids.borrow_mut() = ids;
        self.inner.refresh();
    }
}

impl Inner {
    fn refresh(&self) {
        let (playing, paused) = CURRENT.with_borrow(|current| {
            let playing = current.id.as_ref().is_some_and(|id| self.matches(id));
            (playing, current.paused)
        });
        self.cover.set_visible(playing);
        set_class(&self.cover, PAUSED_CLASS, paused);
        set_class(&self.title, TITLE_CLASS, playing);
    }

    /// Tells if the row shows the song with `playing_id`, or the catalog song that it links to.
    fn matches(&self, playing_id: &str) -> bool {
        let ids = self.ids.borrow();
        let linked = CATALOG_LINKS.with_borrow(|links| links.get(playing_id).cloned());
        ids.iter()
            .any(|id| id == playing_id || linked.as_ref() == Some(id))
    }
}

fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}
