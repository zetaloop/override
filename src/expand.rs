use std::collections::HashSet;

use mbe::{DeclarativeMacro, MacroCallStyle, MatchedArmIndex};
use ra_ap_syntax::{
    AstNode, Edition, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, ast,
    ast::{HasAttrs, HasName},
};
use span::{
    EditionedFileId, FileId, ROOT_ERASED_FILE_AST_ID, Span, SpanAnchor, SpanMap, SyntaxContext,
};
use syntax_bridge::{DocCommentDesugarMode, SpanMapper, TopEntryPoint};

use crate::{
    Result, Source, fragment, resolve,
    source::Location,
    symbol::{self, Binding, Namespace},
};

mod builtin;
#[cfg(feature = "build")]
pub(crate) mod cargo;
mod project;
mod scope;
#[cfg(feature = "build")]
pub(crate) use scope::Model;
pub(crate) use scope::{CallGraph, Scope, Session};

const INPUT: u32 = 0;
const DEFINITION: u32 = 1;
const GENERATED: u32 = 2;

pub(super) fn span_at(map: &SpanMap, offset: ra_ap_syntax::TextSize) -> Option<Span> {
    map.spans_for_range(TextRange::new(
        offset,
        ra_ap_syntax::TextSize::new(u32::MAX),
    ))
    .next()
}

struct Origin<'a> {
    file: u32,
    edition: Edition,
    parent: Option<&'a SpanMap>,
}

impl SpanMapper for Origin<'_> {
    fn span_for(&self, range: TextRange) -> Span {
        Span {
            range,
            anchor: SpanAnchor {
                file_id: EditionedFileId::new(FileId::from_raw(self.file), self.edition),
                ast_id: ROOT_ERASED_FILE_AST_ID,
            },
            ctx: self
                .parent
                .and_then(|p| span_at(p, range.start()))
                .map_or_else(|| SyntaxContext::root(self.edition), |s| s.ctx),
        }
    }
}

enum Rule {
    Declarative(DeclarativeMacro),
    Builtin(String),
    Select(Option<std::rc::Rc<crate::condition::Case>>, String),
}

struct Expansion {
    reads_tokens: bool,
    root: SyntaxNode,
    map: SpanMap,
    arm: MatchedArmIndex,
}

struct View {
    graph_call: Option<hir_expand::MacroCallId>,
    parent: usize,
    depth: usize,
    site: Location,
    definition: Location,
    input: ast::TokenTree,
    rule: Rule,
    expansion: Expansion,
}

pub(crate) struct Invocation {
    pub site: Location,
    pub views: std::ops::Range<usize>,
}

#[derive(Default)]
pub(crate) struct Macros {
    pub calls: Vec<Invocation>,
    graph: Option<scope::CallGraph>,
    db: salsa::DatabaseImpl,
    definitions: Vec<Location>,
    views: Vec<View>,
    recursion_limit: usize,
}

fn attribute(node: &SyntaxNode, name: &str) -> Option<ast::Attr> {
    node.children()
        .filter_map(ast::Attr::cast)
        .find(|a| a.simple_name().as_deref() == Some(name))
}

fn entry(call: &SyntaxNode) -> TopEntryPoint {
    let parent = call.parent().map(|n| {
        if n.kind() == SyntaxKind::MACRO_EXPR {
            n.parent().unwrap_or(n)
        } else {
            n
        }
    });
    match parent.as_ref().map(SyntaxNode::kind) {
        Some(SyntaxKind::EXPR_STMT | SyntaxKind::STMT_LIST | SyntaxKind::MACRO_STMTS) => {
            TopEntryPoint::MacroStmts
        }
        _ => TopEntryPoint::Expr,
    }
}

fn transcribe(
    db: &salsa::DatabaseImpl,
    rule: &Rule,
    args: &tt::TopSubtree,
    call: &SyntaxNode,
    site: Span,
) -> Result<Expansion> {
    let mut reads_tokens = false;
    let (output, arm) = match rule {
        Rule::Declarative(rule) => rule
            .expand(db, args, |_| (), MacroCallStyle::FnLike, site)
            .result()
            .map_err(|e| e.to_string())?,
        Rule::Builtin(name) => {
            let (output, observes) = builtin::flow(db, name, args, site)?;
            reads_tokens = observes;
            (output, None)
        }
        Rule::Select(case, owner) => (
            builtin::select(db, args, site, case.as_deref(), owner)?,
            None,
        ),
    };
    let (parsed, map) =
        syntax_bridge::token_tree_to_syntax_node(&output, entry(call), &mut |ctx| ctx.edition(db));
    let errors = parsed.errors();
    if !errors.is_empty() {
        return Err(format!("invalid macro expansion: {errors:?}").into());
    }
    Ok(Expansion {
        reads_tokens,
        root: parsed.syntax_node(),
        map,
        arm,
    })
}

impl Macros {
    pub fn record(&mut self, start: usize, site: Location) {
        self.calls.push(Invocation {
            site,
            views: start..self.views.len() + 1,
        });
    }
    pub fn graph(&self) -> Option<&CallGraph> {
        self.graph.as_ref()
    }

    pub fn scope(&self) -> Option<&Scope> {
        self.graph.as_ref().map(|g| &g.scope)
    }

    pub fn load_scope(&mut self, source: &Source, at: &Location) -> Result<bool> {
        if self.graph.is_none() {
            self.graph = scope::CallGraph::for_source(source, at)?;
        }
        Ok(self.graph.is_some())
    }

    pub fn finish(&mut self) {
        if self.graph.as_ref().is_some_and(CallGraph::is_shared) {
            self.graph = None;
        }
    }

    fn ensure_mounted_graph(&mut self, source: &Source, at: &Location) -> Result<()> {
        #[cfg(feature = "build")]
        let mounted = source.input.is_some();
        #[cfg(not(feature = "build"))]
        let mounted = false;
        if self.graph.is_none() && (mounted || !source.dependencies.is_empty()) {
            self.graph = scope::CallGraph::for_source(source, at)?;
        }
        Ok(())
    }

    pub fn binding_names(
        &mut self,
        source: &Source,
        at: &Location,
        range: TextRange,
    ) -> Result<HashSet<String>> {
        self.ensure_mounted_graph(source, at)?;
        Ok(self.names_in(self.graph.as_ref(), at, range))
    }

    pub fn names_in(
        &self,
        graph: Option<&CallGraph>,
        at: &Location,
        range: TextRange,
    ) -> HashSet<String> {
        let mut names = HashSet::new();
        if let Some(graph) = graph {
            graph.binding_names(at, &mut names);
            graph.scope.names_at(std::iter::once(range), &mut names);
        }
        names
    }

    fn load(&mut self, source: &Source) -> Result<()> {
        let roots = source.roots().collect::<Vec<_>>();
        self.recursion_limit = roots
            .iter()
            .find(|r| r.module.is_empty())
            .and_then(|r| attribute(&r.root, "recursion_limit"))
            .and_then(|a| a.syntax().descendants().find_map(ast::Literal::cast))
            .map(|lit| lit.to_string().trim_matches('"').parse::<usize>())
            .transpose()?
            .unwrap_or(128);
        std::thread_local! {
            static STDLIB: std::cell::LazyCell<Vec<Location>> = std::cell::LazyCell::new(|| {
                let mut defs = Vec::new();
                for &(module, edition, text) in crate::stdlib::SOURCES {
                    let node = fragment::file(text, edition).expect("valid embedded stdlib source");
                    let mut root = Location::root(node, edition);
                    let (krate, path) = module.split_once("::").unwrap_or((module, ""));
                    root.krate = krate.into();
                    root.module = path.into();
                    defs.extend(
                        root.node
                            .descendants()
                            .filter(|n| n == &root.node || ast::Item::can_cast(n.kind()))
                            .map(|n| root.at(n)),
                    );
                }
                defs
            });
        }
        for root in roots {
            self.definitions.extend(
                root.node
                    .descendants()
                    .filter(|n| n == &root.node || ast::Item::can_cast(n.kind()))
                    .map(|n| root.at(n)),
            );
        }
        STDLIB.with(|defs| self.definitions.extend_from_slice(defs));
        Ok(())
    }

    fn global(&self, site: &Location, name: &str) -> Result<Binding> {
        let matches = symbol::global(
            &self.definitions,
            site,
            name,
            Some(Namespace::Macro),
            &mut HashSet::new(),
        );
        Self::one(matches, name)
    }

    fn one(matches: Vec<Binding>, name: &str) -> Result<Binding> {
        match matches.as_slice() {
            [b] if b.unresolved.is_none() => Ok(b.clone()),
            [b] if let Some(target) = &b.unresolved
                && target != name =>
            {
                Err(
                    format!("`{name}!` resolves to `{target}`, whose definition is unavailable")
                        .into(),
                )
            }
            [] | [_] => Err(format!("definition of `{name}!` is unavailable").into()),
            _ => Err(format!("definition of `{name}!` is ambiguous").into()),
        }
    }

    fn origin(&self, mut view: usize, mut range: TextRange) -> Option<&Location> {
        while view != 0 {
            let v = &self.views[view - 1];
            let span = span_at(&v.expansion.map, range.start())?;
            if span.anchor.file_id.file_id().index() == DEFINITION {
                return Some(&v.definition);
            }
            if v.parent == 0 {
                return Some(&v.site);
            }
            range = if span.anchor.file_id.file_id().index() == INPUT {
                span.range
            } else {
                v.site.node.text_range()
            };
            view = v.parent;
        }
        None
    }

    pub fn parents(&self, view: usize) -> impl Iterator<Item = &Location> + Clone {
        std::iter::successors(view.checked_sub(1), |&i| {
            self.views[i].parent.checked_sub(1)
        })
        .map(|i| &self.views[i].site)
    }

    pub fn source_range(&self, mut view: usize, mut range: TextRange) -> Option<TextRange> {
        while let Some(i) = view.checked_sub(1) {
            let v = &self.views[i];
            let span = span_at(&v.expansion.map, range.start())?;
            if span.anchor.file_id.file_id().index() != INPUT {
                return None;
            }
            range = span.range;
            view = v.parent;
        }
        Some(range)
    }

    pub fn exit_origin(&self, mut view: usize, node: &SyntaxNode) -> String {
        let keyword = node
            .children_with_tokens()
            .filter_map(|e| e.into_token())
            .find(|t| {
                matches!(
                    t.kind(),
                    ra_ap_syntax::T![return] | ra_ap_syntax::T![break] | ra_ap_syntax::T![continue]
                )
            });
        let mut range = keyword
            .as_ref()
            .map_or_else(|| node.text_range(), |t| t.text_range());
        let name = keyword.as_ref().map_or("exit", |t| t.text());
        while let Some(i) = view.checked_sub(1) {
            let v = &self.views[i];
            let def = ast::Macro::cast(v.definition.node.clone())
                .and_then(|m| m.name())
                .map(|n| n.to_string())
                .unwrap_or_default();
            let span = span_at(&v.expansion.map, range.start());
            if let Some(span) = span {
                if span.anchor.file_id.file_id().index() == DEFINITION {
                    return format!(
                        "`{name}` in `{def}!` at {:?}",
                        span.range + v.definition.offset()
                    );
                }
                if span.anchor.file_id.file_id().index() == INPUT {
                    range = span.range;
                    if v.parent == 0 {
                        return format!(
                            "`{name}` in the argument at {range:?}, `{def}!` defined at {:?}",
                            v.definition.range()
                        );
                    }
                    view = v.parent;
                    continue;
                }
            }
            return format!(
                "`{name}` expanded by `{def}!` defined at {:?}",
                v.definition.range()
            );
        }
        format!("`{name}` at {range:?}")
    }

    pub fn bound<'s>(
        &self,
        source: &'s Source,
        mut view: usize,
        at: &Location,
        mut range: TextRange,
    ) -> Option<&'s resolve::method::Target> {
        let mut site = at;
        while let Some(i) = view.checked_sub(1) {
            let v = &self.views[i];
            let span = span_at(&v.expansion.map, range.start())?;
            match span.anchor.file_id.file_id().index() {
                INPUT => {
                    site = &v.site;
                    view = v.parent;
                    range = span.range;
                }
                DEFINITION => return source.bound(&v.definition, span.range),
                _ => return None,
            }
        }
        source.bound(site, range)
    }

    fn resolve(
        &self,
        source: &Source,
        parent: usize,
        at: &Location,
        path: &ast::Path,
    ) -> Result<Binding> {
        let name = resolve::path_name(path);
        let origin = self
            .origin(parent, path.syntax().text_range())
            .unwrap_or(at);
        if let Some(path) = name.strip_prefix("$crate::") {
            let name = if origin.krate.is_empty() {
                path.to_owned()
            } else {
                format!("{}::{path}", origin.krate)
            };
            return self.global(origin, &name);
        }
        let (matches, site) = symbol::scoped(
            &self.definitions,
            at,
            self.parents(parent),
            &name,
            Namespace::Macro,
        );
        if matches
            .iter()
            .any(|b| b.unresolved.is_none() || !b.imports.is_empty())
            && !self.excludes_macro_globs(site, &name, &matches)
        {
            return Self::one(matches, &name);
        }
        if !name.contains("::")
            && !site
                .ancestors()
                .iter()
                .any(|n| attribute(n, "no_implicit_prelude").is_some())
        {
            let core = source
                .roots()
                .any(|r| r.module.is_empty() && attribute(&r.node, "no_std").is_some());
            let krate = if core { "core" } else { "std" };
            return self.global(site, &format!("{krate}::{name}"));
        }
        Err(format!("definition of `{name}!` is unavailable").into())
    }

    fn excludes_macro_globs(&self, site: &Location, name: &str, candidates: &[Binding]) -> bool {
        !name.contains("::")
            && self.graph.as_ref().is_some_and(|g| {
                candidates
                    .iter()
                    .map(Binding::unresolved_glob)
                    .collect::<Option<Vec<_>>>()
                    .is_some_and(|globs| g.excludes_macro_globs(site, name, &globs))
            })
    }

    pub fn expand(
        &mut self,
        source: &Source,
        parent: usize,
        at: &Location,
        call: &ast::MacroCall,
        mut imports: Option<&mut crate::flow::Imports>,
    ) -> Result<(usize, SyntaxNode)> {
        if self.definitions.is_empty() {
            self.load(source)?
        }
        let depth = if parent == 0 {
            1
        } else {
            self.views[parent - 1].depth + 1
        };
        let path = call.path().ok_or("macro call has no path")?;
        if depth > self.recursion_limit {
            return Err(format!(
                "`{path}!` exceeds the crate's macro recursion limit ({})",
                self.recursion_limit
            )
            .into());
        }
        self.ensure_mounted_graph(source, at)?;
        let graph_parent = parent.checked_sub(1).and_then(|i| self.views[i].graph_call);
        let hit = self.graph.as_ref().and_then(|g| {
            g.binding(
                graph_parent,
                parent == 0,
                call,
                self.origin(parent, path.syntax().text_range())
                    .unwrap_or(at),
            )
        });
        let (mut binding, graph_call) = match hit {
            Some(hit) => hit,
            None => (self.resolve(source, parent, at, &path)?, None),
        };
        if self.graph.is_some() && !resolve::path_name(&path).starts_with("$crate::") {
            let (routes, _) = symbol::scoped(
                &self.definitions,
                at,
                self.parents(parent),
                &resolve::path_name(&path),
                Namespace::Macro,
            );
            if let [route] = routes.as_slice()
                && !self.excludes_macro_globs(at, &resolve::path_name(&path), &routes)
            {
                binding.imports.clone_from(&route.imports);
                if route.unresolved.is_none()
                    && route.declaration.krate == binding.declaration.krate
                    && route.declaration.range() == binding.declaration.range()
                {
                    binding.declaration = route.declaration.clone();
                }
            }
        }
        if let Some(imports) = imports.as_deref_mut()
            && !resolve::path_name(&path).starts_with("$crate::")
        {
            imports.binding(
                &path.to_string(),
                Namespace::Macro,
                &binding,
                |destination| {
                    self.resolve(source, 0, destination, &path)
                        .is_ok_and(|b| binding.same_target(&b))
                },
            )?;
        }
        let mut definition = binding.declaration;
        let input = call.token_tree().ok_or("macro call has no arguments")?;
        let origin = Origin {
            file: INPUT,
            edition: at.edition,
            parent: parent.checked_sub(1).map(|i| &self.views[i].expansion.map),
        };
        let site = origin.span_for(path.syntax().text_range());
        let generated = Origin {
            file: GENERATED,
            edition: site.ctx.edition(&self.db),
            parent: None,
        }
        .span_for(path.syntax().text_range());
        let args = syntax_bridge::syntax_node_to_token_tree(
            input.syntax(),
            &origin,
            generated,
            DocCommentDesugarMode::Mbe,
        );
        let mac =
            ast::Macro::cast(definition.node.clone()).ok_or("expected a declarative macro")?;
        let builtin = mac
            .attrs()
            .find(|a| {
                a.simple_name().as_deref() == Some("rustc_builtin_macro")
                    && !definition.krate.is_empty()
            })
            .map(|attr| {
                attr.as_simple_call()
                    .map(|(_, t)| t.to_string().trim_matches(['(', ')']).to_owned())
                    .unwrap_or_else(|| mac.name().unwrap().text().to_owned())
            });
        let rule = match builtin.as_deref() {
            Some("cfg_select") => Rule::Select(
                source.world.clone(),
                self.origin(parent, path.syntax().text_range())
                    .unwrap_or(at)
                    .krate
                    .clone(),
            ),
            Some("std_panic" | "core_panic" | "unreachable") => {
                let era = if site.ctx.edition(&self.db) >= Edition::Edition2021 {
                    "2021"
                } else {
                    "2015"
                };
                let name = mac.name().ok_or("builtin has no name")?;
                definition = self
                    .global(
                        &definition,
                        &format!("{}::panic::{}_{era}", definition.krate, name.text()),
                    )?
                    .declaration;
                self.declarative(&definition)?
            }
            Some(name) => Rule::Builtin(name.to_owned()),
            None => self.declarative(&definition)?,
        };
        let expansion = transcribe(&self.db, &rule, &args, call.syntax(), generated)
            .map_err(|e| format!("`{path}!` at {:?}: {e}", at.range()))?;
        let root = expansion.root.clone();
        if matches!(rule, Rule::Builtin(_))
            && let Some(format) = root.descendants().find_map(ast::FormatArgsExpr::cast)
        {
            let mut imports = imports.filter(|i| i.has_locals);
            let input_range = format.template().and_then(|t| {
                let span = span_at(&expansion.map, t.syntax().text_range().start())?;
                (span.anchor.file_id.file_id().index() == INPUT)
                    .then(|| self.source_range(parent, span.range))
                    .flatten()
            });
            builtin::captures(&format, |name| {
                let Some(imports) = imports.as_deref_mut() else {
                    return Ok(());
                };
                if let Some(r) = input_range
                    && imports.query(
                        &self.definitions,
                        r,
                        name,
                        Namespace::Value,
                        self.graph.as_ref().map(|g| &g.scope),
                    )?
                {
                    return Ok(());
                }
                imports.reference(
                    &self.definitions,
                    at,
                    self.parents(parent),
                    name,
                    Namespace::Value,
                )
            })?;
        }
        self.views.push(View {
            graph_call,
            parent,
            depth,
            site: at.clone(),
            definition,
            input,
            rule,
            expansion,
        });
        Ok((self.views.len(), root))
    }

    pub(crate) fn exposes_declarations(
        &mut self,
        source: &Source,
        parent: usize,
        site: &Location,
        call: &ast::MacroCall,
    ) -> Result<bool> {
        let (view, root) = self.expand(source, parent, site, call, None)?;
        for n in root.children() {
            if let Some(call) = crate::symbol::statement_macro(n.clone()) {
                if self.exposes_declarations(
                    source,
                    view,
                    &site.at(call.syntax().clone()),
                    &call,
                )? {
                    return Ok(true);
                }
            } else if ast::LetStmt::can_cast(n.kind()) || ast::Item::can_cast(n.kind()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn declarative(&self, definition: &Location) -> Result<Rule> {
        let origin = Origin {
            file: DEFINITION,
            edition: definition.edition,
            parent: None,
        };
        let tt = |tree: ast::TokenTree| {
            syntax_bridge::syntax_node_to_token_tree(
                tree.syntax(),
                &origin,
                origin.span_for(tree.syntax().text_range()),
                DocCommentDesugarMode::Mbe,
            )
        };
        let edition = |ctx: SyntaxContext| ctx.edition(&self.db);
        let mac =
            match ast::Macro::cast(definition.node.clone()).ok_or("expected a macro definition")? {
                ast::Macro::MacroRules(m) => DeclarativeMacro::parse_macro_rules(
                    &tt(m.token_tree().ok_or("missing macro rules")?),
                    edition,
                ),
                ast::Macro::MacroDef(m) => DeclarativeMacro::parse_macro2(
                    m.args().map(tt).as_ref(),
                    &tt(m.body().ok_or("missing macro body")?),
                    edition,
                ),
            };
        if let Some(e) = mac.err() {
            return Err(e.to_string().into());
        }
        Ok(Rule::Declarative(mac))
    }
}

fn tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> {
    node.descendants_with_tokens()
        .filter_map(|t| t.into_token())
}
