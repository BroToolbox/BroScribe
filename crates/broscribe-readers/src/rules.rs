//! Embedded, structural-only reader rules. `verified` and
//! `structural_verified` are separate from owner-run in-call verification.
use crate::activity::{IntervalBuilder, SampleParticipant};
use crate::captions::{RawCaption, folded_name, normalize_name};
use crate::selector::Selector;
use crate::{ActiveSpeakerEvent, CaptionTracker, ReaderEvent, RosterEvent, RosterMember};
use broscribe_core::names::has_self_tag;
use broscribe_core::schema::sha256_hex;
use broscribe_core::{Error, Result};
use broscribe_platform::ui::url_origin;
use broscribe_platform::{
    AxNode, AxRect, AxScopePolicy, AxTree, VisualTileQuery, VisualTileResult,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// Synthetic per-rule, per-platform conformance matrix for the platform
/// crates' mapper tests (test support only, never in production builds).
#[cfg(any(test, feature = "conformance"))]
pub mod conformance;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub selector: Option<Selector>,
    #[serde(default = "default_attribute")]
    pub attribute: String,
    #[serde(default)]
    pub index: usize,
    pub strip_prefix: Option<String>,
    /// Additional locale prefixes to strip (first match wins, case-insensitive).
    #[serde(default)]
    pub strip_prefixes: Vec<String>,
}
fn default_attribute() -> String {
    "value".into()
}
impl Field {
    fn read(&self, scope: &AxNode) -> Option<String> {
        let node = if let Some(selector) = &self.selector {
            selector.select_nth_within(scope, self.index)?
        } else {
            scope
        };
        let value = match self.attribute.as_str() {
            "value" => node.value.as_ref().or(node.title.as_ref()),
            "title" => node.title.as_ref(),
            "description" => node.description.as_ref(),
            "identifier" => node.identifier.as_ref(),
            _ => None,
        }?;
        let mut text = value.as_str();
        if let Some(prefix) = &self.strip_prefix
            && let Some(stripped) = strip_prefix_ci(text, prefix)
        {
            text = stripped;
        } else {
            for prefix in &self.strip_prefixes {
                if let Some(stripped) = strip_prefix_ci(text, prefix) {
                    text = stripped;
                    break;
                }
            }
        }
        (!text.trim().is_empty()).then(|| text.trim().to_owned())
    }

    /// Whether reading it may need a web document's own value: a value read
    /// of a node that may be a document (`items` selects the node when the
    /// field has no selector of its own).
    fn reads_document_value(&self, items: &Selector) -> bool {
        self.attribute == "value"
            && self
                .selector
                .as_ref()
                .unwrap_or(items)
                .may_select_document()
    }
}
#[derive(Clone, Debug, Deserialize)]
pub struct RosterRule {
    pub items: Selector,
    pub name: Field,
    pub email: Option<Field>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct CaptionRule {
    pub items: Selector,
    pub speaker: Field,
    pub text: Field,
    pub id: Option<Field>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveRule {
    pub items: Selector,
    #[serde(default)]
    pub extra_items: Vec<Selector>,
    pub name: Field,
}

/// Data-driven participant tile extraction for speaking/active/muted/self
/// intervals and optional visual/OCR fallback (design §9).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TileRule {
    pub items: Selector,
    /// Optional additional tile container selectors (e.g. supporting both
    /// Electron DOM trees and native AccessKit/GPUI trees under one app rule).
    #[serde(default)]
    pub extra_items: Vec<Selector>,
    pub name: Field,
    #[serde(default)]
    pub fallback_name: Option<Field>,
    #[serde(default)]
    pub speaking: Vec<Selector>,
    #[serde(default)]
    pub active: Vec<Selector>,
    #[serde(default)]
    pub muted: Vec<Selector>,
    #[serde(default)]
    pub self_marker: Vec<Selector>,
    /// Optional AX node whose `frame` locates the tile's speaking badge for
    /// visual fallback.
    #[serde(default)]
    pub visual_badge: Option<Selector>,
    /// Optional case-insensitive suffix in a tile's description marking it as
    /// active speaker (e.g. Zoom's `"active speaker"`).
    #[serde(default)]
    pub description_active_suffix: Option<String>,
    /// When set and exactly two named tiles exist without an explicit active
    /// marker, the larger tile marks `active` if its area is at least
    /// `area_active_ratio` times the smaller.
    #[serde(default)]
    pub area_active_ratio: Option<f64>,
}
/// Call-state selectors (plan H): positive, structural and scoped to a
/// recognised call or post-call surface, never chat or caption text.
/// `active` matches an in-call control (any one selector); an `ended`
/// surface needs every selector of one of its groups. A post-call surface
/// counts only inside a [`CallContext`] whose call identity can be read, so
/// it can be tied to the very call seen active. `end_on_window_closed`
/// instead ties the call to the application's top-level windows that showed
/// an in-call control: once the platform verified every one of them
/// destroyed (not hidden, minimized, on another Space or merely missing
/// from a snapshot) and nothing in-call remains, the call ended. Without
/// either a rule has in-call evidence only. Absence is unknown, never an
/// end.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CallRule {
    #[serde(default)]
    pub active: Vec<Selector>,
    #[serde(default)]
    pub ended: Vec<EndedSurface>,
    #[serde(default)]
    pub context: Option<CallContext>,
    #[serde(default)]
    pub end_on_window_closed: bool,
}
/// One recognisable post-call surface: all of its selectors must match.
#[derive(Clone, Debug, Deserialize)]
pub struct EndedSurface {
    pub all: Vec<Selector>,
}
/// Which call an observation belongs to: call selectors are matched inside
/// each `scope` element (a web area). Its identity needs both the
/// platform's identity of that very element (a new document is a new
/// element) and its document URL with a listed origin and a first path
/// segment of the `key` shape (the call code). The identity stays in memory
/// as a hash; it is never logged, sent or stored. The origins also scope
/// snapshots: documents of other origins are not read.
#[derive(Clone, Debug, Deserialize)]
pub struct CallContext {
    pub scope: Selector,
    /// Accepted `scheme://host` origins, compared ASCII case-insensitively.
    pub origins: Vec<String>,
    /// Shape of the call segment: `a` an ASCII lowercase letter, `9` an
    /// ASCII digit, any other character itself.
    pub key: String,
}
impl CallContext {
    /// The canonical `origin/call-code` `url` names, or `None` for another
    /// origin or shape.
    pub fn call_code(&self, url: &str) -> Option<String> {
        let origin = url_origin(url)?;
        if !self.origins.iter().any(|o| o.eq_ignore_ascii_case(&origin)) {
            return None;
        }
        let rest = &url[url.find("://")? + 3..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let segment = rest[end..]
            .strip_prefix('/')?
            .split(['/', '?', '#'])
            .next()?;
        let shaped = segment.chars().count() == self.key.chars().count()
            && segment.chars().zip(self.key.chars()).all(|(c, p)| match p {
                'a' => c.is_ascii_lowercase(),
                '9' => c.is_ascii_digit(),
                p => c == p,
            });
        shaped.then(|| format!("{origin}/{segment}"))
    }
    /// The identity of the call shown in `scope`: its document element and
    /// call code, hashed; `None` when either cannot be read.
    pub fn identity(&self, scope: &AxNode) -> Option<String> {
        let document = scope.document.as_ref()?;
        let element = document.element()?;
        let code = self.call_code(document.url()?)?;
        Some(sha256_hex(format!("{element}\u{0}{code}").as_bytes()))
    }
}
/// What one snapshot shows about calls, before the reader incarnation's
/// own history is applied (the host's job).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallReading {
    /// A whole, untruncated snapshot read with call selectors.
    pub complete: bool,
    /// Calls with a visible in-call control, by identity (`None`: no
    /// readable identity, or a rule without a context policy).
    pub active: Vec<Option<String>>,
    /// Calls showing a whole post-call surface (and no in-call control),
    /// by identity; only identifiable ones are listed.
    pub ended: Vec<String>,
    /// `end_on_window_closed` rules only: the element token of each
    /// top-level window showing an in-call control (`None`: a window
    /// without a token, or a control outside every window).
    pub active_windows: Vec<Option<String>>,
    /// The element tokens of every top-level window in the snapshot.
    pub windows: Vec<String>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct ReaderRule {
    pub id: String,
    pub bundle_ids: Vec<String>,
    pub verified: bool,
    pub structural_verified: bool,
    /// A Chromium-based browser or Electron app: while its reader runs,
    /// `AXManualAccessibility` is turned on if the app reports it off, and
    /// restored when the last reader of that process stops.
    #[serde(default)]
    pub manual_accessibility: bool,
    /// Apps such as Teams desktop that expose participant tiles and controls
    /// only when `AXEnhancedUserInterface` is enabled; leased per process and
    /// restored when the last reader stops.
    #[serde(default)]
    pub enhanced_user_interface: bool,
    /// Whether this rule may use the non-prompting visual/OCR tile fallback
    /// when AX alone lacks speaking indicators or tile names.
    #[serde(default)]
    pub visual_fallback: bool,
    /// Language -> self-labels. Unknown language uses all configured labels.
    pub self_labels: std::collections::BTreeMap<String, Vec<String>>,
    pub roster: RosterRule,
    pub captions: Option<CaptionRule>,
    pub active_speaker: Option<ActiveRule>,
    /// Optional participant tile rules for speaking/active/presence intervals.
    #[serde(default)]
    pub tiles: Option<TileRule>,
    /// Without it the reader reports no call state (always unknown).
    #[serde(default)]
    pub call: Option<CallRule>,
}

/// One tile extracted from an accessibility tree before visual fallback.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtractedTile {
    pub tile_id: String,
    pub name: Option<String>,
    pub is_self: bool,
    pub speaking: bool,
    pub active: bool,
    pub muted: bool,
    pub frame: Option<AxRect>,
    pub badge_frame: Option<AxRect>,
}

/// What one snapshot shows to a rule before the reader's history is
/// applied: pure, so it is computed off the UI loop
/// ([`crate::SnapshotJob::run`]); [`RuleEngine::apply`] adds the history.
#[derive(Clone, Debug, Default)]
pub struct Extracted {
    /// Normalized names and e-mails, in tree order, without repeats.
    roster: Vec<RosterMember>,
    /// The roster is whole (an untruncated snapshot).
    whole: bool,
    captions: Vec<RawCaption>,
    active: Option<String>,
    tiles: Vec<ExtractedTile>,
}

impl Extracted {
    /// Visual/OCR fallback queries for tiles that have a screen frame and
    /// either lack an AX speaking indicator or lack an AX display name.
    pub fn visual_queries(&self) -> Vec<VisualTileQuery> {
        self.tiles
            .iter()
            .filter_map(|t| {
                let frame = t.frame.filter(AxRect::is_valid)?;
                let needs_name = t.name.is_none();
                let needs_speaking = !t.is_self && !t.muted && !t.speaking;
                (needs_name || needs_speaking).then(|| VisualTileQuery {
                    tile_id: t.tile_id.clone(),
                    frame,
                    badge_frame: t.badge_frame,
                    needs_speaking,
                    needs_name,
                })
            })
            .collect()
    }
}

impl ReaderRule {
    pub fn parse(source: &str) -> Result<Self> {
        toml::from_str(source).map_err(|e| Error::InvalidInput(format!("reader rule: {e}")))
    }
    pub fn labels(&self) -> Vec<String> {
        self.self_labels.values().flatten().cloned().collect()
    }
    /// A macOS bundle id, Linux application id / binary name or Windows
    /// executable file name, compared like detection rules: ASCII
    /// case-insensitive, a trailing `*` matching by prefix.
    pub fn matches_app(&self, native_id: &str) -> bool {
        self.bundle_ids
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => native_id
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix)),
                None => pattern.eq_ignore_ascii_case(native_id),
            })
    }

    /// Every selector of the rule (items, fields, call state).
    pub fn selectors(&self) -> Vec<&Selector> {
        fn field(field: &Field) -> Option<&Selector> {
            field.selector.as_ref()
        }
        let mut out = vec![&self.roster.items];
        out.extend(field(&self.roster.name));
        out.extend(self.roster.email.as_ref().and_then(field));
        if let Some(c) = &self.captions {
            out.push(&c.items);
            out.extend(field(&c.speaker));
            out.extend(field(&c.text));
            out.extend(c.id.as_ref().and_then(field));
        }
        if let Some(a) = &self.active_speaker {
            out.push(&a.items);
            out.extend(&a.extra_items);
            out.extend(field(&a.name));
        }
        if let Some(t) = &self.tiles {
            out.push(&t.items);
            out.extend(&t.extra_items);
            out.extend(field(&t.name));
            out.extend(t.fallback_name.as_ref().and_then(field));
            out.extend(&t.speaking);
            out.extend(&t.active);
            out.extend(&t.muted);
            out.extend(&t.self_marker);
            out.extend(t.visual_badge.as_ref());
        }
        if let Some(call) = &self.call {
            out.extend(&call.active);
            out.extend(call.ended.iter().flat_map(|s| &s.all));
            out.extend(call.context.as_ref().map(|c| &c.scope));
        }
        out
    }

    /// Whether any selector or field reads a web document's own value
    /// (whole-document text), which readers otherwise skip.
    pub fn reads_document_text(&self) -> bool {
        let mut fields: Vec<(&Field, &Selector)> = vec![(&self.roster.name, &self.roster.items)];
        fields.extend(self.roster.email.iter().map(|f| (f, &self.roster.items)));
        if let Some(c) = &self.captions {
            fields.extend([(&c.speaker, &c.items), (&c.text, &c.items)]);
            fields.extend(c.id.iter().map(|f| (f, &c.items)));
        }
        if let Some(a) = &self.active_speaker {
            fields.push((&a.name, &a.items));
        }
        if let Some(t) = &self.tiles {
            fields.push((&t.name, &t.items));
            fields.extend(t.fallback_name.iter().map(|f| (f, &t.items)));
        }
        self.selectors().iter().any(|s| s.reads_document_value())
            || fields
                .iter()
                .any(|(field, items)| field.reads_document_value(items))
    }

    /// What a reader incarnation of this rule may read: documents of the
    /// call context's origins (all documents without one), and document
    /// text only when the rule reads it.
    pub fn scope_policy(&self) -> AxScopePolicy {
        AxScopePolicy {
            origins: self
                .call
                .as_ref()
                .and_then(|call| call.context.as_ref())
                .map(|context| context.origins.clone())
                .unwrap_or_default(),
            document_text: self.reads_document_text(),
        }
    }

    /// What `tree` shows about calls. A truncated tree, or a rule without
    /// call selectors, is an incomplete, empty reading. With a context
    /// policy each scope is read on its own: an in-call control there makes
    /// that call active, else a whole post-call surface there ends that
    /// call if its identity is readable; an in-call control outside every
    /// scope still counts as an unidentified active call. Without one, only
    /// in-call controls count. Every selector stops at its first match.
    pub fn read_call(&self, tree: &AxTree) -> CallReading {
        let Some(rule) = &self.call else {
            return CallReading::default();
        };
        if tree.truncated() {
            return CallReading::default();
        }
        let mut reading = CallReading {
            complete: true,
            ..CallReading::default()
        };
        let in_call = |scope: &AxNode| rule.active.iter().any(|s| s.any(scope));
        if let Some(context) = &rule.context {
            for scope in context.scope.select(&tree.root) {
                let identity = context.identity(scope);
                if in_call(scope) {
                    if !reading.active.contains(&identity) {
                        reading.active.push(identity);
                    }
                } else if let Some(identity) = identity
                    // A minimized window's page is not current: never an end.
                    && !scope.document.as_ref().is_some_and(|d| d.hidden())
                    && rule.ended.iter().any(|surface| {
                        !surface.all.is_empty() && surface.all.iter().all(|s| s.any(scope))
                    })
                    && !reading.ended.contains(&identity)
                {
                    reading.ended.push(identity);
                }
            }
        }
        for window in tree.root.children.iter().filter(|n| n.role == "AXWindow") {
            let token = window
                .document
                .as_ref()
                .and_then(|d| d.element())
                .map(str::to_owned);
            if let Some(token) = &token {
                reading.windows.push(token.clone());
            }
            if rule.end_on_window_closed && in_call(window) {
                reading.active_windows.push(token);
            }
        }
        if reading.active.is_empty() && in_call(&tree.root) {
            reading.active.push(None);
        }
        if rule.end_on_window_closed
            && !reading.active.is_empty()
            && (reading.active_windows.is_empty()
                || rule
                    .active
                    .iter()
                    .any(|s| s.any_outside_windows(&tree.root)))
        {
            // Even one loose control makes a window-only end unreliable.
            reading.active_windows.push(None);
        }
        reading
    }

    /// The roster, captions and active speaker `tree` shows (pure).
    pub fn extract(&self, tree: &AxTree) -> Extracted {
        let mut roster: Vec<RosterMember> = Vec::new();
        let mut seen_roster = HashMap::new();
        for item in self.roster.items.select(&tree.root) {
            if let Some(name) = self.roster.name.read(item) {
                let entry = (
                    normalize_name(&name),
                    self.roster
                        .email
                        .as_ref()
                        .and_then(|field| field.read(item)),
                );
                // Reordering a comma-form name can move a trailing self tag.
                let is_self = has_self_tag(&name) || (entry.0 != name && has_self_tag(&entry.0));
                let index = *seen_roster.entry(entry.clone()).or_insert_with(|| {
                    roster.push(RosterMember {
                        name: entry.0,
                        email: entry.1,
                        is_self: false,
                    });
                    roster.len() - 1
                });
                roster[index].is_self |= is_self;
            }
        }
        let captions = self
            .captions
            .as_ref()
            .map(|rule| {
                rule.items
                    .select(&tree.root)
                    .into_iter()
                    .filter_map(|item| {
                        Some(RawCaption {
                            id: rule.id.as_ref().and_then(|id| id.read(item)),
                            speaker_name: rule.speaker.read(item)?,
                            text: rule.text.read(item)?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active = self.active_speaker.as_ref().and_then(|rule| {
            std::iter::once(&rule.items)
                .chain(&rule.extra_items)
                .flat_map(|sel| sel.select(&tree.root))
                .find_map(|item| rule.name.read(item))
                .map(|raw| {
                    raw.split(", ")
                        .map(normalize_name)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
        });
        let mut tiles = self
            .tiles
            .as_ref()
            .map(|rule| extract_tiles(rule, tree))
            .unwrap_or_default();
        // Apply two-tile area ratio heuristic when configured and no explicit
        // active tile was marked.
        if let Some(ratio) = self.tiles.as_ref().and_then(|t| t.area_active_ratio)
            && ratio > 1.0
            && !tiles.iter().any(|t| t.active || t.speaking)
        {
            let named: Vec<(usize, f64)> = tiles
                .iter()
                .enumerate()
                .filter_map(|(i, t)| {
                    (t.name.is_some() && !t.muted)
                        .then(|| t.frame.filter(AxRect::is_valid).map(|r| (i, r.area())))?
                })
                .collect();
            if named.len() == 2 {
                let (i0, a0) = named[0];
                let (i1, a1) = named[1];
                if a0 >= a1 * ratio {
                    tiles[i0].active = true;
                } else if a1 >= a0 * ratio {
                    tiles[i1].active = true;
                }
            }
        }
        Extracted {
            roster,
            whole: !tree.truncated(),
            captions,
            active,
            tiles,
        }
    }
}

/// The reader for a resolved native app identity; `None` when no AX/UIA/AT-SPI
/// rule covers it, so the session records without a reader.
pub fn reader_for_app<'a>(rules: &'a [ReaderRule], native_id: &str) -> Option<&'a ReaderRule> {
    rules.iter().find(|rule| rule.matches_app(native_id))
}

/// The browsers `meet.toml` is read in, in match order: rule ID, native app
/// identities as in `detect.toml`, `manual_accessibility` (Chromium only) and
/// whether the rule was verified in that browser.
const MEET_BROWSERS: [(&str, &[&str], bool, bool); 6] = [
    (
        "meet-chrome",
        &[
            "com.google.Chrome",
            "com.google.Chrome.app.*",
            "chrome",
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "org.chromium.Chromium",
            "chrome.exe",
        ],
        true,
        false,
    ),
    (
        "meet-edge",
        &[
            "com.microsoft.edgemac",
            "microsoft-edge",
            "microsoft-edge-stable",
            "msedge",
            "com.microsoft.Edge",
            "msedge.exe",
        ],
        true,
        false,
    ),
    ("meet-safari", &["com.apple.Safari"], false, false),
    (
        "meet-brave",
        &[
            "com.brave.Browser",
            "brave-browser",
            "brave-browser-stable",
            "brave",
            "brave.exe",
        ],
        true,
        false,
    ),
    (
        "meet-arc",
        &["company.thebrowser.Browser", "arc.exe"],
        true,
        false,
    ),
    (
        "meet-vivaldi",
        &[
            "com.vivaldi.Vivaldi",
            "vivaldi",
            "vivaldi-stable",
            "vivaldi-bin",
            "vivaldi.exe",
        ],
        true,
        false,
    ),
];

fn parse_builtin_rules() -> Result<Vec<Arc<ReaderRule>>> {
    let meet = ReaderRule::parse(include_str!("../readers/meet.toml"))?;
    let mut rules = vec![
        ReaderRule::parse(include_str!("../readers/teams.toml"))?,
        ReaderRule::parse(include_str!("../readers/zoom.toml"))?,
    ];
    rules.extend(
        MEET_BROWSERS.map(
            |(id, bundle_ids, manual_accessibility, verified)| ReaderRule {
                id: id.into(),
                bundle_ids: bundle_ids.iter().map(|&b| b.into()).collect(),
                verified,
                manual_accessibility,
                ..meet.clone()
            },
        ),
    );
    for raw in [
        include_str!("../readers/slack.toml"),
        include_str!("../readers/discord.toml"),
        include_str!("../readers/webex.toml"),
    ] {
        rules.push(ReaderRule::parse(raw)?);
    }
    Ok(rules.into_iter().map(Arc::new).collect())
}

/// Shared, process-wide memoized built-in reader rules so attaching a reader
/// never reparses embedded TOML and CSS selectors on GPUI's main thread.
pub fn builtin_rules_shared() -> Result<&'static [Arc<ReaderRule>]> {
    static CACHE: OnceLock<Vec<Arc<ReaderRule>>> = OnceLock::new();
    if let Some(rules) = CACHE.get() {
        return Ok(rules.as_slice());
    }
    let parsed = parse_builtin_rules()?;
    let _ = CACHE.set(parsed);
    Ok(CACHE.get().expect("initialized above").as_slice())
}

pub fn builtin_rules() -> Result<Vec<ReaderRule>> {
    Ok(builtin_rules_shared()?
        .iter()
        .map(|rule| (**rule).clone())
        .collect())
}

/// One reader incarnation's rule and history: caption revisions, the last
/// roster and active speaker, and the folded self-labels (computed once
/// per alias change).
pub struct RuleEngine {
    pub rule: Arc<ReaderRule>,
    captions: CaptionTracker,
    roster: Option<Vec<RosterMember>>,
    active: Option<String>,
    folded_self: Vec<String>,
    intervals: IntervalBuilder,
}
impl RuleEngine {
    pub fn new(rule: ReaderRule) -> Self {
        Self::shared(Arc::new(rule))
    }
    /// An engine over a rule shared with snapshot jobs.
    pub fn shared(rule: Arc<ReaderRule>) -> Self {
        let mut engine = Self {
            rule,
            captions: CaptionTracker::default(),
            roster: None,
            active: None,
            folded_self: Vec::new(),
            intervals: IntervalBuilder::default(),
        };
        engine.set_self_aliases(Vec::new());
        engine
    }
    pub fn set_self_aliases(&mut self, aliases: Vec<String>) {
        let mut folded: Vec<String> = self
            .rule
            .labels()
            .iter()
            .chain(&aliases)
            .map(|label| folded_name(label))
            .filter(|label| !label.is_empty())
            .collect();
        folded.sort();
        folded.dedup();
        self.folded_self = folded;
    }

    /// Clears library-specific self aliases and drops open activity intervals
    /// so a mid-recording authority transition cannot carry a prior library's
    /// `is_self` classification forward across continuous speech.
    pub fn reset_self_classification(&mut self) {
        self.set_self_aliases(Vec::new());
        self.intervals.clear_open_intervals();
    }
    /// [`ReaderRule::read_call`] of this engine's rule.
    pub fn read_call(&self, tree: &AxTree) -> CallReading {
        self.rule.read_call(tree)
    }
    pub fn read(&mut self, tree: &AxTree, observed_s: f64) -> Vec<ReaderEvent> {
        let extracted = self.rule.extract(tree);
        self.apply(extracted, observed_s)
    }
    /// Whether this rule has any non-visual AX speaking/active indicator.
    pub fn has_ax_speaking_source(&self) -> bool {
        self.rule.active_speaker.is_some()
            || self.rule.tiles.as_ref().is_some_and(|t| {
                !t.speaking.is_empty()
                    || !t.active.is_empty()
                    || t.description_active_suffix.is_some()
            })
    }
    /// Whether remote participants have been seen on the roster for several
    /// minutes without any speaking/active indicator (selector-health metric).
    /// Always `false` for rules that define no speaking/active/visual source.
    pub fn silent_selector_warning(&self) -> bool {
        let has_speaking_source = self.has_ax_speaking_source() || self.rule.visual_fallback;
        has_speaking_source && self.intervals.silent_selector_warning()
    }
    /// Current open speaking and active participant names (for diagnostics).
    pub fn current_speaking_and_active(&self) -> (Vec<String>, Vec<String>) {
        self.intervals.current_speaking_and_active()
    }
    /// Closes any open activity intervals (e.g. on unavailable snapshot or stop).
    pub fn close_intervals(&mut self) -> Vec<ReaderEvent> {
        self.intervals
            .close_all()
            .into_iter()
            .map(ReaderEvent::SpeakerActivity)
            .collect()
    }
    /// Applies what one snapshot showed ([`ReaderRule::extract`]) to this
    /// reader's history: changed roster, new caption revisions, a changed
    /// active speaker, and hysteresis-smoothed speaker-activity intervals.
    pub fn apply(&mut self, extracted: Extracted, observed_s: f64) -> Vec<ReaderEvent> {
        self.apply_with_visual(extracted, &[], observed_s)
    }
    /// Like [`Self::apply`], merging optional visual/OCR fallback observations
    /// additively (never removing AX detections, skipping muted tiles).
    pub fn apply_with_visual(
        &mut self,
        extracted: Extracted,
        visual: &[VisualTileResult],
        observed_s: f64,
    ) -> Vec<ReaderEvent> {
        let mut events = Vec::new();
        let visual_by_id: HashMap<&str, &VisualTileResult> =
            visual.iter().map(|r| (r.tile_id.as_str(), r)).collect();

        // Build per-snapshot participants for the interval builder from tiles,
        // roster, and active_speaker ("Talking:" banner). Roster events stay
        // strictly from `[roster]` selectors so OCR misreads or tile labels
        // never pollute `roster.json`.
        let mut samples: Vec<SampleParticipant> = Vec::new();
        let mut anonymous_remote_tiles = 0usize;

        for tile in &extracted.tiles {
            let vis = tile
                .frame
                .is_some()
                .then(|| visual_by_id.get(tile.tile_id.as_str()).copied())
                .flatten();
            let raw_name = tile
                .name
                .as_deref()
                .or_else(|| vis.and_then(|v| v.ocr_name.as_deref()));
            let Some(raw) = raw_name else {
                if !tile.is_self {
                    anonymous_remote_tiles += 1;
                }
                continue;
            };
            let explicit_self = tile.is_self || has_self_tag(raw);
            let normalized = normalize_name(raw);
            if normalized.is_empty() {
                if !explicit_self {
                    anonymous_remote_tiles += 1;
                }
                continue;
            }
            let is_self = explicit_self || self.folded_self.contains(&folded_name(&normalized));
            let speaking = !tile.muted && (tile.speaking || vis.is_some_and(|v| v.speaking));
            let active = !tile.muted && tile.active;
            samples.push(SampleParticipant {
                display_name: normalized,
                ocr_name: tile.name.is_none(),
                visual_speaking: speaking && !tile.speaking,
                is_self,
                speaking,
                active,
                muted: tile.muted,
            });
        }
        // Pre-index samples by participant key (preserving first-match order)
        // so roster and active-speaker merges are O(1) instead of recomputing
        // NFKC keys across all tiles.
        let mut sample_index: HashMap<String, usize> = HashMap::with_capacity(samples.len());
        for (i, s) in samples.iter().enumerate() {
            sample_index
                .entry(IntervalBuilder::participant_key(&s.display_name))
                .or_insert(i);
        }
        // Include roster-only participants and carry self evidence onto tiles.
        let mut members = extracted.roster;
        for member in &mut members {
            member.is_self |= self.folded_self.contains(&folded_name(&member.name));
            let key = IntervalBuilder::participant_key(&member.name);
            let index = *sample_index.entry(key).or_insert_with(|| {
                samples.push(SampleParticipant {
                    display_name: member.name.clone(),
                    ..Default::default()
                });
                samples.len() - 1
            });
            samples[index].is_self |= member.is_self;
        }
        // Merge active-speaker banner (e.g. Zoom "Talking: Ana, Marco").
        if let Some(active_name) = &extracted.active {
            for part in active_name.split(", ") {
                let explicit_self = has_self_tag(part);
                let normalized = normalize_name(part);
                if normalized.is_empty() {
                    continue;
                }
                let key = IntervalBuilder::participant_key(&normalized);
                match sample_index.entry(key) {
                    std::collections::hash_map::Entry::Occupied(slot) => {
                        let existing = &mut samples[*slot.get()];
                        if explicit_self {
                            existing.is_self = true;
                        }
                        if !existing.muted {
                            existing.speaking = true;
                            existing.visual_speaking = false;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        let is_self =
                            explicit_self || self.folded_self.contains(&folded_name(&normalized));
                        slot.insert(samples.len());
                        samples.push(SampleParticipant {
                            display_name: normalized,
                            is_self,
                            speaking: true,
                            ..Default::default()
                        });
                    }
                }
            }
        }

        // A truncated tree must not erase participants that fell beyond the cap.
        if extracted.whole && self.roster.as_ref() != Some(&members) {
            events.push(ReaderEvent::Roster(RosterEvent {
                observed_s,
                members: members.clone(),
            }));
            self.roster = Some(members);
        }
        if self.rule.captions.is_some() {
            events.extend(
                self.captions
                    .update(extracted.captions, observed_s, &self.folded_self)
                    .into_iter()
                    .map(ReaderEvent::Caption),
            );
        }
        let has_active = extracted.active.is_some();
        if self.rule.active_speaker.is_some() && extracted.active != self.active {
            if let Some(name) = &extracted.active {
                events.push(ReaderEvent::ActiveSpeaker(ActiveSpeakerEvent {
                    observed_s,
                    speaker_name: name.clone(),
                }));
            }
            self.active = extracted.active;
        }
        // Emit hysteresis-smoothed speaker-activity intervals when tile,
        // visual, or active-speaker evidence is observed (or while closing
        // previously opened intervals). `extracted.whole` gates `Present`
        // emissions so truncated snapshots never imply a complete participant
        // list.
        let has_activity_source = !extracted.tiles.is_empty() || has_active || !visual.is_empty();
        if has_activity_source || self.intervals.has_open() {
            let activity_events = self.intervals.observe_with_occupants(
                observed_s,
                true,
                extracted.whole,
                &samples,
                anonymous_remote_tiles,
            );
            events.extend(
                activity_events
                    .into_iter()
                    .map(ReaderEvent::SpeakerActivity),
            );
        } else if samples
            .iter()
            .any(|p| !p.is_self && !p.display_name.is_empty())
        {
            // Roster alone can reveal selector drift without opening intervals.
            self.intervals.observe_remote_roster(observed_s);
        }
        events
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut prefix_chars = prefix.chars().flat_map(char::to_lowercase);
    let mut pending: Option<char> = prefix_chars.next();
    if pending.is_none() {
        return Some(text);
    }
    for (byte_idx, ch) in text.char_indices() {
        let mut lower = ch.to_lowercase();
        while let Some(lc) = lower.next() {
            let expected = pending?;
            if lc != expected {
                return None;
            }
            pending = prefix_chars.next();
            if pending.is_none() {
                if lower.next().is_some() {
                    return None;
                }
                return Some(&text[byte_idx + ch.len_utf8()..]);
            }
        }
    }
    None
}

/// Collects pointers to every node sitting under a minimized or hidden
/// `AXWindow`/`AXWebArea` in one O(N) pass, avoiding an O(T × N) full-tree
/// walk per tile. Tiles inside hidden windows never request visual/OCR capture.
fn collect_hidden_nodes(
    node: &AxNode,
    parent_hidden: bool,
    out: &mut std::collections::HashSet<*const AxNode>,
) {
    let hidden = parent_hidden || node.document.as_ref().is_some_and(|d| d.hidden());
    if hidden {
        out.insert(std::ptr::from_ref(node));
    }
    for child in &node.children {
        collect_hidden_nodes(child, hidden, out);
    }
}

fn extract_tiles(rule: &TileRule, tree: &AxTree) -> Vec<ExtractedTile> {
    let mut out = Vec::new();
    let mut seen_ptrs = std::collections::HashSet::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut hidden_ptrs: Option<std::collections::HashSet<*const AxNode>> = None;
    let selectors = std::iter::once(&rule.items).chain(rule.extra_items.iter());
    for sel in selectors {
        for item in sel.select(&tree.root) {
            let item_ptr = std::ptr::from_ref(item);
            if !seen_ptrs.insert(item_ptr) {
                continue;
            }
            let idx = out.len();
            let hidden = hidden_ptrs
                .get_or_insert_with(|| {
                    let mut set = std::collections::HashSet::new();
                    collect_hidden_nodes(&tree.root, false, &mut set);
                    set
                })
                .contains(&item_ptr);
            let mut name = rule
                .name
                .read(item)
                .or_else(|| rule.fallback_name.as_ref().and_then(|f| f.read(item)));
            let mut active = rule.active.iter().any(|s| s.any(item));
            if let Some(suffix) = &rule.description_active_suffix
                && let Some(desc) = item.description.as_deref()
            {
                let parts: Vec<&str> = desc.split(", ").map(str::trim).collect();
                if parts.last().is_some_and(|p| p.eq_ignore_ascii_case(suffix)) {
                    active = true;
                }
                if name.is_none() && !parts.is_empty() && !parts[0].is_empty() {
                    name = Some(parts[0].to_owned());
                }
            }
            let speaking = rule.speaking.iter().any(|s| s.any(item));
            let muted = rule.muted.iter().any(|s| s.any(item));
            let is_self = rule.self_marker.iter().any(|s| s.any(item));
            let badge_frame = if hidden {
                None
            } else {
                rule.visual_badge
                    .as_ref()
                    .and_then(|sel| sel.select_within(item).into_iter().find_map(|n| n.frame))
            };
            let base_id = item
                .identifier
                .clone()
                .unwrap_or_else(|| format!("tile-{idx}"));
            let tile_id = if seen_ids.insert(base_id.clone()) {
                base_id
            } else {
                let mut n = idx;
                loop {
                    let candidate = format!("{base_id}#{n}");
                    if seen_ids.insert(candidate.clone()) {
                        break candidate;
                    }
                    n += 1;
                }
            };
            out.push(ExtractedTile {
                tile_id,
                name,
                is_self,
                speaking,
                active,
                muted,
                frame: (!hidden).then_some(item.frame).flatten(),
                badge_frame,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn node(role: &str, id: &str, value: &str, children: Vec<AxNode>) -> AxNode {
        AxNode {
            identifier: Some(id.into()),
            value: Some(value.into()),
            children,
            ..AxNode::new(role)
        }
    }
    #[test]
    fn all_embedded_rules_are_unverified_and_have_language_labels() {
        let rules = builtin_rules().unwrap();
        assert_eq!(rules.len(), 11);
        for r in rules {
            assert!(!r.verified && !r.structural_verified);
            assert!(r.self_labels.contains_key("pt"));
        }
    }
    #[test]
    fn synthetic_teams_tree_emits_roster_caption_and_deduplicates() {
        let rule = builtin_rules().unwrap().remove(0);
        let mut engine = RuleEngine::new(rule);
        let tree = AxTree {
            incomplete: Default::default(),
            root: node(
                "AXApplication",
                "",
                "",
                vec![
                    node(
                        "AXGroup",
                        "roster",
                        "",
                        vec![node(
                            "AXGroup",
                            "participant-1",
                            "",
                            vec![node(
                                "AXStaticText",
                                "display-name",
                                "Dária Solís (Guest)",
                                vec![],
                            )],
                        )],
                    ),
                    node(
                        "AXGroup",
                        "captions",
                        "",
                        vec![node(
                            "AXGroup",
                            "caption-1",
                            "",
                            vec![
                                node("AXStaticText", "speaker", "Você", vec![]),
                                node("AXStaticText", "text", "hello invented meeting", vec![]),
                            ],
                        )],
                    ),
                ],
            ),
        };
        let events = engine.read(&tree, 3.0);
        assert!(matches!(&events[0], ReaderEvent::Roster(r) if r.members[0].name == "Dária Solís"));
        assert!(
            matches!(&events[1], ReaderEvent::Caption(c) if c.is_self && c.text == "hello invented meeting")
        );
        assert!(engine.read(&tree, 4.0).is_empty());
    }

    fn rule(id: &str) -> ReaderRule {
        builtin_rules()
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
    }

    fn tree(children: Vec<AxNode>, truncated: bool) -> AxTree {
        AxTree {
            incomplete: broscribe_platform::AxIncomplete {
                read_failed: truncated,
                ..Default::default()
            },
            root: AxNode {
                children: vec![AxNode {
                    children,
                    ..AxNode::new("AXWindow")
                }],
                ..AxNode::new("AXApplication")
            },
        }
    }

    const CALL_URL: &str = "https://meet.google.com/abc-defg-hij?authuser=0";

    /// A web area of document element `element` at `url`.
    fn web(element: Option<&str>, url: Option<&str>, children: Vec<AxNode>) -> AxNode {
        AxNode {
            children,
            document: Some(broscribe_platform::DocumentContext::new(
                url.map(Into::into),
                element.map(Into::into),
                false,
            )),
            ..AxNode::new("AXWebArea")
        }
    }

    fn leave(label: &str) -> AxNode {
        AxNode {
            description: Some(label.into()),
            ..AxNode::new("AXButton")
        }
    }

    /// The Portuguese post-call page, heading text as a child.
    fn left_pt() -> Vec<AxNode> {
        vec![
            AxNode {
                children: vec![AxNode {
                    value: Some("Você saiu da reunião".into()),
                    ..AxNode::new("AXStaticText")
                }],
                ..AxNode::new("AXHeading")
            },
            AxNode {
                title: Some("Participar novamente".into()),
                ..AxNode::new("AXButton")
            },
        ]
    }

    #[test]
    fn record_auto_stop_meet_readings_carry_the_call_identity() {
        for id in ["meet-chrome", "meet-edge", "meet-safari"] {
            let engine = RuleEngine::new(rule(id));
            let context = rule(id).call.unwrap().context.unwrap();
            for label in ["Leave call", "Sair da chamada"] {
                let reading = engine.read_call(&tree(
                    vec![web(Some("doc-1"), Some(CALL_URL), vec![leave(label)])],
                    false,
                ));
                assert!(reading.complete);
                assert_eq!(reading.active.len(), 1, "{id} {label}");
                assert!(reading.active[0].is_some());
            }
            let identity = |element: &str, url: &str| {
                context.identity(&web(Some(element), Some(url), Vec::new()))
            };
            // Same element and call code (query and fragment ignored).
            assert_eq!(
                identity("doc-1", CALL_URL),
                identity("doc-1", "https://MEET.google.com/abc-defg-hij#x")
            );
            // Another document of the same code, another code, another
            // origin or shape, or a missing part: not this call.
            assert_ne!(identity("doc-2", CALL_URL), identity("doc-1", CALL_URL));
            assert_ne!(
                identity("doc-1", "https://meet.google.com/xyz-wxyz-xyz"),
                identity("doc-1", CALL_URL)
            );
            assert_eq!(identity("doc-1", "https://example.com/abc-defg-hij"), None);
            assert_eq!(identity("doc-1", "https://meet.google.com/landing"), None);
            assert_eq!(
                context.identity(&web(None, Some(CALL_URL), Vec::new())),
                None
            );
            assert_eq!(
                context.identity(&web(Some("doc-1"), None, Vec::new())),
                None
            );

            let ended = engine.read_call(&tree(
                vec![web(Some("doc-1"), Some(CALL_URL), left_pt())],
                false,
            ));
            assert!(ended.active.is_empty());
            assert_eq!(ended.ended, [identity("doc-1", CALL_URL).unwrap()]);
            // A post-call page without a readable identity is no evidence.
            let anonymous =
                engine.read_call(&tree(vec![web(Some("doc-1"), None, left_pt())], false));
            assert!(anonymous.ended.is_empty());
            // Half a surface (heading without its Rejoin button) is no end.
            let mut half = left_pt();
            half.pop();
            assert!(
                engine
                    .read_call(&tree(vec![web(Some("doc-1"), Some(CALL_URL), half)], false))
                    .ended
                    .is_empty()
            );
            // A call control in that document wins over its post-call page
            // (e.g. a chat rendering heading and button during the call).
            let mut both = left_pt();
            both.push(leave("Leave call"));
            let reading =
                engine.read_call(&tree(vec![web(Some("doc-1"), Some(CALL_URL), both)], false));
            assert!(reading.ended.is_empty() && reading.active.len() == 1);
            // The same strings outside web content do not count.
            let outside = engine.read_call(&tree(vec![leave("Leave call")], false));
            assert!(outside.active.is_empty() && outside.ended.is_empty());
            // Truncated: incomplete and empty.
            let cut = engine.read_call(&tree(
                vec![web(Some("doc-1"), Some(CALL_URL), left_pt())],
                true,
            ));
            assert_eq!(cut, CallReading::default());
            // A minimized window: its post-call page proves nothing, its
            // call controls still veto.
            let hidden = |children: Vec<AxNode>| AxNode {
                children,
                document: Some(broscribe_platform::DocumentContext::new(
                    Some(CALL_URL.into()),
                    Some("doc-1".into()),
                    true,
                )),
                ..AxNode::new("AXWebArea")
            };
            assert!(
                engine
                    .read_call(&tree(vec![hidden(left_pt())], false))
                    .ended
                    .is_empty()
            );
            assert_eq!(
                engine
                    .read_call(&tree(vec![hidden(vec![leave("Leave call")])], false))
                    .active
                    .len(),
                1
            );
        }
    }

    #[test]
    fn record_auto_stop_native_rules_have_in_call_evidence_only() {
        let teams = RuleEngine::new(rule("teams"));
        // As observed in a real Teams call: AXButton, description "Leave",
        // DOM id `hangup-button`.
        let hangup = AxNode {
            identifier: Some("hangup-button".into()),
            description: Some("Leave".into()),
            ..AxNode::new("AXButton")
        };
        let reading = teams.read_call(&tree(vec![hangup.clone()], false));
        assert_eq!((reading.complete, reading.active), (true, vec![None]));
        assert_eq!(
            teams.read_call(&tree(vec![hangup], true)),
            CallReading::default(),
            "truncated"
        );
        let zoom = RuleEngine::new(rule("zoom"));
        let meeting = AxTree {
            incomplete: Default::default(),
            root: AxNode {
                children: vec![AxNode {
                    title: Some("Zoom Meeting".into()),
                    children: vec![AxNode {
                        title: Some("Leave".into()),
                        ..AxNode::new("AXButton")
                    }],
                    ..AxNode::new("AXWindow")
                }],
                ..AxNode::new("AXApplication")
            },
        };
        assert_eq!(zoom.read_call(&meeting).active, vec![None]);
        // Neither defines a post-call surface or a call identity.
        for id in ["teams", "zoom"] {
            let r = rule(id);
            assert!(
                r.call
                    .as_ref()
                    .is_some_and(|c| c.ended.is_empty() && c.context.is_none()),
                "{id}"
            );
        }
        // Readers without call selectors never claim anything.
        for id in ["slack", "discord", "webex"] {
            assert_eq!(
                RuleEngine::new(rule(id)).read_call(&tree(Vec::new(), false)),
                CallReading::default()
            );
        }
        // Every built-in post-call surface is bound to a call identity.
        for r in builtin_rules().unwrap() {
            if let Some(call) = &r.call {
                assert!(call.ended.is_empty() || call.context.is_some(), "{}", r.id);
            }
        }
    }

    /// A top-level window with element token `token`.
    fn window(token: Option<&str>, children: Vec<AxNode>) -> AxNode {
        AxNode {
            children,
            document: token
                .map(|t| broscribe_platform::DocumentContext::new(None, Some(t.into()), false)),
            ..AxNode::new("AXWindow")
        }
    }

    fn app(windows: Vec<AxNode>) -> AxTree {
        AxTree {
            root: AxNode {
                children: windows,
                ..AxNode::new("AXApplication")
            },
            incomplete: Default::default(),
        }
    }

    fn hangup() -> AxNode {
        AxNode {
            identifier: Some("hangup-button".into()),
            description: Some("Leave".into()),
            ..AxNode::new("AXButton")
        }
    }

    #[test]
    fn record_auto_stop_teams_reading_names_the_windows_hosting_the_call() {
        let teams = rule("teams");
        assert!(teams.call.as_ref().unwrap().end_on_window_closed);
        let reading = teams.read_call(&app(vec![
            window(Some("win-main"), vec![AxNode::new("AXGroup")]),
            window(Some("win-call"), vec![AxNode::new("AXGroup"), hangup()]),
        ]));
        assert!(reading.complete);
        assert_eq!(reading.active, [None]);
        assert_eq!(reading.active_windows, [Some("win-call".to_owned())]);
        assert_eq!(reading.windows, ["win-main", "win-call"]);
        // A window without a token cannot be tracked.
        let anonymous = teams.read_call(&app(vec![window(None, vec![hangup()])]));
        assert_eq!(anonymous.active_windows, [None]);
        assert!(anonymous.windows.is_empty());
        // A control outside every window is untrackable too.
        let mut loose = app(vec![window(Some("win-main"), Vec::new())]);
        loose.root.children.push(hangup());
        assert_eq!(teams.read_call(&loose).active_windows, [None]);
        loose.root.children[0].children.push(hangup());
        assert_eq!(
            teams.read_call(&loose).active_windows,
            [Some("win-main".into()), None]
        );
        // Nothing in call: windows are listed, nothing is active.
        let quiet = teams.read_call(&app(vec![window(Some("win-main"), Vec::new())]));
        assert!(quiet.active.is_empty() && quiet.active_windows.is_empty());
        assert_eq!(quiet.windows, ["win-main"]);
        // A cut snapshot proves nothing, windows included.
        let mut cut = app(vec![window(Some("win-call"), vec![hangup()])]);
        cut.incomplete.time_budget = true;
        assert_eq!(teams.read_call(&cut), CallReading::default());
        // Rules without the policy never list hosting windows.
        let zoom = rule("zoom");
        let reading = zoom.read_call(&app(vec![AxNode {
            title: Some("Zoom Meeting".into()),
            ..window(
                Some("zoom-win"),
                vec![AxNode {
                    title: Some("Leave".into()),
                    ..AxNode::new("AXButton")
                }],
            )
        }]));
        assert_eq!(reading.active, [None]);
        assert!(reading.active_windows.is_empty());
    }

    #[test]
    fn shipped_rules_use_the_cross_platform_vocabulary_and_scope_documents() {
        let mapped = [
            "role",
            "subrole",
            "title",
            "value",
            "description",
            "identifier",
            "class",
        ];
        for r in builtin_rules().unwrap() {
            for selector in r.selectors() {
                for role in selector.roles() {
                    assert!(
                        broscribe_platform::AX_ROLES.contains(&role),
                        "{}: {role} in {selector}",
                        r.id
                    );
                }
                for attribute in selector.attributes() {
                    // Subroles are macOS-only: no shipped rule may need one.
                    assert!(
                        mapped.contains(&attribute) && attribute != "subrole",
                        "{}: {attribute} in {selector}",
                        r.id
                    );
                }
            }
            // No shipped rule reads whole-document text.
            assert!(!r.reads_document_text(), "{}", r.id);
            let policy = r.scope_policy();
            if r.id.starts_with("meet-") {
                assert_eq!(policy.origins, ["https://meet.google.com"], "{}", r.id);
            } else {
                assert!(policy.origins.is_empty(), "{}", r.id);
            }
        }
        // Selecting documents as items reads no document text while every
        // field reads a descendant; a field reading the item's own value
        // (no selector) or a document value test does.
        let mut r = rule("slack");
        r.roster.items = Selector::parse("AXWebArea").unwrap();
        assert!(!r.reads_document_text());
        r.roster.name.selector = None;
        assert!(r.reads_document_text());
        let mut r = rule("slack");
        r.roster.items = Selector::parse(r#"AXWebArea[value*="x"] AXGroup"#).unwrap();
        assert!(r.reads_document_text());
    }

    #[test]
    fn brave_arc_and_vivaldi_are_covered_but_unverified() {
        let rules = builtin_rules().unwrap();
        for (native, id) in [
            ("com.brave.Browser", "meet-brave"),
            ("brave-browser", "meet-brave"),
            ("brave.exe", "meet-brave"),
            ("company.thebrowser.Browser", "meet-arc"),
            ("Arc.exe", "meet-arc"),
            ("com.vivaldi.Vivaldi", "meet-vivaldi"),
            ("vivaldi-stable", "meet-vivaldi"),
            ("vivaldi.exe", "meet-vivaldi"),
        ] {
            let r = reader_for_app(&rules, native).unwrap_or_else(|| panic!("{native}"));
            assert_eq!(r.id, id);
            assert!(!r.verified && !r.structural_verified);
            assert!(r.manual_accessibility);
            // Same call evidence as Chrome's rule.
            let chrome = rule("meet-chrome");
            assert_eq!(
                format!("{:?}", r.call.as_ref().unwrap().active),
                format!("{:?}", chrome.call.as_ref().unwrap().active)
            );
            assert!(r.call.as_ref().unwrap().context.is_some());
        }
    }

    #[test]
    fn engine_folds_self_labels_once_and_extraction_is_pure() {
        let r = rule("teams");
        let mut engine = RuleEngine::new(r.clone());
        engine.set_self_aliases(vec!["  ÁLEX   Example ".into()]);
        let caption = |speaker: &str| {
            node(
                "AXGroup",
                "captions",
                "",
                vec![node(
                    "AXGroup",
                    "caption-1",
                    "",
                    vec![
                        node("AXStaticText", "speaker", speaker, vec![]),
                        node("AXStaticText", "text", "synthetic meeting words", vec![]),
                    ],
                )],
            )
        };
        let tree = AxTree {
            root: node("AXApplication", "", "", vec![caption("alex example")]),
            incomplete: Default::default(),
        };
        let extracted = r.extract(&tree);
        let again = r.extract(&tree);
        assert_eq!(format!("{extracted:?}"), format!("{again:?}"));
        let events = engine.apply(extracted, 2.0);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ReaderEvent::Caption(c) if c.is_self))
        );
        // Applying the same extraction again changes nothing.
        assert!(engine.apply(again, 3.0).is_empty());
    }

    fn zoom_roster(name: &str) -> AxNode {
        node(
            "AXOutline",
            "participants",
            "",
            vec![node(
                "AXRow",
                "",
                "",
                vec![node("AXStaticText", "", name, vec![])],
            )],
        )
    }

    #[test]
    fn roster_self_tag_survives_name_reordering_and_presence_credit() {
        let mut engine = RuleEngine::new(rule("zoom"));
        let tree = tree(
            vec![
                zoom_roster("Example, Alex (You)"),
                node("AXStaticText", "", "Talking: Sam", vec![]),
            ],
            false,
        );
        let first = engine.read(&tree, 0.0);
        assert!(first.iter().any(|e| matches!(e, ReaderEvent::Roster(r)
            if r.members.len() == 1 && r.members[0].is_self)));
        let next = engine.read(&tree, 2.0);
        assert!(
            next.iter()
                .any(|e| matches!(e, ReaderEvent::SpeakerActivity(a)
            if a.signal == crate::ActivitySignal::Present && a.is_self))
        );
    }

    #[test]
    fn roster_alone_can_warn_about_silent_selectors_without_emitting_activity() {
        let mut engine = RuleEngine::new(rule("zoom"));
        let local = tree(vec![zoom_roster("Example, Alex (You)")], false);
        assert_eq!(engine.read(&local, 0.0).len(), 1);
        let remote = tree(vec![zoom_roster("Sam Example")], false);
        assert_eq!(engine.read(&remote, 10.0).len(), 1);
        assert!(engine.read(&remote, 189.0).is_empty());
        assert!(!engine.silent_selector_warning());
        assert!(engine.read(&remote, 190.0).is_empty());
        assert!(engine.silent_selector_warning());
    }

    #[test]
    fn zoom_simultaneous_banner_splits_before_name_normalization() {
        let r = rule("zoom");
        let mut engine = RuleEngine::new(r);
        let tree = AxTree {
            root: node(
                "AXApplication",
                "",
                "",
                vec![node("AXStaticText", "", "Talking: Ana, Marco", vec![])],
            ),
            incomplete: Default::default(),
        };
        let events = engine.read(&tree, 5.0);
        let active: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                ReaderEvent::ActiveSpeaker(a) => Some(a.speaker_name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(active, vec!["Ana, Marco"]);
        let speaking: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                ReaderEvent::SpeakerActivity(a) if a.signal == crate::ActivitySignal::Speaking => {
                    Some(a.display_name.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(speaking.contains(&"Ana"), "got {speaking:?}");
        assert!(speaking.contains(&"Marco"), "got {speaking:?}");
        assert!(
            !speaking.iter().any(|s| s.contains("Marco Ana")),
            "must not mangle comma-separated banner into Last, First: {speaking:?}"
        );
    }

    #[test]
    fn self_tag_unnamed_tile_and_truncation_guard_presence_and_roster() {
        let r = rule("meet-chrome");
        let mut engine = RuleEngine::new(r.clone());
        let tile = |id: &str, name: Option<&str>| AxNode {
            role: "AXGroup".into(),
            identifier: Some(id.into()),
            frame: Some(AxRect {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 150.0,
            }),
            children: name
                .map(|n| vec![node("AXStaticText", "", n, vec![])])
                .unwrap_or_default(),
            ..AxNode::new("AXGroup")
        };
        let web = AxNode {
            role: "AXWebArea".into(),
            children: vec![
                tile("tile-self", Some("Ana Silva (You)")),
                tile("tile-remote", Some("Bruno Costa")),
                tile("tile-anon", None),
            ],
            ..AxNode::new("AXWebArea")
        };
        // Truncated snapshot must not emit `Present` events.
        let mut truncated = AxTree {
            root: node("AXApplication", "", "", vec![web.clone()]),
            incomplete: Default::default(),
        };
        truncated.incomplete.node_cap = true;
        let events = engine.read(&truncated, 1.0);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                ReaderEvent::SpeakerActivity(a) if a.signal == crate::ActivitySignal::Present
            )),
            "truncated snapshot must not emit Present: {events:?}"
        );

        // Complete snapshot with an unnamed tile plus OCR result must NOT leak
        // tile/OCR names into `ReaderEvent::Roster`, and the explicit `(You)`
        // tile must be marked `is_self` (never emitted as a remote participant).
        let whole = AxTree {
            root: node("AXApplication", "", "", vec![web]),
            incomplete: Default::default(),
        };
        let extracted = r.extract(&whole);
        let vis = vec![VisualTileResult {
            tile_id: extracted
                .visual_queries()
                .into_iter()
                .find(|q| q.needs_name)
                .unwrap()
                .tile_id,
            speaking: true,
            ocr_name: Some("Ocr Noise".into()),
        }];
        let events = engine.apply_with_visual(extracted, &vis, 2.0);
        use crate::ActivityMethod::{Accessibility, OcrName, VisualIndicator};
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ReaderEvent::SpeakerActivity(a)
            if a.display_name == "Ocr Noise" && a.signal == crate::ActivitySignal::Speaking
                && a.methods == [OcrName, VisualIndicator].into()))
        );
        let rosters: Vec<&[RosterMember]> = events
            .iter()
            .filter_map(|e| match e {
                ReaderEvent::Roster(r) => Some(r.members.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(
            rosters,
            vec![&[][..]],
            "OCR/tile names must not enter roster"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                ReaderEvent::SpeakerActivity(a) if a.display_name.contains("Ana Silva") && !a.is_self
            )),
            "(You) tile must be flagged is_self: {events:?}"
        );

        // Tiles inside a hidden/minimized window must never emit visual/OCR queries.
        let mut hidden_win = AxNode {
            role: "AXWindow".into(),
            children: vec![AxNode {
                role: "AXWebArea".into(),
                children: vec![tile("tile-hidden", None)],
                ..AxNode::new("AXWebArea")
            }],
            ..AxNode::new("AXWindow")
        };
        hidden_win.document = Some(broscribe_platform::DocumentContext::new(
            None,
            Some("win-hidden".into()),
            true,
        ));
        let hidden_tree = AxTree {
            root: node("AXApplication", "", "", vec![hidden_win]),
            incomplete: Default::default(),
        };
        assert!(
            r.extract(&hidden_tree).visual_queries().is_empty(),
            "tiles in a minimized/hidden window must not produce visual/OCR queries"
        );

        // Duplicate DOM tile_id across a minimized window and a visible window
        // must never let the visible tile's visual result mark the minimized tile
        // as speaking.
        let mut hidden_dup = AxNode {
            role: "AXWindow".into(),
            children: vec![AxNode {
                role: "AXWebArea".into(),
                children: vec![tile("tile-1", Some("Hidden Person"))],
                ..AxNode::new("AXWebArea")
            }],
            ..AxNode::new("AXWindow")
        };
        hidden_dup.document = Some(broscribe_platform::DocumentContext::new(
            None,
            Some("win-hidden-dup".into()),
            true,
        ));
        let mut visible_dup = AxNode {
            role: "AXWindow".into(),
            children: vec![AxNode {
                role: "AXWebArea".into(),
                children: vec![tile("tile-1", Some("Visible Person"))],
                ..AxNode::new("AXWebArea")
            }],
            ..AxNode::new("AXWindow")
        };
        visible_dup.document = Some(broscribe_platform::DocumentContext::new(
            None,
            Some("win-visible-dup".into()),
            false,
        ));
        let dup_tree = AxTree {
            root: node("AXApplication", "", "", vec![hidden_dup, visible_dup]),
            incomplete: Default::default(),
        };
        let dup_extracted = r.extract(&dup_tree);
        let queries = dup_extracted.visual_queries();
        assert_eq!(queries.len(), 1, "only visible tile should query visual");
        let vis_dup = vec![broscribe_platform::VisualTileResult {
            tile_id: queries[0].tile_id.clone(),
            speaking: true,
            ocr_name: None,
        }];
        let mut dup_engine = RuleEngine::new(r.clone());
        let dup_events = dup_engine.apply_with_visual(dup_extracted, &vis_dup, 5.0);
        assert!(
            dup_events.iter().any(|e| matches!(
                e,
                ReaderEvent::SpeakerActivity(a)
                    if a.display_name == "Visible Person"
                        && a.signal == crate::ActivitySignal::Speaking
                        && a.methods == [Accessibility, VisualIndicator].into()
            )),
            "visible tile must receive its speaking result: {dup_events:?}"
        );
        assert!(
            !dup_events.iter().any(|e| matches!(
                e,
                ReaderEvent::SpeakerActivity(a)
                    if a.display_name == "Hidden Person"
                        && a.signal == crate::ActivitySignal::Speaking
            )),
            "hidden tile must not inherit another window's speaking result: {dup_events:?}"
        );
    }

    #[test]
    fn discord_rule_extracts_both_electron_and_native_gpui_voice_tiles() {
        let rules = builtin_rules().unwrap();
        let r = reader_for_app(&rules, "com.hnc.DiscordCanary").expect("discord canary matches");
        // Native Rust/GPUI (Project Phoenix / AccessKit) voice list without CSS classes.
        let native_row = AxNode {
            role: "AXRow".into(),
            description: Some("Marco Diaz".into()),
            children: vec![AxNode {
                role: "AXGroup".into(),
                identifier: Some("speaking-indicator".into()),
                ..AxNode::new("AXGroup")
            }],
            ..AxNode::new("AXRow")
        };
        let tree = AxTree {
            root: node(
                "AXApplication",
                "",
                "",
                vec![AxNode {
                    role: "AXList".into(),
                    identifier: Some("voice-participants".into()),
                    children: vec![native_row],
                    ..AxNode::new("AXList")
                }],
            ),
            incomplete: Default::default(),
        };
        let mut engine = RuleEngine::new(r.clone());
        let events = engine.apply(r.extract(&tree), 4.0);
        assert!(
            events.iter().any(|e| matches!(
                e,
                ReaderEvent::SpeakerActivity(a)
                    if a.display_name == "Marco Diaz"
                        && a.signal == crate::ActivitySignal::Speaking
            )),
            "native Discord voice list should emit speaking interval: {events:?}"
        );
    }
}
