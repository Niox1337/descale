//! Maps the features of a dependency to the public items they gate.
//!
//! The scanner starts at the library root, follows `mod` declarations and records every public
//! item whose `cfg` attributes, `doc(cfg)` annotations, enclosing modules or `cfg` wrapper macros
//! require a feature. It also counts conditional code that has no public name, such as private
//! items, statements and trait implementations, which marks a feature whose effect cannot be
//! traced to a name.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::lexer::{Token, Tokens, tokenize};
use super::usage::use_tree;

/// How a gated item is reached from code that uses the crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ItemKind {
    /// Named through a path such as `crate::module::Item`.
    Path,
    /// A method, associated item or enum variant, often named without the crate path.
    Assoc,
    /// A `macro_rules!` macro exported at the crate root.
    Macro,
}

/// What the source reveals about one feature.
#[derive(Debug, Default, Clone)]
pub struct Evidence {
    /// Public items that only exist with the feature.
    pub items: BTreeSet<(String, ItemKind)>,
    /// Conditional code without a public name.
    pub private_code: usize,
    /// Trait implementations that only exist with the feature and name no item of it.
    pub opaque_impls: usize,
    /// Glob re-exports that only exist with the feature, such as `pub use macros_crate::*`, which
    /// make names public that the scan cannot list.
    pub opaque_exports: usize,
}

/// The evidence for every feature mentioned in the source of one crate.
#[derive(Debug, Default)]
pub struct SourceMap {
    pub features: BTreeMap<String, Evidence>,
    pub files: usize,
    /// For every exported `macro_rules!` macro, the names its expansion reaches through
    /// `$crate::` paths and the macros it invokes.
    pub macro_refs: BTreeMap<String, BTreeSet<String>>,
    /// Feature sets of `cfg(not(..))` predicates: code that only exists while every feature of
    /// a set is off, so turning the last of them off switches to other code.
    pub switch_groups: BTreeSet<BTreeSet<String>>,
}

impl SourceMap {
    /// Every name that the expansion of the macros in `invoked` can reach, following macros that
    /// invoke other macros of the crate.
    pub fn reached_by_macros<'a>(
        &self,
        invoked: impl Iterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        let mut reached = BTreeSet::new();
        let mut pending: Vec<String> = invoked
            .filter(|name| self.macro_refs.contains_key(*name))
            .map(str::to_owned)
            .collect();
        let mut seen: BTreeSet<String> = pending.iter().cloned().collect();
        while let Some(name) = pending.pop() {
            for target in self.macro_refs.get(&name).into_iter().flatten() {
                reached.insert(target.clone());
                if self.macro_refs.contains_key(target) && seen.insert(target.clone()) {
                    pending.push(target.clone());
                }
            }
        }
        reached
    }
}

/// A `macro_rules!` macro that wraps the items passed to it in `cfg` attributes.
#[derive(Debug, Clone, Default)]
struct Wrapper {
    features: BTreeSet<String>,
    /// Feature sets the wrapper names under `not(..)`.
    negated: Vec<BTreeSet<String>>,
    /// The macro takes the predicate as an inner attribute of its input, as in `#![feature = ..]`.
    meta_param: bool,
}

#[derive(Debug, Clone)]
struct Ctx {
    /// Every feature the current position requires.
    gates: BTreeSet<String>,
    /// Features added by something other than a public module, which can hide trait implementations.
    hidden: BTreeSet<String>,
    /// The enclosing modules are all public.
    public: bool,
    /// Directory where file modules declared at this position live.
    dir: PathBuf,
    /// Directory of the current file, the base of `#[path]` attributes.
    file_dir: PathBuf,
    /// Path of the current module, empty at the crate root.
    module: String,
    /// The implementing type inside an inherent `impl` block.
    self_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Module,
    Trait { public: bool },
    InherentImpl,
    TraitImpl,
}

#[derive(Debug, Default)]
struct Attrs {
    features: BTreeSet<String>,
    /// Features of `cfg_attr` predicates that change something other than documentation.
    conditional: BTreeSet<String>,
    /// Feature sets named under `not(..)` in `cfg` and `cfg_attr` predicates.
    negated: Vec<BTreeSet<String>>,
    /// Feature sets under which a `derive` attribute applies.
    derives: Vec<BTreeSet<String>>,
    macro_export: bool,
    path: Option<String>,
}

/// A trait implementation that only exists with some features.
#[derive(Debug)]
struct Impl {
    features: BTreeSet<String>,
    /// Identifiers of the implementing type and of the generic arguments of the trait.
    types: Vec<String>,
    /// Last path segment of the implemented trait, absent when the path starts at a standard crate.
    trait_name: Option<String>,
    /// Generic parameters declared by the impl.
    generics: Vec<String>,
    /// Module that contains the impl.
    module: String,
}

/// A public associated item of an inherent impl inside a private module. It is public when the
/// implementing type can be named from outside the crate, which is known after the scan.
#[derive(Debug)]
struct PendingAssoc {
    name: String,
    gates: BTreeSet<String>,
    own: BTreeSet<String>,
    self_type: String,
    module: String,
}

/// A type or trait definition.
#[derive(Debug, Clone, Copy)]
struct Definition {
    /// Declared with a plain `pub`.
    declared_public: bool,
    /// Declared `pub` inside modules that are all public.
    reachable: bool,
}

struct Scanner {
    wrappers: HashMap<String, Wrapper>,
    map: SourceMap,
    impls: Vec<Impl>,
    pending: Vec<PendingAssoc>,
    visited: HashSet<PathBuf>,
    /// Every type and trait the crate defines, by module and name.
    defined: HashMap<(String, String), Definition>,
    /// Names of every type and trait the crate defines.
    defined_names: HashSet<String>,
    /// Names of every trait the crate defines.
    defined_traits: HashSet<String>,
    /// Names of every public item.
    public: HashSet<String>,
    /// Absolute paths, such as `::io::read_buf::ReadBuf`, that a `pub use` re-exports.
    reexported: HashSet<String>,
    /// Absolute module paths whose items a `pub use module::*` re-exports.
    glob_reexported: HashSet<String>,
}

/// Scans the crate whose library root is `lib`. `extra` holds further files, such as a build
/// script, whose mentions of `CARGO_FEATURE_*` variables count as conditional code.
pub fn scan(lib: &Path, extra: &[PathBuf], features: &[&str]) -> SourceMap {
    let root = lib.parent().unwrap_or(Path::new("."));
    let mut scanner = Scanner {
        wrappers: HashMap::new(),
        map: SourceMap::default(),
        impls: Vec::new(),
        pending: Vec::new(),
        visited: HashSet::new(),
        defined: HashMap::new(),
        defined_names: HashSet::new(),
        defined_traits: HashSet::new(),
        public: HashSet::new(),
        reexported: HashSet::new(),
        glob_reexported: HashSet::new(),
    };
    for file in rust_files(root) {
        if let Ok(text) = fs::read_to_string(&file) {
            scanner.collect_wrappers(&Tokens::new(tokenize(&text, false)));
        }
    }
    let ctx = Ctx {
        gates: BTreeSet::new(),
        hidden: BTreeSet::new(),
        public: true,
        dir: root.to_path_buf(),
        file_dir: root.to_path_buf(),
        module: String::new(),
        self_type: None,
    };
    scanner.scan_file(lib, &ctx);
    scanner.resolve_pending();
    scanner.resolve_impls();
    for path in extra {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for feature in features {
            let variable = format!("CARGO_FEATURE_{}", feature.to_uppercase().replace('-', "_"));
            if text.contains(&variable) {
                scanner
                    .map
                    .features
                    .entry((*feature).to_owned())
                    .or_default()
                    .private_code += 1;
            }
        }
    }
    scanner.map
}

/// Every `.rs` file below `dir`, skipping hidden directories and `target`.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !name.starts_with('.') && name != "target" {
                    pending.push(path);
                }
            } else if name.ends_with(".rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

impl Scanner {
    fn evidence(&mut self, feature: &str) -> &mut Evidence {
        self.map.features.entry(feature.to_owned()).or_default()
    }

    fn record(&mut self, name: &str, kind: ItemKind, gates: &BTreeSet<String>) {
        if name == "_" || name.is_empty() {
            return;
        }
        self.public.insert(name.to_owned());
        for feature in gates {
            self.evidence(feature).items.insert((name.to_owned(), kind));
        }
    }

    fn private(&mut self, features: &BTreeSet<String>) {
        for feature in features {
            self.evidence(feature).private_code += 1;
        }
    }

    fn switches(&mut self, groups: &[BTreeSet<String>]) {
        self.map.switch_groups.extend(groups.iter().cloned());
    }

    /// Records the associated items of inherent impls in private modules, as public items when
    /// their type is reachable from outside the crate and as internal code otherwise.
    fn resolve_pending(&mut self) {
        for item in std::mem::take(&mut self.pending) {
            if self.is_reachable_type(&item.module, &item.self_type) {
                self.record(&item.name, ItemKind::Assoc, &item.gates);
            } else {
                self.private(&item.own);
            }
        }
    }

    /// Whether `name`, seen in `module`, is a type of this crate that code outside can name.
    fn is_reachable_type(&self, module: &str, name: &str) -> bool {
        if let Some(definition) = self.defined.get(&(module.to_owned(), name.to_owned())) {
            return self.is_public_definition(module, name, *definition);
        }
        self.defined.iter().any(|((other, defined), definition)| {
            defined == name && self.is_public_definition(other, name, *definition)
        })
    }

    /// Decides what a conditional trait implementation means for its features. It is harmless
    /// when its trait or type names an item gated by the feature, internal when the trait or the type is
    /// private to the crate and opaque otherwise, because code can rely on a public or foreign type
    /// implementing the trait without naming anything gated.
    fn resolve_impls(&mut self) {
        for record in std::mem::take(&mut self.impls) {
            let private = |name: &String| {
                !record.generics.contains(name) && self.is_private(&record.module, name)
            };
            let internal = private(&record.trait_name.clone().unwrap_or_default())
                || record.types.iter().any(private);
            // A public trait of this crate is only useful to code that names it, or that calls an
            // item bounded by it, so naming the trait counts as using the feature.
            let local_trait = record
                .trait_name
                .as_ref()
                .filter(|name| self.defined_traits.contains(*name) && !internal)
                .cloned();
            for feature in &record.features {
                let evidence = self.map.features.entry(feature.clone()).or_default();
                let named = record
                    .types
                    .iter()
                    .chain(&record.trait_name)
                    .any(|ident| evidence.items.iter().any(|(item, _)| item == ident));
                if named {
                    continue;
                }
                if internal {
                    evidence.private_code += 1;
                } else if let Some(name) = &local_trait {
                    evidence.items.insert((name.clone(), ItemKind::Path));
                } else {
                    evidence.opaque_impls += 1;
                }
            }
        }
    }

    fn scan_file(&mut self, path: &Path, ctx: &Ctx) {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if !self.visited.insert(canonical) {
            return;
        }
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        self.map.files += 1;
        let tokens = Tokens::new(tokenize(&text, false));
        let mut ctx = ctx.clone();
        ctx.file_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        self.items(&tokens, 0, tokens.len(), &ctx, Container::Module);
    }

    /// Finds `macro_rules!` definitions whose expansion wraps `item` fragments in `cfg` attributes.
    fn collect_wrappers(&mut self, tokens: &Tokens) {
        let mut i = 0;
        while i + 3 < tokens.len() {
            if !(tokens.is_ident(i, "macro_rules") && tokens.is_punct(i + 1, '!')) {
                i += 1;
                continue;
            }
            let (Some(name), true) = (tokens.ident(i + 2), tokens.is_open(i + 3)) else {
                i += 1;
                continue;
            };
            let end = tokens.close(i + 3);
            let mut takes_items = false;
            let mut wrapper = Wrapper::default();
            let mut has_cfg = false;
            let mut j = i + 4;
            while j < end {
                if tokens.is_punct(j, '$')
                    && tokens.ident(j + 1).is_some()
                    && tokens.is_punct(j + 2, ':')
                    && tokens.is_ident(j + 3, "item")
                {
                    takes_items = true;
                }
                if tokens.is_ident(j, "cfg") && tokens.is_punct(j + 1, '(') {
                    has_cfg = true;
                    let close = tokens.close(j + 1);
                    if tokens.is_punct(j + 2, '$') && close == j + 4 {
                        wrapper.meta_param = true;
                    }
                    wrapper.features.extend(predicate(tokens, j + 2, close));
                    wrapper.negated.extend(negated(tokens, j + 2, close));
                }
                j += 1;
            }
            if takes_items
                && has_cfg
                && (wrapper.meta_param
                    || !wrapper.features.is_empty()
                    || !wrapper.negated.is_empty())
            {
                self.wrappers.insert(name.to_owned(), wrapper);
            }
            i = end;
        }
    }

    /// Records the `cfg` predicates inside `start..end` as conditional code.
    fn skip_scan(&mut self, tokens: &Tokens, start: usize, end: usize) {
        let mut i = start;
        while i < end {
            if tokens.is_ident(i, "cfg") || tokens.is_ident(i, "cfg_attr") {
                let open = if tokens.is_punct(i + 1, '!') {
                    i + 2
                } else {
                    i + 1
                };
                if tokens.is_punct(open, '(') {
                    let close = tokens.close(open);
                    let stop = if tokens.is_ident(i, "cfg_attr") {
                        top_level_comma(tokens, open + 1, close).unwrap_or(close)
                    } else {
                        close
                    };
                    let close = tokens.close(open);
                    if tokens.is_ident(i, "cfg") || cfg_attr_changes_code(tokens, stop, close) {
                        let features = predicate(tokens, open + 1, stop);
                        self.private(&features);
                        let negated = negated(tokens, open + 1, stop);
                        self.switches(&negated);
                    }
                    i = stop;
                    continue;
                }
            }
            i += 1;
        }
    }

    fn attrs(&mut self, tokens: &Tokens, i: &mut usize, end: usize, inner: bool) -> Attrs {
        let mut attrs = Attrs::default();
        loop {
            let bang = usize::from(inner);
            if !(tokens.is_punct(*i, '#')
                && (!inner || tokens.is_punct(*i + 1, '!'))
                && tokens.is_punct(*i + 1 + bang, '['))
            {
                break;
            }
            if !inner && tokens.is_punct(*i + 1, '!') {
                break;
            }
            let open = *i + 1 + bang;
            let close = tokens.close(open);
            if close >= end {
                break;
            }
            self.attr(tokens, open + 1, &mut attrs);
            *i = close + 1;
        }
        attrs
    }

    fn attr(&mut self, tokens: &Tokens, start: usize, attrs: &mut Attrs) {
        let Some(name) = tokens.ident(start) else {
            return;
        };
        let open = start + 1;
        match name {
            "cfg" if tokens.is_punct(open, '(') => {
                attrs
                    .features
                    .extend(predicate(tokens, open + 1, tokens.close(open)));
                attrs
                    .negated
                    .extend(negated(tokens, open + 1, tokens.close(open)));
            }
            "doc" if tokens.is_punct(open, '(') => {
                attrs
                    .features
                    .extend(doc_cfg(tokens, open + 1, tokens.close(open)));
            }
            "macro_export" => attrs.macro_export = true,
            "path" if tokens.is_punct(open, '=') => {
                if let Some(Token::Str(value)) = tokens.get(open + 1) {
                    attrs.path = Some(value.clone());
                }
            }
            "cfg_attr" if tokens.is_punct(open, '(') => {
                let close = tokens.close(open);
                let split = top_level_comma(tokens, open + 1, close).unwrap_or(close);
                let condition = predicate(tokens, open + 1, split);
                let mut effective = false;
                let mut k = split + 1;
                while k < close {
                    let next = top_level_comma(tokens, k, close).unwrap_or(close);
                    match tokens.ident(k) {
                        Some("doc") if tokens.is_punct(k + 1, '(') => {
                            attrs
                                .features
                                .extend(doc_cfg(tokens, k + 2, tokens.close(k + 1)));
                        }
                        // Lints and documentation change no code.
                        Some("doc" | "allow" | "warn" | "deny" | "forbid" | "expect") => {}
                        Some("derive") if tokens.is_punct(k + 1, '(') && !condition.is_empty() => {
                            attrs.derives.push(condition.clone());
                            effective = true;
                        }
                        Some(_) => {
                            attrs.conditional.extend(condition.iter().cloned());
                            effective = true;
                        }
                        None => {}
                    }
                    k = next + 1;
                }
                if effective {
                    attrs.negated.extend(negated(tokens, open + 1, split));
                }
            }
            _ => {}
        }
    }

    /// Parses the items in `start..end`.
    fn items(
        &mut self,
        tokens: &Tokens,
        start: usize,
        end: usize,
        ctx: &Ctx,
        container: Container,
    ) {
        let mut i = start;
        let mut ctx = ctx.clone();
        let inner = self.attrs(tokens, &mut i, end, true);
        self.switches(&inner.negated);
        self.private(&inner.conditional);
        if !inner.features.is_empty() {
            if !ctx.public && container == Container::Module {
                self.private(&inner.features);
            }
            ctx.gates.extend(inner.features.iter().cloned());
            if !(ctx.public && container == Container::Module) {
                ctx.hidden.extend(inner.features.iter().cloned());
            }
        }
        while i < end {
            let before = i;
            i = self.item(tokens, i, end, &ctx, container);
            if i <= before {
                i = before + 1;
            }
        }
    }

    /// Parses one item at `i` and returns the index after it.
    fn item(
        &mut self,
        tokens: &Tokens,
        start: usize,
        end: usize,
        ctx: &Ctx,
        container: Container,
    ) -> usize {
        let mut i = start;
        let attrs = self.attrs(tokens, &mut i, end, false);
        self.private(&attrs.conditional);
        self.switches(&attrs.negated);
        let mut gates = ctx.gates.clone();
        gates.extend(attrs.features.iter().cloned());

        let mut visible = false;
        if tokens.is_ident(i, "pub") {
            i += 1;
            if tokens.is_punct(i, '(') {
                i = tokens.close(i) + 1;
            } else {
                visible = true;
            }
        }
        let public = match container {
            Container::Module | Container::InherentImpl => ctx.public && visible,
            Container::Trait { public } => public,
            Container::TraitImpl => false,
        };
        // A public method of a type in a private module may still be public through a re-export.
        let deferred = container == Container::InherentImpl
            && visible
            && !ctx.public
            && ctx.self_type.is_some();
        loop {
            match tokens.ident(i) {
                Some("default" | "unsafe" | "async" | "auto" | "safe")
                    if tokens.ident(i + 1).is_some() =>
                {
                    i += 1
                }
                Some("const")
                    if matches!(
                        tokens.ident(i + 1),
                        Some("fn" | "unsafe" | "async" | "extern")
                    ) =>
                {
                    i += 1
                }
                Some("extern")
                    if matches!(tokens.get(i + 1), Some(Token::Str(_)))
                        && tokens.is_ident(i + 2, "fn") =>
                {
                    i += 2
                }
                _ => break,
            }
        }
        // The features this item adds, which hide what it contains unless it is a public module.
        let own = attrs.features.clone();
        let mark_private = |scanner: &mut Self| {
            if !public {
                scanner.private(&own);
            }
        };

        let Some(keyword) = tokens.ident(i) else {
            if tokens.is_punct(i, '{') {
                // The block form of `cfg_if!`: `#[cfg(..)] { items }`.
                let close = tokens.close(i);
                let mut inner = ctx.clone();
                inner.gates = gates;
                inner.hidden.extend(own);
                self.items(tokens, i + 1, close, &inner, container);
                return close + 1;
            }
            if !own.is_empty() {
                self.private(&own);
            }
            if tokens.is_open(i) {
                let close = tokens.close(i);
                self.skip_scan(tokens, i, close);
                return close + 1;
            }
            return i + 1;
        };
        match keyword {
            "mod" => {
                let Some(name) = tokens.ident(i + 1).map(str::to_owned) else {
                    return i + 1;
                };
                let mut inner = ctx.clone();
                inner.gates = gates.clone();
                inner.public = public;
                inner.module = format!("{}::{name}", ctx.module);
                if public {
                    // Items of a public module are reached through its path, which carries the gates.
                    let reach = self.reach_gates(ctx, &own);
                    self.record(&name, ItemKind::Path, &reach);
                    inner.hidden.clear();
                } else {
                    self.private(&own);
                    inner.hidden.extend(own.iter().cloned());
                }
                if tokens.is_punct(i + 2, '{') {
                    let close = tokens.close(i + 2);
                    inner.dir = ctx.dir.join(&name);
                    self.items(tokens, i + 3, close, &inner, Container::Module);
                    return close + 1;
                }
                if let Some(file) = module_file(ctx, &name, attrs.path.as_deref()) {
                    let is_mod_rs = file.file_name().is_some_and(|n| n == "mod.rs");
                    inner.dir = if is_mod_rs {
                        file.parent().unwrap_or(Path::new(".")).to_path_buf()
                    } else {
                        file.with_extension("")
                    };
                    self.scan_file(&file, &inner);
                }
                i + 3
            }
            "fn" => {
                let name = tokens.ident(i + 1).unwrap_or("").to_owned();
                if public {
                    let kind = if container == Container::Module {
                        ItemKind::Path
                    } else {
                        ItemKind::Assoc
                    };
                    let reach = self.reach_gates(ctx, &own);
                    self.record(&name, kind, &reach);
                } else if deferred {
                    self.defer(ctx, &name, &own);
                } else {
                    mark_private(self);
                }
                let stop = body_end(tokens, i + 2, end);
                self.skip_scan(tokens, i + 2, stop);
                stop + 1
            }
            "struct" | "union" | "type" | "static" | "const" | "trait" | "enum" | "impl"
            | "use" | "extern" | "macro_rules"
                if keyword != "union" || tokens.ident(i + 1).is_some() =>
            {
                self.typed_item(
                    tokens, keyword, i, end, ctx, container, public, &gates, &own, &attrs,
                )
            }
            _ if tokens.is_punct(i + 1, '!') || tokens.is_punct(i + 1, ':') => {
                self.invocation(tokens, i, ctx, container, &gates, &own)
            }
            _ => {
                if !own.is_empty() {
                    self.private(&own);
                }
                i + 1
            }
        }
    }

    /// The features to record for an item: everything except what enclosing public modules add,
    /// because code outside the crate reaches such items through the module path, and the module
    /// itself is recorded under those features.
    fn reach_gates(&self, ctx: &Ctx, own: &BTreeSet<String>) -> BTreeSet<String> {
        let mut gates = ctx.hidden.clone();
        gates.extend(own.iter().cloned());
        gates
    }

    /// Records the absolute paths a `pub use` in `module` re-exports.
    fn reexports(&mut self, tokens: &Tokens, start: usize, end: usize, module: &str) {
        let mut paths = Vec::new();
        use_tree(tokens, start, end, &mut Vec::new(), &mut paths);
        for path in paths {
            let mut absolute: Vec<&str> =
                module.split("::").filter(|part| !part.is_empty()).collect();
            let mut segments = path.segments.iter().map(String::as_str).peekable();
            match segments.peek() {
                Some(&"crate") => {
                    absolute.clear();
                    segments.next();
                }
                Some(&"self") => {
                    segments.next();
                }
                _ => {}
            }
            while segments.peek() == Some(&"super") {
                absolute.pop();
                segments.next();
            }
            absolute.extend(segments);
            let text = format!("::{}", absolute.join("::"));
            if path.glob {
                self.glob_reexported.insert(text);
            } else {
                self.reexported.insert(text);
            }
        }
    }

    /// Whether a definition can be named from outside the crate.
    fn is_public_definition(&self, module: &str, name: &str, definition: Definition) -> bool {
        definition.declared_public
            && (definition.reachable
                || self.reexported.contains(&format!("{module}::{name}"))
                || self.glob_reexported.contains(module))
    }

    /// Whether `name`, seen in `module`, refers to a type or trait that is private to the crate.
    fn is_private(&self, module: &str, name: &str) -> bool {
        match self.defined.get(&(module.to_owned(), name.to_owned())) {
            Some(definition) => !self.is_public_definition(module, name, *definition),
            None => {
                let mut found = false;
                for ((other, defined), definition) in &self.defined {
                    if defined == name {
                        if self.is_public_definition(other, name, *definition) {
                            return false;
                        }
                        found = true;
                    }
                }
                found
            }
        }
    }

    fn defer(&mut self, ctx: &Ctx, name: &str, own: &BTreeSet<String>) {
        if name.is_empty() {
            return;
        }
        self.pending.push(PendingAssoc {
            name: name.to_owned(),
            gates: self.reach_gates(ctx, own),
            own: own.clone(),
            self_type: ctx.self_type.clone().unwrap_or_default(),
            module: ctx.module.clone(),
        });
    }

    /// Records a type or trait. Associated types of traits and impls are not definitions.
    fn define(
        &mut self,
        ctx: &Ctx,
        container: Container,
        name: &str,
        declared_public: bool,
        reachable: bool,
    ) {
        if container != Container::Module {
            return;
        }
        self.defined_names.insert(name.to_owned());
        self.defined.insert(
            (ctx.module.clone(), name.to_owned()),
            Definition {
                declared_public,
                reachable,
            },
        );
    }

    /// Records derives that only apply with some features as trait implementations of `name`.
    fn derives(&mut self, ctx: &Ctx, attrs: &Attrs, name: &str) {
        for features in &attrs.derives {
            self.impls.push(Impl {
                features: features.clone(),
                types: vec![name.to_owned()],
                trait_name: None,
                generics: Vec::new(),
                module: ctx.module.clone(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn typed_item(
        &mut self,
        tokens: &Tokens,
        keyword: &str,
        i: usize,
        end: usize,
        ctx: &Ctx,
        container: Container,
        public: bool,
        gates: &BTreeSet<String>,
        own: &BTreeSet<String>,
        attrs: &Attrs,
    ) -> usize {
        let kind = if container == Container::Module {
            ItemKind::Path
        } else {
            ItemKind::Assoc
        };
        let record_gates = self.reach_gates(ctx, own);
        match keyword {
            "struct" | "union" | "type" | "static" | "const" => {
                let mut j = i + 1;
                if tokens.is_ident(j, "mut") {
                    j += 1;
                }
                let name = tokens.ident(j).unwrap_or("").to_owned();
                if keyword != "static" && keyword != "const" {
                    self.define(ctx, container, &name, visible_plain(tokens, i), public);
                }
                self.derives(ctx, attrs, &name);
                if public {
                    self.record(&name, kind, &record_gates);
                } else if container == Container::InherentImpl
                    && visible_plain(tokens, i)
                    && !ctx.public
                    && ctx.self_type.is_some()
                {
                    self.defer(ctx, &name, own);
                } else if !own.is_empty() {
                    self.private(own);
                }
                let stop = body_end(tokens, j + 1, end);
                self.skip_scan(tokens, j + 1, stop);
                stop + 1
            }
            "enum" => {
                let name = tokens.ident(i + 1).unwrap_or("").to_owned();
                self.define(ctx, container, &name, visible_plain(tokens, i), public);
                self.derives(ctx, attrs, &name);
                if public {
                    self.record(&name, ItemKind::Path, &record_gates);
                } else if !own.is_empty() {
                    self.private(own);
                }
                let Some(open) =
                    (i + 2..end).find(|&k| tokens.is_punct(k, '{') || tokens.is_punct(k, ';'))
                else {
                    return end;
                };
                if !tokens.is_punct(open, '{') {
                    return open + 1;
                }
                let close = tokens.close(open);
                self.variants(tokens, open + 1, close, ctx, public);
                close + 1
            }
            "trait" => {
                let name = tokens.ident(i + 1).unwrap_or("").to_owned();
                self.define(ctx, container, &name, visible_plain(tokens, i), public);
                if container == Container::Module {
                    self.defined_traits.insert(name.clone());
                }
                if public {
                    self.record(&name, kind, &record_gates);
                } else if !own.is_empty() {
                    self.private(own);
                }
                let Some(open) =
                    (i + 2..end).find(|&k| tokens.is_punct(k, '{') || tokens.is_punct(k, ';'))
                else {
                    return end;
                };
                if !tokens.is_punct(open, '{') {
                    return open + 1;
                }
                let close = tokens.close(open);
                let mut inner = ctx.clone();
                inner.gates = gates.clone();
                inner.hidden.extend(own.iter().cloned());
                self.items(tokens, open + 1, close, &inner, Container::Trait { public });
                close + 1
            }
            "impl" => {
                let mut depth = 0i32;
                let mut trait_impl = false;
                let mut for_index = None;
                let mut generics = Vec::new();
                let mut open = end;
                let generics_end = if tokens.is_punct(i + 1, '<') {
                    generic_end(tokens, i + 1, end)
                } else {
                    i + 1
                };
                for k in i + 1..end {
                    if k < generics_end
                        && depth == 1
                        && (tokens.is_punct(k - 1, '<') || tokens.is_punct(k - 1, ','))
                    {
                        if let Some(param) = tokens.ident(k) {
                            generics.push(param.to_owned());
                        }
                    }
                    match tokens.get(k) {
                        Some(Token::Punct('<')) => depth += 1,
                        Some(Token::Punct('>')) if !tokens.is_punct(k - 1, '-') => depth -= 1,
                        Some(Token::Punct('{')) if depth <= 0 => {
                            open = k;
                            break;
                        }
                        Some(Token::Punct(';')) if depth <= 0 => {
                            open = k;
                            break;
                        }
                        Some(Token::Ident(word))
                            if word == "for" && depth <= 0 && !tokens.is_punct(k + 1, '<') =>
                        {
                            trait_impl = true;
                            for_index = Some(k);
                        }
                        _ => {}
                    }
                }
                if open >= end || !tokens.is_punct(open, '{') {
                    return open + 1;
                }
                let close = tokens.close(open);
                let mut inner = ctx.clone();
                inner.gates = gates.clone();
                inner.hidden.extend(own.iter().cloned());
                if trait_impl {
                    let candidates: BTreeSet<String> = inner.hidden.clone();
                    if !candidates.is_empty() {
                        let for_index = for_index.unwrap_or(open);
                        self.impls.push(Impl {
                            features: candidates,
                            types: type_idents(tokens, generics_end, for_index, open),
                            // A path such as `fmt::Display` or `std::error::Error` names a foreign
                            // trait, so only paths inside the crate or single names can be local.
                            trait_name: trait_path(tokens, i + 1, for_index)
                                .filter(|(first, _, segments)| {
                                    *segments == 1
                                        || matches!(first.as_str(), "crate" | "self" | "super")
                                })
                                .map(|(_, last, _)| last),
                            generics,
                            module: ctx.module.clone(),
                        });
                    }
                    self.items(tokens, open + 1, close, &inner, Container::TraitImpl);
                } else {
                    inner.self_type = trait_path(tokens, i + 1, open).map(|(_, last, _)| last);
                    self.items(tokens, open + 1, close, &inner, Container::InherentImpl);
                }
                close + 1
            }
            "use" => {
                let stop = (i..end).find(|&k| tokens.is_punct(k, ';')).unwrap_or(end);
                if visible_plain(tokens, i) {
                    self.reexports(tokens, i + 1, stop, &ctx.module);
                }
                if public {
                    for name in use_names(tokens, i + 1, stop) {
                        self.record(&name, ItemKind::Path, &record_gates);
                    }
                    if (i + 1..stop).any(|k| tokens.is_punct(k, '*')) {
                        for feature in &record_gates {
                            self.evidence(feature).opaque_exports += 1;
                        }
                    }
                } else if !own.is_empty() {
                    self.private(own);
                }
                stop + 1
            }
            "extern" => {
                if tokens.is_ident(i + 1, "crate") {
                    let stop = (i..end).find(|&k| tokens.is_punct(k, ';')).unwrap_or(end);
                    if public {
                        let name = if tokens.is_ident(stop.saturating_sub(2), "as") {
                            tokens.ident(stop - 1)
                        } else {
                            tokens.ident(i + 2)
                        };
                        self.record(name.unwrap_or(""), ItemKind::Path, &record_gates);
                    } else if !own.is_empty() {
                        self.private(own);
                    }
                    return stop + 1;
                }
                let stop = body_end(tokens, i + 1, end);
                self.skip_scan(tokens, i + 1, stop);
                stop + 1
            }
            "macro_rules" => {
                let name = tokens.ident(i + 2).unwrap_or("").to_owned();
                if attrs.macro_export {
                    self.record(&name, ItemKind::Macro, gates);
                } else if !own.is_empty() {
                    self.private(own);
                }
                let open = i + 3;
                if !tokens.is_open(open) {
                    return i + 1;
                }
                let close = tokens.close(open);
                if attrs.macro_export {
                    let refs = macro_refs(tokens, open + 1, close);
                    self.map.macro_refs.entry(name).or_default().extend(refs);
                }
                if tokens.is_punct(close + 1, ';') {
                    close + 2
                } else {
                    close + 1
                }
            }
            _ => i + 1,
        }
    }

    fn variants(&mut self, tokens: &Tokens, start: usize, end: usize, ctx: &Ctx, public: bool) {
        let mut i = start;
        while i < end {
            let attrs = self.attrs(tokens, &mut i, end, false);
            let next = top_level_comma(tokens, i, end).unwrap_or(end);
            if !attrs.features.is_empty() {
                if let (true, Some(name)) = (public, tokens.ident(i)) {
                    let mut gates = ctx.hidden.clone();
                    gates.extend(attrs.features.iter().cloned());
                    self.record(name, ItemKind::Assoc, &gates);
                } else {
                    self.private(&attrs.features);
                }
            }
            self.private(&attrs.conditional);
            self.switches(&attrs.negated);
            self.skip_scan(tokens, i, next);
            i = next + 1;
        }
    }

    /// A macro invocation at item position.
    #[allow(clippy::too_many_arguments)]
    fn invocation(
        &mut self,
        tokens: &Tokens,
        start: usize,
        ctx: &Ctx,
        container: Container,
        gates: &BTreeSet<String>,
        own: &BTreeSet<String>,
    ) -> usize {
        let mut i = start;
        // Skip a path such as `cfg_if::cfg_if!`.
        while tokens.ident(i).is_some()
            && tokens.is_punct(i + 1, ':')
            && tokens.is_punct(i + 2, ':')
        {
            i += 3;
        }
        let Some(name) = tokens.ident(i).map(str::to_owned) else {
            return start + 1;
        };
        if name == "compile_error" && tokens.is_punct(i + 1, '!') {
            // Turning off a feature that triggers a compile error can only help the build.
            let open = i + 2;
            if !tokens.is_open(open) {
                return open;
            }
            let close = tokens.close(open);
            return if tokens.is_punct(close + 1, ';') {
                close + 2
            } else {
                close + 1
            };
        }
        if !tokens.is_punct(i + 1, '!') {
            if !own.is_empty() {
                self.private(own);
            }
            return i + 1;
        }
        let open = i + 2;
        if !tokens.is_open(open) {
            return open;
        }
        let close = tokens.close(open);
        let after = if tokens.is_punct(close + 1, ';') {
            close + 2
        } else {
            close + 1
        };
        let mut inner = ctx.clone();
        inner.gates = gates.clone();
        inner.hidden.extend(own.iter().cloned());
        if name == "include" {
            // Items of an included file belong to the current module, `mod` paths start at the file.
            if let (Some(Token::Str(path)), Some(file_dir)) =
                (tokens.get(open + 1), Some(&ctx.file_dir))
            {
                let file = file_dir.join(path);
                let mut included = inner.clone();
                included.dir = file.parent().unwrap_or(file_dir).to_path_buf();
                self.scan_file(&file, &included);
            }
            return after;
        }
        if let Some(wrapper) = self.wrappers.get(&name).cloned() {
            let mut body = open + 1;
            let mut features = wrapper.features.clone();
            if wrapper.meta_param
                && tokens.is_punct(body, '#')
                && tokens.is_punct(body + 1, '!')
                && tokens.is_punct(body + 2, '[')
            {
                let attr_close = tokens.close(body + 2);
                features.extend(predicate(tokens, body + 3, attr_close));
                body = attr_close + 1;
            }
            inner.gates.extend(features.iter().cloned());
            inner.hidden.extend(features);
            self.switches(&wrapper.negated);
            self.items(tokens, body, close, &inner, container);
        } else if tokens.is_punct(open, '{') && container != Container::TraitImpl {
            self.items(tokens, open + 1, close, &inner, container);
        } else {
            if !own.is_empty() {
                self.private(own);
            }
            self.skip_scan(tokens, open, close);
        }
        after
    }
}

/// Identifiers of an impl header except those of the trait path: the generic arguments of the
/// trait in `trait_start..for_index` and the implementing type in `for_index..open`.
fn type_idents(tokens: &Tokens, trait_start: usize, for_index: usize, open: usize) -> Vec<String> {
    let mut i = trait_start;
    while tokens.ident(i).is_some() && tokens.is_punct(i + 1, ':') && tokens.is_punct(i + 2, ':') {
        i += 3;
    }
    if tokens.ident(i).is_some() {
        i += 1;
    }
    (i..open)
        .filter(|&k| k != for_index && !(k > for_index && tokens.is_ident(k, "where")))
        .filter_map(|k| tokens.ident(k).map(str::to_owned))
        .collect()
}

/// Whether the item keyword at `keyword` is preceded by a plain `pub`, skipping qualifiers.
fn visible_plain(tokens: &Tokens, keyword: usize) -> bool {
    let mut k = keyword;
    while k > 0 && matches!(tokens.ident(k - 1), Some("unsafe" | "auto")) {
        k -= 1;
    }
    k > 0 && tokens.is_ident(k - 1, "pub")
}

/// Index after the `>` that closes the angle bracket at `open`.
fn generic_end(tokens: &Tokens, open: usize, end: usize) -> usize {
    let mut depth = 0i32;
    let mut i = open;
    while i < end {
        if tokens.is_punct(i, '<') {
            depth += 1;
        } else if tokens.is_punct(i, '>') && !tokens.is_punct(i - 1, '-') {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    end
}

/// The first and last segment and the number of segments of the first path of an impl header in
/// `start..end`, after the generic parameters of the impl.
fn trait_path(tokens: &Tokens, start: usize, end: usize) -> Option<(String, String, usize)> {
    let mut i = start;
    if tokens.is_punct(i, '<') {
        let mut depth = 0i32;
        while i < end {
            if tokens.is_punct(i, '<') {
                depth += 1;
            } else if tokens.is_punct(i, '>') && !tokens.is_punct(i - 1, '-') {
                depth -= 1;
                if depth == 0 {
                    i += 1;
                    break;
                }
            }
            i += 1;
        }
    }
    while i < end
        && matches!(
            tokens.get(i),
            Some(Token::Punct('&' | '!' | '(')) | Some(Token::Other)
        )
        || tokens.is_ident(i, "mut")
        || tokens.is_ident(i, "dyn")
        || tokens.is_ident(i, "unsafe")
    {
        i += 1;
    }
    let mut first: Option<String> = None;
    let mut last = None;
    let mut segments = 0;
    while i < end {
        let ident = tokens.ident(i)?;
        first.get_or_insert_with(|| ident.to_owned());
        last = Some(ident.to_owned());
        segments += 1;
        if tokens.is_punct(i + 1, ':') && tokens.is_punct(i + 2, ':') {
            i += 3;
        } else {
            break;
        }
    }
    Some((first?, last?, segments))
}

/// Names the body of an exported macro in `start..end` reaches: the segments of `$crate::` paths
/// and the macros it invokes.
fn macro_refs(tokens: &Tokens, start: usize, end: usize) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let mut i = start;
    while i < end {
        if tokens.is_punct(i, '$') && tokens.is_ident(i + 1, "crate") {
            let mut k = i + 2;
            while tokens.is_punct(k, ':') && tokens.is_punct(k + 1, ':') {
                let Some(segment) = tokens.ident(k + 2) else {
                    break;
                };
                refs.insert(segment.to_owned());
                k += 3;
            }
            i = k;
            continue;
        }
        if let Some(name) = tokens.ident(i) {
            if tokens.is_punct(i + 1, '!') && i > 0 && !tokens.is_punct(i - 1, '$') {
                refs.insert(name.to_owned());
            }
        }
        i += 1;
    }
    refs
}

/// Resolves the file of a `mod name` declaration without a body.
fn module_file(ctx: &Ctx, name: &str, path: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = path {
        let file = ctx.file_dir.join(path);
        return file.is_file().then_some(file);
    }
    [
        ctx.dir.join(format!("{name}.rs")),
        ctx.dir.join(name).join("mod.rs"),
    ]
    .into_iter()
    .find(|file| file.is_file())
}

/// Index of the semicolon or of the closing brace that ends an item whose signature starts at `start`.
fn body_end(tokens: &Tokens, start: usize, end: usize) -> usize {
    let mut i = start;
    while i < end {
        match tokens.get(i) {
            Some(Token::Punct(';')) => return i,
            Some(Token::Punct('{')) => return tokens.close(i).min(end),
            Some(Token::Punct('(' | '[')) => i = tokens.close(i) + 1,
            _ => i += 1,
        }
    }
    end
}

fn top_level_comma(tokens: &Tokens, start: usize, end: usize) -> Option<usize> {
    let mut i = start;
    while i < end {
        if tokens.is_open(i) {
            i = tokens.close(i) + 1;
            continue;
        }
        if tokens.is_punct(i, ',') {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The features a `cfg` predicate in `start..end` requires, ignoring everything under `not`.
/// Every feature named under `any` counts, which errs on the side of keeping features.
pub(super) fn predicate(tokens: &Tokens, start: usize, end: usize) -> BTreeSet<String> {
    let mut features = BTreeSet::new();
    let mut i = start;
    while i < end {
        match tokens.ident(i) {
            Some("feature") if tokens.is_punct(i + 1, '=') => {
                if let Some(Token::Str(name)) = tokens.get(i + 2) {
                    features.insert(name.clone());
                }
                i += 3;
            }
            Some("all" | "any") if tokens.is_punct(i + 1, '(') => {
                let close = tokens.close(i + 1);
                features.extend(predicate(tokens, i + 2, close));
                i = close + 1;
            }
            Some("not") if tokens.is_punct(i + 1, '(') => i = tokens.close(i + 1) + 1,
            _ if tokens.is_open(i) => i = tokens.close(i) + 1,
            _ => i += 1,
        }
    }
    features
}

/// Whether the attributes of a `cfg_attr` after the comma at `split`, up to `close`, change code,
/// unlike lint levels and documentation.
fn cfg_attr_changes_code(tokens: &Tokens, split: usize, close: usize) -> bool {
    let mut k = split + 1;
    while k < close {
        let next = top_level_comma(tokens, k, close).unwrap_or(close);
        if tokens.ident(k).is_some_and(|name| {
            !matches!(
                name,
                "doc" | "allow" | "warn" | "deny" | "forbid" | "expect"
            )
        }) {
            return true;
        }
        k = next + 1;
    }
    false
}

/// The feature sets a `cfg` predicate in `start..end` names under `not(..)`. The code exists
/// only while every feature of one set is off: `not(any(a, b))` gives one set, `not(a)` and
/// `not(all(a, b))` give a set for each feature.
fn negated(tokens: &Tokens, start: usize, end: usize) -> Vec<BTreeSet<String>> {
    let mut groups = Vec::new();
    let mut i = start;
    while i < end {
        if tokens.is_ident(i, "not") && tokens.is_punct(i + 1, '(') {
            let close = tokens.close(i + 1);
            let mut features = BTreeSet::new();
            for k in i + 2..close {
                if tokens.is_ident(k, "feature") && tokens.is_punct(k + 1, '=') {
                    if let Some(Token::Str(name)) = tokens.get(k + 2) {
                        features.insert(name.clone());
                    }
                }
            }
            if tokens.is_ident(i + 2, "any")
                && tokens.is_punct(i + 3, '(')
                && tokens.close(i + 3) + 1 == close
            {
                if !features.is_empty() {
                    groups.push(features);
                }
            } else {
                groups.extend(
                    features
                        .into_iter()
                        .map(|feature| BTreeSet::from([feature])),
                );
            }
            i = close + 1;
            continue;
        }
        i += 1;
    }
    groups
}

/// The features of `cfg(..)` inside the arguments of a `doc` attribute.
fn doc_cfg(tokens: &Tokens, start: usize, end: usize) -> BTreeSet<String> {
    let mut features = BTreeSet::new();
    for i in start..end {
        if tokens.is_ident(i, "cfg") && tokens.is_punct(i + 1, '(') {
            features.extend(predicate(tokens, i + 2, tokens.close(i + 1)));
        }
    }
    features
}

/// The names a `use` declaration in `start..end` brings into scope.
fn use_names(tokens: &Tokens, start: usize, end: usize) -> Vec<String> {
    let mut names = Vec::new();
    let mut last: Option<String> = None;
    let mut i = start;
    while i < end {
        match tokens.get(i) {
            Some(Token::Ident(word)) if word == "as" => {
                if let Some(alias) = tokens.ident(i + 1) {
                    last = Some(alias.to_owned());
                }
                i += 2;
                continue;
            }
            Some(Token::Ident(word)) if word == "self" => {}
            Some(Token::Ident(word)) => last = Some(word.clone()),
            Some(Token::Punct(',' | '}')) => {
                names.extend(last.take());
            }
            Some(Token::Punct(':')) => {
                if tokens.is_punct(i + 1, ':') {
                    // The previous segment is a prefix, not a name, unless `self` follows.
                    if tokens.is_ident(i + 2, "self") {
                        i += 3;
                        continue;
                    }
                    last = None;
                    i += 2;
                    continue;
                }
            }
            Some(Token::Punct('*')) => last = None,
            _ => {}
        }
        i += 1;
    }
    names.extend(last);
    names
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use super::{ItemKind, scan};

    fn names(map: &super::SourceMap, feature: &str) -> BTreeSet<String> {
        map.features
            .get(feature)
            .map(|evidence| {
                evidence
                    .items
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn maps_features_to_public_items() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(src.join("net")).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
            #![cfg_attr(docsrs, feature(doc_cfg))]
            macro_rules! cfg_net {
                ($($item:item)*) => { $( #[cfg(feature = "net")] $item )* }
            }
            macro_rules! feature {
                (#![$meta:meta] $($item:item)*) => { $( #[cfg($meta)] $item )* }
            }
            cfg_net! { pub mod net; }
            feature! {
                #![any(feature = "fs", feature = "io")]
                pub fn read_file() {}
            }
            #[cfg(feature = "json")]
            mod json_impl;
            #[cfg(feature = "json")]
            pub use json_impl::to_json as json;
            pub struct Client;
            impl Client {
                #[cfg(feature = "json")]
                #[cfg_attr(docsrs, doc(cfg(feature = "json")))]
                pub fn json(&self) {}
                pub fn plain(&self) {
                    #[cfg(feature = "trace")]
                    eprintln!("trace");
                }
            }
            #[cfg(not(feature = "small"))]
            pub fn large() {}
            #[cfg(feature = "serde")]
            impl serde::Serialize for Client {}
            #[cfg_attr(feature = "derive", derive(Debug))]
            pub struct Value;
            cfg_if::cfg_if! {
                if #[cfg(feature = "tls")] {
                    pub mod tls {}
                } else {
                    pub mod no_tls {}
                }
            }
            pub enum Kind { A, #[cfg(feature = "extra")] Extra }
            "#,
        )
        .unwrap();
        fs::write(
            src.join("net/mod.rs"),
            "pub struct TcpStream;\nimpl TcpStream { pub fn connect() {} }\nmod inner;\n",
        )
        .unwrap();
        fs::write(
            src.join("net/inner.rs"),
            "pub(crate) fn helper() {}\n#[cfg(feature = \"udp\")]\npub fn udp() {}\n",
        )
        .unwrap();
        fs::write(src.join("json_impl.rs"), "pub fn to_json() {}\n").unwrap();

        let map = scan(&src.join("lib.rs"), &[], &[]);
        assert_eq!(
            names(&map, "net"),
            BTreeSet::from(["net".into()]),
            "items of a gated public module need its path"
        );
        assert!(names(&map, "fs").contains("read_file") && names(&map, "io").contains("read_file"));
        assert_eq!(names(&map, "json"), BTreeSet::from(["json".into()]));
        let json = &map.features["json"];
        assert!(json.items.contains(&("json".into(), ItemKind::Assoc)));
        assert!(json.items.contains(&("json".into(), ItemKind::Path)));
        assert_eq!(
            json.private_code, 1,
            "the private module counts as conditional code"
        );
        assert_eq!(map.features["trace"].private_code, 1);
        assert!(
            map.switch_groups
                .contains(&BTreeSet::from(["small".to_owned()])),
            "turning `small` on removes `large`"
        );
        assert!(!map.features.contains_key("small"));
        assert_eq!(map.features["serde"].opaque_impls, 1);
        assert_eq!(map.features["derive"].opaque_impls, 1);
        assert_eq!(names(&map, "tls"), BTreeSet::from(["tls".into()]));
        assert_eq!(names(&map, "extra"), BTreeSet::from(["Extra".into()]));
        assert_eq!(
            names(&map, "udp"),
            BTreeSet::new(),
            "items of a private module are not public"
        );
        assert_eq!(map.features["udp"].private_code, 1);
    }

    #[test]
    fn gated_glob_reexports_are_opaque() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("lib.rs"),
            r#"
            #[cfg(feature = "macros")]
            pub use serde_with_macros::*;
            #[cfg(feature = "named")]
            pub use helper::{Thing, other::Item};
            #[cfg(feature = "local")]
            use helper::*;
            "#,
        )
        .unwrap();
        let map = scan(&temp.path().join("lib.rs"), &[], &[]);
        assert_eq!(map.features["macros"].opaque_exports, 1);
        assert_eq!(map.features["named"].opaque_exports, 0);
        assert_eq!(map.features["local"].opaque_exports, 0, "not public");
    }

    #[test]
    fn trait_impls_that_name_a_gated_item_are_not_opaque() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("lib.rs"),
            r#"
            #[cfg(feature = "ext")]
            pub trait ReadExt { fn read_all(&self) {} }
            #[cfg(feature = "ext")]
            impl<R: std::io::Read> ReadExt for R {}
            "#,
        )
        .unwrap();
        let map = scan(&temp.path().join("lib.rs"), &[], &[]);
        let ext = &map.features["ext"];
        assert_eq!(ext.opaque_impls, 0);
        assert!(ext.items.contains(&("ReadExt".into(), ItemKind::Path)));
        assert!(ext.items.contains(&("read_all".into(), ItemKind::Assoc)));
    }

    #[test]
    fn separates_public_trait_impls_from_internal_ones() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path();
        fs::create_dir_all(src.join("parse")).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
            mod parse;
            mod error;
            pub use crate::parse::ParseError;
            struct Inner;
            #[cfg(feature = "std")]
            impl std::error::Error for ParseError {}
            #[cfg(feature = "fast")]
            impl From<Inner> for u32 { fn from(_: Inner) -> u32 { 0 } }
            include!("generated/mod.rs");
            "#,
        )
        .unwrap();
        fs::write(src.join("parse/mod.rs"), "pub struct ParseError;\n").unwrap();
        fs::write(src.join("error.rs"), "pub(crate) struct Error;\n").unwrap();
        fs::create_dir_all(src.join("generated/Win32")).unwrap();
        fs::write(
            src.join("generated/mod.rs"),
            "#[cfg(feature = \"Win32\")]\npub mod Win32;\n",
        )
        .unwrap();
        fs::write(src.join("generated/Win32/mod.rs"), "pub struct HANDLE;\n").unwrap();

        let map = scan(&src.join("lib.rs"), &[], &[]);
        assert_eq!(
            map.features["std"].opaque_impls, 1,
            "a public type gains a trait"
        );
        assert_eq!(map.features["fast"].opaque_impls, 0);
        assert_eq!(
            map.features["fast"].private_code, 1,
            "the impl involves a private type"
        );
        assert_eq!(names(&map, "Win32"), BTreeSet::from(["Win32".into()]));
    }

    #[test]
    fn methods_of_reexported_types_associated_types_and_macro_bodies() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path();
        fs::write(
            src.join("lib.rs"),
            r#"
            mod runtime;
            mod engine;
            pub use runtime::Runtime;
            pub struct DecodeError;
            use std::error;
            #[cfg(feature = "std")]
            impl error::Error for DecodeError {}
            #[cfg(feature = "fast")]
            pub fn speed() {}
            #[macro_export]
            macro_rules! go { () => { $crate::speed(); $crate::inner!() } }
            #[macro_export]
            macro_rules! inner { () => { $crate::helpers::deep() } }
            "#,
        )
        .unwrap();
        fs::write(
            src.join("runtime.rs"),
            "pub struct Runtime;\nimpl Runtime {\n    #[cfg(feature = \"rt-multi-thread\")]\n    pub fn new() -> Self { Runtime }\n}\nstruct Hidden;\nimpl Hidden {\n    #[cfg(feature = \"hidden\")]\n    pub fn secret() {}\n}\n",
        )
        .unwrap();
        fs::write(
            src.join("engine.rs"),
            "pub(crate) trait Engine { type Error; }\n",
        )
        .unwrap();

        let map = scan(&src.join("lib.rs"), &[], &[]);
        let multi = &map.features["rt-multi-thread"];
        assert!(
            multi.items.contains(&("new".into(), ItemKind::Assoc)),
            "Runtime is public through its re-export"
        );
        assert_eq!(multi.private_code, 0);
        assert_eq!(map.features["hidden"].private_code, 1);
        let std = &map.features["std"];
        assert_eq!(
            (std.private_code, std.opaque_impls),
            (0, 1),
            "an associated type named Error is no definition"
        );
        let reached = map.reached_by_macros(["go"].into_iter());
        assert!(
            reached.contains("speed") && reached.contains("deep"),
            "{reached:?}"
        );
    }

    #[test]
    fn build_script_feature_checks_count_as_conditional_code() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("lib.rs"), "").unwrap();
        fs::write(
            temp.path().join("build.rs"),
            "fn main() { std::env::var(\"CARGO_FEATURE_VENDORED_SSL\"); }",
        )
        .unwrap();
        let map = scan(
            &temp.path().join("lib.rs"),
            &[temp.path().join("build.rs")],
            &["vendored-ssl", "other"],
        );
        assert_eq!(map.features["vendored-ssl"].private_code, 1);
        assert!(!map.features.contains_key("other"));
    }
}
