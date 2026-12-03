//! StatusNotifierItem (SNI) and DBusMenu platform glue for Linux (GNOME, KDE, etc.).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use unicode_width::UnicodeWidthChar;
use zbus::fdo;
use zbus::interface;
use zvariant::{ObjectPath, OwnedValue, Value};

use super::*;

type Properties = HashMap<String, OwnedValue>;
type ItemProperties = (i32, Properties);
type LayoutGroup = (i32, Properties, Vec<OwnedValue>);

// Leave room for system decoration and larger fonts on small screens. Bound
// each submenu too, since Qt can turn any sufficiently tall menu into columns.
// 50% wider than the original 40 so quota rows fit unabridged.
const MAX_LABEL_WIDTH: usize = 60;
const MAX_MENU_ROWS: usize = 12;

#[derive(Clone, PartialEq, Eq, Hash)]
enum ItemKind {
    Title,
    Section,
    Line,
    Action(MenuAction),
    Separator,
    Overflow,
    Page(usize),
}

type ItemKey = (i32, ItemKind, usize);

struct MenuRow {
    properties: Properties,
    children: Vec<i32>,
    action: Option<MenuAction>,
}

struct ExportedMenu {
    rows: HashMap<i32, MenuRow>,
    ids: HashMap<ItemKey, i32>,
}

impl Default for ExportedMenu {
    fn default() -> Self {
        Self {
            rows: HashMap::from([(0, submenu(None, Vec::new()))]),
            ids: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct LinuxMenuState {
    view: Option<MenuView>,
    menu: ExportedMenu,
    last_id: i32,
    revision: u32,
}

#[derive(Default)]
struct MenuChanges {
    layout_revision: Option<u32>,
    layout_parents: Vec<i32>,
    properties: Vec<ItemProperties>,
}

#[derive(Default)]
struct TrayChanges {
    menu: MenuChanges,
    status: Option<&'static str>,
    icon: bool,
    tooltip: bool,
}

impl LinuxMenuState {
    fn update(&mut self, view: Option<MenuView>) -> TrayChanges {
        let mut builder = MenuBuilder {
            previous_ids: &self.menu.ids,
            last_id: &mut self.last_id,
            menu: ExportedMenu::default(),
            occurrences: HashMap::new(),
        };
        if let Some(view) = &view {
            builder.build(&view.items);
        }
        let menu = builder.menu;
        let mut changes = TrayChanges::default();
        for (id, row) in &menu.rows {
            if let Some(old) = self.menu.rows.get(id) {
                // Qt fetches only one level per layout request. Invalidate
                // each surviving parent with changed children, including
                // submenus the importer may already have cached.
                if old.children != row.children {
                    changes.menu.layout_parents.push(*id);
                }
                // A retained ID has the same kind and click target. Only its
                // label can change, so no property removals are needed.
                if let Some(label) = row.properties.get("label")
                    && Some(label) != old.properties.get("label")
                {
                    changes
                        .menu
                        .properties
                        .push((*id, HashMap::from([("label".into(), label.clone())])));
                }
            }
        }
        if !changes.menu.layout_parents.is_empty() {
            self.revision = self.revision.wrapping_add(1);
            changes.menu.layout_revision = Some(self.revision);
            changes.menu.layout_parents.sort_unstable();
        }
        changes.menu.properties.sort_unstable_by_key(|(id, _)| *id);
        changes.icon = self.view.as_ref().map(|v| v.glyph) != view.as_ref().map(|v| v.glyph);
        changes.tooltip = tooltip(&self.view) != tooltip(&view);
        if self.view.is_some() != view.is_some() {
            changes.status = Some(if view.is_some() { "Active" } else { "Passive" });
        }
        self.view = view;
        self.menu = menu;
        changes
    }
}

fn tooltip(view: &Option<MenuView>) -> String {
    bounded_label(view.as_ref().map_or("Mast", |v| v.tooltip.as_str()), 0)
}

fn bounded_label(text: &str, indent: usize) -> String {
    let chars = text
        .split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|word| !word.is_empty())
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1);
    let indent = indent.min(4);
    let mut label = " ".repeat(indent);
    let mut width = indent;
    for ch in chars {
        // Charge at least one unit for combining and zero-width characters.
        let ch_width = ch.width().unwrap_or(0).max(1);
        if width + ch_width > MAX_LABEL_WIDTH {
            if width == MAX_LABEL_WIDTH || label.ends_with(' ') {
                label.pop();
            }
            label.push('…');
            break;
        }
        width += ch_width;
        label.push(ch);
    }
    label
}

fn str_val(s: impl Into<String>) -> OwnedValue {
    OwnedValue::try_from(Value::from(s.into())).unwrap()
}

fn bool_val(b: bool) -> OwnedValue {
    OwnedValue::from(b)
}

/// Convert straight-alpha RGBA bytes to network byte order ARGB32 (big-endian: A, R, G, B)
/// as specified by the FreeDesktop StatusNotifierItem standard.
pub(crate) fn rgba_to_argb32_be(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for chunk in rgba.as_chunks::<4>().0 {
        let (r, g, b, a) = (chunk[0], chunk[1], chunk[2], chunk[3]);
        out.extend_from_slice(&[a, r, g, b]);
    }
    out
}

fn submenu(label: Option<String>, children: Vec<i32>) -> MenuRow {
    let mut properties = HashMap::from([("children-display".into(), str_val("submenu"))]);
    if let Some(label) = label {
        properties.insert("label".into(), str_val(label));
    }
    MenuRow {
        properties,
        children,
        action: None,
    }
}

struct MenuBuilder<'a> {
    previous_ids: &'a HashMap<ItemKey, i32>,
    last_id: &'a mut i32,
    menu: ExportedMenu,
    occurrences: HashMap<(i32, ItemKind), usize>,
}

impl MenuBuilder<'_> {
    fn insert(&mut self, parent: i32, kind: ItemKind, row: MenuRow) -> i32 {
        let occurrence = self.occurrences.entry((parent, kind.clone())).or_default();
        // Qt caches actions by ID and deletes them when removed from their
        // old menu. Give rows a fresh ID if they move to another parent.
        let key = (parent, kind, *occurrence);
        *occurrence += 1;
        let id = self.previous_ids.get(&key).copied().unwrap_or_else(|| {
            *self.last_id = self
                .last_id
                .checked_add(1)
                .expect("DBusMenu item IDs exhausted");
            *self.last_id
        });
        self.menu.ids.insert(key, id);
        self.menu.rows.insert(id, row);
        id
    }

    fn build(&mut self, items: &[Item]) {
        let usage_start = items
            .iter()
            .position(|item| matches!(item, Item::Section(text) if text == USAGE_SECTION));
        let children = match usage_start {
            Some(start) if items.len() > MAX_MENU_ROWS => self.pinned_usage(items, start),
            _ if items.len() <= MAX_MENU_ROWS => self.leaves(0, items),
            _ => {
                // Keep the heading and first few actions immediately reachable,
                // along with the trailing Open Mast action.
                let head = MAX_MENU_ROWS - 2;
                let tail = items.len() - 1;
                let mut rows = self.leaves(0, &items[..head]);
                rows.push(self.add_submenu(
                    0,
                    ItemKind::Overflow,
                    "More items…".into(),
                    &items[head..tail],
                    head,
                ));
                rows.extend(self.leaves(0, &items[tail..]));
                rows
            }
        };
        self.menu.rows.insert(0, submenu(None, children));
    }

    /// Top level: title, every usage row, then "More items…" for everything
    /// else, with Open and Quit last. Usage is never paged or truncated.
    fn pinned_usage(&mut self, items: &[Item], start: usize) -> Vec<i32> {
        let end = items[start..]
            .iter()
            .position(|item| matches!(item, Item::Separator))
            .map_or(items.len(), |at| start + at);
        let is_essential = |item: &Item| {
            matches!(
                item,
                Item::Action { action: MenuAction::OpenMast | MenuAction::Quit, label }
                    if !label.contains("more in Mast")
            )
        };
        let mut top = Vec::new();
        let mut more = Vec::new();
        let mut essential = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if (start..end).contains(&index) || (index == 0 && matches!(item, Item::Title(_))) {
                top.push(item.clone());
            } else if is_essential(item) {
                essential.push(item.clone());
            } else if !matches!(item, Item::Separator)
                || more.last().is_some_and(|last| !matches!(last, Item::Separator))
            {
                more.push(item.clone());
            }
        }
        if matches!(more.last(), Some(Item::Separator)) {
            more.pop();
        }
        let mut rows = self.leaves(0, &top);
        if !more.is_empty() {
            rows.push(self.add_submenu(0, ItemKind::Overflow, "More items…".into(), &more, 0));
        }
        rows.extend(self.leaves(0, &essential));
        rows
    }

    fn add_submenu(
        &mut self,
        parent: i32,
        kind: ItemKind,
        label: String,
        items: &[Item],
        offset: usize,
    ) -> i32 {
        let id = self.insert(parent, kind, submenu(Some(label), Vec::new()));
        let children = self.pages(id, items, offset);
        self.menu
            .rows
            .get_mut(&id)
            .expect("submenu in menu")
            .children = children;
        id
    }

    fn pages(&mut self, parent: i32, items: &[Item], offset: usize) -> Vec<i32> {
        if items.len() <= MAX_MENU_ROWS {
            return self.leaves(parent, items);
        }

        let mut page_size = MAX_MENU_ROWS;
        while items.len().div_ceil(page_size) > MAX_MENU_ROWS {
            page_size *= MAX_MENU_ROWS;
        }
        items
            .chunks(page_size)
            .enumerate()
            .map(|(index, page)| {
                let start = offset + index * page_size;
                let end = start + page.len();
                let label = bounded_label(&format!("Items {}–{end}", start + 1), 0);
                self.add_submenu(parent, ItemKind::Page(start), label, page, start)
            })
            .collect()
    }

    fn leaves(&mut self, parent: i32, items: &[Item]) -> Vec<i32> {
        items
            .iter()
            .map(|item| {
                let (kind, label, indent) = match item {
                    Item::Title(text) => (ItemKind::Title, text.as_str(), 0),
                    Item::Section(text) => (ItemKind::Section, text.as_str(), 0),
                    Item::Line { text, indent } => {
                        (ItemKind::Line, text.text.as_str(), usize::from(*indent) * 2)
                    }
                    Item::Chat { chat_id, text } => (
                        ItemKind::Action(MenuAction::OpenChat(chat_id.clone())),
                        text.text.as_str(),
                        0,
                    ),
                    Item::Action { action, label } => {
                        let indent = label.len() - label.trim_start_matches(' ').len();
                        (ItemKind::Action(action.clone()), label.as_str(), indent)
                    }
                    Item::Separator => (ItemKind::Separator, "", 0),
                };
                let action = match &kind {
                    ItemKind::Action(action) => Some(action.clone()),
                    _ => None,
                };
                let mut properties = HashMap::from([
                    ("visible".into(), bool_val(true)),
                    ("enabled".into(), bool_val(action.is_some())),
                ]);
                if kind == ItemKind::Separator {
                    properties.insert("type".into(), str_val("separator"));
                } else {
                    properties.insert("label".into(), str_val(bounded_label(label, indent)));
                }
                self.insert(
                    parent,
                    kind,
                    MenuRow {
                        properties,
                        children: Vec::new(),
                        action,
                    },
                )
            })
            .collect()
    }
}

impl ExportedMenu {
    fn layout(&self, id: i32, depth: i32, names: &[String]) -> Option<LayoutGroup> {
        let row = self.rows.get(&id)?;
        let children = if depth == 0 {
            Vec::new()
        } else {
            let child_depth = if depth > 0 { depth - 1 } else { depth };
            row.children
                .iter()
                .map(|child| {
                    let layout = self
                        .layout(*child, child_depth, names)
                        .expect("child in menu");
                    OwnedValue::try_from(Value::from(layout)).unwrap()
                })
                .collect()
        };
        Some((id, filtered_properties(row, names), children))
    }
}

fn filtered_properties(row: &MenuRow, names: &[String]) -> Properties {
    row.properties
        .iter()
        .filter(|(name, _)| names.is_empty() || names.contains(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[derive(Clone)]
pub struct StatusNotifierItemInterface {
    state: Arc<Mutex<LinuxMenuState>>,
    event_tx: UnboundedSender<MenuEvent>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItemInterface {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "mast"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        "Mast"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        let state = self.state.lock().unwrap();
        if state.view.is_some() {
            "Active"
        } else {
            "Passive"
        }
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked("/MenuBar")
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let state = self.state.lock().unwrap();
        if let Some(view) = &state.view {
            let width = glyph_width(view.glyph);
            let rgba = lamp_rgba(view.glyph);
            let argb = rgba_to_argb32_be(&rgba);
            vec![(width as i32, GLYPH_PX as i32, argb)]
        } else {
            Vec::new()
        }
    }

    #[zbus(property)]
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    fn tool_tip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        let state = self.state.lock().unwrap();
        (
            "mast".into(),
            Vec::new(),
            "Mast".into(),
            tooltip(&state.view),
        )
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_movie_name(&self) -> &str {
        ""
    }

    fn activate(&self, _x: i32, _y: i32) {
        let _ = self
            .event_tx
            .unbounded_send(MenuEvent::Action(MenuAction::OpenMast));
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(ctxt: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(ctxt: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        status: &str,
    ) -> zbus::Result<()>;
}

pub struct DBusMenuInterface {
    state: Arc<Mutex<LinuxMenuState>>,
    event_tx: UnboundedSender<MenuEvent>,
}

#[interface(name = "com.canonical.dbusmenu")]
impl DBusMenuInterface {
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
        Vec::new()
    }

    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> fdo::Result<(u32, LayoutGroup)> {
        let state = self.state.lock().unwrap();
        let layout = state
            .menu
            .layout(parent_id, recursion_depth, &property_names)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("Unknown menu item {parent_id}")))?;
        Ok((state.revision, layout))
    }

    fn get_group_properties(
        &self,
        mut ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<ItemProperties> {
        let state = self.state.lock().unwrap();
        if ids.is_empty() {
            ids.extend(state.menu.rows.keys().copied());
            ids.sort_unstable();
        }
        ids.into_iter()
            .filter_map(|id| {
                state
                    .menu
                    .rows
                    .get(&id)
                    .map(|row| (id, filtered_properties(row, &property_names)))
            })
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> fdo::Result<OwnedValue> {
        let state = self.state.lock().unwrap();
        state
            .menu
            .rows
            .get(&id)
            .and_then(|row| row.properties.get(name))
            .cloned()
            .ok_or_else(|| fdo::Error::UnknownProperty(name.to_string()))
    }

    fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        if event_id == "clicked" {
            let state = self.state.lock().unwrap();
            if let Some(action) = state.menu.rows.get(&id).and_then(|row| row.action.clone()) {
                let _ = self.event_tx.unbounded_send(MenuEvent::Action(action));
            }
        }
    }

    fn about_to_show(&self, id: i32) -> bool {
        if id == 0 {
            let _ = self.event_tx.unbounded_send(MenuEvent::WillOpen);
            return false;
        }
        // Refresh a submenu on open without waking the Shell. Plasma can
        // ignore the first layout notification after lazily fetching it.
        self.state
            .lock()
            .unwrap()
            .menu
            .rows
            .get(&id)
            .is_some_and(|row| !row.children.is_empty())
    }

    #[zbus(signal)]
    async fn layout_updated(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn items_properties_updated(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        updated_props: Vec<ItemProperties>,
        removed_props: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;
}

static GLOBAL_HANDLE: OnceLock<LinuxTrayHandle> = OnceLock::new();

struct LinuxTrayHandle {
    events: Mutex<Option<UnboundedReceiver<MenuEvent>>>,
    update_tx: UnboundedSender<Option<MenuView>>,
}

fn tray() -> &'static LinuxTrayHandle {
    GLOBAL_HANDLE.get_or_init(|| {
        let (event_tx, event_rx) = unbounded();
        let (update_tx, update_rx) = unbounded();
        let state = Arc::new(Mutex::new(LinuxMenuState::default()));
        std::thread::Builder::new()
            .name("mast-tray-sni".into())
            .spawn(move || async_io::block_on(run_tray_worker(state, event_tx, update_rx)))
            .expect("failed to spawn mast tray dbus thread");
        LinuxTrayHandle {
            events: Mutex::new(Some(event_rx)),
            update_tx,
        }
    })
}

async fn run_tray_worker(
    state: Arc<Mutex<LinuxMenuState>>,
    event_tx: UnboundedSender<MenuEvent>,
    mut update_rx: UnboundedReceiver<Option<MenuView>>,
) {
    let pid = std::process::id();
    let bus_name = format!("org.kde.StatusNotifierItem-{pid}-1");

    let sni_iface = StatusNotifierItemInterface {
        state: state.clone(),
        event_tx: event_tx.clone(),
    };
    let sni_iface_for_updates = sni_iface.clone();
    let menu_iface = DBusMenuInterface {
        state: state.clone(),
        event_tx: event_tx.clone(),
    };

    let conn_builder = match zbus::connection::Builder::session() {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(error = %err, "failed to build session bus connection for tray");
            return;
        }
    };

    let connection = match conn_builder
        .name(bus_name.as_str())
        .map_err(|e| e.to_string())
        .and_then(|b| {
            b.serve_at("/StatusNotifierItem", sni_iface)
                .map_err(|e| e.to_string())
        })
        .and_then(|b| {
            b.serve_at("/MenuBar", menu_iface)
                .map_err(|e| e.to_string())
        }) {
        Ok(builder) => match builder.build().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::warn!(error = %err, "failed to establish dbus connection for tray");
                return;
            }
        },
        Err(err) => {
            tracing::warn!(error = %err, "failed to setup dbus interfaces for tray");
            return;
        }
    };

    let update_task = async {
        while let Some(view) = update_rx.next().await {
            // Publish each snapshot and its signals from the same worker.
            // Queued views cannot change the layout underneath an older signal.
            let changes = state.lock().unwrap().update(view);
            if (changes.menu.layout_revision.is_some() || !changes.menu.properties.is_empty())
                && let Ok(emitter) = zbus::object_server::SignalEmitter::new(
                    &connection,
                    ObjectPath::from_static_str_unchecked("/MenuBar"),
                )
            {
                if let Some(revision) = changes.menu.layout_revision {
                    for parent in changes.menu.layout_parents {
                        let _ = DBusMenuInterface::layout_updated(&emitter, revision, parent).await;
                    }
                }
                if !changes.menu.properties.is_empty() {
                    let _ = DBusMenuInterface::items_properties_updated(
                        &emitter,
                        changes.menu.properties,
                        Vec::new(),
                    )
                    .await;
                }
            }

            if (changes.status.is_some() || changes.icon || changes.tooltip)
                && let Ok(emitter) = zbus::object_server::SignalEmitter::new(
                    &connection,
                    ObjectPath::from_static_str_unchecked("/StatusNotifierItem"),
                )
            {
                if let Some(status) = changes.status {
                    let _ = StatusNotifierItemInterface::new_status(&emitter, status).await;
                    let _ = sni_iface_for_updates.status_changed(&emitter).await;
                }
                if changes.icon {
                    let _ = StatusNotifierItemInterface::new_icon(&emitter).await;
                    let _ = sni_iface_for_updates.icon_pixmap_changed(&emitter).await;
                }
                if changes.tooltip {
                    let _ = StatusNotifierItemInterface::new_tool_tip(&emitter).await;
                    let _ = sni_iface_for_updates.tool_tip_changed(&emitter).await;
                }
            }
        }
    };

    let watcher_task = async {
        register_with_watcher(&connection, &bus_name).await;

        if let Ok(dbus_proxy) = fdo::DBusProxy::new(&connection).await
            && let Ok(mut stream) = dbus_proxy.receive_name_owner_changed().await {
            while let Some(signal) = stream.next().await {
                if let Ok(args) = signal.args()
                    && args.name == "org.kde.StatusNotifierWatcher" && args.new_owner.is_some()
                {
                    register_with_watcher(&connection, &bus_name).await;
                }
            }
        }
    };

    futures::future::join(update_task, watcher_task).await;
}

async fn register_with_watcher(conn: &zbus::Connection, service: &str) {
    let result = conn
        .call_method(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            Some("org.kde.StatusNotifierWatcher"),
            "RegisterStatusNotifierItem",
            &(service),
        )
        .await;

    match result {
        Ok(_) => {
            tracing::info!(service, "registered StatusNotifierItem with watcher");
        }
        Err(err) => {
            tracing::debug!(error = %err, "StatusNotifierWatcher not available (extension may not be active)");
        }
    }
}

pub fn apply(view: Option<&MenuView>) {
    let _ = tray().update_tx.unbounded_send(view.cloned());
}

pub fn take_events() -> Option<UnboundedReceiver<MenuEvent>> {
    tray().events.lock().unwrap().take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rgba_to_argb32_be() {
        let rgba = [10, 20, 30, 255, 100, 150, 200, 128];
        let argb = rgba_to_argb32_be(&rgba);
        assert_eq!(argb, vec![255, 10, 20, 30, 128, 100, 150, 200]);
    }

    fn view(items: Vec<Item>) -> MenuView {
        MenuView {
            glyph: Glyph {
                light: AppLight::Idle,
                ring: false,
                bars: GlyphBars::default(),
            },
            tooltip: "Mast".into(),
            items,
        }
    }

    fn chat(id: impl Into<String>, label: impl Into<String>) -> Item {
        Item::Chat {
            chat_id: id.into(),
            text: Styled::plain(label),
        }
    }

    fn numbered_view(count: usize) -> MenuView {
        view(
            (0..count)
                .map(|i| chat(i.to_string(), format!("Chat {i}")))
                .collect(),
        )
    }

    fn interface(state: LinuxMenuState) -> (DBusMenuInterface, UnboundedReceiver<MenuEvent>) {
        let (event_tx, events) = unbounded();
        (
            DBusMenuInterface {
                state: Arc::new(Mutex::new(state)),
                event_tx,
            },
            events,
        )
    }

    fn click(menu: &DBusMenuInterface, id: i32) {
        menu.event(id, "clicked", Value::from(0i32), 0);
    }

    #[test]
    fn labels_fit_and_use_character_boundaries() {
        for ch in ['a', '界', '💡'] {
            let limit = MAX_LABEL_WIDTH / ch.width().unwrap();
            let at_limit = ch.to_string().repeat(limit);
            assert_eq!(bounded_label(&at_limit, 0), at_limit);
            assert_eq!(
                bounded_label(&format!("{at_limit}{ch}"), 0),
                format!("{}…", ch.to_string().repeat(limit - 1)),
            );
        }
        assert_eq!(
            bounded_label("  first\r\n  second\tthird\0last\u{2028}row ", 2),
            "  first second third last row",
        );
    }

    #[test]
    fn all_exported_labels_use_the_same_bound() {
        let text = format!("a\nb {}", "界".repeat(MAX_LABEL_WIDTH));
        let items = vec![
            Item::Title(text.clone()),
            Item::Section(text.clone()),
            Item::Line {
                text: Styled::plain(&text),
                indent: 2,
            },
            chat("one", &text),
            Item::Action {
                action: MenuAction::OpenRequest {
                    space_id: "space".into(),
                    request_id: "request".into(),
                },
                label: text.clone(),
            },
            Item::Action {
                action: MenuAction::OpenInstructionProposals {
                    space_id: "space".into(),
                    item_id: "item".into(),
                },
                label: text.clone(),
            },
            Item::Separator,
        ];
        let mut state = LinuxMenuState::default();
        state.update(Some(view(items)));
        for (index, id) in state.menu.rows[&0].children.iter().enumerate() {
            let properties = &state.menu.rows[id].properties;
            assert_eq!(properties["enabled"], bool_val((3..=5).contains(&index)));
            if index == 6 {
                assert_eq!(properties["type"], str_val("separator"));
                assert!(!properties.contains_key("label"));
            } else {
                let indent = if index == 2 { 4 } else { 0 };
                let expected = format!(
                    "{}a b {}…",
                    " ".repeat(indent),
                    "界".repeat((MAX_LABEL_WIDTH - indent - 5) / 2)
                );
                assert_eq!(properties["label"], str_val(expected));
            }
        }
    }

    #[test]
    fn pagination_keeps_every_action_ordered_and_reachable() {
        fn collect(menu: &ExportedMenu, id: i32, leaves: &mut Vec<i32>) -> usize {
            let row = &menu.rows[&id];
            assert!(row.children.len() <= MAX_MENU_ROWS);
            if row.children.is_empty() {
                leaves.push(id);
                0
            } else {
                1 + row
                    .children
                    .iter()
                    .map(|id| collect(menu, *id, leaves))
                    .max()
                    .unwrap()
            }
        }

        for (count, min_depth) in [(MAX_MENU_ROWS, 1), (MAX_MENU_ROWS + 1, 2), (500, 4)] {
            let mut state = LinuxMenuState::default();
            state.update(Some(numbered_view(count)));
            let mut leaves = Vec::new();
            assert!(collect(&state.menu, 0, &mut leaves) >= min_depth);
            assert_eq!(leaves.len(), count);
            let (menu, mut events) = interface(state);
            for (i, id) in leaves.into_iter().enumerate() {
                click(&menu, id);
                assert_eq!(
                    events.try_recv().unwrap(),
                    MenuEvent::Action(MenuAction::OpenChat(i.to_string()))
                );
            }
        }
    }

    #[test]
    fn dbus_reads_agree_at_root_and_nested_parents() {
        let mut state = LinuxMenuState::default();
        state.update(Some(numbered_view(40)));
        let overflow = state.menu.rows[&0].children[MAX_MENU_ROWS - 2];
        let page = state.menu.rows[&overflow].children[0];
        let (menu, mut events) = interface(state);
        for id in [0, overflow, page] {
            let props = vec!["children-display".into()];
            let (revision, shallow) = menu.get_layout(id, 0, props.clone()).unwrap();
            assert_eq!(revision, 1);
            assert!(shallow.2.is_empty());
            assert_eq!(
                shallow.1,
                HashMap::from([("children-display".into(), str_val("submenu"))])
            );
            assert_eq!(
                menu.get_group_properties(vec![id, -1], props.clone()),
                vec![(id, shallow.1)]
            );
            assert_eq!(
                menu.get_property(id, "children-display").unwrap(),
                str_val("submenu")
            );
            assert!(
                menu.get_layout(id, 0, vec!["unknown".into()])
                    .unwrap()
                    .1
                    .1
                    .is_empty()
            );

            let (_, one) = menu.get_layout(id, 1, props.clone()).unwrap();
            let (_, all) = menu.get_layout(id, -1, props).unwrap();
            assert_eq!(one.2.len(), all.2.len());
            for (shallow, full) in one.2.into_iter().zip(all.2) {
                let shallow = LayoutGroup::try_from(shallow).unwrap();
                let full = LayoutGroup::try_from(full).unwrap();
                assert_eq!(shallow.0, full.0);
                assert_eq!(shallow.1, full.1);
                assert!(shallow.2.is_empty());
                assert_eq!(!full.2.is_empty(), id == overflow || full.0 == overflow);
            }
        }
        assert!(menu.get_layout(-1, 0, Vec::new()).is_err());
        assert!(menu.get_property(-1, "label").is_err());
        assert!(menu.get_group_properties(Vec::new(), Vec::new()).len() > 40);
        assert!(menu.about_to_show(overflow));
        assert!(!menu.about_to_show(-1));
        assert!(events.try_recv().is_err());
        assert!(!menu.about_to_show(0));
        assert_eq!(events.try_recv().unwrap(), MenuEvent::WillOpen);
    }

    #[test]
    fn exported_state_deduplicates_and_updates_labels_without_rebuilding() {
        let long = "x".repeat(MAX_LABEL_WIDTH);
        let mut state = LinuxMenuState::default();
        let mut initial = view(vec![chat("a", format!("{long}a"))]);
        assert_eq!(
            state.update(Some(initial.clone())).menu.layout_revision,
            Some(1)
        );
        let id = state.menu.rows[&0].children[0];
        for change in [initial.clone(), view(vec![chat("a", format!("{long}b"))])] {
            let changes = state.update(Some(change));
            assert_eq!(changes.menu.layout_revision, None);
            assert!(changes.menu.properties.is_empty());
            assert!(!changes.icon && !changes.tooltip && changes.status.is_none());
        }
        initial.tooltip = "Changed tooltip".into();
        initial.glyph.ring = true;
        let changes = state.update(Some(initial));
        assert!(changes.icon && changes.tooltip);
        assert_eq!(changes.menu.layout_revision, None);
        assert!(changes.menu.properties.is_empty());
        for label in ["Renamed", "Renamed again"] {
            let changes = state.update(Some(view(vec![chat("a", label)])));
            let expected = HashMap::from([("label".into(), str_val(label))]);
            assert_eq!(changes.menu.properties, vec![(id, expected)]);
            assert_eq!(state.menu.rows[&0].children, [id]);
            assert_eq!(changes.menu.layout_revision, None);
            assert_eq!(state.revision, 1);
            assert_eq!(state.menu.rows[&id].properties["label"], str_val(label));
        }
    }

    #[test]
    fn changed_submenu_refreshes_at_its_own_id() {
        let mut state = LinuxMenuState::default();
        let mut initial = numbered_view(40);
        state.update(Some(initial.clone()));
        let root = state.menu.rows[&0].children.clone();
        let overflow = root[MAX_MENU_ROWS - 2];
        let first_page = state.menu.rows[&overflow].children[0];
        let previous_first = state.menu.rows[&first_page].children[0];
        let index = MAX_MENU_ROWS - 2;
        initial.items.swap(index, index + 1);
        let changes = state.update(Some(initial.clone()));
        assert_eq!(changes.menu.layout_revision, Some(2));
        assert_eq!(changes.menu.layout_parents, [first_page]);
        assert!(changes.menu.properties.is_empty());
        assert_eq!(state.menu.rows[&first_page].children[1], previous_first);
        assert_eq!(state.menu.rows[&0].children, root);

        initial.items.swap(index + 1, index - 1);
        let changes = state.update(Some(initial));
        assert_eq!(changes.menu.layout_revision, Some(3));
        assert_eq!(changes.menu.layout_parents, [0, first_page]);
        let moved = state.menu.rows[&0].children[index - 1];
        assert_ne!(moved, previous_first);
        let (menu, mut events) = interface(state);
        click(&menu, previous_first);
        assert!(events.try_recv().is_err());
        click(&menu, moved);
        assert_eq!(
            events.try_recv().unwrap(),
            MenuEvent::Action(MenuAction::OpenChat(index.to_string()))
        );
    }

    #[test]
    fn ids_follow_actions_and_retired_ids_do_not_dispatch() {
        let a = chat("a", "A");
        let b = chat("b", "B");
        let title = Item::Title("Mast".into());
        let mut state = LinuxMenuState::default();
        state.update(Some(view(vec![
            title.clone(),
            a.clone(),
            a.clone(),
            b.clone(),
        ])));
        let original = state.menu.rows[&0].children.clone();
        let changes = state.update(Some(view(vec![
            b.clone(),
            title.clone(),
            a.clone(),
            a.clone(),
        ])));
        assert_eq!(changes.menu.layout_revision, Some(2));
        assert!(changes.menu.properties.is_empty());
        assert_eq!(
            state.menu.rows[&0].children,
            [original[3], original[0], original[1], original[2]]
        );
        let (menu, mut events) = interface(state);
        for id in [original[1], original[2]] {
            click(&menu, id);
            assert_eq!(
                events.try_recv().unwrap(),
                MenuEvent::Action(MenuAction::OpenChat("a".into()))
            );
        }
        {
            let mut state = menu.state.lock().unwrap();
            assert_eq!(
                state
                    .update(Some(view(vec![title.clone(), b.clone()])))
                    .menu
                    .layout_revision,
                Some(3)
            );
            assert_eq!(
                state
                    .update(Some(view(vec![title, b, a])))
                    .menu
                    .layout_revision,
                Some(4)
            );
            assert!(state.menu.rows[&0].children[2] > original[3]);
        }
        for id in [
            original[0],
            original[1],
            original[2],
            -1,
            i32::MIN,
            i32::MAX,
        ] {
            click(&menu, id);
        }
        assert!(events.try_recv().is_err());
        click(&menu, original[3]);
        assert_eq!(
            events.try_recv().unwrap(),
            MenuEvent::Action(MenuAction::OpenChat("b".into()))
        );
    }

    #[test]
    fn hide_and_reshow_publish_fresh_ids_and_consistent_revisions() {
        let mut state = LinuxMenuState::default();
        let open = state.update(Some(view(vec![chat("a", "First")])));
        let id = state.menu.rows[&0].children[0];
        let renamed = state.update(Some(view(vec![chat("a", "Updated")])));
        let hidden = state.update(None);
        assert!(state.menu.rows[&0].children.is_empty());
        let still_hidden = state.update(None);
        let reopened = state.update(Some(view(vec![chat("a", "Final")])));
        assert_eq!(
            [
                open.status,
                hidden.status,
                still_hidden.status,
                reopened.status
            ],
            [Some("Active"), Some("Passive"), None, Some("Active")]
        );
        assert_eq!(
            [
                open.menu.layout_revision,
                renamed.menu.layout_revision,
                hidden.menu.layout_revision,
                still_hidden.menu.layout_revision,
                reopened.menu.layout_revision
            ],
            [Some(1), None, Some(2), None, Some(3)]
        );
        assert_eq!(
            renamed.menu.properties,
            vec![(id, HashMap::from([("label".into(), str_val("Updated"))]))]
        );
        assert!(hidden.menu.properties.is_empty() && reopened.menu.properties.is_empty());
        let new_id = state.menu.rows[&0].children[0];
        assert!(new_id > id);
        let (menu, mut events) = interface(state);
        assert_eq!(
            menu.get_property(new_id, "label").unwrap(),
            str_val("Final")
        );
        click(&menu, id);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn usage_rows_stay_top_level_and_other_items_move_to_more() {
        let line = |text: &str| Item::Line {
            text: Styled::plain(text),
            indent: 1,
        };
        let mut items = vec![Item::Title("Mast".into())];
        items.extend((0..8).map(|i| chat(i.to_string(), format!("Chat {i}"))));
        items.push(Item::Separator);
        items.push(Item::Section(USAGE_SECTION.into()));
        let quota = "5h  ██████████  100%  cap 100%   resets in 4h 59m on Mon";
        for p in 0..4 {
            items.push(line(&format!("Provider {p}")));
            items.extend((0..3).map(|_| line(quota)));
        }
        items.push(Item::Separator);
        for (action, label) in [(MenuAction::OpenMast, "Open Mast"), (MenuAction::Quit, "Quit Mast")] {
            items.push(Item::Action { action, label: label.into() });
        }
        let (menu, _events) = interface(LinuxMenuState::default());
        menu.state.lock().unwrap().update(Some(view(items)));
        let state = menu.state.lock().unwrap();
        let label = |id: &i32| {
            let value = state.menu.rows[id].properties.get("label").cloned();
            value.map(|v| String::try_from(v).unwrap()).unwrap_or_default()
        };
        let top: Vec<String> = state.menu.rows[&0].children.iter().map(label).collect();
        assert_eq!(top.first().map(String::as_str), Some("Mast"));
        assert_eq!(top.iter().filter(|l| l.contains("5h")).count(), 12);
        assert!(top.iter().all(|l| !l.contains('…') || l == "More items…"));
        assert!(top.iter().all(|l| !l.starts_with("Chat ")));
        assert_eq!(top[top.len() - 2..], ["Open Mast", "Quit Mast"]);
        assert!(top.iter().any(|l| l == "More items…"));
        assert_eq!(MAX_LABEL_WIDTH, 60);
    }
}
