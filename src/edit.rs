use std::path::Path;

use ra_ap_syntax::{
    AstNode, SyntaxElement, SyntaxKind, SyntaxNode, T, TextRange,
    ast::{
        self, HasGenericArgs, HasGenericParams, HasName, HasTypeBounds, HasVisibility,
        edit::AstNodeEdit, make,
    },
    match_ast,
    syntax_editor::{Position, Removable, SyntaxEditor},
};

use crate::{
    Boundary, Result, Selected, flow, fragment, region, region::Edge, resolve, select::arguments,
    source::Location,
};

impl Selected<'_> {
    pub fn at(mut self, boundary: Boundary) -> Self {
        self.position = Some(boundary);
        self
    }

    fn insertion(&mut self) -> Result<Option<(Location, Edge)>> {
        self.position
            .take()
            .map(|boundary| boundary.target(self.source, &self.location))
            .transpose()
    }

    pub fn rename(self, name: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            if let Some(tree) = ast::UseTree::cast(node.clone()) {
                let parsed = fragment::file(&format!("use item as {name};"), edition)?;
                let rename = fragment::one::<ast::Rename>(&parsed)?;
                if let Some(old) = tree.rename() {
                    editor.replace(
                        old.syntax().last_token().unwrap(),
                        rename.syntax().last_token().unwrap(),
                    );
                } else {
                    editor.insert_all(
                        Position::last_child_of(node),
                        vec![whitespace(" "), rename.syntax().clone().into()],
                    );
                }
                return Ok(());
            }
            if let Some(old) = ast::LifetimeParam::cast(node.clone()).and_then(|p| p.lifetime()) {
                let signature = fragment::signature(&format!("fn f<{name}>()"), edition)?;
                let new = fragment::one::<ast::Lifetime>(signature.syntax())?;
                editor.replace(old.syntax(), new.syntax());
                return Ok(());
            }
            let new = fragment::name(name, edition)?;
            if ast::RecordPatField::can_cast(node.kind())
                || ast::RecordExprField::can_cast(node.kind())
            {
                if let Some(old) = node.children().find_map(ast::NameRef::cast) {
                    editor.replace(old.syntax(), make::name_ref(new.text()).syntax());
                } else if let Some(value) = node
                    .children()
                    .find(|n| ast::Expr::can_cast(n.kind()) || ast::Pat::can_cast(n.kind()))
                {
                    write_field(editor, &value, new.text(), value.clone());
                }
                return Ok(());
            }
            if let Some(binding) = ast::IdentPat::cast(node.clone()).or_else(|| {
                ast::IdentPat::cast(ast::Param::cast(node.clone())?.pat()?.syntax().clone())
            }) {
                let (edit, pat) = SyntaxEditor::with_ast_node(&binding);
                edit.replace(
                    pat.name().ok_or("missing binding name")?.syntax(),
                    new.syntax(),
                );
                replace_pattern(
                    editor,
                    binding.syntax(),
                    ast::Pat::cast(edit.finish().new_root().clone()).unwrap(),
                );
            } else {
                let old = node
                    .children()
                    .find_map(ast::Name::cast)
                    .ok_or("selected object has no declaration name")?;
                editor.replace(old.syntax(), new.syntax());
            }
            Ok(())
        })
    }

    pub fn set_binding(self, binding: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let old = ast::Pat::cast(node.clone())
                .or_else(|| node.children().find_map(ast::Pat::cast))
                .ok_or("selected object has no pattern")?;
            replace_pattern(editor, old.syntax(), fragment::pattern(binding, edition)?);
            Ok(())
        })
    }

    pub fn set_visibility(self, visibility: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let owner = ast::AnyHasVisibility::cast(node.clone())
                .ok_or("selected object has no visibility position")?;
            let function = fragment::signature(&format!("{visibility} fn f()"), edition)?;
            match (owner.visibility(), function.visibility()) {
                (Some(old), Some(new)) => editor.replace(old.syntax(), new.syntax()),
                (Some(old), None) => remove_node(editor, old.syntax()),
                (None, Some(new)) => editor.insert_all(
                    Position::before(header(node)?),
                    vec![new.syntax().clone().into(), whitespace(" ")],
                ),
                (None, None) => {}
            }
            Ok(())
        })
    }

    pub fn add_attribute(mut self, attribute: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let root = fragment::file(&format!("{attribute}\nstruct S;"), edition)?;
            let attribute = fragment::one::<ast::AnyAttr>(&root)?;
            let position = if let Some(position) = &position {
                let index = insertion(node, position)?;
                let contents = node.children_with_tokens().collect::<Vec<_>>();
                if contents[..index].iter().any(|element| {
                    !element.kind().is_trivia() && !ast::AnyAttr::can_cast(element.kind())
                }) {
                    return Err("attribute insertion must precede the declaration header".into());
                }
                contents.get(index).map_or_else(
                    || Position::last_child_of(node),
                    |element| Position::before(element.clone()),
                )
            } else {
                Position::before(header(node)?)
            };
            let indentation = ast::edit::IndentLevel::from_node(node);
            editor.insert_all(
                position,
                vec![
                    attribute.indent(indentation).syntax().clone().into(),
                    whitespace(&format!("\n{indentation}")),
                ],
            );
            Ok(())
        })
    }

    pub fn add_field(mut self, declaration: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let parse = |kind| -> Result<_> {
                let text = match kind {
                    SyntaxKind::RECORD_FIELD_LIST => format!("struct S {{ {declaration} }}"),
                    SyntaxKind::TUPLE_FIELD_LIST => format!("struct S({declaration});"),
                    SyntaxKind::RECORD_EXPR_FIELD_LIST => {
                        format!("fn f() {{ S {{ {declaration} }} }}")
                    }
                    SyntaxKind::RECORD_PAT_FIELD_LIST => {
                        format!("fn f(S {{ {declaration} }}: ()) {{}}")
                    }
                    _ => unreachable!(),
                };
                let parsed = fragment::file(&text, edition)?;
                let list = parsed
                    .descendants()
                    .find(|n| n.kind() == kind)
                    .ok_or("missing field list")?;
                let mut fields = list.children();
                let field = fields
                    .next()
                    .filter(|_| fields.next().is_none())
                    .ok_or("expected one field")?;
                Ok((list, field))
            };
            if let Some(list) = crate::select::field_list(node) {
                let field = if ast::Pat::can_cast(list.kind()) {
                    fragment::pattern(declaration, edition)?.syntax().clone()
                } else if ast::TupleType::can_cast(list.kind()) {
                    fragment::ty(declaration, edition)?.syntax().clone()
                } else if ast::TupleExpr::can_cast(list.kind()) {
                    fragment::expression(declaration, edition)?.syntax().clone()
                } else {
                    parse(list.kind())?.1
                };
                return append(editor, &list, field.into(), position.as_ref());
            }
            let owner =
                ast::VariantDef::cast(node.clone()).ok_or("selected object has no field list")?;
            if let Some(position) = &position {
                insertion(node, position)?;
            }
            let (fields, _) = parse(SyntaxKind::TUPLE_FIELD_LIST)
                .or_else(|_| parse(SyntaxKind::RECORD_FIELD_LIST))?;
            let record = ast::RecordFieldList::can_cast(fields.kind());
            let elements = record
                .then(|| whitespace(" "))
                .into_iter()
                .chain([fields.into()])
                .collect();
            if record
                && let Some(semi) =
                    ast::Struct::cast(node.clone()).and_then(|s| s.semicolon_token())
            {
                editor.replace_with_many(semi, elements);
            } else {
                let anchor = node
                    .children()
                    .find_map(ast::GenericParamList::cast)
                    .map(|l| l.syntax().clone())
                    .or_else(|| owner.name().map(|n| n.syntax().clone()))
                    .ok_or("declaration has no name")?;
                editor.insert_all(Position::after(anchor), elements);
            }
            Ok(())
        })
    }

    pub fn add_rest(mut self) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, _| {
            let list = ast::Pat::cast(node.clone())
                .and_then(|p| crate::select::field_list(p.syntax()))
                .ok_or("selected pattern has no members")?;
            if list.children().any(|n| {
                ast::RestPat::can_cast(n.kind())
                    || ast::IdentPat::cast(n)
                        .and_then(|p| p.pat())
                        .is_some_and(|p| matches!(p, ast::Pat::RestPat(_)))
            }) {
                return Ok(());
            }
            append(
                editor,
                &list,
                make::rest_pat().syntax().clone().into(),
                position.as_ref(),
            )
        })
    }

    pub fn add_variant(mut self, declaration: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let list = ast::Enum::cast(node.clone())
                .and_then(|node| node.variant_list())
                .ok_or("selected object is not an enum")?;
            let root = fragment::file(&format!("enum E {{ {declaration} }}"), edition)?;
            append(
                editor,
                list.syntax(),
                fragment::one::<ast::Variant>(&root)?
                    .syntax()
                    .clone()
                    .into(),
                position.as_ref(),
            )
        })
    }

    pub fn add_arm(mut self, declaration: &str) -> Result<()> {
        let mut position = self.insertion()?;
        let arm = fragment::arm(declaration, self.source.edition)?;
        if position.is_none()
            && (arm.guard().is_some()
                || !arm.pat().is_some_and(|pattern| {
                    crate::symbol::catch_all(self.source, &self.location, &pattern)
                }))
            && let Some(last) = ast::MatchExpr::cast(self.location.node.clone())
                .and_then(|expression| expression.match_arm_list())
                .and_then(|list| list.arms().last())
            && last.guard().is_none()
            && last
                .pat()
                .zip(last.expr())
                .is_some_and(|(pattern, expression)| {
                    crate::symbol::catch_all(
                        self.source,
                        &self.location.at(expression.syntax().clone()),
                        &pattern,
                    )
                })
        {
            position = Some((self.location.at(last.syntax().clone()), Edge::Before));
        }
        self.edit(|editor, node, _| {
            let list = ast::MatchExpr::cast(node.clone())
                .and_then(|expression| expression.match_arm_list())
                .ok_or("selected object is not a match")?;
            append(
                editor,
                list.syntax(),
                arm.syntax().clone().into(),
                position.as_ref(),
            )
        })
    }

    pub fn add_parameter(mut self, declaration: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let list = node
                .children()
                .find_map(ast::ParamList::cast)
                .ok_or("selected object has no parameter list")?;
            let parameters = if list.pipe_token().is_some() {
                fragment::expression(&format!("|{declaration}| ()"), edition)?
                    .syntax()
                    .clone()
            } else {
                fragment::signature(&format!("fn f({declaration})"), edition)?
                    .syntax()
                    .clone()
            };
            let mut parameters = fragment::one::<ast::ParamList>(&parameters)?
                .syntax()
                .children();
            let parameter = parameters
                .next()
                .filter(|_| parameters.next().is_none())
                .ok_or("expected one parameter")?;
            if ast::SelfParam::can_cast(parameter.kind()) && list.self_param().is_some() {
                return Err("function already has a receiver".into());
            }
            append(editor, list.syntax(), parameter.into(), position.as_ref())
        })
    }

    pub fn add_generic(mut self, declaration: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let owner = ast::AnyHasGenericParams::cast(node.clone())
                .ok_or("selected declaration cannot have generic parameters")?;
            let function = fragment::signature(&format!("fn f<{declaration}>()"), edition)?;
            let list = function
                .syntax()
                .children()
                .find_map(ast::GenericParamList::cast)
                .ok_or("missing generic parameters")?;
            let parameters = list.generic_params().collect::<Vec<_>>();
            let [parameter] = parameters.as_slice() else {
                return Err("expected one generic parameter".into());
            };
            if let Some(existing) = owner.generic_param_list() {
                append(
                    editor,
                    existing.syntax(),
                    parameter.syntax().clone().into(),
                    position.as_ref(),
                )
            } else {
                let anchor = if let Some(implementation) = ast::Impl::cast(node.clone()) {
                    Position::after(implementation.impl_token().ok_or("missing impl keyword")?)
                } else {
                    Position::after(
                        node.children()
                            .find_map(ast::Name::cast)
                            .ok_or("selected declaration has no name")?
                            .syntax(),
                    )
                };
                if let Some(position) = &position {
                    insertion(node, position)?;
                }
                editor.insert(anchor, list.syntax());
                Ok(())
            }
        })
    }

    pub fn add_bound(self, bound: &str) -> Result<()> {
        let signature = fragment::signature(&format!("fn f<T: {bound}>()"), self.source.edition)?;
        let bound = fragment::one::<ast::TypeBound>(signature.syntax())?;
        if let Some(old) = self
            .location
            .object()
            .and_then(|n| ast::AnyHasTypeBounds::cast(n.clone()))
            .and_then(|o| o.type_bound_list())
            && old.bounds().next().is_some()
        {
            let separator = if old.syntax().last_token().is_some_and(|t| t.kind() == T![+]) {
                " "
            } else {
                " + "
            };
            self.set_bounds(&format!("{old}{separator}{bound}"))
        } else {
            self.set_bounds(&bound.to_string())
        }
    }

    pub fn set_bounds(self, bounds: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let signature = fragment::signature(&format!("fn f<T: {bounds}>()"), edition)?;
            let list = fragment::one::<ast::TypeBoundList>(signature.syntax())?;
            let owner = ast::AnyHasTypeBounds::cast(node.clone())
                .ok_or("selected object has no bounds position")?;
            if let Some(old) = owner.type_bound_list() {
                editor.replace(old.syntax(), list.syntax());
            } else {
                let anchor = node
                    .children()
                    .filter(|node| {
                        matches!(
                            node.kind(),
                            SyntaxKind::NAME
                                | SyntaxKind::LIFETIME
                                | SyntaxKind::GENERIC_PARAM_LIST
                        ) || ast::Type::can_cast(node.kind())
                            && ast::WherePred::can_cast(owner.syntax().kind())
                    })
                    .last()
                    .ok_or("missing bound owner")?;
                editor.insert_all(
                    Position::after(anchor),
                    vec![
                        make::token(T![:]).into(),
                        whitespace(" "),
                        list.syntax().clone().into(),
                    ],
                );
            }
            Ok(())
        })
    }

    pub fn set_where_clause(self, clause: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let owner = ast::AnyHasGenericParams::cast(node.clone())
                .ok_or("selected object has no where clause position")?;
            let signature = fragment::signature(&format!("fn f() {clause}"), edition)?;
            match (owner.where_clause(), signature.where_clause()) {
                (Some(old), Some(new)) => editor.replace(old.syntax(), new.syntax()),
                (Some(old), None) => remove_node(editor, old.syntax()),
                (None, Some(new)) => {
                    let index = node
                        .children_with_tokens()
                        .position(|element| {
                            matches!(
                                element.kind(),
                                SyntaxKind::BLOCK_EXPR
                                    | SyntaxKind::RECORD_FIELD_LIST
                                    | SyntaxKind::VARIANT_LIST
                                    | SyntaxKind::ASSOC_ITEM_LIST
                            ) || element.kind() == T![;]
                                || element.kind() == T![=]
                        })
                        .ok_or("missing declaration body")?;
                    insert(
                        editor,
                        node,
                        index,
                        vec![fragment::indent(new.syntax(), &fragment::indentation(node)).into()],
                        (" ".to_owned(), " ".to_owned()),
                        false,
                    );
                }
                (None, None) => {}
            }
            Ok(())
        })
    }

    pub fn set_type(self, ty: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let new = fragment::ty(ty, edition)?;
            if let Some(old) = resolve::node_type(node) {
                editor.replace(old.syntax(), new.syntax());
            } else if let Some(pat) = match_ast! {match (resolve::binding_owner(node)) {
                ast::Param(p) => p.pat(), ast::LetStmt(l) => l.pat(), _ => None,
            }} {
                editor.insert_all(
                    Position::after(pat.syntax()),
                    vec![
                        make::token(T![:]).into(),
                        whitespace(" "),
                        new.syntax().clone().into(),
                    ],
                );
            } else {
                return Err("selected object has no type position".into());
            }
            Ok(())
        })
    }

    pub fn set_return_type(self, ty: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let signature = fragment::signature(&format!("fn f() -> {ty}"), edition)?;
            let new = signature.ret_type().ok_or("missing return type")?;
            if let Some(old) = node.children().find_map(ast::RetType::cast) {
                editor.replace(old.syntax(), new.syntax());
            } else {
                let params = node.children().find_map(ast::ParamList::cast).ok_or("selected object has no return type position")?;
                editor.insert_all(
                    Position::after(params.syntax()),
                    vec![whitespace(" "), new.syntax().clone().into()],
                );
            }
            if let Some(body) = ast::ClosureExpr::cast(node.clone()).and_then(|c|c.body())
                && !matches!(&body,ast::Expr::BlockExpr(b) if b.modifier().is_none() && b.label().is_none()) {
                let block = make::block_expr(std::iter::empty(),Some(body.clone()));
                editor.replace(body.syntax(),block.syntax());
            }
            Ok(())
        })
    }

    pub fn set_signature(self, signature: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let old = ast::Fn::cast(node.clone()).ok_or("selected object is not a function")?;
            let new = fragment::signature(signature, edition)?;
            let (replacement, function) = SyntaxEditor::with_ast_node(&new);
            let body = function.body().ok_or("signature has no body")?;
            if let Some(original) = old.body() {
                replacement.replace(body.syntax(), original.syntax());
            } else {
                replacement.replace(body.syntax(), make::token(T![;]));
            }
            replacement.insert_all(
                Position::first_child_of(function.syntax()),
                attributes(node).collect(),
            );
            editor.replace(node, replacement.finish().new_root());
            Ok(())
        })
    }

    pub fn set_value(self, value: &str) -> Result<()> {
        self.edit(|editor, node, edition| {
            let owner = resolve::binding_owner(node);
            let old = ast::Expr::cast(node.clone()).or_else(|| crate::select::value(&owner));
            let mut expression =
                if old
                    .as_ref()
                    .and_then(|e| e.syntax().parent())
                    .is_some_and(|p| {
                        !ast::ForExpr::can_cast(p.kind()) && crate::select::condition(&p) == old
                    })
                {
                    fragment::guard(value, edition)?
                        .condition()
                        .ok_or("guard has no condition")?
                } else {
                    fragment::expression(value, edition)?
                };
            if (ast::ConstParam::can_cast(owner.kind())
                || old
                    .as_ref()
                    .and_then(|e| e.syntax().parent())
                    .is_some_and(|p| {
                        ast::ConstArg::can_cast(p.kind())
                            && p.parent()
                                .is_some_and(|n| ast::ConstParam::can_cast(n.kind()))
                    }))
                && match &expression {
                    ast::Expr::Literal(_) => false,
                    ast::Expr::BlockExpr(b) => b.modifier().is_some(),
                    ast::Expr::PathExpr(p) => {
                        p.path().is_none_or(|p| p.as_single_name_ref().is_none())
                    }
                    ast::Expr::PrefixExpr(p) => {
                        p.op_kind() != Some(ast::UnaryOp::Neg)
                            || !matches!(p.expr(), Some(ast::Expr::Literal(_)))
                    }
                    _ => true,
                }
            {
                expression = make::block_expr(std::iter::empty(), Some(expression)).into();
            }
            if let Some(old) = old {
                replace_expression(editor, old.syntax(), expression);
                return Ok(());
            }
            let expr = fragment::indent(expression.syntax(), &fragment::indentation(&owner));
            let init = match owner.kind() {
                SyntaxKind::CONST | SyntaxKind::STATIC | SyntaxKind::LET_STMT => expr,
                SyntaxKind::VARIANT | SyntaxKind::CONST_PARAM => fragment::one::<ast::ConstArg>(
                    &fragment::file(&format!("enum E {{ V = {expr} }}"), edition)?,
                )?
                .syntax()
                .clone(),
                _ => return Err("selected object has no initializer".into()),
            };
            let pos = owner
                .last_token()
                .filter(|t| t.kind() == T![;])
                .map_or_else(|| Position::last_child_of(&owner), Position::before);
            editor.insert_all(
                pos,
                vec![
                    whitespace(" "),
                    make::token(T![=]).into(),
                    whitespace(" "),
                    init.into(),
                ],
            );
            Ok(())
        })
    }

    pub fn add_argument(mut self, value: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let list = arguments(node).ok_or("selected object is not a call")?;
            append(
                editor,
                list.syntax(),
                fragment::expression(value, edition)?
                    .syntax()
                    .clone()
                    .into(),
                position.as_ref(),
            )
        })
    }

    pub fn set_condition(mut self, condition: &str) -> Result<()> {
        if let Some(expr) = self.location.object().and_then(crate::select::condition) {
            self.location = self.location.at(expr.syntax().clone());
            return self.set_value(condition);
        }
        self.edit(|editor, node, edition| {
            let pattern = ast::MatchArm::cast(node.clone())
                .and_then(|a| a.pat())
                .ok_or("selected object has no condition")?;
            let guard = fragment::guard(condition, edition)?;
            editor.insert_all(
                Position::after(pattern.syntax()),
                vec![whitespace(" "), guard.syntax().clone().into()],
            );
            Ok(())
        })
    }

    pub fn retain(mut self) -> Result<()> {
        let (scope, from) = Edge::Before.resolve(&self.location, None)?;
        let (_, to) = Edge::After.resolve(&self.location, None)?;
        let list = ast::StmtList::cast(scope.node.clone())
            .ok_or("retain requires a statement or a region of its block")?;
        let contents = block_contents(&list)?;
        let first = contents.partition_point(|e| e.text_range().end() <= from - scope.offset());
        let end = contents.partition_point(|e| e.text_range().start() < to - scope.offset());
        self.location.region = None;
        self.edit(|editor, _, _| {
            let before = after_inner_attrs(&contents[..first]);
            let after = &contents[end..];
            let spacing = usize::from(
                after
                    .first()
                    .is_some_and(|e| e.kind() == SyntaxKind::WHITESPACE),
            );
            for discarded in [before, &after[spacing..]] {
                if let (Some(a), Some(b)) = (discarded.first(), discarded.last()) {
                    editor.delete_all(a.clone()..=b.clone());
                }
            }
            Ok(())
        })
    }

    pub fn remove(mut self) -> Result<()> {
        if let Some(node) = self.location.object()
            && let Some(call) = node.parent().and_then(ast::MethodCallExpr::cast)
            && call.receiver().is_some_and(|r| r.syntax() == node)
        {
            let mut site = self.location.at(call.syntax().clone());
            site.declaration = self.location.receiver_of.clone();
            let dot = call.dot_token().ok_or("method call has no dot")?;
            let suffix = call
                .syntax()
                .children_with_tokens()
                .skip_while(|e| e.as_token() != Some(&dot))
                .skip(1)
                .map(|e| e.to_string())
                .collect::<String>();
            let text = resolve::method::associated_call(self.source, &site, &call, &suffix)?;
            let target = fragment::expression(&text, self.source.edition)?;
            return self.edit(|editor, _, _| {
                replace_expression(editor, call.syntax(), target);
                Ok(())
            });
        }
        let region = self.location.region.take();
        let mut source = self.source.clone();
        Selected {
            source: &mut source,
            ..self
        }
        .edit(|editor, node, _| {
            if let Some(range) = region {
                remove_range(
                    editor,
                    range.first().unwrap().clone(),
                    range.last().unwrap().clone(),
                );
            } else if let Some(tree) = ast::UseTree::cast(node.clone()) {
                let branch = import_branch(&tree)?;
                if let Some(tree) = ast::UseTree::cast(branch.clone()) {
                    tree.remove(editor);
                } else {
                    remove_node(editor, &branch);
                }
            } else if node.parent().is_none() {
                if let (Some(a), Some(b)) =
                    (node.first_child_or_token(), node.last_child_or_token())
                {
                    editor.delete_all(a..=b);
                }
            } else {
                let statement = node.parent().filter(|p| {
                    matches!(
                        p.kind(),
                        SyntaxKind::EXPR_STMT | SyntaxKind::MATCH_GUARD | SyntaxKind::CONST_ARG
                    )
                });
                remove_node(editor, statement.as_ref().unwrap_or(node));
            }
            Ok(())
        })?;
        source.reparse()?;
        *self.source = source;
        Ok(())
    }

    pub fn add_use(mut self, declaration: &str) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let parsed = fragment::file(declaration, edition)?;
            let import = fragment::one::<ast::Use>(&parsed)?;
            if parsed.children().count() != 1 {
                return Err("expected one use declaration".into());
            }
            insert_item(editor, node, import.syntax(), position.as_ref())
        })
    }

    pub fn mount_module(mut self, declaration: &str, path: impl AsRef<Path>) -> Result<()> {
        let position = self.insertion()?;
        self.edit(|editor, node, edition| {
            let path = path.as_ref().to_str().ok_or("module path is not UTF-8")?;
            let parsed = fragment::file(&format!("#[path = {path:?}]\n{declaration};"), edition)?;
            let module = fragment::one::<ast::Module>(&parsed)?;
            if parsed.children().count() != 1 {
                return Err("expected one module declaration".into());
            }
            insert_item(editor, node, module.syntax(), position.as_ref())
        })
    }

    pub fn redirect(self, target: &str) -> Result<()> {
        if self.location.symbol.is_some() {
            return crate::symbol::redirect(self, target);
        }
        if ast::UseTree::can_cast(self.location.node.kind()) {
            return self.redirect_imports(std::iter::once(target), false);
        }
        if ast::RecordExprField::can_cast(self.location.node.kind()) {
            fragment::path(target, self.source.edition)?;
            return self.set_value(target);
        }
        self.edit(|editor, node, edition| {
            let path = fragment::path(target, edition)?;
            if let Some(call) = ast::MethodCallExpr::cast(node.clone()) {
                if path.qualifier().is_some() {
                    return Err("use forward to redirect a method to a qualified function".into());
                }
                let name = call.name_ref().ok_or("method call has no name")?;
                let segment = path.segment();
                let target_name = segment
                    .as_ref()
                    .and_then(ast::PathSegment::name_ref)
                    .ok_or("target has no name")?;
                let mut replacement = vec![target_name.syntax().clone().into()];
                if let Some(arguments) = segment.and_then(|segment| segment.generic_arg_list()) {
                    if let Some(old) = call.generic_arg_list() {
                        editor.replace(old.syntax(), arguments.syntax());
                    } else {
                        replacement.push(arguments.syntax().clone().into());
                    }
                }
                editor.replace_with_many(name.syntax(), replacement);
            } else if let Some(call) = ast::CallExpr::cast(node.clone()) {
                let original = call.expr().ok_or("call has no target")?;
                let generics = match &original {
                    ast::Expr::PathExpr(path) => path
                        .path()
                        .and_then(|path| path.segment())
                        .and_then(|segment| segment.generic_arg_list()),
                    _ => None,
                };
                let replacement = if path
                    .segment()
                    .and_then(|segment| segment.generic_arg_list())
                    .is_none()
                    && let Some(generics) = generics
                {
                    fragment::expression(
                        &format!("{}{}", path.syntax(), generics.syntax()),
                        edition,
                    )?
                } else {
                    make::expr_path(path)
                };
                editor.replace(original.syntax(), replacement.syntax());
            } else if let Some(original) = ast::Path::cast(node.clone()) {
                let arguments = original
                    .segment()
                    .and_then(|segment| segment.generic_arg_list());
                let replacement = if path
                    .segment()
                    .and_then(|segment| segment.generic_arg_list())
                    .is_none()
                    && let Some(arguments) = arguments
                {
                    let mut suffix = arguments.to_string();
                    if !suffix.starts_with("::") {
                        suffix.insert_str(0, "::");
                    }
                    fragment::path(&format!("{target}{suffix}"), edition)?
                } else {
                    path
                };
                editor.replace(node, replacement.syntax());
            } else if ast::IdentPat::can_cast(node.kind()) {
                replace_pattern(editor, node, fragment::pattern(target, edition)?);
            } else if let Some(call) = ast::MacroCall::cast(node.clone()) {
                editor.replace(
                    call.path().ok_or("macro has no path")?.syntax(),
                    path.syntax(),
                );
            } else {
                return Err("selected object has no redirectable path".into());
            }
            Ok(())
        })
    }

    pub(crate) fn redirect_imports<'b>(
        self,
        targets: impl Iterator<Item = &'b str>,
        preserve_name: bool,
    ) -> Result<()> {
        self.edit(|editor, node, edition| {
            let tree = ast::UseTree::cast(node.clone()).ok_or("expected an import")?;
            let original = node
                .ancestors()
                .find_map(ast::Use::cast)
                .ok_or("import has no use declaration")?;
            let suffix = if let Some(list) = tree.use_tree_list() {
                format!("::{list}")
            } else if tree.star_token().is_some() {
                "::*".into()
            } else {
                String::new()
            };
            let original_path = resolve::import_path(&tree);
            let name = original_path.rsplit("::").next().unwrap_or(&original_path);
            let branch = import_branch(&tree)?;
            let indentation = ast::edit::IndentLevel::from_node(original.syntax());
            let mut replacements = Vec::new();
            for target in targets {
                let path = fragment::path(target, edition)?;
                let target_name = target.trim_end_matches("::self").rsplit("::").next();
                let alias = tree.rename().map(|r| format!(" {r}")).unwrap_or_else(|| {
                    if preserve_name && target_name != Some(name) {
                        format!(" as {name}")
                    } else {
                        String::new()
                    }
                });
                let root = fragment::file(&format!("use {path}{suffix}{alias};"), edition)?;
                let new = fragment::one::<ast::Use>(&root)?
                    .use_tree()
                    .ok_or("replacement import has no tree")?;
                let (e, u) = SyntaxEditor::with_ast_node(&original);
                e.replace(
                    u.use_tree().ok_or("import has no tree")?.syntax(),
                    new.syntax(),
                );
                if !replacements.is_empty() || ast::UseTree::can_cast(branch.kind()) {
                    replacements.push(whitespace(&format!("\n{indentation}")));
                }
                replacements.push(e.finish().new_root().clone().into());
            }
            if let Some(branch) = ast::UseTree::cast(branch.clone()) {
                branch.remove(editor);
                editor.insert_all(Position::after(original.syntax()), replacements);
            } else {
                editor.replace_with_many(branch, replacements);
            }
            Ok(())
        })
    }

    pub fn forward(self, helper: &str, context: &[&str]) -> Result<()> {
        self.edit(|editor, node, edition| {
            let helper = fragment::path(helper, edition)?;
            let mut inputs = context
                .iter()
                .map(|text| fragment::expression(text, edition))
                .collect::<Result<Vec<_>>>()?;
            let arguments = arguments(node).ok_or("forward requires a call")?;
            let generics = if let Some(method) = ast::MethodCallExpr::cast(node.clone()) {
                inputs.push(method.receiver().ok_or("method call has no receiver")?);
                method.generic_arg_list()
            } else {
                ast::CallExpr::cast(node.clone())
                    .and_then(|call| call.expr())
                    .and_then(|expression| match expression {
                        ast::Expr::PathExpr(path) => path.path(),
                        _ => None,
                    })
                    .and_then(|path| path.segment())
                    .and_then(|segment| segment.generic_arg_list())
            };
            inputs.extend(arguments.args());
            let helper = if let Some(generics) = generics
                && helper
                    .segment()
                    .is_none_or(|s| s.generic_arg_list().is_none())
            {
                fragment::expression(
                    &format!("{}{}", helper.syntax(), generics.syntax()),
                    edition,
                )?
            } else {
                make::expr_path(helper)
            };
            replace_expression(
                editor,
                node,
                make::expr_call(helper, make::arg_list(inputs)).into(),
            );
            Ok(())
        })
    }

    pub fn wrap(mut self, template: &str) -> Result<()> {
        if let Some(expr) = self
            .location
            .object()
            .and_then(|n| ast::ExprStmt::cast(n.clone())?.expr())
        {
            self.location = self.location.at(expr.syntax().clone());
        }
        let region = self.location.region.take().or_else(|| {
            ast::LetStmt::can_cast(self.location.node.kind())
                .then(|| vec![self.location.node.clone().into()])
        });
        let location = &self.location;
        let edition = self.source.edition;
        let template = fragment::expression(template, edition)?;
        let (wrapper, template) = SyntaxEditor::with_ast_node(&template);
        let hole = fragment::one::<ast::UnderscoreExpr>(template.syntax())
            .map_err(|_| "wrapper requires one expression placeholder `_`")?;
        let block = region
            .is_none()
            .then(|| {
                ast::Fn::cast(location.node.clone())
                    .and_then(|f| f.body())
                    .or_else(|| {
                        ast::BlockExpr::cast(location.node.clone())
                            .filter(|b| b.modifier().is_none())
                    })
            })
            .flatten();
        let original = if let Some(region) = &region {
            fragment::block(region, edition)?
        } else if let Some(block) = &block {
            ast::Expr::BlockExpr(block.reset_indent())
        } else {
            ast::Expr::cast(location.node.clone())
                .ok_or("wrap requires an expression, function body or region")?
        };
        if hole.syntax() == template.syntax() {
            return self.edit(|_, _, _| Ok(()));
        }
        let original = if attributes(original.syntax()).next().is_some() && region.is_none() {
            let (editor, original) = SyntaxEditor::with_ast_node(&original);
            for attr in attributes(original.syntax()) {
                editor.delete(attr);
            }
            ast::Expr::cast(editor.finish().new_root().clone()).unwrap()
        } else {
            original
        };
        replace_expression(&wrapper, hole.syntax(), original);
        let wrapped = ast::Expr::cast(wrapper.finish().new_root().clone())
            .ok_or("wrapper is not an expression")?;
        self.edit(|editor, node, _| {
            if let Some(region) = region {
                let first = region
                    .iter()
                    .find(|element| element.kind() != SyntaxKind::WHITESPACE)
                    .ok_or("selected region is empty")?;
                let last = region
                    .iter()
                    .rfind(|element| element.kind() != SyntaxKind::WHITESPACE)
                    .ok_or("selected region is empty")?;
                let replacement = if region::expression(&region) || region::tail(&region) {
                    wrapped.syntax().clone()
                } else {
                    make::expr_stmt(wrapped).syntax().clone()
                };
                let indentation = first
                    .as_node()
                    .map(fragment::indentation)
                    .unwrap_or_else(|| fragment::indentation(node));
                editor.replace_all(
                    first.clone()..=last.clone(),
                    vec![fragment::indent(&replacement, &indentation).into()],
                );
            } else if let Some(body) = block {
                let replacement = make::block_expr(
                    std::iter::empty(),
                    Some(wrapped.indent(ast::edit::IndentLevel(1))),
                )
                .indent(body.indent_level());
                replace_expression(editor, body.syntax(), replacement.into());
            } else {
                replace_expression(editor, node, wrapped);
            }
            Ok(())
        })
    }

    pub(crate) fn extraction_region(&self) -> Result<Vec<SyntaxElement>> {
        let function = self
            .location
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .ok_or("extraction requires an enclosing function")?;
        let node = &self.location.node;
        let target = ast::MatchArm::cast(node.clone())
            .and_then(|arm| arm.expr())
            .map_or_else(|| node.clone(), |expression| expression.syntax().clone());
        let node = &target;
        let function_body = function
            .body()
            .and_then(|body| body.stmt_list())
            .ok_or("function has no body")?;
        let region = if let Some(region) = &self.location.region {
            region.clone()
        } else if node == function.syntax() {
            block_contents(&function_body)?
        } else if let Some(block) = ast::BlockExpr::cast(node.clone())
            && block.modifier().is_none()
        {
            let list = block.stmt_list().ok_or("block has no statements")?;
            block_contents(&list)?
        } else {
            let statement = node
                .parent()
                .filter(|parent| ast::ExprStmt::can_cast(parent.kind()))
                .unwrap_or_else(|| node.clone());
            vec![statement.into()]
        };
        Ok(after_inner_attrs(&region).to_vec())
    }

    pub(crate) fn extract_one(
        mut self,
        generated: &ast::Fn,
        arguments: &[&str],
        region: &[SyntaxElement],
        analysis: &flow::Analysis,
        contract: &flow::Contract,
        writes: &[(TextRange, String)],
    ) -> Result<()> {
        let function = self
            .location
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .ok_or("extraction requires an enclosing function")?;
        let anchor = self.location.at(function.syntax().clone()).range().start();
        let library = contract
            .import
            .as_ref()
            .map(|name| -> Result<_> {
                let scope = self.location.at(flow::module_scope(function.syntax())?);
                let import = fragment::one::<ast::ExternCrate>(&fragment::file(
                    &format!("extern crate core as {name};"),
                    scope.edition,
                )?)?;
                Ok((scope.range().start(), scope.node.kind(), import))
            })
            .transpose()?;
        self.location.region = None;
        let location = self.location.clone();
        let mut source = self.source.clone();
        let (generated, declaration, local_call) = Selected {
            source: &mut source,
            location: self.location,
            flow: flow::Options::default(),
            position: self.position,
        }
        .edit(|editor, node, edition| {
            let target = ast::MatchArm::cast(node.clone())
                .and_then(|arm| arm.expr())
                .map_or_else(|| node.clone(), |expression| expression.syntax().clone());
            let node = &target;

            let name = generated.name().ok_or("extracted function has no name")?;
            let container = location
                .at(function.syntax().clone())
                .ancestors()
                .into_iter()
                .skip(1)
                .find(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::ASSOC_ITEM_LIST | SyntaxKind::ITEM_LIST | SyntaxKind::STMT_LIST
                    )
                });
            let block_local = container
                .as_ref()
                .is_some_and(|n| ast::StmtList::can_cast(n.kind()));
            let path = if block_local {
                name.to_string()
            } else if let Some(owner) = container
                .filter(|n| ast::AssocItemList::can_cast(n.kind()))
                .and_then(|n| n.parent())
            {
                let trait_ = if let Some(t) = ast::Trait::cast(owner.clone()) {
                    let prefix = if owner
                        .parent()
                        .is_some_and(|p| ast::StmtList::can_cast(p.kind()))
                    {
                        ""
                    } else {
                        "self::"
                    };
                    let args = t
                        .generic_param_list()
                        .map(|p| p.to_generic_args(editor.make()).to_string())
                        .unwrap_or_default();
                    Some(format!(
                        "{prefix}{}{args}",
                        t.name().ok_or("trait has no name")?
                    ))
                } else {
                    ast::Impl::cast(owner.clone())
                        .and_then(|i| i.trait_())
                        .map(|t| {
                            resolve::type_text(self.source, &location.at(owner), t.syntax(), &[])
                        })
                };
                trait_.map_or_else(
                    || format!("Self::{name}"),
                    |t| format!("<Self as {t}>::{name}"),
                )
            } else {
                format!("self::{name}")
            };
            let call = extraction_call(&location, &function, generated, &path, arguments)?;
            let dot = matches!(call, ast::Expr::MethodCallExpr(_));
            let call = if generated.async_token().is_some() {
                make::expr_await(call)
            } else {
                call
            };
            let tail = region::tail(region);
            let expression = tail || region::expression(region);
            let first = region
                .iter()
                .find(|element| element.kind() != SyntaxKind::WHITESPACE)
                .ok_or("selected region is empty")?;
            let last = region
                .iter()
                .rfind(|element| element.kind() != SyntaxKind::WHITESPACE)
                .ok_or("selected region is empty")?;
            let parent = first.parent().ok_or("region has no enclosing scope")?;
            let mut members = region.iter().filter(|e| !e.kind().is_trivia());
            let site = match (members.next().and_then(|e| e.as_node()), members.next()) {
                (Some(n), None) => ast::ExprStmt::cast(n.clone())
                    .and_then(|s| s.expr())
                    .map_or_else(|| n.clone(), |e| e.syntax().clone()),
                _ => parent.clone(),
            };
            let contexts = location.at(site).ancestors();
            let list = function.syntax().parent().ok_or("function has no scope")?;
            let inherited = |scope: &SyntaxNode, indent: &str| {
                contexts
                    .iter()
                    .take_while(|n| *n != scope)
                    .flat_map(|n| {
                        location.world.as_ref().map_or_else(
                            || crate::condition::Case::default().cfg_attributes(&location.krate, n),
                            |w| w.cfg_attributes(&location.krate, n),
                        )
                    })
                    .map(make::attr_outer)
                    .flat_map(|a| {
                        [
                            a.syntax().clone().into(),
                            whitespace(&format!("\n{indent}")),
                        ]
                    })
                    .collect()
            };
            let transformed =
                analysis.render(edition, region, generated, call, contract, writes)?;
            let indentation = first
                .as_node()
                .map(fragment::indentation)
                .unwrap_or_else(|| fragment::indentation(node));
            let call = ast::Expr::cast(fragment::indent(transformed.call.syntax(), &indentation))
                .ok_or("generated call is not an expression")?;
            let (body_editor, generated) = SyntaxEditor::with_ast_node(generated);
            body_editor.insert_all(
                Position::first_child_of(generated.syntax()),
                inherited(&list, ""),
            );
            body_editor.replace(
                generated.body().ok_or("missing generated body")?.syntax(),
                transformed.body.syntax(),
            );
            if let Some(ty) = transformed.return_type {
                let signature = fragment::signature(&format!("fn f() -> {ty}"), edition)?;
                let ret = signature.ret_type().ok_or("missing return type")?;
                if let Some(old) = generated.ret_type() {
                    body_editor.replace(old.syntax(), ret.syntax());
                } else {
                    body_editor.insert_all(
                        Position::after(
                            generated.param_list().ok_or("missing parameters")?.syntax(),
                        ),
                        vec![whitespace(" "), ret.syntax().clone().into()],
                    );
                }
            }
            let generated = body_editor.finish().new_root().clone();
            let replacement = if let Some(binding) = transformed.binding {
                make::let_stmt(binding, None, Some(call)).syntax().clone()
            } else if expression {
                call.syntax().clone()
            } else {
                make::expr_stmt(call).syntax().clone()
            };
            let replacement: SyntaxElement =
                with_attributes(replacement, inherited(&parent, &indentation)).into();
            let separator = replacement
                .as_node()
                .cloned()
                .and_then(ast::Expr::cast)
                .and_then(|expr| separator(last.as_node()?, &expr));
            let mut replacements: Vec<SyntaxElement> = transformed
                .retained
                .into_iter()
                .flat_map(|u| {
                    [
                        u.syntax().clone().into(),
                        whitespace(&format!("\n{indentation}")),
                    ]
                })
                .collect();
            let start = location.offset()
                + first.text_range().start()
                + replacements
                    .iter()
                    .map(|e| e.text_range().len())
                    .sum::<ra_ap_syntax::TextSize>();
            let local_call = (dot || block_local).then(|| {
                let root = replacement.as_node().unwrap();
                let kind = if dot {
                    SyntaxKind::METHOD_CALL_EXPR
                } else {
                    SyntaxKind::CALL_EXPR
                };
                let call = root.descendants().find(|n| n.kind() == kind).unwrap();
                (
                    start + (call.text_range().start() - root.text_range().start()),
                    kind,
                )
            });
            replacements.push(replacement);
            replacements.extend(separator.map(SyntaxElement::from));
            editor.replace_all(first.clone()..=last.clone(), replacements);
            let declaration = transformed.declaration.map(|declaration| {
                let scope = if ast::AssocItemList::can_cast(list.kind()) {
                    list.parent()
                        .and_then(|p| p.parent())
                        .unwrap_or_else(|| list.clone())
                } else {
                    list.clone()
                };
                ast::Enum::cast(with_attributes(
                    declaration.syntax().clone(),
                    inherited(&scope, ""),
                ))
                .unwrap()
            });
            Ok((generated, declaration, local_call))
        })?;
        let root = source.roots().next().unwrap();
        let location = root
            .descendants()
            .into_iter()
            .find(|location| {
                ast::Fn::can_cast(location.node.kind()) && location.range().start() == anchor
            })
            .ok_or("enclosing function is missing after extraction")?;
        let owner = location
            .ancestors()
            .into_iter()
            .find(|node| {
                matches!(
                    node.kind(),
                    SyntaxKind::FN | SyntaxKind::IMPL | SyntaxKind::TRAIT
                ) && node.parent().is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        SyntaxKind::SOURCE_FILE | SyntaxKind::ITEM_LIST | SyntaxKind::STMT_LIST
                    )
                }) && location.at(node.clone()).parents.iter().all(|frame| {
                    !frame
                        .tree
                        .syntax()
                        .ancestors()
                        .any(|ancestor| matches!(ancestor.kind(), SyntaxKind::ASSOC_ITEM_LIST))
                })
            })
            .map(|node| location.at(node));
        let position = (location.clone(), Edge::After);
        Selected {
            source: &mut source,
            location,
            flow: flow::Options::default(),
            position: None,
        }
        .edit(|editor, node, _| {
            insert_item(
                editor,
                &node.parent().ok_or("function has no scope")?,
                &generated,
                Some(&position),
            )
        })?;
        if let Some((start, kind)) = local_call {
            let site = source
                .roots()
                .next()
                .unwrap()
                .find_at(start, &|n| n.kind() == kind)
                .ok_or("generated call has no source location")?;
            check_extraction_call(
                &source,
                &site,
                anchor + function.syntax().text_range().len(),
            )?;
        }
        if let Some(declaration) = declaration {
            let owner = owner.ok_or("extracted control-flow type has no declaration scope")?;
            let root = source.roots().next().unwrap();
            let location = root
                .descendants()
                .into_iter()
                .find(|location| {
                    location.node.kind() == owner.node.kind()
                        && location.range().start() == owner.range().start()
                })
                .ok_or("control-flow declaration scope is missing after extraction")?;
            let name = declaration.name().ok_or("control-flow type has no name")?;
            let scope = location.node.parent().ok_or("declaration has no parent")?;
            if crate::symbol::declares_type(&source, &location.at(scope), name.text()) {
                return Err(format!("control-flow type `{}` already exists", name.text()).into());
            }
            let position = (location.clone(), Edge::Before);
            Selected {
                source: &mut source,
                location,
                flow: flow::Options::default(),
                position: None,
            }
            .edit(|editor, node, _| {
                insert_item(
                    editor,
                    &node.parent().ok_or("declaration has no scope")?,
                    declaration.syntax(),
                    Some(&position),
                )
            })?;
        }
        if let Some((start, kind, import)) = library {
            let loc = source
                .roots()
                .next()
                .unwrap()
                .find_at(start, &|n| n.kind() == kind)
                .ok_or("enclosing module of the extracted function is unavailable")?;
            Selected {
                source: &mut source,
                location: loc,
                flow: flow::Options::default(),
                position: None,
            }
            .edit(|ed, node, _| insert_item(ed, node, import.syntax(), None))?;
        }
        *self.source = source;
        Ok(())
    }
}

fn with_attributes(node: SyntaxNode, attrs: Vec<SyntaxElement>) -> SyntaxNode {
    if attrs.is_empty() {
        return node;
    }
    let (editor, root) = SyntaxEditor::new(node);
    editor.insert_all(Position::first_child_of(&root), attrs);
    editor.finish().new_root().clone()
}

fn extraction_call(
    site: &Location,
    function: &ast::Fn,
    helper: &ast::Fn,
    path: &str,
    arguments: &[&str],
) -> Result<ast::Expr> {
    use ast::SelfParamKind::{MutRef, Owned, Ref};
    let mut inputs = arguments
        .iter()
        .map(|s| fragment::expression(s, site.edition))
        .collect::<Result<Vec<_>>>()?;
    if let Some(target) = helper.param_list().and_then(|p| p.self_param()) {
        let kind = |p: ast::SelfParam| match p.ty() {
            None => Some(p.kind()),
            Some(t) if fragment::spelling(t.syntax()) == "Self" => Some(Owned),
            Some(ast::Type::RefType(r))
                if r.ty()
                    .is_some_and(|t| fragment::spelling(t.syntax()) == "Self") =>
            {
                Some(if r.mut_token().is_some() { MutRef } else { Ref })
            }
            _ => None,
        };
        let caller = function
            .param_list()
            .and_then(|p| p.self_param())
            .and_then(kind);
        let receiver = match (caller, kind(target)) {
            (Some(Owned), Some(MutRef))
                if inputs.iter().any(|e| {
                    e.syntax().descendants().any(|n| {
                        ast::MacroCall::can_cast(n.kind())
                            || ast::PathExpr::cast(n).is_some_and(|e| {
                                e.path().is_some_and(|p| resolve::path_name(&p) == "self")
                            })
                    })
                }) =>
            {
                None
            }
            (Some(Owned), Some(MutRef)) => Some("&mut self"),
            (Some(Owned), Some(Ref)) => Some("&self"),
            (Some(Ref | MutRef), Some(Owned)) => Some("*self"),
            (Some(_), Some(_)) => Some("self"),
            _ => None,
        };
        if let Some(receiver) = receiver {
            inputs.insert(0, fragment::expression(receiver, site.edition)?);
        } else {
            // Dot syntax retains rustc's receiver adjustments and two-phase borrow.
            return Ok(make::expr_method_call(
                fragment::expression("self", site.edition)?,
                make::name_ref(helper.name().ok_or("extracted method has no name")?.text()),
                make::arg_list(inputs),
            )
            .into());
        }
    }
    Ok(make::expr_call(
        make::expr_path(fragment::path(path, site.edition)?),
        make::arg_list(inputs),
    )
    .into())
}

fn check_extraction_call(
    source: &crate::Source,
    site: &Location,
    original_end: ra_ap_syntax::TextSize,
) -> Result<()> {
    let function = site
        .ancestors()
        .into_iter()
        .find_map(ast::Fn::cast)
        .ok_or("generated call has no enclosing function")?;
    let function = site.at(function.syntax().clone());
    let helper = function
        .node
        .next_sibling()
        .and_then(ast::Fn::cast)
        .ok_or("extracted function has no declaration")?;
    let name = helper.name().ok_or("extracted function has no name")?;
    let defs = resolve::declarations(source)
        .into_iter()
        .map(|(_, d)| d)
        .collect::<Vec<_>>();
    if let Some(call) = ast::MethodCallExpr::cast(site.node.clone()) {
        if let Some(decl) =
            crate::expand::CallGraph::for_source(source, site)?.and_then(|g| g.callable(site))
            && !decl.same(&site.at(helper.syntax().clone()))
        {
            return Err(format!(
                "`{call}` calls `{}` instead of the extracted method `{name}`",
                resolve::qualified(&decl)
            )
            .into());
        }
        return Ok(());
    }
    let calls = site
        .ancestors()
        .into_iter()
        .take_while(|n| n != &function.node)
        .filter(|n| ast::StmtList::can_cast(n.kind()))
        .flat_map(|l| l.children())
        .filter_map(crate::symbol::statement_macro)
        .map(|m| site.at(m.syntax().clone()))
        .collect::<Vec<_>>();
    let shadow = if calls.is_empty() {
        crate::symbol::shadow(&defs, site, &function, name.text())
            .map(|(kind, d)| (kind, d.range()))
    } else {
        let target = ast::CallExpr::cast(site.node.clone())
            .and_then(|c| c.expr())
            .ok_or("extracted call has no target")?;
        crate::expand::Scope::block_call(
            source,
            &function,
            site.at(target.syntax().clone()).range(),
            name.text(),
            site.at(helper.syntax().clone()).range(),
            &calls,
        )?
    };
    if let Some((kind, mut range)) = shadow {
        if range.start() > site.range().start() && function.range().contains_range(range) {
            let end = function.range().end();
            range = ra_ap_syntax::TextRange::new(
                original_end - (end - range.start()),
                original_end - (end - range.end()),
            );
        }
        return Err(format!("cannot call extracted block-local function `{name}`: {kind} `{name}` at {range:?} shadows it at the call site").into());
    }
    Ok(())
}

pub(crate) fn import_branch(tree: &ast::UseTree) -> Result<SyntaxNode> {
    let mut branch = tree.clone();
    while let Some(list) = branch.syntax().parent().and_then(ast::UseTreeList::cast) {
        if list.use_trees().count() != 1 {
            return Ok(branch.syntax().clone());
        }
        branch = list
            .syntax()
            .parent()
            .and_then(ast::UseTree::cast)
            .ok_or("import list has no owner")?;
    }
    branch
        .syntax()
        .parent()
        .filter(|node| ast::Use::can_cast(node.kind()))
        .ok_or_else(|| "import has no declaration".into())
}

fn attributes(node: &SyntaxNode) -> impl Iterator<Item = SyntaxElement> {
    node.children_with_tokens()
        .take_while(|e| ast::AnyAttr::can_cast(e.kind()) || e.kind().is_trivia())
}

fn replace_pattern(editor: &SyntaxEditor, node: &SyntaxNode, mut pattern: ast::Pat) {
    let parent = node.parent();
    if matches!(pattern, ast::Pat::OrPat(_))
        && parent.as_ref().is_some_and(|n| {
            matches!(
                n.kind(),
                SyntaxKind::PARAM
                    | SyntaxKind::LET_STMT
                    | SyntaxKind::IDENT_PAT
                    | SyntaxKind::REF_PAT
                    | SyntaxKind::BOX_PAT
            )
        })
    {
        pattern = make::paren_pat(pattern).into();
    }
    if let Some(field) = parent.and_then(ast::RecordPatField::cast)
        && field.colon_token().is_none()
        && let Some(name) = field.field_name()
        && !matches!(&pattern, ast::Pat::IdentPat(p) if p.pat().is_none() && p.name().is_some_and(|n| n.text() == name.text()))
    {
        write_field(editor, node, name.text(), pattern.syntax().clone());
    } else {
        editor.replace(node, pattern.syntax());
    }
}

fn replace_expression(editor: &SyntaxEditor, node: &SyntaxNode, expression: ast::Expr) {
    let attributes: Vec<_> = attributes(node).collect();
    let expression = if !attributes.is_empty()
        && matches!(
            expression,
            ast::Expr::BinExpr(_) | ast::Expr::CastExpr(_) | ast::Expr::RangeExpr(_)
        )
        || node
            .parent()
            .is_some_and(|parent| expression.needs_parens_in_place_of(&parent, node))
    {
        make::expr_paren(expression).into()
    } else {
        expression
    };
    let replacement = fragment::indent(expression.syntax(), &fragment::indentation(node));
    let replacement = with_attributes(replacement, attributes);
    if let Some(field) = node.parent().and_then(ast::RecordExprField::cast)
        && field.colon_token().is_none()
        && let Some(name) = field.field_name()
    {
        write_field(editor, node, name.text(), replacement);
        return;
    }
    if let Some(separator) = separator(node, &expression) {
        editor.replace_with_many(node, vec![replacement.into(), separator.into()]);
    } else {
        editor.replace(node, replacement);
    }
}

fn write_field(editor: &SyntaxEditor, node: &SyntaxNode, name: &str, value: SyntaxNode) {
    editor.replace_with_many(
        node,
        vec![
            make::name_ref(name).syntax().clone().into(),
            make::token(T![:]).into(),
            whitespace(" "),
            value.into(),
        ],
    );
}

fn separator(node: &SyntaxNode, expression: &ast::Expr) -> Option<ra_ap_syntax::SyntaxToken> {
    if expression.is_block_like() {
        return None;
    }
    node.parent().and_then(|parent| match_ast! {
        match parent {
            ast::ExprStmt(stmt) => stmt.semicolon_token().is_none().then_some(T![;]),
            ast::MatchArm(arm) => (arm.comma_token().is_none() && arm.syntax().next_sibling().is_some()).then_some(T![,]),
            _ => None,
        }
    }).map(make::token)
}

fn remove_node(editor: &SyntaxEditor, node: &SyntaxNode) {
    remove_range(editor, node.clone().into(), node.clone().into());
}

fn leading_comment(node: &SyntaxNode) -> impl Iterator<Item = SyntaxElement> {
    let mut same_line = node
        .first_child_or_token()
        .is_some_and(|e| e.kind() == SyntaxKind::COMMENT);
    node.children_with_tokens().take_while(move |e| {
        let take = same_line && e.kind().is_trivia();
        same_line &= !(e.kind() == SyntaxKind::WHITESPACE && e.to_string().contains('\n'));
        take
    })
}

fn remove_range(editor: &SyntaxEditor, mut first: SyntaxElement, mut last: SyntaxElement) {
    let parent = first.parent().unwrap();
    if !ast::BinExpr::can_cast(parent.kind())
        && let Some(eq) =
            ra_ap_syntax::algo::non_trivia_sibling(first.clone(), ra_ap_syntax::Direction::Prev)
                .filter(|e| e.kind() == T![=])
    {
        first = eq;
    }
    let selected = first.text_range().cover(last.text_range());
    let separator = match parent.kind() {
        SyntaxKind::OR_PAT => T![|],
        SyntaxKind::TYPE_BOUND_LIST => T![+],
        _ => T![,],
    };
    let mut prefix = Vec::new();
    if first
        .prev_sibling_or_token()
        .is_some_and(|element| !element.to_string().contains('\n'))
        && let Some(node) = first.as_node()
    {
        prefix.extend(leading_comment(node));
    }
    let space = |e: &SyntaxElement| e.kind() == SyntaxKind::WHITESPACE;
    let mut following = std::iter::successors(
        last.next_sibling_or_token(),
        SyntaxElement::next_sibling_or_token,
    )
    .peekable();
    if let Some(token) = following
        .clone()
        .find(|e| !space(e))
        .filter(|e| e.kind() == separator)
    {
        following.by_ref().find(|e| e == &token);
        last = token;
    }
    let mut newline = false;
    while let Some(e) =
        following.next_if(|e| space(e) || (!newline && e.kind() == SyntaxKind::COMMENT))
    {
        newline |= space(&e) && e.to_string().contains('\n');
        last = e;
    }
    let next = following.peek();
    if !newline && let Some(next) = next.and_then(SyntaxElement::as_node) {
        for element in leading_comment(next) {
            editor.delete(element);
        }
    }
    let closing = next.is_none_or(|e| region::closing(e.kind()));
    if closing {
        if let Some(space) = first.prev_sibling_or_token().filter(space) {
            first = space;
        }
        if !newline
            && let Some(token) = first
                .prev_sibling_or_token()
                .filter(|element| element.kind() == separator)
        {
            first = token;
        }
        if last.text_range().end() > selected.end()
            && space(&last)
            && (newline || next.is_some_and(|e| e.kind() == T!['}']))
        {
            last = last.prev_sibling_or_token().unwrap();
        }
        if prefix.last().is_some_and(space) {
            prefix.pop();
        }
        if !prefix.is_empty() {
            prefix.insert(0, whitespace(" "));
        }
    }
    if crate::select::tuple(&parent) {
        let mut remaining = parent.children().filter(|n| {
            !ast::AnyAttr::can_cast(n.kind()) && !selected.contains_range(n.text_range())
        });
        if let Some(only) = remaining.next()
            && remaining.next().is_none()
        {
            let deleted = first.text_range().cover(last.text_range());
            if !parent
                .children_with_tokens()
                .any(|e| e.kind() == T![,] && !deleted.contains_range(e.text_range()))
            {
                editor.insert(Position::after(only), make::token(T![,]));
            }
        }
    }
    editor.replace_all(first..=last, prefix);
}

fn whitespace(text: &str) -> SyntaxElement {
    make::tokens::whitespace(text).into()
}

fn header(node: &SyntaxNode) -> Result<SyntaxElement> {
    node.children_with_tokens()
        .find(|element| {
            !element.kind().is_trivia()
                && element
                    .as_node()
                    .is_none_or(|node| !ast::AnyAttr::can_cast(node.kind()))
        })
        .ok_or_else(|| "declaration has no header".into())
}

fn insertion(list: &SyntaxNode, (location, edge): &(Location, Edge)) -> Result<usize> {
    let (container, offset) = edge.resolve(location, Some(list))?;
    if container.node != *list {
        return Err("insertion position is not between members of the selected object".into());
    }
    let offset = offset - container.offset();
    Ok(list
        .children_with_tokens()
        .take_while(|e| {
            e.text_range().start() < offset
                || matches!(edge, Edge::After | Edge::Start)
                    && (e.kind().is_trivia() || e.kind() == T![,])
        })
        .count())
}

fn insert(
    editor: &SyntaxEditor,
    list: &SyntaxNode,
    index: usize,
    mut elements: Vec<SyntaxElement>,
    (mut before, mut after): (String, String),
    separator: bool,
) {
    let contents = list.children_with_tokens().collect::<Vec<_>>();
    let mut start = contents[..index]
        .iter()
        .rposition(|element| element.kind() != SyntaxKind::WHITESPACE)
        .map_or(0, |index| index + 1);
    let mut space = contents[start..index]
        .iter()
        .map(ToString::to_string)
        .collect::<String>();
    let mut prefix: Vec<_> = separator
        .then(|| make::token(T![,]).into())
        .into_iter()
        .collect();
    if !space.contains('\n')
        && start > 0
        && let Some(node) = contents.get(index).and_then(SyntaxElement::as_node)
        && let mut trivia = leading_comment(node).peekable()
        && trivia.peek().is_some()
    {
        if !space.is_empty() {
            prefix.push(whitespace(&space));
        }
        for element in trivia {
            if element.kind() == SyntaxKind::WHITESPACE && element.to_string().contains('\n') {
                space = element.to_string();
                editor.delete(element);
                break;
            }
            prefix.push(element.clone());
            editor.delete(element);
        }
    }
    let lines = space.matches('\n').count();
    let target = if start == 0
        || before.matches('\n').count() > after.matches('\n').count()
        || index == contents.len()
    {
        &mut before
    } else {
        &mut after
    };
    if lines > target.matches('\n').count() {
        let indent = target.rsplit('\n').next().unwrap_or_default();
        *target = format!("{}{indent}", "\n".repeat(lines));
    }
    if !before.is_empty() {
        prefix.push(whitespace(&before));
    }
    prefix.append(&mut elements);
    if !after.is_empty() {
        prefix.push(whitespace(&after));
    }
    if let Some(tail) = ast::StmtList::cast(list.clone()).and_then(|l| l.tail_expr())
        && tail.syntax().index() < start
    {
        let i = tail.syntax().index();
        prefix.splice(
            ..0,
            std::iter::once(editor.make().expr_stmt(tail).syntax().clone().into())
                .chain(contents[i + 1..start].iter().cloned()),
        );
        start = i;
    }
    if start < index {
        editor.replace_all(
            contents[start].clone()..=contents[index - 1].clone(),
            prefix,
        );
    } else {
        let position = contents.get(index).map_or_else(
            || Position::last_child_of(list),
            |element| Position::before(element.clone()),
        );
        editor.insert_all(position, prefix);
    }
}

fn append(
    editor: &SyntaxEditor,
    list: &SyntaxNode,
    element: SyntaxElement,
    position: Option<&(Location, Edge)>,
) -> Result<()> {
    let contents = list.children_with_tokens().collect::<Vec<_>>();
    let end = if let Some(position) = position {
        insertion(list, position)?
    } else {
        contents
            .iter()
            .position(|member| match element.kind() {
                SyntaxKind::SELF_PARAM => {
                    matches!(member.kind(), SyntaxKind::PARAM | T![')'] | T![|])
                }
                SyntaxKind::LIFETIME_PARAM => matches!(
                    member.kind(),
                    SyntaxKind::TYPE_PARAM | SyntaxKind::CONST_PARAM
                ),
                _ => member.kind() == T![..] || member.kind() == SyntaxKind::REST_PAT,
            })
            .unwrap_or(
                contents
                    .len()
                    .checked_sub(1)
                    .ok_or("list has no delimiter")?,
            )
    };
    let previous = contents[..end]
        .iter()
        .rfind(|e| !e.kind().is_trivia() && !ast::AnyAttr::can_cast(e.kind()))
        .ok_or("list has no opening delimiter")?;
    let occupied = !region::opening(previous.kind());
    let comma = |element: &SyntaxElement| {
        element.kind() == T![,]
            || element
                .as_node()
                .and_then(SyntaxNode::last_token)
                .is_some_and(|token| token.kind() == T![,])
    };
    let block_arm = |element: &SyntaxElement| {
        element
            .as_node()
            .cloned()
            .and_then(ast::MatchArm::cast)
            .and_then(|arm| arm.expr())
            .is_some_and(|expression| expression.is_block_like())
    };
    let separator = occupied && !comma(previous) && !block_arm(previous);
    let line_break =
        |e: &SyntaxElement| e.kind() == SyntaxKind::WHITESPACE && e.to_string().contains('\n');
    let multiline = contents.iter().any(line_break)
        || element
            .as_node()
            .is_some_and(|n| n.descendants_with_tokens().any(|e| line_break(&e)));
    let indent = contents
        .iter()
        .filter_map(SyntaxElement::as_node)
        .next()
        .map(fragment::indentation)
        .filter(|indent| !indent.is_empty())
        .unwrap_or_else(|| format!("{}    ", fragment::indentation(list)));
    let next = contents.get(end).ok_or("list has no closing delimiter")?;
    let closing = region::closing(next.kind());
    let spacing = |space, indent: &str| match (multiline, space) {
        (true, _) => format!("\n{indent}"),
        (false, true) => " ".into(),
        (false, false) => String::new(),
    };
    let before = spacing(occupied || previous.kind() == T!['{'], &indent);
    let outer = (closing && multiline).then(|| fragment::indentation(list));
    let after = spacing(
        !closing || next.kind() == T!['}'],
        outer.as_deref().unwrap_or(&indent),
    );
    let trailing = !comma(&element)
        && element.kind() != SyntaxKind::REST_PAT
        && !block_arm(&element)
        && (multiline || !closing || !occupied && crate::select::tuple(list));
    let element = element
        .as_node()
        .map(|node| fragment::indent(node, &indent).into())
        .unwrap_or(element);
    let mut elements = vec![element];
    if trailing {
        elements.push(make::token(T![,]).into());
    }
    insert(editor, list, end, elements, (before, after), separator);
    Ok(())
}

fn insert_item(
    editor: &SyntaxEditor,
    node: &SyntaxNode,
    item: &SyntaxNode,
    position: Option<&(Location, Edge)>,
) -> Result<()> {
    let list = crate::select::item_list(node).ok_or("selected object has no item position")?;
    let contents = list.children_with_tokens().collect::<Vec<_>>();
    let index = if let Some(position) = position {
        insertion(&list, position)?
    } else {
        let declarations = list
            .children()
            .filter(|n| !ast::AnyAttr::can_cast(n.kind()))
            .take_while(|node| {
                matches!(node.kind(), SyntaxKind::USE | SyntaxKind::EXTERN_CRATE)
                    || ast::Module::cast(node.clone())
                        .is_some_and(|module| module.semicolon_token().is_some())
            })
            .collect::<Vec<_>>();
        let import_root = |node: &SyntaxNode| {
            ast::Use::cast(node.clone())
                .and_then(|import| import.use_tree())
                .and_then(|tree| tree.path())
                .and_then(|path| path.segments().next().map(|segment| segment.to_string()))
        };
        let last = |kind| declarations.iter().rfind(|n| n.kind() == kind);
        let anchor = if item.kind() == SyntaxKind::USE {
            declarations
                .iter()
                .rev()
                .find(|node| {
                    node.kind() == SyntaxKind::USE && import_root(node) == import_root(item)
                })
                .or_else(|| last(SyntaxKind::USE))
                .or_else(|| last(SyntaxKind::EXTERN_CRATE))
        } else {
            last(SyntaxKind::MODULE).or_else(|| declarations.last())
        };
        if let Some(anchor) = anchor {
            let after = anchor.index() + 1;
            after
                + contents[after..]
                    .iter()
                    .take_while(|e| e.kind().is_trivia())
                    .count()
        } else {
            contents
                .iter()
                .position(|e| {
                    e.kind() == T!['}']
                        || e.as_node()
                            .is_some_and(|n| !ast::AnyAttr::can_cast(n.kind()))
                })
                .unwrap_or(contents.len())
        }
    };
    let prior = contents[..index]
        .iter()
        .rfind(|element| !element.kind().is_trivia());
    let next = contents.get(index);
    let file = list.kind() == SyntaxKind::SOURCE_FILE;
    let indent = list
        .children()
        .find(|node| !ast::AnyAttr::can_cast(node.kind()))
        .map(|node| fragment::indentation(&node))
        .unwrap_or_else(|| {
            format!(
                "{}{}",
                fragment::indentation(&list),
                if file { "" } else { "    " }
            )
        });
    let grouped = |e: &SyntaxElement| {
        e.kind() == item.kind()
            && matches!(
                item.kind(),
                SyntaxKind::USE | SyntaxKind::MODULE | SyntaxKind::EXTERN_CRATE
            )
    };
    let before = match prior {
        None => indent.clone(),
        Some(e) if e.kind() == T!['{'] || grouped(e) => format!("\n{indent}"),
        Some(_) => format!("\n\n{indent}"),
    };
    let after = match next {
        None => "\n".to_owned(),
        Some(element) if element.kind() == T!['}'] => format!("\n{}", fragment::indentation(&list)),
        Some(e) if grouped(e) => format!("\n{indent}"),
        Some(_) => format!("\n\n{indent}"),
    };
    insert(
        editor,
        &list,
        index,
        vec![fragment::indent(item, &indent).into()],
        (before, after),
        false,
    );
    Ok(())
}

fn block_contents(list: &ast::StmtList) -> Result<Vec<SyntaxElement>> {
    let open = list.l_curly_token().ok_or("block has no opening brace")?;
    let close = list.r_curly_token().ok_or("block has no closing brace")?;
    Ok(list
        .syntax()
        .children_with_tokens()
        .skip_while(|element| element != &SyntaxElement::Token(open.clone()))
        .skip(1)
        .take_while(|element| element != &SyntaxElement::Token(close.clone()))
        .collect())
}

fn after_inner_attrs(elements: &[SyntaxElement]) -> &[SyntaxElement] {
    let Some(i) = elements.iter().rposition(|e| {
        e.as_node()
            .and_then(|n| ast::AnyAttr::cast(n.clone()))
            .is_some_and(|a| a.kind().is_inner())
    }) else {
        return elements;
    };
    let rest = &elements[i + 1..];
    &rest[usize::from(
        rest.first()
            .is_some_and(|e| e.kind() == SyntaxKind::WHITESPACE),
    )..]
}
