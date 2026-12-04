use super::*;
use crate::expand::{Position, View};
use hir_expand::{HirFileId, MacroCallId, MacroDefKind, builtin::BuiltinFnLikeExpander, tt};
use ra_ap_syntax::ast::AstToken;
use std::rc::Rc;

impl CallGraph {
    fn file_path(&self, file: FileId) -> Rc<VfsPath> {
        let db: &Db = &self.scope.db;
        let sr = db.file_source_root(file).source_root_id(db);
        Rc::new(
            db.source_root(sr)
                .source_root(db)
                .path_for_file(&file)
                .unwrap()
                .clone(),
        )
    }
    pub(in super::super::super) fn caller_path(&self) -> Rc<VfsPath> {
        self.file_path(self.caller.file_id(&*self.scope.db))
    }

    // A cfg_select! asks about the compilation unit of its invocation, including when its path came from a macro definition in another crate.
    fn observe_cfg_select(&self, id: MacroCallId) -> EditResult<()> {
        let db: &Db = &self.scope.db;
        let loc = id.loc(db);
        let unit = self.crates.iter().position(|c| *c == loc.krate).unwrap();
        let owner = &self.inventory[unit].owner;
        let (args, _, _) = id.macro_arg_considering_derives(db, &loc.kind);
        let mut it = args.iter();
        while !it.is_empty() {
            let mut head = it.clone();
            if matches!(head.peek(), Some(tt::TtElement::Leaf(tt::Leaf::Ident(_)))) {
                let p = cfg::CfgExpr::parse_from_iter(&mut head);
                if p != cfg::CfgExpr::Invalid
                    && head
                        .expect_glued_punct()
                        .is_ok_and(|s| matches!(s.as_slice(),[a,b] if a.char=='=' && b.char=='>'))
                {
                    let text = p.to_string();
                    if text == "_"
                        || self.world.enabled(
                            owner,
                            &crate::condition::Predicate::parse(&text, loc.def.edition)?,
                        )
                    {
                        break;
                    }
                    it = head;
                    continue;
                }
            }
            it.next();
        }
        Ok(())
    }
    pub(in super::super::super) fn expand_call(
        &self,
        parent: Option<MacroCallId>,
        at: &Location,
        call: &ast::MacroCall,
        origin: &Location,
        outer: &Location,
    ) -> EditResult<View> {
        let db: &Db = &self.scope.db;
        let path = call.path().ok_or("macro has no path")?;
        let name = crate::resolve::path_name(&path);
        let unit = self
            .inventory
            .iter()
            .position(|i| i.owner == origin.krate)
            .unwrap_or(0);
        self.observe(unit, &name, origin, Some(Namespace::Macro));
        let sema = hir::Semantics::new(db);
        let file = parent.map_or_else(|| self.caller.into(), HirFileId::from);
        let range = if parent.is_none() {
            self.scope.positions.model(at.range())
        } else {
            call.syntax().text_range()
        };
        let tree = sema.parse_or_expand(file);
        let actual = super::super::in_source::<ast::MacroCall>(&sema, &tree, range);
        let id = actual
            .as_ref()
            .and_then(|m| sema.to_def(m))
            .or_else(|| {
                if parent.is_none() {
                    self.scope
                        .source_call(call)
                        .and_then(|m| self.scope.call_id(&m))
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                self.more_macro_sources();
                format!(
                    "definition of `{name}!` is unavailable at {:?}",
                    outer.range()
                )
            })?;
        let loc = id.loc(db);
        let limit = crate_def_map(db, loc.krate).recursion_limit();
        if loc.macro_depth > limit {
            return Err(
                format!("`{name}!` exceeds the crate's macro recursion limit ({limit})").into(),
            );
        }
        let definition = self
            .macro_definition(loc.def)
            .ok_or_else(|| format!("definition of `{name}!` is unavailable"))?;
        if matches!(
            loc.def.kind,
            MacroDefKind::BuiltIn(_, BuiltinFnLikeExpander::CfgSelect)
        ) {
            self.observe_cfg_select(id)?;
        }
        let expansion = id.parse_macro_expansion(db);
        if let Some(err) = &expansion.err {
            return Err(format!(
                "`{name}!` at {:?}: {}",
                outer.range(),
                err.render_to_string(db)
            )
            .into());
        }
        let (parsed, map) = &expansion.value;
        let errors = parsed.errors();
        if !errors.is_empty() {
            return Err(format!(
                "invalid expansion of `{name}!` at {:?}: {errors:?}",
                outer.range()
            )
            .into());
        }
        let root = parsed.syntax_node();
        let mut paths = std::collections::HashMap::new();
        let mut position = |file, range| -> Option<Position> {
            let range = if file == self.caller.file_id(db) {
                self.scope.positions.source(range)?
            } else {
                range
            };
            Some(Position {
                file: paths
                    .entry(file)
                    .or_insert_with(|| self.file_path(file))
                    .clone(),
                range,
            })
        };
        let spans = map
            .iter()
            .map(|(end, span)| {
                let p = (!matches!(
                    span.anchor.ast_id,
                    span::FIXUP_ERASED_FILE_AST_ID_MARKER
                        | span::NO_DOWNMAP_ERASED_FILE_AST_ID_MARKER
                ))
                .then(|| hir_expand::resolve_span(db, span))
                .and_then(|r| position(r.file_id.file_id(db), r.range));
                (end, p)
            })
            .collect();
        let def = loc
            .def
            .definition_range(db)
            .original_node_file_range_with_macro_call_input(db);
        let definition_at = Position {
            file: self.file_path(def.file_id.file_id(db)),
            range: if def.file_id == self.caller {
                self.scope.positions.source(def.range).unwrap_or(def.range)
            } else {
                def.range
            },
        };
        let observes_input = match loc.def.kind {
            MacroDefKind::BuiltIn(_, BuiltinFnLikeExpander::Stringify) => true,
            MacroDefKind::BuiltIn(_, BuiltinFnLikeExpander::Assert) => root
                .descendants()
                .find_map(ast::IfExpr::cast)
                .and_then(|i| i.then_branch())
                .and_then(|b| b.syntax().descendants().find_map(ast::MacroCall::cast))
                .and_then(|c| c.token_tree())
                .is_some_and(|t| {
                    t.syntax()
                        .children_with_tokens()
                        .filter(|e| !e.kind().is_trivia())
                        .count()
                        == 2
                }),
            _ => false,
        };
        Ok(View {
            id,
            parent: 0,
            site: at.clone(),
            definition,
            definition_at,
            input: call.token_tree().ok_or("macro has no arguments")?,
            root,
            spans,
            arm: map.matched_arm,
            observes_input,
        })
    }
    pub(in super::super::super) fn format_imports(
        &self,
        view: &View,
        outer: &Location,
        imports: &mut crate::flow::Imports,
    ) -> EditResult<()> {
        let db: &Db = &self.scope.db;
        if !matches!(
            view.id.loc(db).def.kind,
            MacroDefKind::BuiltIn(
                _,
                BuiltinFnLikeExpander::FormatArgs
                    | BuiltinFnLikeExpander::FormatArgsNl
                    | BuiltinFnLikeExpander::ConstFormatArgs
            )
        ) {
            return Ok(());
        }
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let root = sema.parse_or_expand(view.id.into());
            let Some(expr) = root.descendants().find_map(ast::FormatArgsExpr::cast) else {
                return Ok(());
            };
            let Some(ast::Expr::Literal(lit)) = expr.template() else {
                return Ok(());
            };
            let ast::LiteralKind::String(literal) = lit.kind() else {
                return Ok(());
            };
            let ignored = expr
                .args()
                .filter_map(|a| a.name())
                .map(|n| crate::resolve::ident(n.text()).to_string())
                .collect::<std::collections::HashSet<_>>();
            let range = view
                .range(literal.syntax().text_range())
                .filter(|p| p.file == self.caller_path())
                .map_or_else(|| outer.range(), |p| p.range);
            for (r, _) in sema.as_format_args_parts(&literal).into_iter().flatten() {
                let r = r - literal.syntax().text_range().start();
                let name = &literal.syntax().text()[std::ops::Range::<usize>::from(r)];
                if !ignored.contains(name) && !name.starts_with(|c: char| c.is_ascii_digit()) {
                    imports.query(&self.scope, range, name, Namespace::Value)?;
                }
            }
            Ok(())
        })
    }
}
