//! A div's Tab behaviour comes from its focus handle (docs/design.md,
//! "Keyboard focus in scroll areas").
//!
//! GPUI applies a div's `tab_stop(..)` and `tab_index(..)` only to the
//! handle it makes for a div that has none of its own (`focusable()` or
//! `tab_index(..)` without `track_focus`). On a div that tracks a handle the
//! view gave it, both are ignored: the Actions list said `tab_stop(true)` and
//! was never a Tab stop. On a div that is not focusable at all, `tab_stop`
//! does nothing either. Components (buttons, radios, checkboxes) apply them
//! to their handle themselves; a kit scroll area is a div.
//!
//! The test reads the app's shipping sources with `syn` and fails on a
//! method chain that builds a div and calls `tab_stop` or `tab_index` on it
//! where GPUI ignores the call:
//!
//! 1. the chain also tracks a focus handle (`track_focus`, here or in a
//!    `when`/`map` closure that continues the chain), unless `tab_index` sets
//!    a `tab_group`'s place;
//! 2. the chain starts from an app function that returns a div which
//!    tracks a handle (as `kit::meeting_row` does);
//! 3. the div is not focusable through a handle of its own.
//!
//! Give the handle its Tab behaviour instead (`handle.tab_stop(..)` in the
//! `track_focus` argument, or where the handle is made).

use std::collections::BTreeMap;

use syn::visit::{self, Visit};

use super::scroll_regions::{shipping, test_only};

/// Methods that continue the element they are called on in a closure.
const CONTINUATIONS: &[&str] = &["when", "when_some", "when_none", "when_else", "map"];

/// What a method chain does to the element it builds.
#[derive(Default, Debug)]
struct Chain {
    methods: Vec<String>,
}

impl Chain {
    fn has(&self, method: &str) -> bool {
        self.methods.iter().any(|m| m == method)
    }
}

/// How a chain's first expression makes the element.
enum Root {
    /// `div()`.
    Div,
    /// A call of a function (`kit::meeting_row(..)`, `section(..)`), and
    /// whether its first argument is a component it passes on
    /// (`play_text(Button::new(..), ..)`).
    Call(String, bool),
    /// A type's constructor (`Button::new(..)`): a component.
    Constructor,
    /// A variable or anything else.
    Other,
}

fn last_segment(path: &syn::Path) -> String {
    path.segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default()
}

fn root_of(expr: &syn::Expr) -> Root {
    match expr {
        syn::Expr::Call(call) => match &*call.func {
            syn::Expr::Path(path) => {
                let names: Vec<String> = path
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect();
                let passes_component = call
                    .args
                    .first()
                    .is_some_and(|arg| matches!(root_of(chain_of(arg).1), Root::Constructor));
                match names.as_slice() {
                    [.., last] if last == "div" => Root::Div,
                    [.., _, last] if last == "new" => Root::Constructor,
                    [.., last] => Root::Call(last.clone(), passes_component),
                    [] => Root::Other,
                }
            }
            _ => Root::Other,
        },
        syn::Expr::Paren(inner) => root_of(&inner.expr),
        _ => Root::Other,
    }
}

/// The methods a chain calls on its element, in order, with the methods of
/// closures that continue it (`.when(c, |el| el.track_focus(..))`); and the
/// chain's first expression.
fn chain_of(expr: &syn::Expr) -> (Chain, &syn::Expr) {
    match expr {
        syn::Expr::MethodCall(call) => chain_of_call(call),
        other => (Chain::default(), other),
    }
}

fn chain_of_call(last: &syn::ExprMethodCall) -> (Chain, &syn::Expr) {
    let mut chain = Chain::default();
    let mut calls = vec![last];
    let mut expr = &*last.receiver;
    while let syn::Expr::MethodCall(call) = expr {
        calls.push(call);
        expr = &call.receiver;
    }
    for call in calls.into_iter().rev() {
        let method = call.method.to_string();
        if CONTINUATIONS.contains(&method.as_str()) {
            for arg in &call.args {
                if let syn::Expr::Closure(closure) = arg
                    && let Some(syn::Pat::Ident(param)) = closure.inputs.first()
                {
                    let (inner, root) = chain_of(&closure.body);
                    if matches!(root, syn::Expr::Path(path)
                        if path.path.is_ident(&param.ident))
                    {
                        chain.methods.extend(inner.methods);
                    }
                }
            }
        }
        chain.methods.push(method);
    }
    (chain, expr)
}

/// A chain that sets Tab behaviour on its element.
struct Finding {
    file: String,
    function: String,
    root: Root,
    chain: Chain,
}

/// Functions by name: whether one returns a div, and whether its body
/// builds a div that tracks a handle.
#[derive(Default, Clone, Copy)]
struct Function {
    returns_div: bool,
    tracks_focus: bool,
}

#[derive(Default)]
struct Scan {
    file: String,
    functions_stack: Vec<String>,
    findings: Vec<Finding>,
    /// Whether the function being visited builds a div that tracks a
    /// handle.
    tracks: Vec<bool>,
    /// Variables bound to a function (`let group = settings_group;`), per
    /// function being visited.
    aliases: Vec<BTreeMap<String, String>>,
    functions: BTreeMap<String, Function>,
}

fn returns_div(output: &syn::ReturnType) -> bool {
    let syn::ReturnType::Type(_, ty) = output else {
        return false;
    };
    let syn::Type::Path(path) = &**ty else {
        return false;
    };
    // A kit scroll area forwards its interactivity to its div.
    matches!(
        last_segment(&path.path).as_str(),
        "Div" | "Stateful" | "ScrollArea"
    )
}

impl Scan {
    fn enter(&mut self, name: String) {
        self.functions_stack.push(name);
        self.tracks.push(false);
        self.aliases.push(BTreeMap::new());
    }

    fn leave(&mut self, output: &syn::ReturnType) {
        let name = self.functions_stack.pop().unwrap_or_default();
        let tracks = self.tracks.pop().unwrap_or_default();
        self.aliases.pop();
        let entry = self.functions.entry(name).or_default();
        entry.returns_div |= returns_div(output);
        entry.tracks_focus |= tracks && returns_div(output);
    }
}

impl<'ast> Visit<'ast> for Scan {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            visit::visit_item_impl(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            self.enter(item.sig.ident.to_string());
            visit::visit_item_fn(self, item);
            self.leave(&item.sig.output);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            self.enter(item.sig.ident.to_string());
            visit::visit_impl_item_fn(self, item);
            self.leave(&item.sig.output);
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if let syn::Pat::Ident(name) = &local.pat
            && let Some(init) = &local.init
            && let syn::Expr::Path(path) = &*init.expr
            && let Some(aliases) = self.aliases.last_mut()
        {
            aliases.insert(name.ident.to_string(), last_segment(&path.path));
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        // Each chain once, as a whole; then what its calls are given.
        let (chain, root) = chain_of_call(call);
        let root_kind = match root_of(root) {
            Root::Call(name, component) => Root::Call(
                self.aliases
                    .last()
                    .and_then(|aliases| aliases.get(&name))
                    .cloned()
                    .unwrap_or(name),
                component,
            ),
            other => other,
        };
        if matches!(root_kind, Root::Div)
            && chain.has("track_focus")
            && let Some(tracks) = self.tracks.last_mut()
        {
            *tracks = true;
        }
        if chain.has("tab_stop") || chain.has("tab_index") {
            self.findings.push(Finding {
                file: self.file.clone(),
                function: self.functions_stack.last().cloned().unwrap_or_default(),
                root: root_kind,
                chain,
            });
        }
        let mut node = call;
        loop {
            for arg in &node.args {
                self.visit_expr(arg);
            }
            match &*node.receiver {
                syn::Expr::MethodCall(inner) => node = inner,
                other => {
                    self.visit_expr(other);
                    break;
                }
            }
        }
    }
}

/// The calls GPUI ignores in `sources` (file name, text).
fn ignored_tab_calls<'a>(sources: impl IntoIterator<Item = &'a (String, String)>) -> Vec<String> {
    // Functions by name, with the file that defines each.
    let mut functions: BTreeMap<String, Vec<(String, Function)>> = BTreeMap::new();
    let mut candidates = Vec::new();
    for (name, source) in sources {
        let file = syn::parse_file(source).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut scan = Scan {
            file: name.clone(),
            ..Scan::default()
        };
        scan.visit_file(&file);
        for (function, found) in scan.functions {
            functions
                .entry(function)
                .or_default()
                .push((name.clone(), found));
        }
        candidates.extend(scan.findings);
    }
    // The function a call means: the one in the calling file, else any.
    let resolve = |file: &str, name: &str| -> Option<Function> {
        let defined = functions.get(name)?;
        defined
            .iter()
            .find(|(defined_in, _)| defined_in == file)
            .or_else(|| defined.iter().find(|(_, found)| found.returns_div))
            .or_else(|| defined.first())
            .map(|(_, found)| *found)
    };
    let mut findings = Vec::new();
    for Finding {
        file,
        function,
        root,
        chain,
    } in candidates
    {
        let div = match &root {
            Root::Div => Some(Function {
                returns_div: true,
                tracks_focus: false,
            }),
            // A function the app does not define, or a closure in a
            // variable, is taken for a div unless it is handed a component:
            // components are built with their constructors.
            Root::Call(name, passes_component) => match resolve(&file, name) {
                Some(found) if found.returns_div => Some(found),
                Some(_) => None,
                None if *passes_component => None,
                None => Some(Function::default()),
            },
            Root::Constructor | Root::Other => None,
        };
        let Some(div) = div else {
            continue;
        };
        let tracks = chain.has("track_focus") || div.tracks_focus;
        let own_handle = !tracks && (chain.has("tab_index") || chain.has("focusable"));
        let ignored = [
            (
                chain.has("tab_stop") && tracks,
                "tab_stop on a div that tracks a handle",
            ),
            (
                chain.has("tab_stop") && !tracks && !own_handle,
                "tab_stop on a div that is not focusable",
            ),
            (
                chain.has("tab_index") && tracks && !chain.has("tab_group"),
                "tab_index on a div that tracks a handle",
            ),
        ];
        let calls = chain.methods.join(".");
        for (_, what) in ignored.iter().filter(|(ignored, _)| *ignored) {
            findings.push(format!("{file}::{function}: {what} (.{calls})"));
        }
    }
    findings
}

#[test]
fn a_div_takes_its_tab_behaviour_from_its_handle() {
    let findings = ignored_tab_calls(shipping());
    assert!(
        findings.is_empty(),
        "GPUI ignores these calls; give the focus handle its Tab behaviour \
         (`handle.tab_stop(..)`) instead:\n{}",
        findings.join("\n")
    );
}

/// Self-attack on the rule: each way a view can write the ignored call is
/// caught, and the calls GPUI honours are not.
#[test]
fn the_tab_stop_rule_sees_through_closures_helpers_and_aliases() {
    let source = r#"
        fn direct(focus: &FocusHandle) -> impl IntoElement {
            div().id("a").track_focus(focus).tab_stop(true)
        }
        fn in_a_closure(focus: &FocusHandle, on: bool) -> impl IntoElement {
            div().id("b").when(on, |el| el.track_focus(focus)).tab_stop(true)
        }
        fn tracked_row(focus: &FocusHandle) -> Stateful<Div> {
            selected_row(div().id("c").track_focus(focus))
        }
        fn through_a_helper(focus: &FocusHandle) -> impl IntoElement {
            tracked_row(focus).tab_stop(true)
        }
        fn group_of(cx: &App) -> Div { div() }
        fn through_an_alias(focus: &FocusHandle, cx: &App) -> impl IntoElement {
            let group = group_of;
            group(cx).id("d").track_focus(focus).tab_index(0)
        }
        fn not_focusable() -> impl IntoElement {
            div().id("e").tab_stop(true)
        }
        fn honoured(focus: &FocusHandle) -> impl IntoElement {
            div()
                .child(div().id("f").track_focus(&focus.clone().tab_stop(true)))
                .child(div().id("g").tab_index(0).tab_stop(false))
                .child(div().id("h").track_focus(focus).tab_index(1).tab_group())
                .child(Button::new("i").track_focus(focus).tab_stop(false))
                .child(play_text(Button::new("j"), "Play").tab_stop(false))
        }
    "#;
    let findings = ignored_tab_calls(&[("probe.rs".into(), source.into())]);
    let functions: Vec<&str> = findings
        .iter()
        .map(|finding| {
            finding
                .split_once("::")
                .and_then(|(_, rest)| rest.split_once(':'))
                .map_or("", |(function, _)| function)
        })
        .collect();
    assert_eq!(
        functions,
        [
            "direct",
            "in_a_closure",
            "through_a_helper",
            "through_an_alias",
            "not_focusable"
        ],
        "{findings:#?}"
    );
}
