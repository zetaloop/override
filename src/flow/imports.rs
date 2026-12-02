use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, SyntaxElement, SyntaxNode, TextRange, ast,
    ast::{HasAttrs, HasName},
    syntax_editor::{Removable, SyntaxEditor},
};

use crate::{
    Result, resolve,
    source::Location,
    symbol::{self, Binding, Namespace},
};

pub(crate) struct Imports {
    moved: Location,
    pub(super) destination: Location,
    pub uses: Vec<String>,
    pub has_locals: bool,
    pub caller: Option<TextRange>,
    caller_leaves: HashSet<TextRange>,
    helper_leaves: HashSet<TextRange>,
    helper: Location,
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
            helper: Location::root(signature.syntax().clone(), moved.edition),
        })
    }

    fn lost(&self, item: &Location) -> bool {
        self.destination.contains(item) && !self.moved.contains(item)
    }

    pub fn query(
        &mut self,
        definitions: &[Location],
        at: TextRange,
        name: &str,
        namespace: Namespace,
        scope: Option<&crate::expand::Scope>,
    ) -> Result<bool> {
        let Some(found) = scope.and_then(|s| s.reference(at, name, namespace)) else {
            return Ok(false);
        };
        if let Some(call) = found.expansion {
            self.check_declaration(name, call)?;
            if found.import.is_none()
                && self.caller.is_none()
                && self.destination.range().contains_range(call)
                && !self.moved.range().contains_range(call)
                && !self.parameter(name, namespace)
            {
                return Err(format!("`{name}` refers to a declaration generated at {call:?}, outside the extracted code").into());
            }
        }
        if let Some(tree) = found.import {
            let pos = found
                .expansion
                .unwrap_or_else(|| tree.syntax().text_range());
            if self.moved.range().contains_range(pos) {
                self.record_leaf(pos);
            } else if self.caller.is_none() {
                let lookup = |path: &str| {
                    symbol::lookup(
                        definitions,
                        &self.destination,
                        path,
                        Some(namespace),
                        &mut HashSet::new(),
                    )
                };
                let mut target = resolve::import_path(&tree);
                if tree.star_token().is_some() {
                    target = format!("{target}::{name}");
                }
                if !matches!((lookup(name).as_slice(),lookup(&target).as_slice()),([a],[b]) if a.same_target(b))
                {
                    self.import(&tree, name);
                }
            }
        }
        Ok(true)
    }

    pub fn reference<'a>(
        &mut self,
        definitions: &[Location],
        at: &'a Location,
        parents: impl Iterator<Item = &'a Location>,
        name: &str,
        namespace: Namespace,
    ) -> Result<()> {
        let (bindings, _) = symbol::scoped(definitions, at, parents, name, namespace);
        if let [b] = bindings.as_slice() {
            self.binding(name, namespace, b, |dest| matches!(
                symbol::lookup(definitions, dest, name, Some(namespace), &mut HashSet::new()).as_slice(),
                [other] if b.same_target(other)
            ))?;
        }
        Ok(())
    }

    pub fn method(
        &mut self,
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
        } else if self.caller.is_none() {
            self.import(&tree, name);
        }
        Ok(())
    }

    pub fn visit<'a>(
        &mut self,
        definitions: &[Location],
        at: &'a Location,
        parents: impl Iterator<Item = &'a Location> + Clone,
        explicit: Option<&resolve::method::Target>,
        origin: Option<ra_ap_syntax::TextRange>,
        scope: Option<&crate::expand::Scope>,
    ) -> Result<()> {
        if let Some(tree) = ast::UseTree::cast(at.node.clone()) {
            if tree.use_tree_list().is_none() && !self.direct_leaf(&tree) {
                self.use_path(definitions, at, &tree)?;
            }
        } else if let Some(call) = ast::MacroCall::cast(at.node.clone())
            && self.caller.is_some()
        {
            let path = call.path().ok_or("macro call has no path")?;
            let name = resolve::path_name(&path);
            if let Some(pos) = origin.and_then(|r| scope?.macro_declaration(r)) {
                self.check_declaration(&name, pos)?;
            }
            if path.as_single_name_ref().is_none()
                || match origin {
                    Some(r) => !self.query(definitions, r, &name, Namespace::Macro, scope)?,
                    None => true,
                }
            {
                self.reference(definitions, at, parents, &name, Namespace::Macro)?;
            }
        } else if let Some(path) = ast::Path::cast(at.node.clone())
            && let Some(namespace) = symbol::path_namespace(&path)
            && namespace != Namespace::Macro
            && !path
                .syntax()
                .ancestors()
                .any(|n| ast::UseTree::can_cast(n.kind()))
        {
            let name = resolve::path_name(&path);
            if path.as_single_name_ref().is_none()
                || match origin {
                    Some(r) => !self.query(definitions, r, &name, namespace, scope)?,
                    None => true,
                }
            {
                self.reference(definitions, at, parents, &name, namespace)?;
            }
        } else if let Some(pat) = ast::IdentPat::cast(at.node.clone())
            && pat.ref_token().is_none()
            && pat.mut_token().is_none()
            && pat.pat().is_none()
            && let Some(name) = pat.name()
        {
            let (bindings, _) = symbol::scoped(
                definitions,
                at,
                parents.clone(),
                name.text(),
                Namespace::Value,
            );
            if matches!(bindings.as_slice(),[b] if b.unresolved.is_none() && matches!(b.declaration.node.kind(),ra_ap_syntax::SyntaxKind::CONST|ra_ap_syntax::SyntaxKind::STRUCT|ra_ap_syntax::SyntaxKind::VARIANT))
            {
                self.reference(definitions, at, parents, name.text(), Namespace::Value)?;
            }
        } else if let Some(call) = ast::MethodCallExpr::cast(at.node.clone()) {
            let name = call.name_ref().ok_or("method call has no name")?;
            let imports: Vec<_> = origin
                .zip(scope)
                .into_iter()
                .flat_map(|(r, s)| s.imports(r, name.text()))
                .filter_map(|(r, t)| {
                    let site = self
                        .destination
                        .file_root()
                        .covering_element(r)
                        .ancestors()
                        .find_map(ast::MacroCall::cast)?;
                    Some((self.destination.at(site.syntax().clone()), t))
                })
                .collect();
            match resolve::method::with_imports(
                definitions,
                at,
                parents.clone(),
                &call,
                name.text(),
                explicit,
                &imports,
            )? {
                Some(method) => {
                    if let Some((b, name)) = method.trait_ {
                        if let Some((site, tree)) = imports.iter().find(|(_, tree)| {
                            b.imports.iter().any(|i| &i.leaf.node == tree.syntax())
                        }) {
                            self.check_declaration(&call.to_string(), site.range())?;
                            if self.caller.is_none()
                                && self.lost(site)
                                && symbol::in_scope_trait(definitions, &self.destination, &b, &name)
                                    .is_none()
                            {
                                self.import(tree, &name);
                            }
                        }
                        self.binding(&name, Namespace::Type, &b, |dest| {
                            symbol::in_scope_trait(definitions, dest, &b, &name).is_some()
                        })?;
                    }
                }
                None => {
                    for site in std::iter::once(at).chain(parents) {
                        if let Some(import) = symbol::method_import(
                            definitions,
                            site,
                            name.text(),
                            |leaf| {
                                if self.caller.is_some() {
                                    self.moved.contains(leaf)
                                } else {
                                    self.lost(leaf)
                                }
                            },
                            &self.destination,
                            &imports,
                        ) {
                            return Err(format!("cannot determine whether `{call}` uses `{import}`; supply its declarations or use Source::bind_method").into());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn binding(
        &mut self,
        path: &str,
        namespace: Namespace,
        binding: &Binding,
        same_at_destination: impl FnOnce(&Location) -> bool,
    ) -> Result<()> {
        for import in &binding.imports {
            if self.moved.contains(&import.leaf) {
                self.record_leaf(import.leaf.range());
            }
        }
        let decl = &binding.declaration;
        let local = binding.unresolved.is_none()
            && self.destination.contains(decl)
            && (ast::Item::can_cast(decl.node.kind()) || ast::Variant::can_cast(decl.node.kind()))
            && !ast::MacroRules::cast(decl.node.clone()).is_some_and(|r| {
                r.attrs()
                    .any(|a| a.simple_name().as_deref() == Some("macro_export"))
            })
            && decl
                .ancestors()
                .into_iter()
                .take_while(|n| n != &self.destination.node)
                .find(|n| {
                    n.parent()
                        .is_some_and(|p| ast::StmtList::can_cast(p.kind()))
                })
                .is_some_and(|n| ast::Item::can_cast(n.kind()) && !ast::Impl::can_cast(n.kind()));
        if self.caller.is_some() {
            if local {
                self.check_declaration(path, decl.range())?;
            }
            return Ok(());
        }
        if !local && !binding.imports.iter().any(|i| self.lost(&i.leaf)) {
            return Ok(());
        }
        if same_at_destination(&self.destination) || self.moved.contains(&binding.declaration) {
            return Ok(());
        }
        if !local {
            self.carry(binding)?;
            return Ok(());
        }
        if self.parameter(path, namespace) {
            return Ok(());
        }
        let name = binding
            .declaration
            .node
            .children()
            .find_map(ast::Name::cast);
        Err(format!("`{path}` uses the local declaration `{}` at {:?}, outside the extracted code and not visible from the helper",
            name.map(|n| n.to_string()).unwrap_or_else(||path.into()), binding.declaration.range()).into())
    }

    fn parameter(&self, path: &str, namespace: Namespace) -> bool {
        let (head, ns) = path
            .split_once("::")
            .map_or((path, namespace), |(head, _)| (head, Namespace::Type));
        symbol::locals(&self.helper, head, Some(ns)).is_some()
    }

    pub(super) fn parameter_value(&self, at: &Location, expr: &ast::Expr) -> Option<ast::Type> {
        let ast::Expr::PathExpr(p) = expr else {
            return None;
        };
        let name = p.path()?.as_single_name_ref()?;
        let ns = Some(Namespace::Value);
        let (original, _) = symbol::locals(&at.at(p.syntax().clone()), name.text(), ns)?;
        if self.moved.contains(&original) {
            return None;
        }
        let (parameter, _) = symbol::locals(&self.helper, name.text(), ns)?;
        ast::Param::cast(parameter.node.parent()?)?.ty()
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

    fn use_path(&mut self, defs: &[Location], site: &Location, tree: &ast::UseTree) -> Result<()> {
        let path = resolve::import_path(tree);
        for ns in [Namespace::Type, Namespace::Value, Namespace::Macro] {
            self.reference(defs, site, std::iter::empty(), &path, ns)?;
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
        definitions: &[Location],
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
                self.use_path(definitions, site, leaf)?;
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

    fn carry(&mut self, binding: &Binding) -> Result<()> {
        for import in &binding.imports {
            if !self.lost(&import.leaf) {
                continue;
            }
            let tree = ast::UseTree::cast(import.leaf.node.clone()).ok_or("expected an import")?;
            if tree.star_token().is_some() && binding.unresolved.is_some() {
                continue;
            }
            self.import(&tree, &import.name);
        }
        Ok(())
    }

    fn import(&mut self, tree: &ast::UseTree, name: &str) {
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
        if !self.uses.contains(&decl) {
            self.uses.push(decl)
        }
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
