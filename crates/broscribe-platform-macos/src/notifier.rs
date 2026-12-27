//! UNUserNotificationCenter, initialized/submitted on GPUI's main loop.
//! Apple callbacks only enqueue actions; they never start a UI loop.
use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use block2::{DynBlock, RcBlock};
use broscribe_platform::system::{
    Notification, NotificationAction, NotificationActionSpec, NotificationAuthorization,
    NotificationDelivery, NotificationLabels, NotificationPreview,
};
use broscribe_platform::{Error, Notifier, Result};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send};
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSError, NSObject, NSProcessInfo, NSSet, NSString,
};
use objc2_user_notifications::*;

fn bundled() -> bool {
    let bundle = NSBundle::mainBundle();
    let id = bundle.bundleIdentifier().map(|id| id.to_string());
    bundle
        .bundleURL()
        .to_file_path()
        .is_some_and(|path| notification_bundle(&path, id.as_deref()))
}

fn notification_bundle(path: &std::path::Path, id: Option<&str>) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        && matches!(id, Some("org.broscribe.BroScribe" | "org.broscribe.Agent"))
}

pub(crate) fn authorization_status() -> Option<&'static str> {
    // Unbundled executables have no notification identity.
    if !bundled() {
        return None;
    }
    let receiver = autoreleasepool(|_| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let completion = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            // The notification centre owns settings for this callback.
            let status = unsafe { settings.as_ref() }.authorizationStatus();
            let words = match status {
                UNAuthorizationStatus::NotDetermined => "not_determined",
                UNAuthorizationStatus::Denied => "denied",
                UNAuthorizationStatus::Authorized
                | UNAuthorizationStatus::Provisional
                | UNAuthorizationStatus::Ephemeral => "granted",
                _ => "unknown",
            };
            let _ = sender.try_send(words);
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .getNotificationSettingsWithCompletionHandler(&completion);
        receiver
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(2))
        .ok()
}

type Callback = Arc<dyn Fn(NotificationAction) + Send + Sync>;
/// Keep the most recent callbacks for notifications still in Notification Center.
const MAX_CALLBACKS: usize = 256;

struct Registration {
    id: String,
    generation: Arc<str>,
    callback: Callback,
    pending: Option<Notification>,
}

#[derive(Default)]
struct Callbacks(VecDeque<Registration>);

impl Callbacks {
    fn insert(
        &mut self,
        notification: Notification,
        callback: Callback,
    ) -> (Arc<str>, Option<Registration>) {
        // A delivered banner stays clickable until the replacement is authorized.
        self.0
            .retain(|entry| entry.id != notification.id || entry.pending.is_none());
        let displaced = if self.0.len() == MAX_CALLBACKS {
            self.0.pop_front().filter(|entry| entry.pending.is_some())
        } else {
            None
        };
        let generation: Arc<str> = NSProcessInfo::processInfo()
            .globallyUniqueString()
            .to_string()
            .into();
        self.0.push_back(Registration {
            id: notification.id.clone(),
            generation: generation.clone(),
            callback,
            pending: Some(notification),
        });
        (generation, displaced)
    }

    fn update_pending_text(&mut self, id: &str, title: String, body: String) {
        if let Some(notification) = self
            .0
            .iter_mut()
            .filter_map(|entry| entry.pending.as_mut())
            .find(|post| post.id == id)
        {
            notification.title = title;
            notification.body = body;
        }
    }

    fn finish(&mut self, generation: &str, allowed: bool) -> Option<(Notification, Callback)> {
        let index = self
            .0
            .iter()
            .position(|entry| entry.generation.as_ref() == generation)?;
        let notification = self.0[index].pending.take()?;
        // Only a posted banner needs its callback for a future click.
        let callback = if allowed {
            let callback = self.0[index].callback.clone();
            self.0.retain(|entry| {
                entry.id != notification.id || entry.generation.as_ref() == generation
            });
            callback
        } else {
            self.0.remove(index)?.callback
        };
        Some((notification, callback))
    }

    fn take_response(&mut self, id: &str, generation: &str) -> Option<Callback> {
        let index = self.0.iter().position(|entry| {
            entry.id == id && entry.generation.as_ref() == generation && entry.pending.is_none()
        })?;
        self.0.remove(index).map(|entry| entry.callback)
    }

    fn withdraw(&mut self, id: &str) {
        self.0.retain(|entry| entry.id != id);
    }
}

// Keep the public request ID stable for replacement and withdrawal. A
// response carries the generation of the banner that was actually clicked.
const GENERATION_KEY: &str = "broscribe-generation";

fn set_generation(content: &UNMutableNotificationContent, generation: &str) {
    let key = NSString::from_str(GENERATION_KEY);
    let value = NSString::from_str(generation);
    let info = NSDictionary::from_slices(&[&*key], &[&*value]);
    // SAFETY: immutable string keys and values are valid property-list
    // objects. The framework takes an untyped copy of the dictionary.
    unsafe { content.setUserInfo(info.cast_unchecked()) };
}

fn response_generation(content: &UNNotificationContent) -> Option<String> {
    content
        .userInfo()
        .objectForKey(&NSString::from_str(GENERATION_KEY))?
        .downcast_ref::<NSString>()
        .map(ToString::to_string)
}

#[derive(Default)]
struct DelegateIvars {
    callbacks: Mutex<Callbacks>,
    unmatched_action: Mutex<Option<Callback>>,
}

define_class!(
    // SAFETY: NSObject has no subclass invariants; all ivars are synchronized.
    #[unsafe(super(NSObject))]
    #[name = "BroScribeNotificationDelegate"]
    #[ivars = DelegateIvars]
    struct NotificationDelegate;
    unsafe impl NSObjectProtocol for NotificationDelegate {}
    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn present(
            &self,
            _: &UNUserNotificationCenter,
            notification: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            // A notification posted with a sound plays it in the
            // foreground too; a silent one stays silent.
            let sound = notification.request().content().sound().is_some();
            completion.call((presentation(sound),));
        }
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn respond(
            &self,
            _: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            let request = response.notification().request();
            let id = request.identifier().to_string();
            let content = request.content();
            let category = content.categoryIdentifier().to_string();
            let identifier = response.actionIdentifier().to_string();
            // SAFETY: these constants are provided by the linked framework.
            let (default, dismiss) = unsafe {
                (
                    UNNotificationDefaultActionIdentifier.to_string(),
                    UNNotificationDismissActionIdentifier.to_string(),
                )
            };
            let action = reported_action(&identifier, &category, &default, &dismiss);
            let callback = response_generation(&content).and_then(|generation| {
                self.ivars()
                    .callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take_response(&id, &generation)
            });
            let callback = callback.or_else(|| {
                self.ivars()
                    .unmatched_action
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });
            if let Some(callback) = callback {
                callback(NotificationAction { id, action });
            }
            completion.call(());
        }
    }
);
impl NotificationDelegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars::default());
        // SAFETY: designated NSObject initializer, no additional invariants.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    // UNUserNotificationCenter.delegate is weak. Keep it alive on the app loop.
    static DELEGATE: RefCell<Option<Retained<NotificationDelegate>>> = const { RefCell::new(None) };
    static CATEGORIES: RefCell<Categories> = RefCell::new(Categories::default());
}

/// The original open button has a fixed identifier, even in a process
/// whose current fallback title is in another language.
const OPEN: &str = "Open";

/// Used by callers that post before supplying their catalogue.
const ENGLISH: NotificationLabels = NotificationLabels {
    open_titles: std::collections::BTreeMap::new(),
    record: "Record",
    ignore: "Ignore",
    dismiss: "Dismiss",
    open: OPEN,
    detection: "Meeting detected",
    calendar: "Meeting starting",
    recording: "Recording update",
    meeting: "Meeting update",
    app: "BroScribe update",
};

/// `label` spelt in hex: every label gives a valid identifier, the same
/// label always the same one and two labels never the same one.
fn hex(label: &str) -> String {
    label.bytes().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// The native action identifier of the `open` button titled `label`.
/// Notification Center wants every action identifier unique among all the
/// app's categories: "Open" keeps `open`, any other title gets
/// `open-<hex>`, with the same hex as its category.
fn open_action_id(label: &str) -> String {
    if label == OPEN {
        "open".into()
    } else {
        format!("open-{}", hex(label))
    }
}

/// Whether `identifier` is the native identifier of an `open` button.
fn is_open_action_id(identifier: &str) -> bool {
    identifier == "open"
        || identifier.strip_prefix("open-").is_some_and(|hex| {
            !hex.is_empty()
                && hex.len() % 2 == 0
                && hex
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// How a notification shows while the app is in front: a banner and a
/// row in Notification Center, with its sound when it was posted with one.
fn presentation(sound: bool) -> UNNotificationPresentationOptions {
    let shown = UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List;
    if sound {
        shown | UNNotificationPresentationOptions::Sound
    } else {
        shown
    }
}

/// The action a response reports, from its native action identifier, the
/// notification's category identifier and Notification Center's
/// identifiers for a body click (`default`) and a dismissal (`dismiss`). A
/// body click and every `open` button report `open`; a dismissal reports
/// `dismiss` for a calendar reminder and `ignore` otherwise; every other
/// button reports its action.
fn reported_action(identifier: &str, category: &str, default: &str, dismiss: &str) -> String {
    if identifier == default || is_open_action_id(identifier) {
        "open".into()
    } else if identifier == dismiss {
        if category == Category::CalendarReminder.identifier() {
            "dismiss".into()
        } else {
            "ignore".into()
        }
    } else if let Some(action) = Category::CalendarReminder
        .buttons(&ENGLISH)
        .into_iter()
        .find(|button| button.id == identifier)
    {
        action.action.into()
    } else {
        identifier.into()
    }
}

/// The buttons of a notification, registered with Notification Center as
/// one category. Its identifier is stable for its buttons.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    /// Record and Ignore, for a detected meeting; dismissing it is
    /// reported as Ignore.
    Record,
    /// Record and Dismiss, for a calendar meeting about to start; never a
    /// detection ask. Dismissing it is reported as Dismiss.
    CalendarReminder,
    /// One `open` button with this title.
    Open(String),
    Notice(NotificationPreview),
}

/// A button a category registers.
#[derive(Debug, PartialEq, Eq)]
struct Button {
    /// Its native action identifier, unique among every button the app
    /// registers.
    id: String,
    /// The action reported when it is clicked.
    action: &'static str,
    title: String,
    /// Clicking it brings the app forward.
    foreground: bool,
}

impl Category {
    fn of(actions: &[NotificationActionSpec], preview: NotificationPreview, open: &str) -> Self {
        let has = |id: &str| actions.iter().any(|action| action.id == id);
        if has("record") {
            // Only Record with Ignore is a detection ask.
            return if has("dismiss") && !has("ignore") {
                Self::CalendarReminder
            } else {
                Self::Record
            };
        }
        match actions.iter().find(|action| action.id == "open") {
            Some(action) if !action.label.trim().is_empty() => {
                Self::Open(action.label.trim().to_owned())
            }
            Some(_) => Self::Open(open.into()),
            None => Self::Notice(preview),
        }
    }

    fn preview(&self, labels: &NotificationLabels) -> &'static str {
        match self {
            Self::Record | Self::Notice(NotificationPreview::Detection) => labels.detection,
            Self::CalendarReminder => labels.calendar,
            Self::Notice(NotificationPreview::Recording) => labels.recording,
            Self::Notice(NotificationPreview::Meeting) => labels.meeting,
            Self::Open(_) | Self::Notice(NotificationPreview::App) => labels.app,
        }
    }

    /// Its identifier. "Open" keeps `broscribe-open`; any other title gets
    /// its own, spelt in hex, so every title is a valid identifier, the same
    /// title always gets the same one and two titles never share one.
    fn identifier(&self) -> String {
        match self {
            Self::Record => "broscribe-record".into(),
            Self::CalendarReminder => "broscribe-calendar-reminder".into(),
            Self::Open(label) if label == OPEN => "broscribe-open".into(),
            Self::Open(label) => format!("broscribe-open-{}", hex(label)),
            Self::Notice(preview) => match preview {
                NotificationPreview::Detection => "broscribe-notice-detection",
                NotificationPreview::Recording => "broscribe-notice-recording",
                NotificationPreview::Meeting => "broscribe-notice-meeting",
                NotificationPreview::App => "broscribe-notice-app",
            }
            .into(),
        }
    }

    fn buttons(&self, labels: &NotificationLabels) -> Vec<Button> {
        match self {
            Self::Record => vec![
                Button {
                    id: "record".into(),
                    action: "record",
                    title: labels.record.into(),
                    foreground: false,
                },
                Button {
                    id: "ignore".into(),
                    action: "ignore",
                    title: labels.ignore.into(),
                    foreground: false,
                },
            ],
            // Native ids unique among all categories; each reports the
            // action the agent answers.
            Self::CalendarReminder => vec![
                Button {
                    id: "calendar-record".into(),
                    action: "record",
                    title: labels.record.into(),
                    foreground: false,
                },
                Button {
                    id: "calendar-dismiss".into(),
                    action: "dismiss",
                    title: labels.dismiss.into(),
                    foreground: false,
                },
            ],
            Self::Open(label) => vec![Button {
                id: open_action_id(label),
                action: "open",
                title: labels
                    .open_titles
                    .get(label.as_str())
                    .copied()
                    .unwrap_or(label)
                    .to_owned(),
                foreground: true,
            }],
            Self::Notice(_) => Vec::new(),
        }
    }

    /// Dismissing the notification is reported (`ignore` for an ask,
    /// `dismiss` for a calendar reminder).
    fn reports_dismiss(&self) -> bool {
        matches!(self, Self::Record | Self::CalendarReminder)
    }
}

/// Keep one copy of each stable category. A language switch replaces
/// their shared wording while retaining open buttons in every language.
#[derive(Clone)]
struct Categories {
    labels: NotificationLabels,
    kinds: BTreeSet<Category>,
}

impl Default for Categories {
    fn default() -> Self {
        let notices = [
            NotificationPreview::App,
            NotificationPreview::Detection,
            NotificationPreview::Recording,
            NotificationPreview::Meeting,
        ]
        .into_iter()
        .map(Category::Notice);
        // Keep actions from older installations even if their wording
        // changes in a future catalogue.
        let legacy = [OPEN, "Open meeting", "Sign in"].map(|label| Category::Open(label.into()));
        Self {
            labels: ENGLISH,
            kinds: [Category::Record, Category::CalendarReminder]
                .into_iter()
                .chain(legacy)
                .chain(notices)
                .collect(),
        }
    }
}

impl Categories {
    fn set_labels(&mut self, labels: NotificationLabels) {
        self.labels = labels;
        self.kinds.extend(
            self.labels
                .open_titles
                .keys()
                .copied()
                .chain([self.labels.open])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Category::Open(s.to_owned())),
        );
    }

    fn register(
        &mut self,
        actions: &[NotificationActionSpec],
        preview: NotificationPreview,
    ) -> Category {
        let category = Category::of(actions, preview, self.labels.open);
        self.kinds.insert(category.clone());
        category
    }
}

/// Each registration replaces the full set in Notification Center. Drop
/// the UI-loop borrow before entering native code.
fn update_categories<T>(
    center: &UNUserNotificationCenter,
    update: impl FnOnce(&mut Categories) -> T,
) -> T {
    let (result, categories) =
        CATEGORIES.with_borrow_mut(|current| (update(current), current.clone()));
    let registered: Vec<_> = categories
        .kinds
        .iter()
        .map(|kind| un_category(kind, &categories.labels))
        .collect();
    center.setNotificationCategories(&NSSet::from_retained_slice(&registered));
    result
}

/// `category` as Notification Center registers it.
fn un_category(
    category: &Category,
    labels: &NotificationLabels,
) -> Retained<UNNotificationCategory> {
    let buttons: Vec<_> = category
        .buttons(labels)
        .into_iter()
        .map(|button| {
            UNNotificationAction::actionWithIdentifier_title_options(
                &NSString::from_str(&button.id),
                &NSString::from_str(&button.title),
                if button.foreground {
                    UNNotificationActionOptions::Foreground
                } else {
                    UNNotificationActionOptions::empty()
                },
            )
        })
        .collect();
    UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_hiddenPreviewsBodyPlaceholder_options(
        &NSString::from_str(&category.identifier()),
        &NSArray::from_retained_slice(&buttons),
        &NSArray::<NSString>::new(),
        &NSString::from_str(category.preview(labels)),
        if category.reports_dismiss() {
            UNNotificationCategoryOptions::CustomDismissAction
        } else {
            UNNotificationCategoryOptions::empty()
        },
    )
}

fn with_delegate<T>(
    center: &UNUserNotificationCenter,
    register: impl FnOnce(&DelegateIvars) -> T,
) -> T {
    DELEGATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let delegate = slot.get_or_insert_with(NotificationDelegate::new);
        let result = register(delegate.ivars());
        center.setDelegate(Some(ProtocolObject::from_ref(&**delegate)));
        result
    })
}

fn with_callbacks<T>(f: impl FnOnce(&mut Callbacks) -> T) -> Option<T> {
    DELEGATE.with(|slot| {
        slot.borrow().as_ref().map(|delegate| {
            let mut callbacks = delegate
                .ivars()
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            f(&mut callbacks)
        })
    })
}

fn finish_authorization(generation: Arc<str>, allowed: bool) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        let Some((notification, callback)) =
            with_callbacks(|c| c.finish(&generation, allowed)).flatten()
        else {
            return;
        };
        if allowed {
            post_authorized(notification, callback, &generation);
        } else {
            callback(NotificationAction {
                id: notification.id,
                action: "__denied".into(),
            });
        }
    });
}

fn post_authorized(notification: Notification, callback: Callback, generation: &str) {
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let category = update_categories(&center, |categories| {
        categories.register(&notification.actions, notification.preview)
    });
    let content = UNMutableNotificationContent::new();
    set_generation(&content, generation);
    content.setTitle(&NSString::from_str(&notification.title));
    content.setBody(&NSString::from_str(&notification.body));
    content.setCategoryIdentifier(&NSString::from_str(&category.identifier()));
    // No sound object means a silent notification.
    if notification.sound {
        content.setSound(Some(&UNNotificationSound::defaultSound()));
    }
    // A result of a newer run replaces the earlier row in Notification Center.
    let identifiers = NSArray::from_retained_slice(&[NSString::from_str(&notification.id)]);
    center.removeDeliveredNotificationsWithIdentifiers(&identifiers);
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(&notification.id),
        &content,
        None,
    );
    let id = notification.id;
    let block = RcBlock::new(move |error: *mut NSError| {
        callback(NotificationAction {
            id: id.clone(),
            action: if error.is_null() {
                "__delivered"
            } else {
                "__post_failed"
            }
            .into(),
        });
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&block));
}

pub struct MacNotifier;
impl Notifier for MacNotifier {
    fn update_pending_text(&self, id: &str, title: String, body: String) {
        with_callbacks(|c| c.update_pending_text(id, title, body));
    }

    fn set_notification_labels(&self, labels: NotificationLabels) {
        if MainThreadMarker::new().is_some() && bundled() {
            update_categories(
                &UNUserNotificationCenter::currentNotificationCenter(),
                |categories| {
                    categories.set_labels(labels);
                },
            );
        }
    }

    fn authorization(&self) -> NotificationAuthorization {
        match authorization_status() {
            Some("not_determined") => NotificationAuthorization::NotDetermined,
            Some("denied") => NotificationAuthorization::Denied,
            Some("granted") => NotificationAuthorization::Granted,
            _ if bundled() => NotificationAuthorization::Unknown,
            _ => NotificationAuthorization::Unsupported,
        }
    }

    fn request_authorization(&self) -> NotificationAuthorization {
        let status = self.authorization();
        if status != NotificationAuthorization::NotDetermined {
            return status;
        }
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let completion = RcBlock::new(move |granted: Bool, error: *mut NSError| {
            let result = if !error.is_null() {
                NotificationAuthorization::Unknown
            } else if granted.as_bool() {
                NotificationAuthorization::Granted
            } else {
                NotificationAuthorization::Denied
            };
            let _ = sender.try_send(result);
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert
                    | UNAuthorizationOptions::Badge
                    | UNAuthorizationOptions::Sound,
                &completion,
            );
        receiver
            .recv_timeout(std::time::Duration::from_secs(120))
            .unwrap_or(NotificationAuthorization::Unknown)
    }

    fn notify(&self, title: &str, body: &str) -> Result<()> {
        let notification = Notification {
            preview: NotificationPreview::App,
            opens_on_click: false,
            id: format!("broscribe-{}", std::process::id()),
            title: title.into(),
            body: body.into(),
            actions: Vec::new(),
            sound: true,
        };
        self.notify_actionable(notification, Arc::new(|_| {}))
            .map(|_| ())
    }

    fn notify_actionable(
        &self,
        notification: Notification,
        callback: Callback,
    ) -> Result<NotificationDelivery> {
        if MainThreadMarker::new().is_none() {
            return Err(Error::Unsupported(
                "notifications must run on the application UI loop".into(),
            ));
        }
        // An unbundled command-line executable has no notification identity;
        // currentNotificationCenter may raise an Objective-C exception there.
        if !bundled() {
            return Ok(NotificationDelivery::Denied);
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let (generation, displaced) = with_delegate(&center, |delegate| {
            delegate
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(notification, callback)
        });
        // An evicted pending post can no longer reach the OS. Release the
        // caller to show its fallback, outside the delegate and callback locks.
        if let Some(entry) = displaced {
            (entry.callback)(NotificationAction {
                id: entry.id,
                action: "__post_failed".into(),
            });
        }
        let settings_center = center.clone();
        let block = RcBlock::new(move |granted: Bool, error: *mut NSError| {
            if !granted.as_bool() || !error.is_null() {
                finish_authorization(generation.clone(), false);
                return;
            }
            let generation = generation.clone();
            let settings = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
                // SAFETY: Apple guarantees this settings object during the callback.
                let settings = unsafe { settings.as_ref() };
                let visible = settings.authorizationStatus() == UNAuthorizationStatus::Authorized
                    && settings.alertSetting() == UNNotificationSetting::Enabled;
                finish_authorization(generation.clone(), visible);
            });
            settings_center.getNotificationSettingsWithCompletionHandler(&settings);
        });
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Badge
                | UNAuthorizationOptions::Sound,
            &block,
        );
        Ok(NotificationDelivery::Pending)
    }

    fn set_unmatched_action_handler(&self, callback: Callback) {
        if MainThreadMarker::new().is_some() && bundled() {
            with_delegate(
                &UNUserNotificationCenter::currentNotificationCenter(),
                |delegate| {
                    *delegate
                        .unmatched_action
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(callback);
                },
            );
        }
    }

    fn withdraw(&self, id: &str) -> Result<()> {
        if MainThreadMarker::new().is_none() {
            return Err(Error::Unsupported(
                "notifications must run on the application UI loop".into(),
            ));
        }
        // Even a banner whose callback aged out can still be in the center.
        if with_callbacks(|c| c.withdraw(id)).is_some() {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let identifiers = NSArray::from_retained_slice(&[NSString::from_str(id)]);
            center.removePendingNotificationRequestsWithIdentifiers(&identifiers);
            center.removeDeliveredNotificationsWithIdentifiers(&identifiers);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_identity_requires_the_app_or_agent_bundle() {
        use std::path::Path;

        let app = Some("org.broscribe.BroScribe");
        let agent = Some("org.broscribe.Agent");
        for (path, id, eligible) in [
            ("Renamed.APP", app, true),
            ("Agent.app", agent, true),
            ("work.app", None, false),
            ("Other.app", Some("org.example.other"), false),
            ("work.app/bin", app, false),
        ] {
            assert_eq!(notification_bundle(Path::new(path), id), eligible, "{path}");
        }
    }

    fn prompt(id: &str) -> Notification {
        Notification {
            id: id.into(),
            title: "Meeting detected".into(),
            body: "Synthetic call".into(),
            actions: vec![action("record", "Record"), action("ignore", "Ignore")],
            preview: NotificationPreview::Detection,
            opens_on_click: true,
            sound: false,
        }
    }

    #[test]
    fn only_the_current_pending_post_takes_the_latest_words_once() {
        let mut callbacks = Callbacks::default();
        let callback: Callback = Arc::new(|_| {});
        let (first, _) = callbacks.insert(prompt("ask"), callback.clone());
        let (current, displaced) = callbacks.insert(prompt("ask"), callback.clone());
        assert!(displaced.is_none());
        let (other, _) = callbacks.insert(prompt("other"), callback.clone());
        callbacks.update_pending_text("ask", "Chamada".into(), "Primeira".into());
        callbacks.update_pending_text("ask", "Appel".into(), "Deuxième".into());
        assert!(callbacks.finish(&first, true).is_none());
        let (posted, _) = callbacks.finish(&current, true).unwrap();
        assert_eq!(
            posted,
            Notification {
                title: "Appel".into(),
                body: "Deuxième".into(),
                ..prompt("ask")
            }
        );
        callbacks.update_pending_text("ask", "Later".into(), String::new());
        assert!(callbacks.finish(&current, false).is_none());
        assert!(Arc::ptr_eq(
            &callbacks.take_response("ask", &current).unwrap(),
            &callback
        ));
        assert_eq!(callbacks.finish(&other, false).unwrap().0, prompt("other"));
        assert!(callbacks.take_response("other", &other).is_none());
    }

    #[test]
    fn an_old_banner_cannot_consume_a_replacement_callback() {
        let mut callbacks = Callbacks::default();
        let old: Callback = Arc::new(|_| {});
        let new: Callback = Arc::new(|_| {});
        let (first, _) = callbacks.insert(prompt("same"), old.clone());
        callbacks.finish(&first, true).unwrap();
        let content = UNMutableNotificationContent::new();
        set_generation(&content, &first);
        let clicked = response_generation(&content).unwrap();

        let (second, _) = callbacks.insert(prompt("same"), new.clone());
        callbacks.update_pending_text("same", "Updated".into(), String::new());
        assert!(callbacks.take_response("same", &second).is_none());
        assert!(Arc::ptr_eq(
            &callbacks.take_response("same", &clicked).unwrap(),
            &old
        ));
        let (posted, _) = callbacks.finish(&second, true).unwrap();
        assert_eq!(posted.title, "Updated");
        assert!(callbacks.take_response("same", &clicked).is_none());
        assert!(Arc::ptr_eq(
            &callbacks.take_response("same", &second).unwrap(),
            &new
        ));
    }

    #[test]
    fn callback_responses_consume_one_entry_and_capacity_evicts_the_oldest() {
        let mut callbacks = Callbacks::default();
        let callback: Callback = Arc::new(|_| {});
        let replacement: Callback = Arc::new(|_| {});
        let (withdrawn, _) = callbacks.insert(prompt("n-0"), callback.clone());
        let (evicted, _) = callbacks.insert(prompt("n-1"), callback.clone());
        let (delivered, _) = callbacks.insert(prompt("n-2"), callback.clone());
        callbacks.finish(&delivered, true).unwrap();
        for ordinal in 3..MAX_CALLBACKS {
            callbacks.insert(prompt(&format!("n-{ordinal}")), callback.clone());
        }
        let (latest, _) = callbacks.insert(prompt("n-0"), replacement);
        let (_, displaced) = callbacks.insert(prompt("new"), callback.clone());
        assert!(displaced.is_some_and(|entry| Arc::ptr_eq(&entry.generation, &evicted)));
        let (_, displaced) = callbacks.insert(prompt("next"), callback.clone());
        assert!(displaced.is_none());
        assert_eq!(callbacks.0.len(), MAX_CALLBACKS);
        assert!(callbacks.finish(&evicted, true).is_none());
        assert!(callbacks.finish(&withdrawn, true).is_none());
        callbacks.withdraw("n-0");
        assert!(callbacks.finish(&latest, true).is_none());
        assert_eq!(callbacks.0.len(), MAX_CALLBACKS - 1);
        assert!(callbacks.0.iter().any(|entry| entry.id == "new"));
    }

    fn action(id: &str, label: &str) -> NotificationActionSpec {
        NotificationActionSpec {
            id: id.into(),
            label: label.into(),
        }
    }

    fn open(label: &str) -> Category {
        Category::of(&[action("open", label)], NotificationPreview::App, OPEN)
    }

    /// The one button an `open` category registers, which reports `open`:
    /// its native id and title.
    fn open_button(category: &Category) -> (String, String) {
        let buttons = category.buttons(&ENGLISH);
        assert_eq!(buttons.len(), 1, "{category:?}");
        assert!(buttons[0].foreground, "{category:?}");
        assert_eq!(buttons[0].action, "open", "{category:?}");
        (buttons[0].id.clone(), buttons[0].title.clone())
    }

    /// The action a response with this native identifier reports, with
    /// Notification Center's own body-click and dismiss identifiers.
    fn reported(identifier: &str) -> String {
        // SAFETY: these constants are provided by the linked framework.
        let (default, dismiss) = unsafe {
            (
                UNNotificationDefaultActionIdentifier.to_string(),
                UNNotificationDismissActionIdentifier.to_string(),
            )
        };
        reported_action(identifier, "broscribe-record", &default, &dismiss)
    }

    /// WRT-06: the button shows the label the request gives, as on Windows
    /// and Linux, and still reports `open`.
    #[test]
    fn an_open_button_shows_the_label_its_request_gives() {
        // "Final transcript ready" (broscribed's scheduler).
        let ready = open("Open meeting");
        assert_eq!(ready, Category::Open("Open meeting".into()));
        assert_eq!(
            open_button(&ready),
            (
                "open-4f70656e206d656574696e67".into(),
                "Open meeting".into()
            )
        );
        assert!(!ready.reports_dismiss());
        // "Sign-in required" (broscribed's integrations).
        assert_eq!(
            open_button(&open("Sign in")),
            ("open-5369676e20696e".into(), "Sign in".into())
        );
        // A finished summary (the app's generation notice) asks for "Open":
        // the category and action it always had.
        assert_eq!(open("Open").identifier(), "broscribe-open");
        assert_eq!(open_button(&open("Open")), ("open".into(), "Open".into()));
        // Space around a label is not shown.
        assert_eq!(open(" Open meeting\n"), ready);
        // An explicitly requested button with an empty label keeps "Open".
        for actions in [vec![action("open", "")], vec![action("open", "  ")]] {
            let category = Category::of(&actions, NotificationPreview::App, OPEN);
            assert_eq!(category.identifier(), "broscribe-open", "{actions:?}");
            assert_eq!(open_button(&category), ("open".into(), "Open".into()));
        }
    }

    #[test]
    fn hidden_previews_use_generic_text_and_actionless_categories_have_no_open_button() {
        for (category, expected) in [
            (Category::Record, "Meeting detected"),
            (Category::CalendarReminder, "Meeting starting"),
            (
                Category::Notice(NotificationPreview::Recording),
                "Recording update",
            ),
            (
                Category::Notice(NotificationPreview::Meeting),
                "Meeting update",
            ),
        ] {
            assert_eq!(
                un_category(&category, &ENGLISH)
                    .hiddenPreviewsBodyPlaceholder()
                    .to_string(),
                expected
            );
        }
        let category = Category::of(&[], NotificationPreview::Meeting, OPEN);
        assert!(un_category(&category, &ENGLISH).actions().is_empty());
    }

    /// A meeting prompt keeps its own Record and Ignore buttons and
    /// category, whatever else it carries.
    #[test]
    fn a_meeting_prompt_keeps_record_and_ignore() {
        for actions in [
            vec![action("record", "Record"), action("ignore", "Ignore")],
            vec![action("open", "Open meeting"), action("record", "Record")],
        ] {
            let prompt = Category::of(&actions, NotificationPreview::App, OPEN);
            assert_eq!(prompt, Category::Record, "{actions:?}");
            assert_eq!(prompt.identifier(), "broscribe-record");
            assert!(prompt.reports_dismiss());
            assert_eq!(
                prompt.buttons(&ENGLISH),
                vec![
                    Button {
                        id: "record".into(),
                        action: "record",
                        title: "Record".into(),
                        foreground: false,
                    },
                    Button {
                        id: "ignore".into(),
                        action: "ignore",
                        title: "Ignore".into(),
                        foreground: false,
                    },
                ]
            );
        }
    }

    /// A calendar reminder's Record and Dismiss are their own category,
    /// never the detection ask's: its buttons report `record` and
    /// `dismiss`, and so does swiping it away.
    #[test]
    fn a_calendar_reminder_has_record_and_dismiss_and_never_ignore() {
        let reminder = Category::of(
            &[action("record", "Record"), action("dismiss", "Dismiss")],
            NotificationPreview::App,
            OPEN,
        );
        assert_eq!(reminder, Category::CalendarReminder);
        assert_ne!(reminder.identifier(), Category::Record.identifier());
        assert!(reminder.reports_dismiss());
        let buttons = reminder.buttons(&ENGLISH);
        assert_eq!(
            buttons
                .iter()
                .map(|button| (button.title.as_str(), button.action))
                .collect::<Vec<_>>(),
            [("Record", "record"), ("Dismiss", "dismiss")]
        );
        // SAFETY: these constants are provided by the linked framework.
        let (default, dismiss) = unsafe {
            (
                UNNotificationDefaultActionIdentifier.to_string(),
                UNNotificationDismissActionIdentifier.to_string(),
            )
        };
        let category = reminder.identifier();
        for button in &buttons {
            assert_eq!(
                reported_action(&button.id, &category, &default, &dismiss),
                button.action
            );
        }
        assert_eq!(
            reported_action(&dismiss, &category, &default, &dismiss),
            "dismiss"
        );
        // Both are registered from the start, with unique native ids.
        let registered = Categories::default().kinds;
        assert!(registered.contains(&Category::Record));
        assert!(registered.contains(&reminder));
        let mut ids = BTreeSet::new();
        for category in &registered {
            for button in category.buttons(&ENGLISH) {
                assert!(ids.insert(button.id.clone()), "{button:?} shares its id");
            }
        }
    }

    #[test]
    fn foreground_notifications_play_their_sound_only_when_posted_with_one() {
        assert!(presentation(true).contains(UNNotificationPresentationOptions::Sound));
        assert!(!presentation(false).contains(UNNotificationPresentationOptions::Sound));
        for sound in [true, false] {
            assert!(presentation(sound).contains(
                UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List
            ));
        }
    }

    /// Record, Ignore, a body click and a dismissal report what they
    /// always did.
    #[test]
    fn record_ignore_body_click_and_dismiss_report_as_before() {
        assert_eq!(reported("record"), "record");
        assert_eq!(reported("ignore"), "ignore");
        // SAFETY: these constants are provided by the linked framework.
        let (default, dismiss) = unsafe {
            (
                UNNotificationDefaultActionIdentifier.to_string(),
                UNNotificationDismissActionIdentifier.to_string(),
            )
        };
        assert_eq!(reported(&default), "open");
        assert_eq!(reported(&dismiss), "ignore");
        // Only an `open` button's own identifier is read as `open`.
        for other in ["open-", "open-4", "open-4F", "open-zz", "opener", "Open"] {
            assert_eq!(reported(other), other);
        }
    }

    /// Notification Center wants every action identifier unique among all
    /// the app's categories: every button registered has its own, and each
    /// reports the action it stands for (every `open` button `open`).
    #[test]
    fn every_registered_button_has_its_own_native_id() {
        let mut categories = Categories::default();
        let open_labels = [
            ("Open", "Open", "Ouvrir"),
            ("Abrir", "Open", "Ouvrir"),
            ("Ouvrir", "Open", "Ouvrir"),
            ("Open meeting", "Open meeting", "Ouvrir la réunion"),
            ("Ouvrir la réunion", "Open meeting", "Ouvrir la réunion"),
            ("Sign in", "Sign in", "Se connecter"),
            ("Entrar", "Sign in", "Se connecter"),
        ];
        categories.set_labels(NotificationLabels {
            open_titles: open_labels.iter().map(|&(id, en, _)| (id, en)).collect(),
            ..ENGLISH
        });
        for title in [
            "Synthetic button",
            "open",
            "Open-meeting",
            "Open meeting…",
            "Reunião aberta",
            "Record",
            "Ignore",
        ] {
            categories.register(&[action("open", title)], NotificationPreview::App);
        }
        let kinds = categories.kinds.clone();
        let french = NotificationLabels {
            open_titles: open_labels.iter().map(|&(id, _, fr)| (id, fr)).collect(),
            record: "Enregistrer",
            ignore: "Ignorer",
            dismiss: "Fermer",
            open: "Ouvrir",
            detection: "Réunion détectée",
            calendar: "Début de réunion",
            recording: "État de l’enregistrement",
            meeting: "État de la réunion",
            app: "État de BroScribe",
        };
        categories.set_labels(french.clone());
        assert_eq!(categories.kinds, kinds);
        for (label, _, _) in open_labels {
            assert!(categories.kinds.contains(&open(label)));
        }
        assert_eq!(
            categories.register(&[action("open", "")], NotificationPreview::App),
            open("Ouvrir")
        );
        let mut category_ids = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for category in &categories.kinds {
            assert!(category_ids.insert(category.identifier()));
            let placeholder = match category {
                Category::Record | Category::Notice(NotificationPreview::Detection) => {
                    french.detection
                }
                Category::CalendarReminder => french.calendar,
                Category::Notice(NotificationPreview::Recording) => french.recording,
                Category::Notice(NotificationPreview::Meeting) => french.meeting,
                Category::Open(_) | Category::Notice(NotificationPreview::App) => french.app,
            };
            assert_eq!(
                un_category(category, &categories.labels)
                    .hiddenPreviewsBodyPlaceholder()
                    .to_string(),
                placeholder
            );
            for button in category.buttons(&categories.labels) {
                match button.action {
                    "record" => assert_eq!(button.title, french.record),
                    "ignore" => assert_eq!(button.title, french.ignore),
                    "dismiss" => assert_eq!(button.title, french.dismiss),
                    "open" => {
                        let Category::Open(original) = category else {
                            unreachable!()
                        };
                        assert_eq!(button.id, open_action_id(original));
                        let expected = match original.as_str() {
                            "Open" | "Abrir" => "Ouvrir",
                            "Open meeting" => "Ouvrir la réunion",
                            "Sign in" | "Entrar" => "Se connecter",
                            other => other,
                        };
                        assert_eq!(button.title, expected);
                    }
                    _ => panic!("unexpected button {button:?}"),
                }
                assert_eq!(reported(&button.id), button.action, "{button:?}");
                assert!(button.id.is_ascii(), "{button:?}");
                assert!(ids.insert(button.id.clone()), "{button:?} shares its id");
            }
        }
        for id in ["record", "ignore", "open", "open-4f70656e206d656574696e67"] {
            assert!(ids.contains(id), "{id}");
        }
    }

    /// The same title always gets the same identifier, and two titles
    /// never share one, with each other or with the fixed categories.
    #[test]
    fn each_title_has_one_stable_category() {
        assert_eq!(
            open("Open meeting").identifier(),
            "broscribe-open-4f70656e206d656574696e67"
        );
        let titles = [
            "Open",
            "Open meeting",
            "Sign in",
            "open",
            "Open-meeting",
            "Open meeting…",
            "Reunião aberta",
            "broscribe-open",
            "Record",
        ];
        let mut identifiers = BTreeSet::from([Category::Record.identifier()]);
        let mut natives = BTreeSet::from(["record".to_owned(), "ignore".to_owned()]);
        for title in titles {
            let identifier = open(title).identifier();
            assert_eq!(identifier, open(title).identifier(), "{title}");
            assert!(identifier.starts_with("broscribe-open"), "{identifier}");
            assert!(identifier.is_ascii(), "{identifier}");
            assert!(identifiers.insert(identifier), "{title} shares one");
            // Its button's native id too: stable, its own, and `open`.
            let (native, _) = open_button(&open(title));
            assert_eq!(native, open_button(&open(title)).0, "{title}");
            assert_eq!(reported(&native), "open", "{title}");
            assert!(natives.insert(native), "{title} shares its action id");
        }
    }

    /// The first registration already holds the labels the app is known to
    /// use, so a notification an earlier run left keeps its button after a
    /// relaunch; registering a new title keeps those registered before it,
    /// so an earlier notification keeps its button.
    #[test]
    fn registering_a_title_keeps_the_earlier_ones() {
        let mut registry = Categories::default();
        registry.register(
            &[action("open", "Synthetic first")],
            NotificationPreview::App,
        );
        for category in [
            Category::Record,
            open("Open"),
            open("Open meeting"),
            open("Sign in"),
        ] {
            assert!(registry.kinds.contains(&category), "{category:?}");
        }
        registry.register(
            &[action("open", "Synthetic second")],
            NotificationPreview::App,
        );
        for category in [
            Category::Record,
            open("Open"),
            open("Synthetic first"),
            open("Synthetic second"),
        ] {
            assert!(registry.kinds.contains(&category), "{category:?}");
        }
        // A title registered again is still registered once.
        registry.register(
            &[action("open", "Synthetic first")],
            NotificationPreview::App,
        );
        assert_eq!(
            registry
                .kinds
                .iter()
                .filter(|category| **category == open("Synthetic first"))
                .count(),
            1
        );
    }
}
