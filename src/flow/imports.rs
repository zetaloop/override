use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, SyntaxElement, SyntaxNode, TextRange, ast,
    ast::{HasAttrs, HasName},
    syntax_editor::{Removable, SyntaxEditor},
};

use crate::{
    Result, resolve,
    source::Location,
    symbol::{self, Namespace},
};

pub(crate) struct Imports {
    moved: Location,
    pub(super) destination: Location,
    pub uses: Vec<String>,
    pub has_locals: bool,
    pub caller: Option<TextRange>,
    caller_leaves: HashSet<TextRange>,
    helper_leaves: HashSet<TextRange>,
    helper: ast::Fn,
}

pub(crate) struct Reference {
    pub import: Option<ast::UseTree>,
    pub expansion: Option<TextRange>,
}

impl Imports {
    pub fn new(
        source: &crate::Source,
        moved: &Location,
        signature: &ast::Fn,
        macros: &mut crate::expand::Macros,
    ) -> Result<Self> {
        let owner = moved
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .ok_or("extraction requires an enclosing function")?;
        let destination = moved.at(owner.syntax().clone());
        let has_locals = owner
            .syntax()
            .descendants()
            .filter(|n| {
                ast::Item::can_cast(n.kind())
                    && n.parent()
                        .is_some_and(|p| ast::StmtList::can_cast(p.kind()))
            })
            .any(|n| !moved.contains(&destination.at(n)));
        let has_macro_scope = if has_locals
            || owner
                .syntax()
                .descendants()
                .any(|n| ast::MacroCall::can_cast(n.kind()))
        {
            macros.load_scope(source, &destination)?
        } else {
            false
        };
        let has_locals = has_locals || has_macro_scope;
        Ok(Self {
            moved: moved.clone(),
            destination,
            uses: Vec::new(),
            has_locals,
            caller: None,
            caller_leaves: HashSet::new(),
            helper_leaves: HashSet::new(),
            helper: signature.clone(),
        })
    }

    pub fn query(
        &mut self,
        scope: &crate::expand::Scope,
        at: TextRange,
        name: &str,
        ns: Namespace,
    ) -> Result<()> {
        let (head, ns) = name
            .split_once("::")
            .map_or((name, ns), |(p, _)| (p, Namespace::Type));
        if let Some((found, visible)) = scope.reference(at, head, ns) {
            self.resolved(scope, head, ns, found, visible)?;
        }
        Ok(())
    }
    pub(crate) fn resolved(
        &mut self,
        scope: &crate::expand::Scope,
        name: &str,
        ns: Namespace,
        found: Reference,
        visible: bool,
    ) -> Result<()> {
        if let Some(call) = found.expansion {
            self.check_declaration(name, call)?;
            if found.import.is_none()
                && self.caller.is_none()
                && self.destination.range().contains_range(call)
                && !self.moved.range().contains_range(call)
                && !self.parameter(name, ns)
            {
                return Err(format!(
                    "`{name}` uses a local declaration at {call:?}, outside the extracted code"
                )
                .into());
            }
        }
        if let Some(tree) = found.import {
            let pos = found
                .expansion
                .unwrap_or_else(|| tree.syntax().text_range());
            if self.moved.range().contains_range(pos) {
                self.record_leaf(pos);
            } else if self.caller.is_none()
                && !visible
                && self.destination.range().contains_range(pos)
                && self.import(&tree, name)
            {
                self.use_path(scope, pos, &tree)?;
            }
        }
        Ok(())
    }
    pub(super) fn loses_import(&self, range: TextRange) -> bool {
        self.destination.range().contains_range(range)
            && self.moved.range().contains_range(range) == self.caller.is_some()
    }
    pub fn method(
        &mut self,
        scope: &crate::expand::Scope,
        call: &ast::MethodCallExpr,
        name: &str,
        reference: Reference,
    ) -> Result<()> {
        let Some(tree) = reference.import else {
            return Ok(());
        };
        let pos = reference
            .expansion
            .unwrap_or_else(|| tree.syntax().text_range());
        if reference.expansion.is_some() {
            self.check_declaration(&call.to_string(), pos)?;
        }
        if self.moved.range().contains_range(pos) {
            self.record_leaf(pos);
        } else if self.caller.is_none() && self.import(&tree, name) {
            self.use_path(scope, pos, &tree)?;
        }
        Ok(())
    }

    pub fn visit(
        &mut self,
        at: &Location,
        range: TextRange,
        scope: &crate::expand::Scope,
    ) -> Result<()> {
        if let Some(tree) = ast::UseTree::cast(at.node.clone()) {
            if tree.use_tree_list().is_none() && !self.direct_leaf(&tree) {
                self.use_path(scope, range, &tree)?;
            }
        } else if let Some(p) = ast::Path::cast(at.node.clone())
            && p.qualifier().is_none()
            && let Some(ns) = symbol::path_namespace(&p)
            && ns != Namespace::Macro
            && !p
                .syntax()
                .ancestors()
                .any(|n| ast::UseTree::can_cast(n.kind()))
        {
            self.query(scope, range, &resolve::path_name(&p), ns)?;
        } else if let Some(p) = ast::IdentPat::cast(at.node.clone())
            && let Some(n) = p.name()
            && p.ref_token().is_none()
            && p.mut_token().is_none()
            && p.pat().is_none()
        {
            self.query(scope, range, n.text(), Namespace::Value)?;
        }
        Ok(())
    }
    fn parameter(&self, name: &str, ns: Namespace) -> bool {
        let f = &self.helper;
        let ident = resolve::ident(name);
        if let Some(list) = f.syntax().children().find_map(ast::GenericParamList::cast)
            && list.generic_params().any(|p| {
                matches!(
                    (&p, ns),
                    (ast::GenericParam::TypeParam(_), Namespace::Type)
                        | (ast::GenericParam::ConstParam(_), Namespace::Value)
                ) && p
                    .syntax()
                    .children()
                    .find_map(ast::Name::cast)
                    .is_some_and(|n| resolve::ident(n.text()) == ident)
            })
        {
            return true;
        }
        ns == Namespace::Value
            && f.param_list().is_some_and(|l| {
                ident == "self" && l.self_param().is_some()
                    || l.params()
                        .filter_map(|p| p.pat())
                        .flat_map(|p| {
                            p.syntax()
                                .descendants()
                                .filter_map(ast::IdentPat::cast)
                                .collect::<Vec<_>>()
                        })
                        .any(|p| p.name().is_some_and(|n| resolve::ident(n.text()) == ident))
            })
    }
    pub(super) fn parameter_value(
        &self,
        scope: &crate::expand::Scope,
        at: &Location,
        e: &ast::Expr,
    ) -> Option<ast::Type> {
        let ast::Expr::PathExpr(p) = e else {
            return None;
        };
        let name = p.path()?.as_single_name_ref()?;
        let original = scope.local_declaration(at.at(p.syntax().clone()).range(), name.text())?;
        if self.moved.range().contains_range(original) {
            return None;
        }
        self.helper.param_list()?.params().find_map(|p| {
            let ast::Pat::IdentPat(binding) = p.pat()? else {
                return None;
            };
            (resolve::ident(binding.name()?.text()) == resolve::ident(name.text()))
                .then(|| p.ty())
                .flatten()
        })
    }
    fn direct_leaf(&self, tree: &ast::UseTree) -> bool {
        tree.syntax()
            .ancestors()
            .find_map(ast::Use::cast)
            .is_some_and(|u| {
                self.moved
                    .region
                    .iter()
                    .flatten()
                    .any(|e| e.as_node() == Some(u.syntax()))
            })
    }

    fn use_path(
        &mut self,
        scope: &crate::expand::Scope,
        at: TextRange,
        tree: &ast::UseTree,
    ) -> Result<()> {
        let path = resolve::import_path(tree);
        for ns in [Namespace::Type, Namespace::Value, Namespace::Macro] {
            self.query(scope, at, &path, ns)?;
        }
        Ok(())
    }
    pub(crate) fn macro_declaration(&self, name: &str, decl: &Location) -> Result<()> {
        if !self.destination.contains(decl) {
            return Ok(());
        }
        let range = decl.range();
        self.check_declaration(name, range)?;
        if self.caller.is_none()
            && self.destination.range().contains_range(range)
            && !self.moved.range().contains_range(range)
        {
            return Err(format!(
                "`{name}` uses the local macro at {range:?}, outside the extracted code"
            )
            .into());
        }
        Ok(())
    }
    fn check_declaration(&self, name: &str, declaration: TextRange) -> Result<()> {
        if let Some(at) = self.caller
            && self.moved.range().contains_range(declaration)
        {
            return Err(format!(
                "retained `{name}` at {at:?} refers to the selected declaration at {declaration:?}"
            )
            .into());
        }
        Ok(())
    }

    fn record_leaf(&mut self, position: TextRange) {
        if self.caller.is_some() {
            &mut self.caller_leaves
        } else {
            &mut self.helper_leaves
        }
        .insert(position);
    }

    pub fn partition(
        &mut self,
        region: &[SyntaxElement],
        edits: &mut Vec<(TextRange, String)>,
        scope: Option<&crate::expand::Scope>,
    ) -> Result<Vec<ast::Use>> {
        let mut retained = Vec::new();
        let items = || {
            region
                .iter()
                .filter_map(|e| ast::Use::cast(e.as_node()?.clone()))
        };
        let paths = items()
            .flat_map(|u| leaves(u.syntax()))
            .map(|t| (self.moved.at(t.syntax().clone()), t))
            .collect::<Vec<_>>();
        for caller in [true, false] {
            let mut visited = HashSet::new();
            while let Some((site, leaf)) = paths.iter().find(|(site, _)| {
                let p = site.range();
                (self.caller_leaves.contains(&p) == caller
                    || !caller && self.helper_leaves.contains(&p))
                    && visited.insert(p)
            }) {
                self.caller = caller.then(|| site.range());
                if let Some(scope) = scope {
                    self.use_path(scope, site.range(), leaf)?;
                }
            }
        }
        for item in items() {
            let leaves = leaves(item.syntax())
                .map(|t| self.moved.at(t.syntax().clone()).range())
                .collect::<Vec<_>>();
            if !leaves.iter().any(|p| self.caller_leaves.contains(p)) {
                continue;
            }
            if let Some(left) =
                select_leaves(&item, leaves.iter().map(|p| self.caller_leaves.contains(p)))?
            {
                retained.push(left)
            }
            let right = select_leaves(
                &item,
                leaves
                    .iter()
                    .map(|p| !self.caller_leaves.contains(p) || self.helper_leaves.contains(p)),
            )?;
            if right.as_ref() != Some(&item) {
                edits.push((
                    item.syntax().text_range(),
                    right.map_or_else(String::new, |u| u.to_string()),
                ));
            }
        }
        Ok(retained)
    }

    fn import(&mut self, tree: &ast::UseTree, name: &str) -> bool {
        let mut path = symbol::import_target(tree);
        if tree.star_token().is_some() {
            let prefix = if ra_ap_syntax::utils::is_raw_identifier(name, self.destination.edition) {
                "r#"
            } else {
                ""
            };
            path = format!("{path}::{prefix}{name}");
        } else if let Some(rename) = tree.rename() {
            path = format!(
                "{path} as {}",
                rename.name().map_or_else(|| "_".into(), |n| n.to_string())
            );
        }
        let item = tree
            .syntax()
            .ancestors()
            .find_map(ast::Use::cast)
            .expect("import tree belongs to a use declaration");
        let attrs: String = item.attrs().map(|a| format!("{a}\n")).collect();
        let decl = format!("{attrs}use {path};");
        if self.uses.contains(&decl) {
            return false;
        }
        self.uses.push(decl);
        true
    }
}

fn leaves(node: &SyntaxNode) -> impl Iterator<Item = ast::UseTree> + use<> {
    node.descendants()
        .filter_map(ast::UseTree::cast)
        .filter(|tree| tree.use_tree_list().is_none())
}

fn select_leaves(item: &ast::Use, keep: impl Iterator<Item = bool>) -> Result<Option<ast::Use>> {
    let keep: Vec<_> = keep.collect();
    if !keep.contains(&true) {
        return Ok(None);
    }
    let mut item = item.clone();
    for (i, _) in keep.iter().enumerate().rev().filter(|(_, k)| !**k) {
        let (ed, root) = SyntaxEditor::with_ast_node(&item);
        let leaf = leaves(root.syntax())
            .nth(i)
            .ok_or("missing import member")?;
        let branch = super::super::edit::import_branch(&leaf)?;
        ast::UseTree::cast(branch)
            .ok_or("missing import branch")?
            .remove(&ed);
        item = ast::Use::cast(ed.finish().new_root().clone()).unwrap();
    }
    Ok(Some(item))
}
