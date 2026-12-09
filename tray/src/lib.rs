//! One StatusNotifierItem tray for the Maprisma app family (KDE Plasma, Hyprland bars with a
//! tray), instead of a near-copy of the same D-Bus plumbing in every app.
//!
//! An app describes what its tray shows in a [`Look`] (icon, tooltip, status, menu), starts it
//! with [`start`], and gets a [`Tray`] handle plus a stream of [`Event`]s (clicks, menu items).
//! [`Tray::update`] changes the look and sends exactly the signals the change needs
//! (`NewIcon`, `NewToolTip`, `NewStatus`, `NewTitle`, the menu's `LayoutUpdated`).
//! Registration with the StatusNotifierWatcher follows the watcher (Plasma or the bar starting
//! after us, panel restarts) by `NameOwnerChanged`, without polling.
//!
//! - [`watch`]: [`watch::NameWatch`] (owner of a bus name by signal), [`watch::keep_registered`],
//!   [`watch::FileStamp`] (re-read a file only after it changed).
//! - [`window`]: open, close or bring to the front the app's own window from its tray.
//!
//! Object paths and behaviour are the family's: the item at `/StatusNotifierItem`, its menu at
//! `/MenuBar`, `ItemIsMenu` false (a left click is [`Event::Activate`]), one tray per session
//! (the bus name is requested without queueing).
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, mpsc};
use zbus::{
    Connection,
    object_server::SignalEmitter,
    zvariant::{OwnedObjectPath, OwnedValue, Value as Variant},
};

pub mod watch;
pub mod window;

/// Icon pixels as the StatusNotifierItem spec wants them: (width, height, ARGB32 big-endian).
pub type Pixmaps = Vec<(i32, i32, Vec<u8>)>;
type Props = HashMap<String, OwnedValue>;
type Layout = (i32, Props, Vec<OwnedValue>);

pub const ITEM_PATH: &str = "/StatusNotifierItem";
pub const MENU_PATH: &str = "/MenuBar";

/// What a menu entry is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Normal,
    Separator,
    /// A check box, ticked or not.
    Check(bool),
    /// One of a group of choices, chosen or not.
    Radio(bool),
}

/// One menu entry; the root's children are the menu. Ids must be unique (the root is 0).
/// Labels are plain text (an `_` shows as itself, no mnemonics).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub kind: Kind,
    pub children: Vec<MenuItem>,
}

/// An enabled, empty entry with id 0 (so `Look::default()` has a usable root).
impl Default for MenuItem {
    fn default() -> Self {
        Self { id: 0, label: String::new(), enabled: true, kind: Kind::Normal, children: vec![] }
    }
}

impl MenuItem {
    /// The menu's root with these entries.
    pub fn root(children: Vec<MenuItem>) -> Self {
        Self { id: 0, enabled: true, children, ..Default::default() }
    }
    /// An enabled entry.
    pub fn item(id: i32, label: impl Into<String>) -> Self {
        Self { id, label: label.into(), enabled: true, ..Default::default() }
    }
    /// A separator line.
    pub fn separator(id: i32) -> Self {
        Self { id, enabled: true, kind: Kind::Separator, ..Default::default() }
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    pub fn kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }
    pub fn children(mut self, children: Vec<MenuItem>) -> Self {
        self.children = children;
        self
    }
    /// The entry with this id, here or below.
    pub fn find(&self, id: i32) -> Option<&MenuItem> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(id))
    }
}

/// `Active`, `Passive` (the host may hide it) or `NeedsAttention` (shows the attention icon).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Active,
    Passive,
    NeedsAttention,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Active => "Active",
            Status::Passive => "Passive",
            Status::NeedsAttention => "NeedsAttention",
        }
    }
}

/// Everything the tray shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    /// The item's id (`maprisma-<app>`); fixed for the tray's life.
    pub id: String,
    /// `ApplicationStatus` (when empty), `Communications`, `SystemServices` or `Hardware`;
    /// fixed for the tray's life.
    pub category: String,
    pub title: String,
    pub status: Status,
    /// A theme icon name; empty when [`Look::icon_pixmap`] carries the pixels.
    pub icon_name: String,
    pub icon_pixmap: Pixmaps,
    pub attention_icon_name: String,
    pub attention_icon_pixmap: Pixmaps,
    /// The tooltip's icon name (empty: the icon's).
    pub tooltip_icon: String,
    /// The tooltip's icon pixels (for an icon the app draws itself).
    pub tooltip_pixmap: Pixmaps,
    pub tooltip_title: String,
    pub tooltip_body: String,
    /// Extra folder the host searches for the icon names (an AppImage's or tarball's bundled
    /// `share/icons`, see [`bundled_icons`]); empty when they are in the icon theme. Fixed for
    /// the tray's life (set it in the look given to [`start`]).
    pub icon_theme_path: String,
    pub menu: MenuItem,
}

/// The app's bundled icon folder for [`Look::icon_theme_path`] when the icons aren't in the
/// icon theme: `$APPDIR/usr/share/icons` (AppImage), else `share/icons` or `usr/share/icons`
/// in the program's folder or up to three folders above it (prefix installs, extracted
/// tarballs `app/bin/` → `app/share/icons`). A folder counts only when it has
/// `hicolor/scalable/apps/<marker>.svg`. Empty when none has it.
pub fn bundled_icons(marker: &str) -> String {
    let appdir = std::env::var("APPDIR").ok();
    let exe = std::env::current_exe().ok();
    find_bundled_icons(appdir.as_deref(), exe.as_deref(), marker)
}

fn find_bundled_icons(appdir: Option<&str>, exe: Option<&std::path::Path>, marker: &str) -> String {
    let has = |icons: &std::path::Path| icons.join(format!("hicolor/scalable/apps/{marker}.svg")).is_file();
    if let Some(dir) = appdir.filter(|d| !d.is_empty()) {
        let icons = std::path::Path::new(dir).join("usr/share/icons");
        if has(&icons) {
            return icons.to_string_lossy().into_owned();
        }
    }
    let Some(mut folder) = exe.and_then(std::path::Path::parent) else { return String::new() };
    for _ in 0..4 {
        for sub in ["share/icons", "usr/share/icons"] {
            let icons = folder.join(sub);
            if has(&icons) {
                return icons.to_string_lossy().into_owned();
            }
        }
        let Some(parent) = folder.parent() else { break };
        folder = parent;
    }
    String::new()
}

/// What the user did with the tray. More kinds may come: match with a `_` arm.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// Left click (`Activate`).
    Activate { x: i32, y: i32 },
    /// Middle click (`SecondaryActivate`).
    SecondaryActivate { x: i32, y: i32 },
    /// Mouse wheel over the icon.
    Scroll { delta: i32, orientation: String },
    /// A menu entry was clicked (its id).
    Menu(i32),
    /// The host is about to show the menu or a submenu (`AboutToShow`, `AboutToShowGroup`, an
    /// `opened` event), with that entry's id (0: the menu): a moment to read fresh state.
    MenuOpened(i32),
    /// The menu or a submenu was closed (a `closed` event), with that entry's id.
    MenuClosed(i32),
}

struct State {
    look: Look,
    revision: u32,
}

type Shared = Arc<Mutex<State>>;

fn owned<T: Into<Variant<'static>>>(value: T) -> OwnedValue {
    OwnedValue::try_from(value.into()).expect("plain values convert")
}

/// The dbusmenu properties of one entry, only [names] when given.
fn properties(item: &MenuItem, names: &[String]) -> Props {
    let mut props = Props::new();
    // `_` marks a mnemonic in dbusmenu: double it so labels show as written.
    props.insert("label".into(), owned(item.label.replace('_', "__")));
    props.insert("enabled".into(), owned(item.enabled));
    props.insert("visible".into(), owned(true));
    // Every property is always sent (defaults too), so a host updating an entry in place
    // drops an old submenu arrow or check box.
    let submenu = if item.children.is_empty() { "" } else { "submenu" };
    props.insert("children-display".into(), owned(submenu));
    let kind = if item.kind == Kind::Separator { "separator" } else { "standard" };
    props.insert("type".into(), owned(kind));
    let (toggle, state) = match item.kind {
        Kind::Check(on) => ("checkmark", i32::from(on)),
        Kind::Radio(on) => ("radio", i32::from(on)),
        Kind::Normal | Kind::Separator => ("", -1),
    };
    props.insert("toggle-type".into(), owned(toggle));
    props.insert("toggle-state".into(), owned(state));
    if !names.is_empty() {
        props.retain(|key, _| names.contains(key));
    }
    props
}

fn layout(item: &MenuItem, depth: i32, names: &[String]) -> Layout {
    let children = if depth == 0 {
        vec![]
    } else {
        let next = if depth < 0 { -1 } else { depth - 1 };
        item.children
            .iter()
            .map(|c| OwnedValue::try_from(Variant::new(layout(c, next, names))).expect("layout converts"))
            .collect()
    };
    (item.id, properties(item, names), children)
}

/// [item] and everything below it, depth first.
fn every(item: &MenuItem, visit: &mut impl FnMut(&MenuItem)) {
    visit(item);
    for child in &item.children {
        every(child, visit);
    }
}

struct Menu {
    state: Shared,
    tx: mpsc::UnboundedSender<Event>,
    /// The last `MenuOpened` sent: hosts announce one opening twice (Plasma: `AboutToShow` and
    /// an `opened` event), the app hears it once.
    opened: std::sync::Mutex<Option<(i32, std::time::Instant)>>,
}

/// Announcements of the same entry's opening this close together are one opening.
const SAME_OPENING: std::time::Duration = std::time::Duration::from_millis(500);

impl Menu {
    fn opened(&self, id: i32) {
        let mut last = self.opened.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|(seen, at)| seen == id && at.elapsed() < SAME_OPENING) {
            return;
        }
        *last = Some((id, std::time::Instant::now()));
        let _ = self.tx.send(Event::MenuOpened(id));
    }
    /// Closing the menu (0) or the entry last opened ends that opening; closing another
    /// submenu leaves it.
    fn closed(&self, id: i32) {
        let mut last = self.opened.lock().unwrap_or_else(|e| e.into_inner());
        if id == 0 || last.is_some_and(|(seen, _)| seen == id) {
            *last = None;
        }
        drop(last);
        let _ = self.tx.send(Event::MenuClosed(id));
    }
}

impl Menu {
    async fn dispatch(&self, id: i32, event: &str) -> bool {
        let s = self.state.lock().await;
        let Some(item) = s.look.menu.find(id) else { return false };
        match event {
            "clicked" if item.enabled && item.kind != Kind::Separator && id != 0 => {
                let _ = self.tx.send(Event::Menu(id));
            }
            "opened" => self.opened(id),
            "closed" => self.closed(id),
            _ => {}
        }
        true
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        vec![]
    }
    async fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        let s = self.state.lock().await;
        let item = s
            .look
            .menu
            .find(parent_id)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("Unknown menu ID".into()))?;
        Ok((s.revision, layout(item, recursion_depth, &property_names)))
    }
    /// An empty id list means every entry (dbusmenu spec).
    async fn get_group_properties(&self, ids: Vec<i32>, property_names: Vec<String>) -> Vec<(i32, Props)> {
        let s = self.state.lock().await;
        if ids.is_empty() {
            let mut all = vec![];
            every(&s.look.menu, &mut |i| all.push((i.id, properties(i, &property_names))));
            return all;
        }
        ids.iter()
            .filter_map(|id| s.look.menu.find(*id).map(|i| (*id, properties(i, &property_names))))
            .collect()
    }
    async fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        let s = self.state.lock().await;
        s.look
            .menu
            .find(id)
            .and_then(|i| properties(i, &[]).remove(&name))
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("Unknown menu property".into()))
    }
    async fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        self.dispatch(id, &event_id).await;
    }
    async fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        let mut errors = vec![];
        for (id, event, _, _) in events {
            if !self.dispatch(id, &event).await {
                errors.push(id);
            }
        }
        errors
    }
    /// Tells the app (it may read fresh state and update the menu) and asks the host to fetch
    /// this (sub)menu again (`true`), so it never shows one it fetched before a change.
    async fn about_to_show(&self, id: i32) -> bool {
        if self.state.lock().await.look.menu.find(id).is_none() {
            return false;
        }
        self.opened(id);
        true
    }
    /// One [`Event::MenuOpened`] for the group (its first known id; none without one); every
    /// known id needs an update (see `about_to_show`).
    async fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let s = self.state.lock().await;
        if let Some(first) = ids.iter().copied().find(|id| s.look.menu.find(*id).is_some()) {
            self.opened(first);
        }
        ids.into_iter().partition(|id| s.look.menu.find(*id).is_some())
    }
    #[zbus(signal)]
    async fn layout_updated(emitter: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}

struct Item {
    state: Shared,
    tx: mpsc::UnboundedSender<Event>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    async fn category(&self) -> String {
        let category = &self.state.lock().await.look.category;
        if category.is_empty() { "ApplicationStatus".into() } else { category.clone() }
    }
    #[zbus(property)]
    async fn id(&self) -> String {
        self.state.lock().await.look.id.clone()
    }
    #[zbus(property)]
    async fn title(&self) -> String {
        self.state.lock().await.look.title.clone()
    }
    #[zbus(property)]
    async fn status(&self) -> &str {
        self.state.lock().await.look.status.as_str()
    }
    /// `i` (INT32) as in KDE's org.kde.StatusNotifierItem.xml, which hosts check.
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }
    /// Plasma (Wayland) sends an activation token before a click; the window is raised with
    /// `maprisma_kit::present` instead, so it is only accepted (no error reply).
    fn provide_xdg_activation_token(&self, _token: String) {}
    #[zbus(property)]
    async fn icon_name(&self) -> String {
        self.state.lock().await.look.icon_name.clone()
    }
    #[zbus(property)]
    async fn icon_pixmap(&self) -> Pixmaps {
        self.state.lock().await.look.icon_pixmap.clone()
    }
    #[zbus(property)]
    async fn icon_theme_path(&self) -> String {
        self.state.lock().await.look.icon_theme_path.clone()
    }
    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Pixmaps {
        vec![]
    }
    #[zbus(property)]
    async fn attention_icon_name(&self) -> String {
        self.state.lock().await.look.attention_icon_name.clone()
    }
    #[zbus(property)]
    async fn attention_icon_pixmap(&self) -> Pixmaps {
        self.state.lock().await.look.attention_icon_pixmap.clone()
    }
    #[zbus(property)]
    fn attention_movie_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    async fn tool_tip(&self) -> (String, Pixmaps, String, String) {
        let s = self.state.lock().await;
        let look = &s.look;
        let icon = if look.tooltip_icon.is_empty() && look.tooltip_pixmap.is_empty() {
            look.icon_name.clone() // the bar icon, unless the tooltip has a picture of its own
        } else {
            look.tooltip_icon.clone()
        };
        (icon, look.tooltip_pixmap.clone(), look.tooltip_title.clone(), look.tooltip_body.clone())
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).expect("valid path")
    }
    fn activate(&self, x: i32, y: i32) {
        let _ = self.tx.send(Event::Activate { x, y });
    }
    fn secondary_activate(&self, x: i32, y: i32) {
        let _ = self.tx.send(Event::SecondaryActivate { x, y });
    }
    /// The host shows the exported menu itself.
    fn context_menu(&self, _x: i32, _y: i32) {}
    fn scroll(&self, delta: i32, orientation: String) {
        let _ = self.tx.send(Event::Scroll { delta, orientation });
    }
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_attention_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Which signals a change from [before] to [after] needs.
#[derive(Debug, Default, PartialEq, Eq)]
struct Changes {
    title: bool,
    icon: bool,
    attention: bool,
    status: bool,
    tooltip: bool,
    menu: bool,
    submenus: Vec<i32>,
}

fn changes(before: &Look, after: &Look) -> Changes {
    Changes {
        title: before.title != after.title,
        icon: before.icon_name != after.icon_name || before.icon_pixmap != after.icon_pixmap,
        attention: before.attention_icon_name != after.attention_icon_name
            || before.attention_icon_pixmap != after.attention_icon_pixmap,
        status: before.status != after.status,
        tooltip: before.tooltip_title != after.tooltip_title
            || before.tooltip_body != after.tooltip_body
            || before.tooltip_icon != after.tooltip_icon
            || before.tooltip_pixmap != after.tooltip_pixmap
            || (before.tooltip_icon.is_empty()
                && before.tooltip_pixmap.is_empty()
                && after.tooltip_pixmap.is_empty()
                && before.icon_name != after.icon_name),
        menu: before.menu != after.menu,
        submenus: changed_submenus(&before.menu, &after.menu),
    }
}

/// The submenus (not the root) whose entries differ: each gets its own `LayoutUpdated`, as
/// hosts (Plasma) refetch only the named parent.
fn changed_submenus(before: &MenuItem, after: &MenuItem) -> Vec<i32> {
    let mut ids = vec![];
    every(after, &mut |item| {
        if item.id != 0 && !item.children.is_empty() && before.find(item.id).map(|b| &b.children) != Some(&item.children) {
            ids.push(item.id);
        }
    });
    ids
}

/// The running tray: change what it shows with [`Tray::update`]. Dropping the last copy ends
/// the watcher registration (the connection and bus name go with it).
#[derive(Clone)]
pub struct Tray {
    connection: Connection,
    state: Shared,
    /// Taken for a whole update, signals included, so two updates never send theirs crossed;
    /// `state` itself is only held for the change (hosts' property reads go on meanwhile).
    updates: Arc<Mutex<()>>,
    _registration: Arc<Registration>,
}

struct Registration(tokio::task::AbortHandle);

impl Drop for Registration {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Tray {
    /// The session bus connection the tray is served on (also for the app's own calls).
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// A copy of what the tray shows now.
    pub async fn look(&self) -> Look {
        self.state.lock().await.look.clone()
    }

    /// Changes the look and sends the signals the change needs; nothing when nothing changed.
    /// Updates run one after the other, signals included (hosts take `NewStatus`'s argument as
    /// the status, so crossed signals would leave a wrong one).
    pub async fn update(&self, change: impl FnOnce(&mut Look)) -> zbus::Result<()> {
        let _one_at_a_time = self.updates.lock().await;
        let (what, revision, status) = {
            let mut s = self.state.lock().await;
            let before = s.look.clone();
            change(&mut s.look);
            // Fixed for the tray's life (hosts read them once).
            s.look.id = before.id.clone();
            s.look.category = before.category.clone();
            s.look.icon_theme_path = before.icon_theme_path.clone();
            let what = changes(&before, &s.look);
            if what.menu {
                s.revision = s.revision.wrapping_add(1);
            }
            (what, s.revision, s.look.status)
        };
        let item = SignalEmitter::new(&self.connection, ITEM_PATH)?;
        if what.title {
            Item::new_title(&item).await?;
        }
        if what.icon {
            Item::new_icon(&item).await?;
        }
        if what.attention {
            Item::new_attention_icon(&item).await?;
        }
        if what.status {
            Item::new_status(&item, status.as_str()).await?;
        }
        if what.tooltip {
            Item::new_tool_tip(&item).await?;
        }
        if what.menu {
            let menu = SignalEmitter::new(&self.connection, MENU_PATH)?;
            Menu::layout_updated(&menu, revision, 0).await?;
            for id in &what.submenus {
                Menu::layout_updated(&menu, revision, *id).await?;
            }
        }
        Ok(())
    }
}

/// Serves the tray under [bus_name] on the session bus and keeps it registered with the
/// StatusNotifierWatcher. `Ok(None)` when another process already owns [bus_name] (one tray
/// per session: this one should end); other failures (bad name, no bus) are errors.
pub async fn start(bus_name: &str, look: Look) -> zbus::Result<Option<(Tray, mpsc::UnboundedReceiver<Event>)>> {
    start_on(zbus::connection::Builder::session()?, bus_name, look).await
}

/// [`start`] on a connection being built (another bus, for tests).
pub async fn start_on(
    builder: zbus::connection::Builder<'_>,
    bus_name: &str,
    look: Look,
) -> zbus::Result<Option<(Tray, mpsc::UnboundedReceiver<Event>)>> {
    let state = Arc::new(Mutex::new(State { look, revision: 1 }));
    let (tx, rx) = mpsc::unbounded_channel();
    let connection = builder
        .serve_at(ITEM_PATH, Item { state: state.clone(), tx: tx.clone() })?
        .serve_at(MENU_PATH, Menu { state: state.clone(), tx, opened: Default::default() })?
        .build()
        .await?;
    match connection.request_name_with_flags(bus_name, zbus::fdo::RequestNameFlags::DoNotQueue.into()).await {
        Ok(_) => {}
        Err(zbus::Error::NameTaken) => return Ok(None),
        Err(error) => return Err(error),
    }
    let task = tokio::spawn(watch::keep_registered(connection.clone(), bus_name.to_string()));
    let registration = Arc::new(Registration(task.abort_handle()));
    let updates = Arc::new(Mutex::new(()));
    Ok(Some((Tray { connection, state, updates, _registration: registration }, rx)))
}

#[cfg(test)]
mod test_bus;

#[cfg(test)]
mod tests {
    use super::*;

    fn menu() -> MenuItem {
        MenuItem::root(vec![
            MenuItem::item(1, "Open"),
            MenuItem::separator(2),
            MenuItem::item(3, "Mode").children(vec![
                MenuItem::item(4, "A").kind(Kind::Radio(true)),
                MenuItem::item(5, "B").kind(Kind::Radio(false)),
            ]),
            MenuItem::item(6, "Pause").kind(Kind::Check(false)).enabled(false),
        ])
    }

    #[test]
    fn menu_properties_follow_the_dbusmenu_spec() {
        let m = menu();
        let p = properties(m.find(2).unwrap(), &[]);
        assert_eq!(p["type"], owned("separator"));
        let p = properties(m.find(3).unwrap(), &[]);
        assert_eq!(p["children-display"], owned("submenu"));
        let p = properties(m.find(4).unwrap(), &[]);
        assert_eq!((p["toggle-type"].clone(), p["toggle-state"].clone()), (owned("radio"), owned(1i32)));
        let p = properties(m.find(6).unwrap(), &[]);
        assert_eq!((p["toggle-type"].clone(), p["toggle-state"].clone(), p["enabled"].clone()), (owned("checkmark"), owned(0i32), owned(false)));
        // Defaults are sent too, so an entry updated in place loses an old arrow or check box.
        let p = properties(m.find(1).unwrap(), &[]);
        assert_eq!(p["type"], owned("standard"));
        assert_eq!((p["toggle-type"].clone(), p["toggle-state"].clone()), (owned(""), owned(-1i32)));
        assert_eq!(p["children-display"], owned(""));
        // `_` is literal (dbusmenu mnemonics need it doubled).
        let p = properties(&MenuItem::item(9, "work_desk"), &[]);
        assert_eq!(p["label"], owned("work__desk"));
        // A default root is enabled (else hosts grey out the whole menu).
        assert!(Look::default().menu.enabled);
        // Only the asked-for names.
        let p = properties(m.find(1).unwrap(), &["label".into()]);
        assert_eq!(p.keys().collect::<Vec<_>>(), vec!["label"]);
        // Depth 1 lists the children without theirs.
        let (id, _, children) = layout(&m, 1, &[]);
        assert_eq!((id, children.len()), (0, 4));
        let sub: Layout = children[2].clone().try_into().unwrap();
        assert!(sub.2.is_empty());
        let (_, _, all) = layout(&m, -1, &[]);
        let sub: Layout = all[2].clone().try_into().unwrap();
        assert_eq!(sub.2.len(), 2);
    }

    #[test]
    fn bundled_icons_are_found_where_installs_put_them() {
        let root = std::env::temp_dir().join(format!("kit-tray-icons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mark = |icons: &std::path::Path| {
            let apps = icons.join("hicolor/scalable/apps");
            std::fs::create_dir_all(&apps).unwrap();
            std::fs::write(apps.join("app-idle.svg"), "<svg/>").unwrap();
        };
        // Extracted tarball: app/bin/tray → app/share/icons.
        let tarball = root.join("app");
        mark(&tarball.join("share/icons"));
        let exe = tarball.join("bin/tray");
        assert_eq!(find_bundled_icons(None, Some(&exe), "app-idle"), tarball.join("share/icons").to_string_lossy());
        // Without the marker icon the folder doesn't count.
        assert_eq!(find_bundled_icons(None, Some(&exe), "other"), "");
        // AppImage: $APPDIR/usr/share/icons comes first.
        let appdir = root.join("squashfs");
        mark(&appdir.join("usr/share/icons"));
        assert_eq!(
            find_bundled_icons(Some(appdir.to_str().unwrap()), Some(&exe), "app-idle"),
            appdir.join("usr/share/icons").to_string_lossy()
        );
        // An empty APPDIR is ignored; no program path: nothing.
        assert_eq!(find_bundled_icons(Some(""), Some(&exe), "app-idle"), tarball.join("share/icons").to_string_lossy());
        assert_eq!(find_bundled_icons(None, None, "app-idle"), "");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_needed_signals() {
        let a = Look { id: "x".into(), icon_name: "a".into(), tooltip_title: "T".into(), menu: menu(), ..Default::default() };
        assert_eq!(changes(&a, &a), Changes::default());
        let mut b = a.clone();
        b.tooltip_body = "now".into();
        assert_eq!(changes(&a, &b), Changes { tooltip: true, ..Default::default() });
        let mut b = a.clone();
        b.icon_name = "b".into();
        // The tooltip shows the icon too while it has none of its own.
        assert_eq!(changes(&a, &b), Changes { icon: true, tooltip: true, ..Default::default() });
        let mut b = a.clone();
        b.tooltip_icon = "own".into();
        let mut c = b.clone();
        c.icon_name = "b".into();
        assert_eq!(changes(&b, &c), Changes { icon: true, ..Default::default() });
        let mut b = a.clone();
        b.icon_pixmap = vec![(1, 1, vec![255, 0, 0, 0])];
        assert_eq!(changes(&a, &b), Changes { icon: true, ..Default::default() });
        let mut b = a.clone();
        b.tooltip_pixmap = vec![(1, 1, vec![255, 0, 0, 0])];
        assert_eq!(changes(&a, &b), Changes { tooltip: true, ..Default::default() });
        let mut b = a.clone();
        b.status = Status::NeedsAttention;
        assert_eq!(changes(&a, &b), Changes { status: true, ..Default::default() });
        let mut b = a.clone();
        b.menu.children[0].enabled = false;
        assert_eq!(changes(&a, &b), Changes { menu: true, ..Default::default() });
        let mut b = a.clone();
        b.title = "New".into();
        assert_eq!(changes(&a, &b), Changes { title: true, ..Default::default() });
        // A changed submenu is named (hosts refetch only the named parent).
        let mut b = a.clone();
        b.menu.children[2].children[1].kind = Kind::Radio(true);
        assert_eq!(changes(&a, &b), Changes { menu: true, submenus: vec![3], ..Default::default() });
        // A tooltip with a picture of its own doesn't follow the bar icon.
        let mut p = a.clone();
        p.tooltip_pixmap = vec![(1, 1, vec![255, 0, 0, 0])];
        let mut q = p.clone();
        q.icon_name = "b".into();
        assert_eq!(changes(&p, &q), Changes { icon: true, ..Default::default() });
    }

    /// The next event, failing the test (not hanging it) when none comes.
    async fn recv(events: &mut mpsc::UnboundedReceiver<Event>) -> Option<Event> {
        tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()).await.expect("no event came")
    }

    /// The whole round trip on a private bus: properties, a click, a menu entry, an update
    /// with its signal, and one tray per bus name.
    #[tokio::test(flavor = "current_thread")]
    async fn serves_clicks_menu_and_updates_on_a_bus() {
        use futures_util::StreamExt;
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let builder = || zbus::connection::Builder::address(address.as_str()).unwrap();
        let look = Look {
            id: "maprisma-test".into(),
            title: "Test".into(),
            icon_name: "icon".into(),
            tooltip_title: "Test".into(),
            tooltip_body: "idle".into(),
            menu: menu(),
            ..Default::default()
        };
        let (tray, mut events) = start_on(builder(), "test.Tray", look.clone()).await.unwrap().unwrap();
        // A second tray with the same name ends.
        assert!(start_on(builder(), "test.Tray", look).await.unwrap().is_none());
        let host = builder().build().await.unwrap();
        // As a panel host does: properties read fresh (SNI sends no PropertiesChanged).
        let item: zbus::Proxy = zbus::proxy::Builder::new(&host)
            .destination("test.Tray")
            .unwrap()
            .path(ITEM_PATH)
            .unwrap()
            .interface("org.kde.StatusNotifierItem")
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let id: String = item.get_property("Id").await.unwrap();
        assert_eq!(id, "maprisma-test");
        // WindowId is INT32 ("i") as in KDE's interface XML.
        let props = zbus::fdo::PropertiesProxy::builder(&host).destination("test.Tray").unwrap().path(ITEM_PATH).unwrap().build().await.unwrap();
        let all = props.get_all(zbus::names::InterfaceName::from_static_str("org.kde.StatusNotifierItem").unwrap()).await.unwrap();
        assert_eq!(all["WindowId"].value_signature().to_string(), "i");
        item.call::<_, _, ()>("ProvideXdgActivationToken", &("token",)).await.unwrap();
        let category: String = item.get_property("Category").await.unwrap();
        assert_eq!(category, "ApplicationStatus", "the default");
        let tip: (String, Pixmaps, String, String) = item.get_property("ToolTip").await.unwrap();
        assert_eq!((tip.0.as_str(), tip.2.as_str(), tip.3.as_str()), ("icon", "Test", "idle"));
        item.call::<_, _, ()>("Activate", &(3i32, 4i32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::Activate { x: 3, y: 4 }));
        let menu_proxy = zbus::Proxy::new(&host, "test.Tray", MENU_PATH, "com.canonical.dbusmenu").await.unwrap();
        let data = OwnedValue::try_from(Variant::from(0i32)).unwrap();
        menu_proxy.call::<_, _, ()>("Event", &(1i32, "clicked", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::Menu(1)));
        // A disabled entry and a separator send nothing; an unknown id is an error in a group.
        menu_proxy.call::<_, _, ()>("Event", &(6i32, "clicked", &data, 0u32)).await.unwrap();
        menu_proxy.call::<_, _, ()>("Event", &(2i32, "clicked", &data, 0u32)).await.unwrap();
        let errors: Vec<i32> = menu_proxy.call("EventGroup", &(vec![(99i32, "clicked", &data, 0u32)],)).await.unwrap();
        assert_eq!(errors, vec![99]);
        // An empty id list asks for every entry.
        let all: Vec<(i32, Props)> = menu_proxy.call("GetGroupProperties", &(Vec::<i32>::new(), Vec::<String>::new())).await.unwrap();
        assert_eq!(all.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4, 5, 6]);
        let path: String = item.get_property("IconThemePath").await.unwrap();
        assert_eq!(path, "");
        assert!(events.try_recv().is_err());
        // Opening and closing the menu.
        // The host fetches the (sub)menu again, so a changed submenu never shows stale.
        let refetch: bool = menu_proxy.call("AboutToShow", &(3i32,)).await.unwrap();
        assert!(refetch);
        assert_eq!(recv(&mut events).await, Some(Event::MenuOpened(3)));
        menu_proxy.call::<_, _, ()>("Event", &(3i32, "closed", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuClosed(3)));
        let group: (Vec<i32>, Vec<i32>) = menu_proxy.call("AboutToShowGroup", &(vec![99i32, 3],)).await.unwrap();
        assert_eq!(group, (vec![3], vec![99]));
        assert_eq!(recv(&mut events).await, Some(Event::MenuOpened(3)));
        menu_proxy.call::<_, _, ()>("Event", &(3i32, "closed", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuClosed(3)));
        // Unknown ids: no refetch, no event.
        let refetch: bool = menu_proxy.call("AboutToShow", &(99i32,)).await.unwrap();
        assert!(!refetch);
        let group: (Vec<i32>, Vec<i32>) = menu_proxy.call("AboutToShowGroup", &(vec![99i32],)).await.unwrap();
        assert_eq!(group, (vec![], vec![99]));
        let _: (Vec<i32>, Vec<i32>) = menu_proxy.call("AboutToShowGroup", &(Vec::<i32>::new(),)).await.unwrap();
        // Plasma: AboutToShow(0) and an "opened" event for one opening: heard once.
        let _: bool = menu_proxy.call("AboutToShow", &(0i32,)).await.unwrap();
        menu_proxy.call::<_, _, ()>("Event", &(0i32, "opened", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuOpened(0)));
        menu_proxy.call::<_, _, ()>("Event", &(0i32, "closed", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuClosed(0)));
        // Another submenu closing doesn't end this opening: "opened" for it is still the same one.
        let _: bool = menu_proxy.call("AboutToShow", &(3i32,)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuOpened(3)));
        menu_proxy.call::<_, _, ()>("Event", &(6i32, "closed", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuClosed(6)));
        menu_proxy.call::<_, _, ()>("Event", &(3i32, "opened", &data, 0u32)).await.unwrap();
        menu_proxy.call::<_, _, ()>("Event", &(0i32, "closed", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuClosed(0)), "a second MenuOpened(3) came");
        // Closed and opened again: a new opening.
        menu_proxy.call::<_, _, ()>("Event", &(0i32, "opened", &data, 0u32)).await.unwrap();
        assert_eq!(recv(&mut events).await, Some(Event::MenuOpened(0)));
        assert!(events.try_recv().is_err(), "an unknown id sent an event");
        // An update sends NewToolTip and the new text is served.
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.kde.StatusNotifierItem")
            .unwrap()
            .build();
        let mut signals = zbus::MessageStream::for_match_rule(rule, &host, Some(8)).await.unwrap();
        tray.update(|l| l.tooltip_body = "busy".into()).await.unwrap();
        let signal = tokio::time::timeout(std::time::Duration::from_secs(2), signals.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(signal.header().member().unwrap().as_str(), "NewToolTip");
        let tip: (String, Pixmaps, String, String) = item.get_property("ToolTip").await.unwrap();
        assert_eq!(tip.3, "busy");
        // The menu's revision moves with a menu change.
        let (rev1, _): (u32, Layout) = menu_proxy.call("GetLayout", &(0i32, -1i32, Vec::<String>::new())).await.unwrap();
        tray.update(|l| l.menu.children[0].label = "Close".into()).await.unwrap();
        let (rev2, _): (u32, Layout) = menu_proxy.call("GetLayout", &(0i32, -1i32, Vec::<String>::new())).await.unwrap();
        assert_ne!(rev1, rev2);
        // A status change sends NewStatus with the new status, a menu change LayoutUpdated.
        tray.update(|l| {
            l.status = Status::NeedsAttention;
            l.menu.children[0].label = "Open".into();
        })
        .await
        .unwrap();
        let signal = tokio::time::timeout(std::time::Duration::from_secs(2), signals.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(signal.header().member().unwrap().as_str(), "NewStatus");
        assert_eq!(signal.body().deserialize::<String>().unwrap(), "NeedsAttention");
        let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).member("LayoutUpdated").unwrap().build();
        let mut layout_signals = zbus::MessageStream::for_match_rule(rule, &host, Some(8)).await.unwrap();
        tray.update(|l| l.menu.children[0].label = "Show".into()).await.unwrap();
        let signal = tokio::time::timeout(std::time::Duration::from_secs(2), layout_signals.next()).await.unwrap().unwrap().unwrap();
        let (revision, parent): (u32, i32) = signal.body().deserialize().unwrap();
        assert_eq!((revision, parent), (rev2 + 2, 0));
        // A submenu change also names the submenu.
        tray.update(|l| l.menu.children[2].children[1].kind = Kind::Radio(true)).await.unwrap();
        let mut parents = vec![];
        for _ in 0..2 {
            let signal = tokio::time::timeout(std::time::Duration::from_secs(2), layout_signals.next()).await.unwrap().unwrap().unwrap();
            parents.push(signal.body().deserialize::<(u32, i32)>().unwrap().1);
        }
        assert_eq!(parents, vec![0, 3]);
        // The tooltip's own picture is not hidden behind the bar icon's name.
        tray.update(|l| l.tooltip_pixmap = vec![(1, 1, vec![255, 0, 0, 0])]).await.unwrap();
        let tip: (String, Pixmaps, String, String) = item.get_property("ToolTip").await.unwrap();
        assert_eq!((tip.0.as_str(), tip.1.len()), ("", 1));
        // The icon folder is fixed for the tray's life.
        tray.update(|l| l.icon_theme_path = "/elsewhere".into()).await.unwrap();
        assert_eq!(tray.look().await.icon_theme_path, "");
        // Dropping the tray frees its bus name for a new one.
        drop((tray, events));
        let mut again = None;
        for _ in 0..40 {
            again = start_on(builder(), "test.Tray", Look::default()).await.unwrap();
            if again.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(again.is_some(), "the bus name stayed taken");
        // A bad bus name is an error, not "another tray runs".
        assert!(start_on(builder(), "no-dot", Look::default()).await.is_err());
    }
}
