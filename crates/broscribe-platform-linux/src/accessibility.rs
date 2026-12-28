use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

use crate::dictation_policy::Field;
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::collection::CollectionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::document::DocumentProxy;
use atspi::proxy::text::TextProxy;
use atspi::{
    CoordType, Event, EventTypeProperties, MatchType, ObjectMatchRule, ObjectRefOwned, Role,
    SortOrder, State,
};
use broscribe_platform::{
    AppUiReader, AxChange, AxChangeCallback, AxIncomplete, AxLimits, AxNode, AxObservation, AxRect,
    AxScope, AxScopePolicy, AxTree, DocumentContext, Error, Result, ax_transient,
};
use futures::channel::{mpsc as asynchronous, oneshot};
use futures::future::OptionFuture;
use futures::{FutureExt, StreamExt};

#[derive(Default)]
pub struct LinuxAppUiReader;
type Callback = Rc<dyn Fn(AxChange) + Send>;
struct CallbackEntry {
    callback: Callback,
    pending: Arc<AtomicU8>,
}
struct Bridge {
    next: u64,
    callbacks: HashMap<u64, CallbackEntry>,
    sender: asynchronous::UnboundedSender<(u64, AxChange)>,
    receiver: Option<asynchronous::UnboundedReceiver<(u64, AxChange)>>,
}
impl Default for Bridge {
    fn default() -> Self {
        let (sender, receiver) = asynchronous::unbounded();
        Self {
            next: 0,
            callbacks: HashMap::new(),
            sender,
            receiver: Some(receiver),
        }
    }
}
thread_local! { static BRIDGE: RefCell<Bridge> = RefCell::new(Bridge::default()); }
struct Dispatcher(asynchronous::UnboundedReceiver<(u64, AxChange)>);
impl Drop for Dispatcher {
    fn drop(&mut self) {
        // Preserve queued events if GPUI cancels/restarts its foreground task.
        let (_, empty) = asynchronous::unbounded();
        let receiver = std::mem::replace(&mut self.0, empty);
        BRIDGE.with(|bridge| bridge.borrow_mut().receiver = Some(receiver));
    }
}
impl LinuxAppUiReader {
    /// Spawn once on GPUI's foreground executor, on the same thread that calls
    /// observe. Only this future invokes callbacks; D-Bus I/O has no UI loop.
    pub async fn dispatch_events() {
        let Some(receiver) = BRIDGE.with(|bridge| bridge.borrow_mut().receiver.take()) else {
            return;
        };
        let mut dispatcher = Dispatcher(receiver);
        while let Some((id, change)) = dispatcher.0.next().await {
            let callback = BRIDGE.with(|bridge| {
                bridge.borrow().callbacks.get(&id).map(|entry| {
                    entry
                        .pending
                        .fetch_and(!change_bit(change), Ordering::AcqRel);
                    entry.callback.clone()
                })
            });
            if let Some(callback) = callback {
                callback(change);
            }
        }
    }
}
fn change_bit(change: AxChange) -> u8 {
    1 << change as u8
}

/// Per-call D-Bus timeout outside snapshots (observer setup, trust checks).
const METHOD_TIMEOUT: Duration = Duration::from_secs(2);
/// Whole observer or trust setup.
const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
/// Characters of one text attribute kept; longer text is clipped and the
/// snapshot marked incomplete.
const MAX_TEXT: usize = 65536;

/// A D-Bus failure that may pass: the reply timed out.
fn transient_dbus(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::InputOutput(io) => io.kind() == std::io::ErrorKind::TimedOut,
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.NoReply"
                | "org.freedesktop.DBus.Error.Timeout"
                | "org.freedesktop.DBus.Error.TimedOut"
        ),
        _ => false,
    }
}

fn dbus_error(context: &str, error: zbus::Error) -> Error {
    if transient_dbus(&error) {
        ax_transient(format!("{context}: {error}"))
    } else {
        crate::platform_error(context, error)
    }
}

async fn bounded_request<T>(limit: Duration, future: impl Future<Output = Result<T>>) -> Result<T> {
    let request = future.fuse();
    let timeout = FutureExt::fuse(async_io::Timer::after(limit));
    futures::pin_mut!(request, timeout);
    futures::select! {
        result = request => result,
        _ = timeout => Err(ax_transient("reading AT-SPI: accessibility service timed out")),
    }
}

async fn connect(method_timeout: Duration) -> Result<zbus::Connection> {
    let session = zbus::connection::Builder::session()
        .map_err(|e| crate::platform_error("opening AT-SPI session", e))?
        .method_timeout(method_timeout)
        .build()
        .await
        .map_err(|e| dbus_error("connecting AT-SPI session", e))?;
    let bus = atspi::proxy::bus::BusProxy::new(&session)
        .await
        .map_err(|e| dbus_error("finding AT-SPI bus", e))?;
    let address = bus
        .get_address()
        .await
        .map_err(|e| dbus_error("reading AT-SPI address", e))?;
    zbus::connection::Builder::address(address.as_str())
        .map_err(|e| crate::platform_error("parsing AT-SPI address", e))?
        .method_timeout(method_timeout)
        .build()
        .await
        .map_err(|e| dbus_error("connecting AT-SPI bus", e))
}
async fn apps_for_pid(
    connection: &zbus::Connection,
    pid: u32,
    all: bool,
) -> Result<Vec<ObjectRefOwned>> {
    let root = AccessibleProxy::builder(connection)
        .destination("org.a11y.atspi.Registry")
        .map_err(|e| crate::platform_error("locating AT-SPI registry", e))?
        .path("/org/a11y/atspi/accessible/root")
        .map_err(|e| crate::platform_error("locating AT-SPI root", e))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| dbus_error("opening AT-SPI root", e))?;
    let dbus = zbus::Proxy::new(
        connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    .map_err(|e| dbus_error("opening AT-SPI process resolver", e))?;
    let apps = root
        .get_children()
        .await
        .map_err(|e| dbus_error("listing accessible applications", e))?;
    if all && root.child_count().await.ok() != i32::try_from(apps.len()).ok() {
        return Err(ax_transient("incomplete AT-SPI application list"));
    }
    find_apps_by_pid(apps, pid, all, async |name| {
        dbus.call("GetConnectionUnixProcessID", &(name,)).await
    })
    .await
}

async fn find_apps_by_pid(
    apps: Vec<ObjectRefOwned>,
    pid: u32,
    all: bool,
    lookup: impl AsyncFn(&str) -> zbus::Result<u32>,
) -> Result<Vec<ObjectRefOwned>> {
    let mut timeout = None;
    let mut matched = Vec::new();
    if all && (apps.len() > 1024 || apps.iter().any(|app| app.is_null())) {
        return Err(ax_transient("incomplete AT-SPI application list"));
    }
    for app in apps.into_iter().take(1024) {
        let Some(name) = app.name_as_str() else {
            continue;
        };
        match lookup(name).await {
            Ok(found) if found == pid => {
                if !all {
                    return Ok(vec![app]);
                }
                if !matched.contains(&app) {
                    matched.push(app);
                }
            }
            Err(error) if transient_dbus(&error) => timeout = Some(error),
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner" => {}
            Err(_) if all => {
                return Err(ax_transient("could not verify AT-SPI application process"));
            }
            _ => {}
        }
    }
    // A vanished application can be skipped, but a timeout may hide our target.
    if let Some(error) = timeout {
        return Err(dbus_error("resolving AT-SPI application process", error));
    }
    if matched.is_empty() {
        return Err(Error::NotFound(format!("AT-SPI application for pid {pid}")));
    }
    Ok(matched)
}

struct Budget {
    left: usize,
    max_depth: usize,
    incomplete: AxIncomplete,
    deadline: Instant,
    visited: HashSet<(String, String)>,
}
impl Budget {
    /// Whether the time is up, asked when there is more to read: marks the cut.
    fn expired(&mut self) -> bool {
        let expired = Instant::now() >= self.deadline;
        self.incomplete.time_budget |= expired;
        expired
    }
}

/// A text attribute, clipped at [`MAX_TEXT`] characters (marked).
fn bounded(text: String, incomplete: &mut AxIncomplete) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    if text.chars().count() > MAX_TEXT {
        incomplete.clipped = true;
        return Some(text.chars().take(MAX_TEXT).collect());
    }
    Some(text)
}

/// A field read: a failure leaves the snapshot incomplete.
fn read<T>(result: zbus::Result<T>, incomplete: &mut AxIncomplete) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(_) => {
            incomplete.read_failed = true;
            None
        }
    }
}

/// The D-Bus error a service answers for a method its object does not
/// implement.
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";

/// `GetAttributes`: an object whose service does not implement it has no
/// attributes (AccessKit's application root answers `UnknownMethod`). Only
/// that remote reply is treated so; any other failure, including another
/// method error, leaves the snapshot incomplete as [`read`] does.
fn read_attributes(
    result: zbus::Result<HashMap<String, String>>,
    incomplete: &mut AxIncomplete,
) -> HashMap<String, String> {
    match result {
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == UNKNOWN_METHOD => {
            HashMap::new()
        }
        result => read(result, incomplete).unwrap_or_default(),
    }
}

/// AT-SPI roles onto the shared vocabulary ([`broscribe_platform::AX_ROLES`]).
fn role_name(role: Role) -> &'static str {
    match role {
        Role::Application => "AXApplication",
        Role::Frame | Role::Dialog | Role::Window => "AXWindow",
        Role::Label | Role::Static | Role::Paragraph | Role::Text | Role::Caption => "AXStaticText",
        Role::Entry | Role::PasswordText | Role::SpinButton => "AXTextField",
        Role::Button | Role::ToggleButton => "AXButton",
        Role::CheckBox => "AXCheckBox",
        Role::RadioButton | Role::PageTab => "AXRadioButton",
        Role::ComboBox => "AXComboBox",
        Role::Heading => "AXHeading",
        Role::List | Role::ListBox => "AXList",
        Role::ListItem | Role::TableRow | Role::TreeItem => "AXRow",
        Role::Table => "AXTable",
        Role::ColumnHeader => "AXColumn",
        Role::Tree | Role::TreeTable => "AXOutline",
        Role::Link => "AXLink",
        Role::Image | Role::Icon => "AXImage",
        Role::Menu => "AXMenu",
        Role::MenuItem | Role::CheckMenuItem | Role::RadioMenuItem => "AXMenuItem",
        Role::MenuBar => "AXMenuBar",
        Role::PageTabList => "AXTabGroup",
        Role::ToolBar => "AXToolbar",
        Role::ScrollPane => "AXScrollArea",
        Role::ScrollBar => "AXScrollBar",
        Role::Slider => "AXSlider",
        Role::Separator => "AXSplitter",
        Role::ProgressBar => "AXProgressIndicator",
        Role::DocumentWeb | Role::DocumentFrame => "AXWebArea",
        _ => "AXGroup",
    }
}

/// One AT-SPI object's fields onto an [`AxNode`], with macOS Chromium
/// semantics: the single accessible name is both `title` and
/// `description` (macOS splits it between them by where it came from),
/// static text without a text interface carries its name as `value`, the
/// DOM `id` and `class` object attributes are the identifier and classes.
/// The AT-SPI description (macOS `AXHelp`, never read there) is left out.
fn mapped(
    role: Role,
    name: Option<String>,
    text: Option<String>,
    attributes: &HashMap<String, String>,
    frame: Option<AxRect>,
) -> AxNode {
    let role = role_name(role);
    let value = text.or_else(|| (role == "AXStaticText").then(|| name.clone()).flatten());
    AxNode {
        role: role.into(),
        subrole: None,
        title: name.clone(),
        value,
        description: name,
        identifier: attributes
            .get("id")
            .or_else(|| attributes.get("accessible-id"))
            .filter(|id| !id.is_empty())
            .cloned(),
        classes: attributes
            .get("class")
            .map(|s| s.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
        frame,
        document: None,
        children: Vec::new(),
    }
}

/// A document's URL from its AT-SPI document attributes (`DocURL`, `URI`).
fn document_url(attributes: &HashMap<String, String>) -> Option<String> {
    ["DocURL", "URI"]
        .iter()
        .find_map(|key| attributes.get(*key).filter(|url| !url.is_empty()).cloned())
}

/// Whether [`walk`] reads an object's text interface: never a password,
/// and a web document's whole text only when a rule reads it (and only once
/// its origin is known to be in scope).
fn reads_text(role: Role, has_text: bool, scope: &AxScope) -> bool {
    role != Role::PasswordText
        && has_text
        && (role_name(role) != "AXWebArea" || scope.policy().document_text)
}

/// What one AT-SPI object answered, before mapping.
struct Native {
    role: Role,
    name: Option<String>,
    text: Option<String>,
    attributes: HashMap<String, String>,
    /// A window's iconified state (`None`: unknown, or not a window).
    iconified: Option<bool>,
    /// A document's URL.
    url: Option<String>,
    /// Screen-space bounding rectangle from AT-SPI Component, when available.
    frame: Option<AxRect>,
}

/// One object placed in a snapshot.
struct Placed {
    node: AxNode,
    /// The minimized state its subtree inherits.
    hidden: Option<bool>,
    /// Whether its contents may be read: not a document of another origin.
    open: bool,
}

/// Maps one object ([`mapped`]) and places it in the snapshot at `depth`
/// under an ancestor window's `hidden` state. `token` (its bus name and
/// path) is computed for top-level windows and documents only.
fn place(
    native: Native,
    token: impl FnOnce() -> String,
    depth: usize,
    hidden: Option<bool>,
    scope: &AxScope,
) -> Placed {
    let mut node = mapped(
        native.role,
        native.name,
        native.text,
        &native.attributes,
        native.frame,
    );
    let hidden = if node.role == "AXWindow" {
        // Unknown state never makes a window count as visible.
        Some(hidden.unwrap_or(false) || native.iconified.unwrap_or(true))
    } else {
        hidden
    };
    if node.role == "AXWindow" && depth == 1 {
        node.document = Some(DocumentContext::new(
            None,
            Some(token()),
            hidden.unwrap_or(true),
        ));
    } else if node.role == "AXWebArea" {
        let context = DocumentContext::new(native.url, Some(token()), hidden.unwrap_or(true));
        let open = scope.permits(context.url());
        node.document = Some(context);
        return Placed { node, hidden, open };
    }
    Placed {
        node,
        hidden,
        open: true,
    }
}

/// An object's text up to [`MAX_TEXT`] characters, and whether it has more.
/// After `deadline` it fails as a late reply does.
async fn read_text(
    connection: &zbus::Connection,
    proxy: &AccessibleProxy<'_>,
    deadline: Instant,
) -> zbus::Result<(String, bool)> {
    let text = TextProxy::builder(connection)
        .destination(proxy.inner().destination().clone())?
        .path(proxy.inner().path().clone())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let characters = text.character_count().await?;
    if Instant::now() >= deadline {
        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
    }
    let whole = text
        .get_text(0, characters.clamp(0, MAX_TEXT as i32))
        .await?;
    Ok((whole, usize::try_from(characters).unwrap_or(0) > MAX_TEXT))
}

/// What [`read_text`] read, with its failure or clipping marked.
fn read_whole(text: zbus::Result<(String, bool)>, incomplete: &mut AxIncomplete) -> Option<String> {
    let (whole, clipped) = read(text, incomplete)?;
    incomplete.clipped |= clipped;
    bounded(whole, incomplete)
}

async fn read_document_attributes(
    connection: &zbus::Connection,
    proxy: &AccessibleProxy<'_>,
) -> zbus::Result<HashMap<String, String>> {
    let document = DocumentProxy::builder(connection)
        .destination(proxy.inner().destination().clone())?
        .path(proxy.inner().path().clone())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    document.get_attributes().await
}

async fn read_frame(connection: &zbus::Connection, proxy: &AccessibleProxy<'_>) -> Option<AxRect> {
    let component = ComponentProxy::builder(connection)
        .destination(proxy.inner().destination().clone())
        .ok()?
        .path(proxy.inner().path().clone())
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()?;
    let (x, y, width, height) = component.get_extents(CoordType::Screen).await.ok()?;
    let rect = AxRect {
        x: x as f64,
        y: y as f64,
        width: width as f64,
        height: height as f64,
    };
    rect.is_valid().then_some(rect)
}

/// Reads `object` and, within the budget, its subtree. A failure below the
/// root never fails the snapshot: it marks it incomplete. `hidden`: the
/// ancestor window's minimized state, `None` above any window.
fn walk<'a>(
    connection: &'a zbus::Connection,
    scope: &'a AxScope,
    object: ObjectRefOwned,
    depth: usize,
    hidden: Option<bool>,
    budget: &'a mut Budget,
) -> Pin<Box<dyn Future<Output = Result<AxNode>> + 'a>> {
    Box::pin(async move {
        budget.left = budget.left.saturating_sub(1);
        let proxy = object
            .as_accessible_proxy(connection)
            .await
            .map_err(|e| crate::platform_error("opening accessible node", e))?;
        // Each request waits for the app to answer: they go out together.
        let (role, name, attributes, interfaces, count) = futures::join!(
            proxy.get_role(),
            proxy.name(),
            proxy.get_attributes(),
            proxy.get_interfaces(),
            proxy.child_count(),
        );
        let role = role.map_err(|e| dbus_error("reading accessible role", e))?;
        let ax_role = role_name(role);
        let web = ax_role == "AXWebArea";
        let incomplete = &mut budget.incomplete;
        let name = read(name, incomplete).and_then(|n| bounded(n, incomplete));
        let attributes = read_attributes(attributes, incomplete);
        let interfaces = read(interfaces, incomplete);
        let has = |interface| interfaces.is_some_and(|set| set.contains(interface));
        let has_text = reads_text(role, has(atspi::Interface::Text), scope);
        let window = ax_role == "AXWindow";
        let framed = hidden != Some(true)
            && !matches!(ax_role, "AXApplication" | "AXStaticText")
            && has(atspi::Interface::Component);
        let documented = web && has(atspi::Interface::Document);
        let [texted, window, documented, framed] =
            [has_text && !web, window, documented, framed].map(|more| more && !budget.expired());
        let deadline = budget.deadline;
        let (text, state, document, frame) = futures::join!(
            OptionFuture::from(texted.then(|| read_text(connection, &proxy, deadline))),
            OptionFuture::from(window.then(|| proxy.get_state())),
            OptionFuture::from(documented.then(|| read_document_attributes(connection, &proxy))),
            OptionFuture::from(framed.then(|| read_frame(connection, &proxy))),
        );
        let incomplete = &mut budget.incomplete;
        let text = text.and_then(|text| read_whole(text, incomplete));
        let iconified = state
            .and_then(|state| read(state, incomplete))
            .map(|states| states.contains(State::Iconified));
        let url = document
            .and_then(|attributes| read(attributes, incomplete))
            .and_then(|attributes| document_url(&attributes));
        let frame = frame.flatten();
        let Placed {
            mut node,
            hidden,
            open,
        } = place(
            Native {
                role,
                name,
                text,
                attributes,
                iconified,
                url,
                frame,
            },
            || format!("{}{}", proxy.inner().destination(), proxy.inner().path()),
            depth,
            hidden,
            scope,
        );
        if !open {
            // Another origin: identity only, nothing inside is read.
            return Ok(node);
        }
        if web && has_text && !budget.expired() {
            let text = read_text(connection, &proxy, deadline).await;
            node.value = read_whole(text, &mut budget.incomplete);
        }
        let mut count = read(count, &mut budget.incomplete).unwrap_or(0).max(0);
        // The whole list in one call when it fits the budget. An app that does
        // not list as many as it counts is asked for the count again, since
        // the window may have changed, and then for each child.
        let whole = |children: &Vec<ObjectRefOwned>, count| children.len() == count as usize;
        let mut listed = None;
        if count > 0
            && depth < budget.max_depth
            && count as usize <= budget.left
            && !budget.expired()
        {
            let children = proxy.get_children().await.ok();
            if !children.as_ref().is_some_and(|c| whole(c, count)) && !budget.expired() {
                count = read(proxy.child_count().await, &mut budget.incomplete)
                    .map_or(count, |again| again.max(0));
            }
            match children {
                Some(children) if whole(&children, count) => listed = Some(children.into_iter()),
                Some(_) => budget.incomplete.read_failed = true,
                None => {}
            }
        }
        for index in 0..count {
            if depth >= budget.max_depth {
                budget.incomplete.depth_cap = true;
                break;
            }
            if budget.left == 0 {
                budget.incomplete.node_cap = true;
                break;
            }
            if budget.expired() {
                break;
            }
            // A child that could not be read leaves the snapshot partial
            // (marked incomplete), never silently whole.
            let child = match &mut listed {
                Some(children) => children.next().ok_or(zbus::Error::InvalidReply),
                None => proxy.get_child_at_index(index).await,
            };
            let child = match child {
                Ok(child) if !child.is_null() => child,
                _ => {
                    budget.incomplete.read_failed = true;
                    continue;
                }
            };
            if budget.expired() {
                break;
            }
            let key = (
                child.name_as_str().unwrap_or_default().to_owned(),
                child.path_as_str().to_owned(),
            );
            if !budget.visited.insert(key) {
                budget.incomplete.read_failed = true;
                continue;
            }
            match walk(connection, scope, child, depth + 1, hidden, budget).await {
                Ok(child) => node.children.push(child),
                Err(_) => budget.incomplete.read_failed = true,
            }
        }
        Ok(node)
    })
}

impl LinuxAppUiReader {
    fn read_tree(&self, scope: &AxScope, limits: AxLimits) -> Result<AxTree> {
        limits.validate()?;
        // The walk stops at its budget; this bounds connecting and one
        // element still answering at the deadline.
        let whole = limits.budget + limits.element_timeout * 3;
        futures::executor::block_on(bounded_request(whole, async {
            let connection = connect(limits.element_timeout).await?;
            let app = apps_for_pid(&connection, scope.pid(), false)
                .await?
                .remove(0);
            let mut budget = Budget {
                left: limits.max_nodes,
                max_depth: limits.max_depth,
                incomplete: AxIncomplete::default(),
                deadline: Instant::now() + limits.budget,
                visited: HashSet::new(),
            };
            budget.visited.insert((
                app.name_as_str().unwrap_or_default().to_owned(),
                app.path_as_str().to_owned(),
            ));
            let root = walk(&connection, scope, app, 0, None, &mut budget).await?;
            Ok(AxTree {
                root,
                incomplete: budget.incomplete,
            })
        }))
    }
}

/// Changes an observed application posts, in signal order; the stream ends
/// when its bus subscription does.
type ChangeStream = futures::stream::LocalBoxStream<'static, Vec<AxChange>>;

/// Connects, finds `pid`'s application and subscribes to its signals. The
/// stream owns the connection: dropping it disconnects, which unregisters
/// this client's subscriptions.
async fn subscribe(pid: u32) -> Result<ChangeStream> {
    let connection = connect(METHOD_TIMEOUT).await?;
    let app = apps_for_pid(&connection, pid, false).await?.remove(0);
    let name = app
        .name_as_str()
        .ok_or_else(|| Error::NotFound("AT-SPI application bus name".into()))?
        .to_owned();
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(name.as_str())
        .map_err(|e| crate::platform_error("matching accessible signals", e))?
        .build();
    let stream = zbus::MessageStream::for_match_rule(rule, &connection, Some(64))
        .await
        .map_err(|e| crate::platform_error("subscribing accessible signals", e))?;
    let registry = atspi::proxy::registry::RegistryProxy::new(&connection)
        .await
        .map_err(|e| crate::platform_error("opening accessibility registry", e))?;
    for event in [
        "object:property-change",
        "object:text-changed",
        "object:text-attributes-changed",
        "object:children-changed",
        "object:visible-data-changed",
        "object:announcement",
        "window:",
        "focus:",
    ] {
        registry
            .register_event(event)
            .await
            .map_err(|e| crate::platform_error("registering accessible observation", e))?;
    }
    let changes = futures::stream::unfold(
        (connection, stream),
        |(connection, mut stream)| async move {
            // A failed read ends the subscription; an unparsable signal is skipped.
            while let Some(Ok(message)) = stream.next().await {
                if let Ok(event) = Event::try_from(&message) {
                    return Some((event_changes(&event), (connection, stream)));
                }
            }
            None
        },
    );
    Ok(changes.boxed_local())
}

struct Observation {
    id: u64,
    stop: Option<oneshot::Sender<()>>,
    _main_thread: std::marker::PhantomData<Rc<()>>,
}
impl Drop for Observation {
    fn drop(&mut self) {
        // Erasing the callback here, on the dispatching thread, is what
        // ends the observation: a change queued earlier finds no callback.
        // The I/O thread is not joined, since it may still be connecting;
        // the stop signal cancels its setup or ends its subscription.
        BRIDGE.with(|bridge| {
            bridge.borrow_mut().callbacks.remove(&self.id);
        });
        if let Some(stop) = self.stop.take() {
            // An error means the I/O thread already ended.
            let _ = stop.send(());
        }
    }
}
impl AxObservation for Observation {}

/// Registers `callback` on this thread (GPUI's, which runs
/// [`LinuxAppUiReader::dispatch_events`]) and returns without waiting for
/// `setup`, which runs on its own I/O thread and then forwards the changes
/// in `changes` until the observation is dropped. A failed setup leaves the
/// observation silent, never faking a change: snapshots then run on the
/// reader host's heartbeat, as for an app posting no notifications (the
/// host discards observer errors either way).
fn observe_with<F, S>(
    changes: &[AxChange],
    callback: AxChangeCallback,
    setup: F,
) -> Result<Observation>
where
    F: FnOnce() -> S + Send + 'static,
    S: Future<Output = Result<ChangeStream>>,
{
    let pending = Arc::new(AtomicU8::new(0));
    let (id, sender) = BRIDGE.with(|bridge| {
        let mut bridge = bridge.borrow_mut();
        bridge.next += 1;
        let id = bridge.next;
        bridge.callbacks.insert(
            id,
            CallbackEntry {
                callback: Rc::from(callback),
                pending: pending.clone(),
            },
        );
        (id, bridge.sender.clone())
    });
    let (stop, stopped) = oneshot::channel();
    let changes = changes.to_vec();
    let io = move || {
        futures::executor::block_on(async move {
            let mut stopped = stopped.fuse();
            let setup = setup().fuse();
            futures::pin_mut!(setup);
            // Dropping the observation cancels a setup still connecting,
            // scanning or registering; its connection closes with it. Stop
            // wins over a setup or change ready at the same time.
            let mut stream = futures::select_biased! {
                _ = stopped => return,
                subscribed = setup => match subscribed {
                    Ok(stream) => stream,
                    // `observe` has returned: the observation stays silent.
                    Err(_) => return,
                },
            };
            loop {
                futures::select_biased! {
                    _ = stopped => break,
                    changed = stream.next().fuse() => {
                        let Some(changed) = changed else { break };
                        for change in changed.into_iter().filter(|c| changes.contains(c)) {
                            let bit = change_bit(change);
                            if pending.fetch_or(bit, Ordering::AcqRel) & bit == 0
                                && sender.unbounded_send((id, change)).is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            }
        });
    };
    if let Err(e) = std::thread::Builder::new()
        .name("broscribe-atspi-io".into())
        .spawn(io)
    {
        BRIDGE.with(|bridge| {
            bridge.borrow_mut().callbacks.remove(&id);
        });
        return Err(Error::io("starting accessibility I/O", e));
    }
    Ok(Observation {
        id,
        stop: Some(stop),
        _main_thread: std::marker::PhantomData,
    })
}

fn event_changes(event: &Event) -> Vec<AxChange> {
    match event.member() {
        "TextChanged" | "TextAttributesChanged" => {
            vec![AxChange::ValueChanged, AxChange::LiveRegionChanged]
        }
        "Announcement" => vec![AxChange::LiveRegionChanged],
        "PropertyChange" => vec![AxChange::TitleChanged, AxChange::ValueChanged],
        "ChildrenChanged" => vec![
            AxChange::ElementCreated,
            AxChange::ElementDestroyed,
            AxChange::LayoutChanged,
        ],
        "Create" => vec![AxChange::WindowCreated],
        "Destroy" | "Close" => vec![AxChange::ElementDestroyed],
        "Activate" | "Focus" => vec![AxChange::FocusedWindowChanged],
        _ => vec![AxChange::LayoutChanged],
    }
}
impl AppUiReader for LinuxAppUiReader {
    fn is_trusted(&self) -> bool {
        futures::executor::block_on(bounded_request(SETUP_TIMEOUT, connect(METHOD_TIMEOUT))).is_ok()
    }
    fn request_trust(&self) -> bool {
        futures::executor::block_on(bounded_request(SETUP_TIMEOUT, async {
            atspi::connection::set_session_accessibility(true)
                .await
                .map_err(|e| crate::platform_error("enabling session accessibility", e))
        }))
        .is_ok()
            && self.is_trusted()
    }
    fn snapshot(&self, pid: u32, limits: AxLimits) -> Result<AxTree> {
        self.read_tree(&AxScope::new(pid, AxScopePolicy::default()), limits)
    }
    /// Element tokens (bus name and object path) need no per-incarnation
    /// state; documents of other origins are skipped while walking.
    fn snapshot_in(&self, scope: &AxScope, limits: AxLimits) -> Result<AxTree> {
        self.read_tree(scope, limits)
    }
    fn observe(
        &self,
        pid: u32,
        changes: &[AxChange],
        callback: AxChangeCallback,
    ) -> Result<Box<dyn AxObservation>> {
        let observation = observe_with(changes, callback, move || {
            bounded_request(SETUP_TIMEOUT, subscribe(pid))
        })?;
        Ok(Box::new(observation))
    }
    fn manual_accessibility(&self, _pid: u32) -> Result<Option<bool>> {
        Ok(None)
    }
    fn set_manual_accessibility(&self, _pid: u32, _enabled: bool) -> Result<()> {
        Err(Error::Unsupported("AXManualAccessibility is a macOS-only Chromium attribute; Linux uses the AT-SPI accessibility bus".into()))
    }
}

/// Dictation only needs the identity and state of the focused editor.
pub(crate) async fn focused_field(
    pid: u32,
    release: Option<oneshot::Receiver<()>>,
) -> Result<Field> {
    const BUDGET: Duration = Duration::from_millis(220);
    let started = Instant::now();
    let probe = async {
        let bus = connect(BUDGET).await?;
        let roots = apps_for_pid(&bus, pid, true).await?;
        Ok(field_in_app(&bus, &roots, release)
            .await
            .unwrap_or(Field::Protected))
    };
    match bounded_request(BUDGET, probe).await {
        // The reply and timer can both be ready after a delayed poll.
        _ if started.elapsed() >= BUDGET => Ok(Field::Protected),
        Err(e) if broscribe_platform::is_ax_transient(&e) => Ok(Field::Protected),
        result => result,
    }
}

async fn field_in_app(
    bus: &zbus::Connection,
    roots: &[ObjectRefOwned],
    release: Option<oneshot::Receiver<()>>,
) -> atspi::Result<Field> {
    // Preserve the first observation. Only a grab that hid focus entirely
    // (e.g. GTK) warrants a retry, inside the original time and node limits.
    let mut left = 512;
    let first = probe_field(bus, roots, &mut left).await?;
    if matches!(first, Field::Unfocused)
        && let Some(release) = release
    {
        if release.await.is_ok() {
            let retry = probe_field(bus, roots, &mut left).await?;
            if !matches!(retry, Field::Unfocused) {
                return Ok(retry);
            }
        }
        return Ok(Field::Protected);
    }
    Ok(first)
}

async fn probe_field(
    bus: &zbus::Connection,
    roots: &[ObjectRefOwned],
    left: &mut usize,
) -> atspi::Result<Field> {
    // A Qt process can register a second, empty GTK application. Count
    // focused controls across all its roots and recheck after the last one.
    let mut candidate = None;
    let mut writable = true;
    for root in roots {
        let application = root.as_accessible_proxy(bus).await?;
        let matches = async {
            let collection = CollectionProxy::builder(bus)
                .destination(application.inner().destination().clone())?
                .path(application.inner().path().clone())?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await?;
            let rule = ObjectMatchRule::builder()
                .states([State::Focused], MatchType::All)
                .build();
            // Distinguish a Qt focus proxy pair from a capped list.
            collection
                .get_matches(rule, SortOrder::Canonical, 3, true)
                .await
        }
        .await;
        let (mut pending, walk) = match matches {
            // A capped or stale list can omit a focused password.
            Ok(nodes) if nodes.len() >= 3 => return Ok(Field::Protected),
            Ok(nodes) if !nodes.is_empty() => (VecDeque::from(nodes), false),
            Err(e) if transient_dbus(&e) => return Ok(Field::Protected),
            _ => (VecDeque::from([root.clone()]), true),
        };
        let mut visited = HashSet::new();
        while let Some(node) = pending.pop_front() {
            if *left == 0 || node.is_null() || !visited.insert(node.clone()) {
                return Ok(Field::Protected);
            }
            *left -= 1;
            let object = node.as_accessible_proxy(bus).await?;
            let state = object.get_state().await?;
            if state.contains(State::Focused) {
                let role = object.get_role().await?;
                if protected(role, state) {
                    return Ok(Field::Protected);
                }
                // Only the peer whose PID was resolved at the application root
                // can vouch for the editor. Embedded peers still protect passwords.
                // Qt may report both a container and its focus proxy. Finish
                // looking for passwords but never send keys on ambiguous focus.
                writable &= candidate.is_none()
                    && node.name_as_str() == root.name_as_str()
                    && editable(role, state);
                candidate.get_or_insert_with(|| node.clone());
            } else if !walk {
                return Ok(Field::Protected);
            }
            if !walk || (&node != root && !state.contains(State::Showing | State::Visible)) {
                continue;
            }
            let (count, children) =
                futures::try_join!(object.child_count(), object.get_children())?;
            if usize::try_from(count) != Ok(children.len())
                || children.len() > *left - pending.len()
            {
                return Ok(Field::Protected);
            }
            pending.extend(children);
        }
    }
    let Some(node) = candidate else {
        return Ok(Field::Unfocused);
    };
    // The fallback walk may have visited hundreds of nodes since finding
    // this candidate. Recheck it rather than trusting an earlier focus bit.
    let object = node.as_accessible_proxy(bus).await?;
    let state = object.get_state().await?;
    let role = object.get_role().await?;
    if !state.contains(State::Focused) || protected(role, state) {
        return Ok(Field::Protected);
    }
    if !writable || !editable(role, state) {
        return Ok(Field::Other);
    }
    let Some(peer) = node.name_as_str() else {
        return Ok(Field::Other);
    };
    Ok(Field::Editor {
        bus: bus.server_guid().to_string(),
        peer: peer.to_owned(),
        path: node.path().to_string(),
    })
}

fn protected(role: Role, state: atspi::StateSet) -> bool {
    // A stale object cannot reliably tell us whether it holds a password.
    matches!(role, Role::PasswordText | Role::Invalid | Role::Unknown)
        || state.intersects(State::Defunct | State::Stale | State::Invalid)
}

fn editable(role: Role, state: atspi::StateSet) -> bool {
    use State::*;
    matches!(role, Role::Entry | Role::Text)
        && state.contains(Focused | Editable | Enabled | Sensitive | Showing | Visible)
        && !state.contains(ReadOnly)
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::AX_ROLES;
    use broscribe_readers::rules::conformance::{self, Element, Kind, Mapper, Os};

    #[test]
    fn every_role_maps_into_and_covers_the_shared_vocabulary() {
        let emitted: HashSet<&str> = (0..=u32::from(u8::MAX))
            .filter_map(|n| Role::try_from(n).ok())
            .map(role_name)
            .collect();
        for ax in &emitted {
            assert!(AX_ROLES.contains(ax), "{ax}");
        }
        for ax in AX_ROLES {
            assert!(emitted.contains(ax), "no AT-SPI role maps to {ax}");
        }
    }

    #[test]
    fn get_attributes_unknown_method_means_none_and_every_other_failure_is_incomplete() {
        let call = zbus::Message::method_call("/org/a11y/atspi/accessible/root", "GetAttributes")
            .unwrap()
            .interface("org.a11y.atspi.Accessible")
            .unwrap()
            .build(&())
            .unwrap();
        let reply = |name: &str| -> zbus::Result<HashMap<String, String>> {
            let message = zbus::Message::error(&call.header(), name)
                .unwrap()
                .build(&("synthetic detail",))
                .unwrap();
            Err(zbus::Error::from(message))
        };

        let mut incomplete = AxIncomplete::default();
        assert!(read_attributes(reply(UNKNOWN_METHOD), &mut incomplete).is_empty());
        assert_eq!(
            incomplete,
            AxIncomplete::default(),
            "no attributes, not a failure"
        );

        let attributes = HashMap::from([("id".to_owned(), "synthetic".to_owned())]);
        assert_eq!(
            read_attributes(Ok(attributes.clone()), &mut incomplete),
            attributes
        );
        assert!(!incomplete.any());

        for failure in [
            reply("org.freedesktop.DBus.Error.UnknownObject"),
            reply("org.freedesktop.DBus.Error.AccessDenied"),
            Err(zbus::Error::InvalidReply),
            Err(zbus::Error::Failure(UNKNOWN_METHOD.into())),
        ] {
            let mut incomplete = AxIncomplete::default();
            assert!(read_attributes(failure, &mut incomplete).is_empty());
            assert!(incomplete.read_failed, "{incomplete:?}");
        }
    }

    /// Synthetic AT-SPI answers for a conformance element, through
    /// [`reads_text`] and [`place`]: windows are frames, web containers
    /// sections and native ones panels, static text answers through its
    /// text interface, DOM ids are `id` object attributes and native ones
    /// `accessible-id`, a document's URL is its `DocURL`, and each keyed
    /// element keeps its own object path.
    fn object(
        element: &Element,
        depth: usize,
        web: bool,
        hidden: Option<bool>,
        scope: &AxScope,
        incomplete: &mut AxIncomplete,
    ) -> AxNode {
        let web = web || element.kind == Kind::Document;
        let role = match element.kind {
            Kind::Window => Role::Frame,
            Kind::Document => Role::DocumentWeb,
            Kind::Group if web => Role::Section,
            Kind::Group => Role::Panel,
            Kind::Outline => Role::Tree,
            Kind::List => Role::List,
            Kind::TabGroup => Role::PageTabList,
            Kind::Row => Role::TreeItem,
            Kind::Button => Role::Button,
            Kind::Text => Role::Static,
            Kind::Heading => Role::Heading,
        };
        let answered = if element.unreadable {
            Err(zbus::Error::Failure("unanswered".into()))
        } else {
            Ok(element.name.clone().unwrap_or_default())
        };
        let name = read(answered, incomplete).and_then(|n| bounded(n, incomplete));
        let mut attributes = HashMap::new();
        if let Some(id) = &element.id {
            let key = if web { "id" } else { "accessible-id" };
            attributes.insert(key.to_owned(), id.clone());
        }
        if !element.classes.is_empty() {
            attributes.insert("class".to_owned(), element.classes.join(" "));
        }
        let has_text = matches!(element.kind, Kind::Text | Kind::Document);
        let text = if reads_text(role, has_text, scope) {
            element.text.clone().and_then(|t| bounded(t, incomplete))
        } else {
            None
        };
        let url = (element.kind == Kind::Document)
            .then(|| {
                document_url(&HashMap::from([(
                    "DocURL".to_owned(),
                    element.url.clone().unwrap_or_default(),
                )]))
            })
            .flatten();
        let iconified = if element.kind == Kind::Window {
            element.minimized
        } else {
            None
        };
        let key = element.key.as_deref().unwrap_or("anonymous");
        let placed = place(
            Native {
                role,
                name,
                text,
                attributes,
                iconified,
                url,
                frame: None,
            },
            || format!(":1.42/org/a11y/atspi/accessible/{key}"),
            depth,
            hidden,
            scope,
        );
        let mut node = placed.node;
        if placed.open {
            node.children = element
                .children
                .iter()
                .map(|child| object(child, depth + 1, web, placed.hidden, scope, incomplete))
                .collect();
        }
        node
    }

    struct AtSpi;

    impl Mapper for AtSpi {
        fn os(&self) -> Os {
            Os::Linux
        }

        fn snapshot(&self, windows: &[Element], policy: &AxScopePolicy) -> AxTree {
            let scope = AxScope::new(4242, policy.clone());
            let mut incomplete = AxIncomplete::default();
            let application = Native {
                role: Role::Application,
                name: Some("Synthetic app".into()),
                text: None,
                attributes: HashMap::new(),
                iconified: None,
                url: None,
                frame: None,
            };
            let mut root = place(application, String::new, 0, None, &scope).node;
            root.children = windows
                .iter()
                .map(|window| object(window, 1, false, None, &scope, &mut incomplete))
                .collect();
            AxTree { root, incomplete }
        }
    }

    /// One object of [`fake_app`], under the path `/<its index>`.
    #[derive(Clone)]
    struct Fake {
        role: Role,
        name: &'static str,
        text: Option<&'static str>,
        url: Option<&'static str>,
        children: Vec<usize>,
        states: atspi::StateSet,
        collection: bool,
    }

    fn fake(role: Role, name: &'static str, children: Vec<usize>) -> Fake {
        Fake {
            role,
            name,
            text: None,
            url: None,
            children,
            states: atspi::StateSet::empty(),
            collection: false,
        }
    }

    /// A window with a list of three people and one document.
    fn fake_call(url: &'static str) -> Vec<Fake> {
        let mut document = fake(Role::DocumentWeb, "Notes", vec![7]);
        document.url = Some(url);
        document.text = Some("synthetic page text");
        vec![
            fake(Role::Application, "Call", vec![1]),
            fake(Role::Frame, "Call window", vec![2, 6]),
            fake(Role::List, "People", vec![3, 4, 5]),
            fake(Role::ListItem, "Ana", vec![]),
            fake(Role::ListItem, "Bruno", vec![]),
            fake(Role::ListItem, "Chloe", vec![]),
            document,
            fake(Role::Button, "Inside the page", vec![]),
        ]
    }

    /// How [`fake_app`] answers, mostly `GetChildren`.
    #[derive(Clone, Copy, PartialEq)]
    enum Lists {
        Whole,
        /// One fewer than it counts.
        Short,
        /// The last person came after the first count.
        Grown,
        Not,
        /// Not, and a child or the length of a text only after 300 ms.
        Slow,
    }

    fn reference(index: usize) -> ObjectRefOwned {
        atspi::ObjectRef::new_owned(
            zbus::names::UniqueName::try_from(":1.42").unwrap(),
            zbus::zvariant::ObjectPath::try_from(format!("/{index}")).unwrap(),
        )
    }

    fn fake_app<T>(
        objects: Vec<Fake>,
        lists: Lists,
        read: impl AsyncFnOnce(&zbus::Connection) -> T,
    ) -> (T, Vec<String>) {
        // Collection.xml uses signed integers for MatchType on the wire.
        type Rule = (
            Vec<i32>,
            i32,
            HashMap<String, String>,
            i32,
            Vec<i32>,
            i32,
            Vec<String>,
            i32,
            bool,
        );
        const GUID: &str = "0123456789abcdef0123456789abcdef";
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let end = |stream| {
            let socket = async_io::Async::<std::os::unix::net::UnixStream>::new(stream).unwrap();
            zbus::connection::Builder::authenticated_socket(socket, GUID)
                .unwrap()
                .method_timeout(Duration::from_secs(5))
        };
        let asked = RefCell::new(Vec::new());
        // Listening before the reader connects: no call can be missed.
        let app = futures::executor::block_on(end(theirs).build()).unwrap();
        let mut calls = zbus::MessageStream::from(&app);
        let app = async {
            while let Some(Ok(call)) = calls.next().await {
                let header = call.header();
                let member = header.member().unwrap().to_string();
                let index: usize = header.path().unwrap()[1..].parse().unwrap();
                let object = &objects[index];
                let (member, property) = if member == "Get" {
                    let (_, name): (String, String) = call.body().deserialize().unwrap();
                    (name, true)
                } else {
                    (member, false)
                };
                asked.borrow_mut().push(format!("{member} {index}"));
                let children = object.children.iter().map(|&child| reference(child));
                if lists == Lists::Slow && ["CharacterCount", "GetChildAtIndex"].contains(&&*member)
                {
                    async_io::Timer::after(Duration::from_millis(300)).await;
                }
                macro_rules! answer {
                    ($value:expr) => {{
                        let value = $value;
                        if property {
                            app.reply(&header, &zbus::zvariant::Value::from(value))
                                .await
                        } else {
                            app.reply(&header, &value).await
                        }
                    }};
                }
                match member.as_str() {
                    "GetRole" => app.reply(&header, &object.role).await,
                    "Name" => answer!(object.name),
                    "ChildCount" => {
                        let call = format!("{member} {index}");
                        let first = asked.borrow().iter().filter(|c| **c == call).count() == 1;
                        let late = first && index == 2 && lists == Lists::Grown;
                        answer!((object.children.len() - usize::from(late)) as i32)
                    }
                    "GetInterfaces" => {
                        let mut interfaces = vec!["org.a11y.atspi.Accessible"];
                        interfaces.extend(object.text.map(|_| "org.a11y.atspi.Text"));
                        interfaces.extend(object.url.map(|_| "org.a11y.atspi.Document"));
                        app.reply(&header, &interfaces).await
                    }
                    "GetAttributes" => {
                        let url = object.url.map(|url| ("DocURL", url));
                        app.reply(&header, &HashMap::<&str, &str>::from_iter(url))
                            .await
                    }
                    "GetState" => app.reply(&header, &object.states).await,
                    "GetMatches" if object.collection => {
                        let (_, _, count, _): (Rule, u32, i32, bool) =
                            call.body().deserialize().unwrap();
                        app.reply(&header, &children.take(count as usize).collect::<Vec<_>>())
                            .await
                    }
                    "CharacterCount" => answer!(object.text.unwrap().len() as i32),
                    "GetText" => app.reply(&header, &object.text.unwrap()).await,
                    "GetChildren" if !matches!(lists, Lists::Not | Lists::Slow) => {
                        let skipped = usize::from(lists == Lists::Short);
                        let children: Vec<_> = children.skip(skipped).collect();
                        app.reply(&header, &children).await
                    }
                    "GetChildAtIndex" => {
                        let index: i32 = call.body().deserialize().unwrap();
                        let child = object.children[index as usize];
                        app.reply(&header, &reference(child)).await
                    }
                    _ => app.reply_error(&header, UNKNOWN_METHOD, &"synthetic").await,
                }
                .unwrap();
            }
        };
        let read = async {
            let bus = end(ours).build().await.unwrap();
            read(&bus).await
        };
        let both = futures::future::select(Box::pin(read), Box::pin(app));
        let root = match futures::executor::block_on(both) {
            futures::future::Either::Left((root, _)) => root,
            futures::future::Either::Right(_) => panic!("the synthetic app ended first"),
        };
        (root, asked.into_inner())
    }

    /// Walks `objects`, served by a synthetic app over a socket pair, and
    /// returns the snapshot with every method the app was asked for.
    fn walk_fake(
        objects: Vec<Fake>,
        lists: Lists,
        policy: AxScopePolicy,
        (nodes, ms): (usize, u64),
    ) -> (AxTree, Vec<String>) {
        let mut budget = Budget {
            left: nodes,
            max_depth: 10,
            incomplete: AxIncomplete::default(),
            deadline: Instant::now() + Duration::from_millis(ms),
            visited: HashSet::new(),
        };
        let scope = AxScope::new(1, policy);
        let (root, asked) = fake_app(objects, lists, async |bus| {
            walk(bus, &scope, reference(0), 0, None, &mut budget)
                .await
                .unwrap()
        });
        let incomplete = budget.incomplete;
        (AxTree { root, incomplete }, asked)
    }

    #[test]
    fn dictation_requires_one_writable_editor_and_never_asks_for_text() {
        let focused = [
            State::Focused,
            State::Editable,
            State::Enabled,
            State::Showing,
            State::Visible,
            State::Sensitive,
        ];
        for collection in [true, false] {
            let check = |roles: &[Role], extra: Option<State>, lists| {
                let mut app = fake(Role::Application, "App", (1..=roles.len()).collect());
                app.collection = collection;
                let mut objects = vec![app];
                objects.extend(roles.iter().map(|role| {
                    let mut editor = fake(*role, "Editor", vec![]);
                    editor.states = focused.into_iter().chain(extra).collect();
                    editor
                }));
                let (field, calls) = fake_app(objects, lists, async |bus| {
                    field_in_app(bus, &[reference(0)], None).await.unwrap()
                });
                assert!(calls.iter().all(|call| matches!(
                    call.split_once(' ').unwrap().0,
                    "GetMatches" | "GetState" | "GetRole" | "GetChildren" | "ChildCount"
                )));
                assert_eq!(times(&calls, "GetChildren") == 0, collection);
                field
            };
            let entry = &[Role::Entry];
            assert!(
                matches!(check(entry, None, Lists::Whole), Field::Editor { peer, path, .. }
                if peer == ":1.42" && path == "/1")
            );
            assert!(matches!(
                check(entry, Some(State::ReadOnly), Lists::Whole),
                Field::Other
            ));
            for state in [State::Defunct, State::Stale, State::Invalid] {
                assert!(matches!(
                    check(entry, Some(state), Lists::Whole),
                    Field::Protected
                ));
            }
            assert!(matches!(
                check(&[Role::PasswordText], None, Lists::Whole),
                Field::Protected
            ));
            let pair = check(&[Role::ComboBox, Role::Entry], None, Lists::Whole);
            assert!(matches!(pair, Field::Other));
            if collection {
                let capped = [Role::Entry, Role::Text, Role::Text, Role::PasswordText];
                assert!(matches!(
                    check(&capped, None, Lists::Whole),
                    Field::Protected
                ));
            } else {
                assert!(matches!(
                    check(&[Role::PasswordText, Role::Entry], None, Lists::Short),
                    Field::Protected
                ));
            }
        }
    }

    fn times(asked: &[String], member: &str) -> usize {
        let named = |call: &&String| call.split(' ').next() == Some(member);
        asked.iter().filter(named).count()
    }

    #[test]
    fn children_come_in_one_call_and_one_by_one_from_an_app_that_lists_them_badly() {
        const PAGE: &str = "https://call.example/room";
        let read =
            |lists, nodes| walk_fake(fake_call(PAGE), lists, Default::default(), (nodes, 10_000));
        let (whole, asked) = read(Lists::Whole, 100);
        assert_eq!(whole.incomplete, AxIncomplete::default());
        let people = &whole.root.children[0].children[0].children;
        let names: Vec<_> = people.iter().map(|p| p.title.as_deref().unwrap()).collect();
        assert_eq!(names, ["Ana", "Bruno", "Chloe"]);
        // One list for each of the four objects with children, none for leaves.
        assert_eq!(times(&asked, "GetChildren"), 4);
        assert_eq!(times(&asked, "GetChildAtIndex"), 0);

        // Nobody is dropped by a list that grew since the count, by a short one
        // or by a refusal. The app of the short one contradicts itself, so its
        // tree does not pass for whole.
        for (lists, one_by_one) in [(Lists::Grown, 0), (Lists::Short, 7), (Lists::Not, 7)] {
            let (tree, asked) = read(lists, 100);
            assert_eq!(tree.root, whole.root);
            assert_eq!(tree.incomplete.read_failed, lists == Lists::Short);
            assert_eq!(times(&asked, "GetChildAtIndex"), one_by_one);
        }

        // The node limit still cuts the tree, and says so.
        let (cut, asked) = read(Lists::Whole, 4);
        assert!(cut.incomplete.node_cap);
        assert_eq!(times(&asked, "GetRole"), 4);
    }

    /// Whatever the time runs out on, the app gets no further request, and the
    /// snapshot does not pass for whole.
    #[test]
    fn nothing_more_is_requested_after_the_deadline() {
        let policy = AxScopePolicy {
            document_text: true,
            ..Default::default()
        };
        let read = |objects, lists, ms| {
            let (tree, asked) = walk_fake(objects, lists, policy.clone(), (100, ms));
            assert!(tree.truncated());
            assert!(tree.root.title.is_some());
            asked
        };
        let mut document = fake_call("https://call.example/room");
        document.swap(0, 6);
        let mut label = fake(Role::Static, "Ana", vec![]);
        label.text = Some("synthetic line");
        // On the first fields, which go out together.
        for objects in [document, vec![label.clone()]] {
            let asked = read(objects, Lists::Whole, 0);
            assert_eq!(asked.len(), 5, "{asked:?}");
        }
        // On the length of a text, and on looking up a child.
        let asked = read(vec![label], Lists::Slow, 200);
        assert_eq!(times(&asked, "GetText"), 0);
        let asked = read(fake_call("https://call.example/room"), Lists::Slow, 200);
        assert_eq!(times(&asked, "GetRole"), 1);
    }

    /// A rule may read a document's text, but only in its own origins: the
    /// page of another origin is not even asked for it.
    #[test]
    fn a_document_is_asked_for_its_text_only_after_the_scope_check() {
        let policy = AxScopePolicy {
            origins: vec!["https://call.example".into()],
            document_text: true,
        };
        let read = |url| walk_fake(fake_call(url), Lists::Whole, policy.clone(), (100, 10_000));
        let (tree, _) = read("https://call.example/room");
        let page = &tree.root.children[0].children[1];
        assert_eq!(page.value.as_deref(), Some("synthetic page text"));
        assert_eq!(page.children.len(), 1);

        let (tree, asked) = read("https://bank.example/account");
        let page = &tree.root.children[0].children[1];
        assert_eq!((page.value.as_deref(), page.children.len()), (None, 0));
        assert_eq!(times(&asked, "GetText"), 0);
        assert!(!asked.contains(&"GetChildren 6".to_owned()));
        assert_eq!(times(&asked, "GetRole"), 7);
    }

    #[test]
    fn every_shipped_rule_reads_through_the_at_spi_mapping() {
        conformance::check(&AtSpi);
    }

    #[test]
    fn fields_follow_macos_chromium_semantics() {
        let attributes = HashMap::from([
            ("id".to_owned(), "hangup-button".to_owned()),
            ("class".to_owned(), "control  leave".to_owned()),
        ]);
        let button = mapped(
            Role::Button,
            Some("Leave call".into()),
            None,
            &attributes,
            None,
        );
        assert_eq!(button.role, "AXButton");
        assert_eq!(button.title.as_deref(), Some("Leave call"));
        assert_eq!(button.description.as_deref(), Some("Leave call"));
        assert_eq!(button.identifier.as_deref(), Some("hangup-button"));
        assert_eq!(button.classes, ["control", "leave"]);
        assert_eq!(button.value, None);
        assert_eq!(button.subrole, None, "no platform text in role slots");
        let label = mapped(
            Role::Static,
            Some("You left the meeting".into()),
            None,
            &HashMap::new(),
            None,
        );
        assert_eq!(label.value.as_deref(), Some("You left the meeting"));
        let text = mapped(
            Role::Paragraph,
            Some("name".into()),
            Some("content".into()),
            &HashMap::new(),
            None,
        );
        assert_eq!(text.value.as_deref(), Some("content"));
        let attrs = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        assert_eq!(
            document_url(&attrs(&[
                ("URI", "https://b.example"),
                ("DocURL", "https://a.example")
            ])),
            Some("https://a.example".into())
        );
        assert_eq!(
            document_url(&attrs(&[("DocURL", ""), ("URI", "https://b.example")])),
            Some("https://b.example".into())
        );
        assert_eq!(document_url(&attrs(&[("MimeType", "text/html")])), None);
    }

    #[test]
    fn clipped_text_and_failed_reads_mark_incomplete() {
        let mut incomplete = AxIncomplete::default();
        assert_eq!(bounded(String::new(), &mut incomplete), None);
        assert_eq!(
            bounded("x".repeat(MAX_TEXT), &mut incomplete).map(|t| t.len()),
            Some(MAX_TEXT)
        );
        assert!(!incomplete.any());
        let clipped = bounded("x".repeat(MAX_TEXT + 1), &mut incomplete).unwrap();
        assert_eq!(clipped.chars().count(), MAX_TEXT);
        assert!(incomplete.clipped && !incomplete.read_failed);
        let failed: zbus::Result<String> = Err(zbus::Error::Failure("gone".into()));
        assert_eq!(read(failed, &mut incomplete), None);
        assert!(incomplete.read_failed);
    }

    #[test]
    fn a_pid_lookup_timeout_is_retryable_unless_a_later_app_matches() {
        let app = |name: &'static str| {
            atspi::ObjectRef::new_owned(
                zbus::names::UniqueName::try_from(name).unwrap(),
                zbus::zvariant::ObjectPath::try_from("/app").unwrap(),
            )
        };
        let find = |names: &[&'static str], all| {
            futures::executor::block_on(find_apps_by_pid(
                names.iter().copied().map(app).collect(),
                42,
                all,
                async |name| match name {
                    ":1.1" => Err(zbus::Error::InputOutput(Arc::new(
                        std::io::ErrorKind::TimedOut.into(),
                    ))),
                    ":1.2" => Err(zbus::Error::Failure("gone".into())),
                    _ => Ok(42),
                },
            ))
        };
        assert!(broscribe_platform::is_ax_transient(
            &find(&[":1.1", ":1.2"], false).unwrap_err()
        ));
        assert!(matches!(find(&[":1.2"], false), Err(Error::NotFound(_))));
        assert_eq!(
            find(&[":1.1", ":1.3"], false).unwrap()[0].name_as_str(),
            Some(":1.3")
        );
        assert_eq!(find(&[":1.3", ":1.3"], true).unwrap().len(), 1);
        assert_eq!(find(&[":1.3", ":1.4"], true).unwrap().len(), 2);
    }

    #[test]
    fn only_timeouts_are_transient() {
        let timeout =
            zbus::Error::InputOutput(Arc::new(std::io::Error::from(std::io::ErrorKind::TimedOut)));
        assert!(broscribe_platform::is_ax_transient(&dbus_error(
            "x", timeout
        )));
        let refused = zbus::Error::InputOutput(Arc::new(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        )));
        assert!(!broscribe_platform::is_ax_transient(&dbus_error(
            "x", refused
        )));
        assert!(!broscribe_platform::is_ax_transient(&dbus_error(
            "x",
            zbus::Error::Failure("no".into())
        )));
    }

    /// Sends `passed` when dropped: a synthetic setup or change stream
    /// ended, and whether that setup got past its gate first.
    struct Ended {
        to: std::sync::mpsc::Sender<bool>,
        passed: bool,
    }
    impl Drop for Ended {
        fn drop(&mut self) {
            self.to.send(self.passed).unwrap();
        }
    }
    fn ended(to: std::sync::mpsc::Sender<bool>) -> Ended {
        Ended { to, passed: false }
    }

    /// A change stream posting `items`, reporting on `end` once exhausted.
    fn finite(items: Vec<Vec<AxChange>>, end: std::sync::mpsc::Sender<bool>) -> ChangeStream {
        futures::stream::unfold(
            (items.into_iter(), ended(end)),
            |(mut items, end)| async move { items.next().map(|item| (item, (items, end))) },
        )
        .boxed_local()
    }

    fn registered(id: u64) -> bool {
        BRIDGE.with(|bridge| bridge.borrow().callbacks.contains_key(&id))
    }

    /// Runs this thread's dispatcher (GPUI's foreground task) over the
    /// changes already queued for this thread's callbacks.
    fn dispatch_queued() {
        assert_eq!(LinuxAppUiReader::dispatch_events().now_or_never(), None);
    }

    #[test]
    fn observing_returns_before_setup_and_a_drop_during_setup_cancels_it() {
        let (release, gate) = oneshot::channel::<()>();
        // The gate's controller keeps it closed while this (owner) thread
        // acknowledges that `observe_with` returned, then until the owner
        // drops `ack`. Should observe block on its setup again, the
        // controller gives up after the setup bound itself and releases
        // the gate: the test then fails below instead of hanging.
        let (ack, acks) = std::sync::mpsc::channel::<()>();
        let controller = std::thread::spawn(move || {
            let prompt = acks.recv_timeout(SETUP_TIMEOUT).is_ok();
            if prompt {
                // Waits for the owner's release request: `ack` dropped.
                let _ = acks.recv();
            }
            drop(release);
            prompt
        });
        let (report, setup_ended) = std::sync::mpsc::channel();
        let (seen, changes) = std::sync::mpsc::channel();
        let observation = observe_with(
            &[AxChange::ValueChanged],
            Box::new(move |change| seen.send(change).unwrap()),
            move || {
                let mut setup = ended(report);
                async move {
                    // An abandoned gate opens too: a failing test leaves no
                    // setup waiting.
                    let _ = gate.await;
                    setup.passed = true;
                    drop(setup);
                    Ok::<ChangeStream, Error>(
                        futures::stream::iter([vec![AxChange::ValueChanged]]).boxed_local(),
                    )
                }
            },
        )
        .unwrap();
        // Acknowledged once returned; an error means the controller had
        // already given up, which the join below reports.
        let _ = ack.send(());
        // Returned with the setup gated, its callback registered.
        let id = observation.id;
        assert!(registered(id));
        drop(observation);
        // The drop returned with the setup still gated, and erased the callback.
        assert!(!registered(id));
        drop(ack);
        assert!(
            controller.join().unwrap(),
            "observe returned only after its setup was released"
        );
        // The stop, sent before the gate opened, cancelled the setup at it.
        assert_eq!(setup_ended.recv(), Ok(false));
        // A change that raced the drop finds no callback; the callback is gone.
        BRIDGE
            .with(|bridge| {
                bridge
                    .borrow()
                    .sender
                    .unbounded_send((id, AxChange::ValueChanged))
            })
            .unwrap();
        dispatch_queued();
        assert_eq!(
            changes.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
    }

    #[test]
    fn requested_changes_reach_the_callback_on_the_dispatching_thread() {
        let (report, stream_ended) = std::sync::mpsc::channel();
        let (seen, changes) = std::sync::mpsc::channel();
        let observation = observe_with(
            &[AxChange::ValueChanged],
            Box::new(move |change| seen.send(change).unwrap()),
            move || async move {
                Ok::<ChangeStream, Error>(finite(
                    vec![vec![AxChange::LayoutChanged, AxChange::ValueChanged]],
                    report,
                ))
            },
        )
        .unwrap();
        // The I/O thread forwarded everything before its stream ended.
        stream_ended.recv().unwrap();
        assert_eq!(
            changes.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty),
            "callbacks run only on the dispatching thread"
        );
        dispatch_queued();
        assert_eq!(changes.try_recv(), Ok(AxChange::ValueChanged));
        assert_eq!(
            changes.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty),
            "an unrequested change is not delivered"
        );
        drop(observation);
        // Dropping erased the callback and the sender it held.
        assert_eq!(
            changes.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
    }

    #[test]
    fn a_failed_setup_leaves_a_silent_observation() {
        let (report, setup_ended) = std::sync::mpsc::channel();
        let (seen, changes) = std::sync::mpsc::channel();
        let observation = observe_with(
            &AxChange::ALL,
            Box::new(move |change| seen.send(change).unwrap()),
            move || {
                let setup = ended(report);
                async move {
                    let _setup = setup;
                    Err::<ChangeStream, Error>(Error::NotFound("synthetic application".into()))
                }
            },
        )
        .unwrap();
        setup_ended.recv().unwrap();
        dispatch_queued();
        // No change is faked; the reader host keeps its heartbeat snapshots.
        assert_eq!(
            changes.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        let id = observation.id;
        assert!(registered(id));
        drop(observation);
        assert!(!registered(id));
        assert_eq!(
            changes.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
    }
}
