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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub kind: Kind,
    pub children: Vec<MenuItem>,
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
    /// `share/icons`, see [`bundled_icons`]); empty when they are in the icon theme.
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
    props.insert("label".into(), owned(item.label.clone()));
    props.insert("enabled".into(), owned(item.enabled));
    props.insert("visible".into(), owned(true));
    if !item.children.is_empty() {
        props.insert("children-display".into(), owned("submenu"));
    }
    match item.kind {
        Kind::Normal => {}
        Kind::Separator => {
            props.insert("type".into(), owned("separator"));
        }
        Kind::Check(on) | Kind::Radio(on) => {
            let kind = if matches!(item.kind, Kind::Check(_)) { "checkmark" } else { "radio" };
            props.insert("toggle-type".into(), owned(kind));
            props.insert("toggle-state".into(), owned(i32::from(on)));
        }
    }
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
}

impl Menu {
    async fn dispatch(&self, id: i32, event: &str) -> bool {
        let s = self.state.lock().await;
        let Some(item) = s.look.menu.find(id) else { return false };
        match event {
            "clicked" if item.enabled && item.kind != Kind::Separator && id != 0 => {
                let _ = self.tx.send(Event::Menu(id));
            }
            "opened" => {
                let _ = self.tx.send(Event::MenuOpened(id));
            }
            "closed" => {
                let _ = self.tx.send(Event::MenuClosed(id));
            }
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
    /// Tells the app (it may read fresh state and update the menu); the layout stays as it is
    /// for this showing (`false`), an update sends `LayoutUpdated` anyway.
    async fn about_to_show(&self, id: i32) -> bool {
        let _ = self.tx.send(Event::MenuOpened(id));
        false
    }
    /// One [`Event::MenuOpened`] for the group (its first known id, else 0).
    async fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let s = self.state.lock().await;
        let first = ids.iter().copied().find(|id| s.look.menu.find(*id).is_some()).unwrap_or(0);
        let _ = self.tx.send(Event::MenuOpened(first));
        (vec![], ids.into_iter().filter(|id| s.look.menu.find(*id).is_none()).collect())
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
    #[zbus(property)]
    fn window_id(&self) -> u32 {
        0
    }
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
        let icon = if look.tooltip_icon.is_empty() { look.icon_name.clone() } else { look.tooltip_icon.clone() };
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
            || (before.tooltip_icon.is_empty() && before.icon_name != after.icon_name),
        menu: before.menu != after.menu,
    }
}

/// The running tray: change what it shows with [`Tray::update`].
#[derive(Clone)]
pub struct Tray {
    connection: Connection,
    state: Shared,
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
    pub async fn update(&self, change: impl FnOnce(&mut Look)) -> zbus::Result<()> {
        let (what, revision, status) = {
            let mut s = self.state.lock().await;
            let before = s.look.clone();
            change(&mut s.look);
            // Fixed for the tray's life (hosts read them once).
            s.look.id = before.id.clone();
            s.look.category = before.category.clone();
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
            Menu::layout_updated(&SignalEmitter::new(&self.connection, MENU_PATH)?, revision, 0).await?;
        }
        Ok(())
    }
}

/// Serves the tray under [bus_name] on the session bus and keeps it registered with the
/// StatusNotifierWatcher. `Ok(None)` when another process already owns [bus_name] (one tray
/// per session: this one should end).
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
        .serve_at(MENU_PATH, Menu { state: state.clone(), tx })?
        .build()
        .await?;
    if connection
        .request_name_with_flags(bus_name, zbus::fdo::RequestNameFlags::DoNotQueue.into())
        .await
        .is_err()
    {
        return Ok(None);
    }
    tokio::spawn(watch::keep_registered(connection.clone(), bus_name.to_string()));
    Ok(Some((Tray { connection, state }, rx)))
}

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
    }

    /// The whole round trip on a private bus: properties, a click, a menu entry, an update
    /// with its signal, and one tray per bus name.
    #[tokio::test(flavor = "current_thread")]
    async fn serves_clicks_menu_and_updates_on_a_bus() {
        use futures_util::StreamExt;
        let Some((mut daemon, address)) = private_bus() else { return };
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
        let category: String = item.get_property("Category").await.unwrap();
        assert_eq!(category, "ApplicationStatus", "the default");
        let tip: (String, Pixmaps, String, String) = item.get_property("ToolTip").await.unwrap();
        assert_eq!((tip.0.as_str(), tip.2.as_str(), tip.3.as_str()), ("icon", "Test", "idle"));
        item.call::<_, _, ()>("Activate", &(3i32, 4i32)).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::Activate { x: 3, y: 4 }));
        let menu_proxy = zbus::Proxy::new(&host, "test.Tray", MENU_PATH, "com.canonical.dbusmenu").await.unwrap();
        let data = OwnedValue::try_from(Variant::from(0i32)).unwrap();
        menu_proxy.call::<_, _, ()>("Event", &(1i32, "clicked", &data, 0u32)).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::Menu(1)));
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
        let _: bool = menu_proxy.call("AboutToShow", &(0i32,)).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::MenuOpened(0)));
        let _: (Vec<i32>, Vec<i32>) = menu_proxy.call("AboutToShowGroup", &(vec![99i32, 3],)).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::MenuOpened(3)));
        menu_proxy.call::<_, _, ()>("Event", &(0i32, "opened", &data, 0u32)).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::MenuOpened(0)));
        menu_proxy.call::<_, _, ()>("Event", &(0i32, "closed", &data, 0u32)).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::MenuClosed(0)));
        assert!(events.try_recv().is_err());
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
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    fn private_bus() -> Option<(std::process::Child, String)> {
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .ok()?;
        let mut address = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(daemon.stdout.take()?), &mut address).ok()?;
        Some((daemon, address.trim().to_string()))
    }
}
