use std::{collections::HashSet, rc::Rc};

use hir_expand::MacroCallId;
use ra_ap_syntax::{AstNode, SyntaxNode, SyntaxToken, TextRange, TextSize, ast, ast::HasName};

use crate::{Result, Source, resolve, source::Location, symbol::Namespace};

#[cfg(feature = "build")]
pub(crate) mod cargo;
mod project;
mod scope;
pub(crate) use scope::{CallGraph, Scope};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Position {
    file: Rc<base_db::VfsPath>,
    range: TextRange,
}

struct View {
    id: MacroCallId,
    parent: usize,
    site: Location,
    definition: Location,
    definition_at: Position,
    input: ast::TokenTree,
    root: SyntaxNode,
    spans: Vec<(TextSize, Option<Position>)>,
    arm: Option<u32>,
    observes_input: bool,
}

impl View {
    fn position(&self, offset: TextSize) -> Option<&Position> {
        self.spans
            .get(self.spans.partition_point(|(end, _)| *end <= offset))?
            .1
            .as_ref()
    }
    fn range(&self, r: TextRange) -> Option<Position> {
        if r.is_empty() {
            return None;
        }
        let i = self.spans.partition_point(|(end, _)| *end <= r.start());
        let last = self.spans.partition_point(|(end, _)| *end < r.end());
        let mut parts = self.spans.get(i..=last)?.iter().map(|(_, s)| s.as_ref());
        let mut p = parts.next()??.clone();
        for q in parts {
            let q = q?;
            if p.file != q.file {
                return None;
            }
            p.range = p.range.cover(q.range);
        }
        Some(p)
    }
}
pub(crate) struct Invocation {
    pub site: Location,
    pub views: std::ops::Range<usize>,
}

#[derive(Default)]
pub(crate) struct Macros {
    pub calls: Vec<Invocation>,
    graph: Option<scope::CallGraph>,
    source: Option<Source>,
    file: Option<Rc<base_db::VfsPath>>,
    views: Vec<View>,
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
        self.graph = None;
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

    fn ancestry(&self, view: usize) -> impl Iterator<Item = &View> + Clone {
        std::iter::successors(view.checked_sub(1), |&i| {
            self.views[i].parent.checked_sub(1)
        })
        .map(|i| &self.views[i])
    }
    pub fn parents(&self, view: usize) -> impl Iterator<Item = &Location> + Clone {
        self.ancestry(view).map(|v| &v.site)
    }
    pub fn source_range(&self, view: usize, range: TextRange) -> Option<TextRange> {
        if view == 0 {
            return Some(range);
        }
        let pos = self.views[view - 1].range(range)?;
        let root = self.ancestry(view).last()?;
        (Some(pos.file.as_ref()) == self.file.as_deref()
            && root.input.syntax().text_range().contains_range(pos.range))
        .then_some(pos.range)
    }
    fn origin(&self, view: usize, range: TextRange) -> Option<&Location> {
        let pos = self
            .views
            .get(view.checked_sub(1)?)?
            .position(range.start())?;
        self.ancestry(view)
            .find(|v| {
                v.definition_at.file == pos.file && v.definition_at.range.contains_range(pos.range)
            })
            .map(|v| &v.definition)
            .or_else(|| self.parents(view).last())
    }
    pub fn exit_origin(&self, view: usize, node: &SyntaxNode) -> String {
        let keyword = node
            .children_with_tokens()
            .filter_map(|e| e.into_token())
            .find(|t| {
                matches!(
                    t.kind(),
                    ra_ap_syntax::T![return] | ra_ap_syntax::T![break] | ra_ap_syntax::T![continue]
                )
            });
        let name = keyword.as_ref().map_or("exit", |t| t.text());
        let range = keyword
            .as_ref()
            .map_or_else(|| node.text_range(), SyntaxToken::text_range);
        if let Some(r) = self.source_range(view, range) {
            return format!("`{name}` at {r:?}");
        }
        let v = &self.views[view - 1];
        let pos = v.range(range);
        let decl = self.origin(view, range).unwrap_or(&v.definition);
        let def = ast::Macro::cast(decl.node.clone())
            .and_then(|m| m.name())
            .map(|n| n.to_string())
            .unwrap_or_default();
        format!(
            "`{name}` in `{def}!` at {:?}",
            pos.map_or(decl.range(), |p| p.range)
        )
    }
    pub fn bound<'s>(
        &self,
        source: &'s Source,
        view: usize,
        site: &Location,
        range: TextRange,
    ) -> Option<&'s resolve::method::Target> {
        if let Some(r) = self.source_range(view, range) {
            return source.bound(self.parents(view).last().unwrap_or(site), r);
        }
        let v = self.views.get(view.checked_sub(1)?)?;
        source.bound(self.origin(view, range)?, v.range(range)?.range)
    }
    pub fn expand(
        &mut self,
        source: &Source,
        parent: usize,
        at: &Location,
        call: &ast::MacroCall,
        imports: Option<&mut crate::flow::Imports>,
    ) -> Result<(usize, SyntaxNode)> {
        let outer = self.parents(parent).last().unwrap_or(at).clone();
        self.load_scope(source, &outer)?;
        let graph = self
            .graph
            .as_ref()
            .ok_or("macro call has no semantic scope")?;
        let path = call.path().ok_or("macro has no path")?;
        let origin = self
            .origin(parent, path.syntax().text_range())
            .unwrap_or(at);
        let parent_id = parent.checked_sub(1).map(|i| self.views[i].id);
        let mut v = graph.expand_call(parent_id, at, call, origin, &outer)?;
        v.parent = parent;
        if let Some(imports) = imports.filter(|i| i.has_locals) {
            if !resolve::path_name(&path).starts_with("$crate::") {
                let range = self
                    .source_range(parent, path.syntax().text_range())
                    .unwrap_or_else(|| outer.range());
                imports.query(
                    graph.scope(),
                    range,
                    &resolve::path_name(&path),
                    Namespace::Macro,
                )?;
                imports.macro_declaration(&path.to_string(), &v.definition)?;
            }
            graph.format_imports(&v, &outer, imports)?;
        }
        if self.source.is_none() {
            self.source = Some(source.clone());
            self.file = Some(graph.caller_path());
        }
        let root = v.root.clone();
        self.views.push(v);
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
}

fn tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> {
    node.descendants_with_tokens()
        .filter_map(|t| t.into_token())
}
