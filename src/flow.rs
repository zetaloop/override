use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, ast,
    ast::{HasName, HasVisibility, make},
    syntax_editor::{Position, SyntaxEditor},
};

use crate::{
    Result, Selected, Source, expand::Macros, fragment, resolve, source::Location, symbol,
};

mod capture;
mod conditional;
mod imports;
mod library;
mod lifetime;
pub(crate) use library::module_scope;

mod invocation;
pub(crate) use imports::{Imports, Reference};

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Options {
    control_flow: bool,
    propagate: bool,
    outputs: Vec<String>,
}

impl Selected<'_> {
    pub fn control_flow(mut self) -> Self {
        self.flow.control_flow = true;
        self
    }

    pub fn propagate(mut self) -> Self {
        self.flow.propagate = true;
        self
    }

    pub fn outputs(mut self, names: impl IntoIterator<Item: Into<String>>) -> Self {
        self.flow.outputs = names.into_iter().map(Into::into).collect();
        self
    }
}

#[derive(Clone)]
enum Action {
    Return,
    Break(Option<String>),
    Continue(Option<String>),
}

impl Action {
    fn name(&self) -> String {
        match self {
            Self::Return => "Return".to_owned(),
            Self::Break(label) => {
                format!("Break{}", label.as_deref().map(camel).unwrap_or_default())
            }
            Self::Continue(label) => format!(
                "Continue{}",
                label.as_deref().map(camel).unwrap_or_default()
            ),
        }
    }

    fn expression(&self, value: Option<&str>) -> String {
        let (keyword, label) = match self {
            Self::Return => ("return", None),
            Self::Break(label) => ("break", label.as_deref()),
            Self::Continue(label) => ("continue", label.as_deref()),
        };
        format!(
            "{keyword}{}{}",
            label.map(|label| format!(" {label}")).unwrap_or_default(),
            value.map(|value| format!(" {value}")).unwrap_or_default()
        )
    }
}

struct Jump {
    location: Location,
    target: Location,
    action: Action,
    view: usize,
}

impl Jump {
    fn same_exit(&self, other: &Self) -> bool {
        std::mem::discriminant(&self.action) == std::mem::discriminant(&other.action)
            && self.target.same(&other.target)
    }

    fn operand(&self) -> Option<ast::Expr> {
        match self.action {
            Action::Return => ast::ReturnExpr::cast(self.location.node.clone())?.expr(),
            Action::Break(_) => ast::BreakExpr::cast(self.location.node.clone())?.expr(),
            Action::Continue(_) => None,
        }
    }

    fn value_type(
        &self,
        source: &Source,
        jumps: &[Self],
        macros: &mut Macros,
        imports: &Imports,
        library: &str,
    ) -> Result<Option<String>> {
        let returning = matches!(self.action, Action::Return);
        if matches!(self.action, Action::Continue(_)) {
            return Ok(None);
        }
        let values: Vec<_> = jumps
            .iter()
            .filter(|j| self.same_exit(j))
            .map(|j| (j, j.operand()))
            .collect();
        if !returning && values.iter().all(|(_, v)| v.is_none()) {
            return Ok(None);
        }
        let destination = &imports.destination;
        let declared = if returning {
            return_type(&self.target)
        } else {
            resolve::expected_type(&self.target)
        };
        if let Some(ty) = declared
            .and_then(|ty| resolve::retarget_type(source, &self.target, destination, ty, library))
        {
            return Ok(Some(ty.to_string()));
        }
        if values.iter().any(|(_, v)| v.is_none()) {
            return Ok(Some("()".into()));
        }
        let mut parameters = values.iter().map(|(j, v)| {
            (j.view == 0).then_some(())?;
            imports
                .parameter_value(&j.location, v.as_ref()?)
                .map(|t| t.to_string())
        });
        let parameter = parameters
            .next()
            .flatten()
            .filter(|ty| parameters.all(|p| p.as_ref() == Some(ty)));
        let (jump, expression) = &values[0];
        let defs = resolve::declarations(source)
            .into_iter()
            .map(|(_, at)| at)
            .collect::<Vec<_>>();
        let spelling = expression
            .as_ref()
            .and_then(|expr| resolve::scoped_value_type(source, &defs, &jump.location, expr));
        let written = || {
            Some(
                spelling
                    .as_ref()?
                    .write_type(&defs, destination, library)?
                    .to_string(),
            )
        };
        if self.target.file_root() == &source.root
            && source
                .world
                .as_ref()
                .is_none_or(|w| w.sysroot.replace(true))
            && macros.load_scope(source, destination)?
            && let Some(ty) = macros.graph().and_then(|g| {
                for (j, value) in &values {
                    if let Some(expr) = value {
                        g.observe_paths(&j.location, expr.syntax());
                    }
                }
                let s = macros.scope()?;
                s.exit_type(
                    &self.target,
                    values.iter().map(|(j, e)| {
                        (j.view == 0).then_some(())?;
                        Some(j.location.at(e.as_ref()?.syntax().clone()).range())
                    }),
                    parameter.as_deref(),
                    spelling.as_ref().map(|s| &s.ty),
                    written,
                )
            })
            && let Some(ty) = values.iter().find_map(|(j, e)| {
                resolve::inferred_type(&ty, e.as_ref()?, &j.location, destination, &defs, library)
            })
        {
            return Ok(Some(ty));
        }
        parameter.or_else(written).map(Some).ok_or_else(|| {
            format!(
                "{} value needs a type in its destination or expression at {:?}",
                if returning { "return" } else { "break" },
                self.location.range()
            )
            .into()
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    pub token: SyntaxToken,
    pub before: String,
    pub value: String,
    pub after: String,
}

impl Edit {
    fn at(edits: &mut Vec<Self>, token: SyntaxToken) -> &mut Self {
        if let Some(i) = edits.iter().position(|e| e.token == token) {
            return &mut edits[i];
        }
        edits.push(Self {
            value: token.text().to_owned(),
            token,
            before: String::new(),
            after: String::new(),
        });
        edits.last_mut().unwrap()
    }

    pub fn text(&self) -> String {
        format!("{}{}{}", self.before, self.value, self.after)
    }
}

struct Exits {
    macros: Macros,
    jumps: Vec<Jump>,
    tries: Vec<Location>,
    imports: Imports,
    definitions: Vec<Location>,
    track_exits: bool,
}

impl Exits {
    fn collect(
        source: &Source,
        scope: &Location,
        region: &[SyntaxElement],
        retained: &[SyntaxNode],
        mut imports: Imports,
        macros: Macros,
        flow: bool,
    ) -> Result<Self> {
        imports.has_locals |= !retained.is_empty();
        let definitions = if imports.has_locals {
            resolve::declarations(source)
                .into_iter()
                .map(|(_, at)| at)
                .collect()
        } else {
            Vec::new()
        };
        let mut exits = Self {
            macros,
            imports,
            definitions,
            jumps: Vec::new(),
            tries: Vec::new(),
            track_exits: flow,
        };
        for (caller, node) in retained.iter().map(|n| (true, n)).chain(
            region
                .iter()
                .filter_map(SyntaxElement::as_node)
                .map(|n| (false, n)),
        ) {
            let at = scope.at(node.clone());
            let mut ancestors: Vec<_> = at
                .ancestors()
                .into_iter()
                .skip(1)
                .rev()
                .map(|n| (0, n))
                .collect();
            exits.imports.caller = caller.then(|| at.range());
            exits.track_exits = flow && !caller;
            exits.visit(source, &at, 0, node, &mut ancestors, 0)?;
        }
        Ok(exits)
    }

    fn visit(
        &mut self,
        source: &Source,
        site: &Location,
        view: usize,
        node: &SyntaxNode,
        ancestors: &mut Vec<(usize, SyntaxNode)>,
        inside: usize,
    ) -> Result<()> {
        let kind = node.kind();
        if (self.track_exits
            && matches!(
                kind,
                SyntaxKind::RETURN_EXPR
                    | SyntaxKind::TRY_EXPR
                    | SyntaxKind::BREAK_EXPR
                    | SyntaxKind::CONTINUE_EXPR
                    | SyntaxKind::AWAIT_EXPR
            )
            || ast::MacroCall::can_cast(kind)
            || !self.definitions.is_empty()
                && matches!(
                    kind,
                    SyntaxKind::PATH
                        | SyntaxKind::METHOD_CALL_EXPR
                        | SyntaxKind::IDENT_PAT
                        | SyntaxKind::USE_TREE
                ))
            && !site.available(node)
        {
            return Ok(());
        }
        let at = site.at(node.clone());
        if !self.definitions.is_empty() {
            let imports = &mut self.imports;
            imports.caller = imports.caller.map(|_| {
                self.macros
                    .source_range(view, node.text_range())
                    .map(|r| r + site.offset())
                    .unwrap_or_else(|| self.macros.parents(view).last().unwrap_or(site).range())
            });
            let bound = ast::MethodCallExpr::cast(node.clone())
                .and_then(|call| call.name_ref())
                .and_then(|name| {
                    self.macros
                        .bound(source, view, &at, name.syntax().text_range())
                });
            let method = if bound.is_none()
                && let Some(call) = ast::MethodCallExpr::cast(node.clone())
                && let Some(graph) = self.macros.graph()
            {
                let origin = self.macros.parents(view).last().unwrap_or(&at);
                graph.observe_method(origin);
                let range = self
                    .macros
                    .source_range(view, node.text_range())
                    .unwrap_or_else(|| origin.range());
                graph
                    .scope()
                    .method_import(&self.macros, view, &call, range)
                    .map(|import| (call, import))
            } else {
                None
            };
            if let Some((call, import)) = method {
                if let Some((name, r)) = import {
                    imports.method(&call, &name, r)?;
                }
            } else {
                imports.visit(
                    &self.definitions,
                    &at,
                    self.macros.parents(view),
                    bound,
                    self.macros.source_range(view, node.text_range()),
                    self.macros.scope(),
                )?;
            }
        }
        if let Some(call) = ast::MacroCall::cast(node.clone()) {
            if node.parent().is_some_and(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::MACRO_PAT
                        | SyntaxKind::MACRO_TYPE
                        | SyntaxKind::ITEM_LIST
                        | SyntaxKind::ASSOC_ITEM_LIST
                )
            }) {
                return Ok(());
            }
            let (expanded, root) =
                self.macros
                    .expand(source, view, &at, &call, Some(&mut self.imports))?;
            self.visit(source, &at, expanded, &root, ancestors, inside)?;

            if view == 0 && self.track_exits {
                self.macros.record(expanded, at);
            }
            return Ok(());
        }
        let outer = ancestors.len() - inside;

        if self.track_exits
            && kind == SyntaxKind::AWAIT_EXPR
            && view != 0
            && ancestors
                .iter()
                .rev()
                .find(|(_, n)| {
                    ast::Fn::can_cast(n.kind())
                        || ast::ClosureExpr::can_cast(n.kind())
                        || ast::BlockExpr::cast(n.clone())
                            .is_some_and(|b| b.async_token().is_some())
                })
                .is_some_and(|(v, _)| *v == 0)
        {
            self.macros.crossing(view, node);
        }
        if self.track_exits && matches!(kind, SyntaxKind::RETURN_EXPR | SyntaxKind::TRY_EXPR) {
            let (index, (target_view, target)) = ancestors
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (_, n))| {
                    matches!(n.kind(), SyntaxKind::FN | SyntaxKind::CLOSURE_EXPR)
                        || ast::BlockExpr::cast(n.clone()).is_some_and(|b| {
                            b.async_token().is_some()
                                || b.gen_token().is_some()
                                || kind == SyntaxKind::TRY_EXPR && b.try_block_modifier().is_some()
                        })
                })
                .ok_or("exit has no enclosing return context")?;

            if view != 0 && *target_view == 0 && (kind == SyntaxKind::TRY_EXPR || index >= outer) {
                self.macros.crossing(view, node);
            }
            if index < outer {
                let target = site.at(target.clone());
                if kind == SyntaxKind::TRY_EXPR {
                    if !self.tries.iter().any(|t| t.same(&target)) {
                        self.tries.push(target);
                    }
                } else {
                    self.jumps.push(Jump {
                        location: at.clone(),
                        target,
                        action: Action::Return,
                        view,
                    });
                }
            }
        } else if self.track_exits
            && matches!(kind, SyntaxKind::BREAK_EXPR | SyntaxKind::CONTINUE_EXPR)
        {
            let label = node
                .children()
                .find_map(ast::Lifetime::cast)
                .map(|label| label.to_string());
            let (index, (target_view, target)) = ancestors
                .iter()
                .enumerate()
                .rev()
                .take_while(|(_, (_, node))| {
                    !matches!(node.kind(), SyntaxKind::FN | SyntaxKind::CLOSURE_EXPR)
                        && !ast::BlockExpr::cast(node.clone()).is_some_and(|block| {
                            block.async_token().is_some() || block.gen_token().is_some()
                        })
                })
                .find(|(_, (_, node))| {
                    if let Some(label) = &label {
                        node.children()
                            .find_map(ast::Label::cast)
                            .is_some_and(|candidate| {
                                candidate.to_string().trim_end_matches(':') == label
                            })
                    } else {
                        matches!(
                            node.kind(),
                            SyntaxKind::FOR_EXPR | SyntaxKind::WHILE_EXPR | SyntaxKind::LOOP_EXPR
                        )
                    }
                })
                .ok_or("loop exit has no enclosing destination")?;

            if view != 0 && *target_view == 0 {
                self.macros.crossing(view, node);
            }
            if index < outer {
                let action = if kind == SyntaxKind::BREAK_EXPR {
                    Action::Break(label)
                } else {
                    Action::Continue(label)
                };
                self.jumps.push(Jump {
                    location: at.clone(),
                    target: site.at(target.clone()),
                    action,
                    view,
                });
            }
        }
        ancestors.push((view, node.clone()));
        for child in node.children() {
            self.visit(source, site, view, &child, ancestors, inside + 1)?;
        }
        ancestors.pop();
        Ok(())
    }
}

#[derive(Clone)]
struct Exit {
    guard: String,
    action: Action,
    target: Location,
    ty: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Container {
    Result(String),
    Option,
    ControlFlow(String),
}

impl Container {
    fn of(source: &Source, location: &Location, macros: &mut Macros, root: &str) -> Result<Self> {
        let ty = return_type(location);
        if source
            .world
            .as_ref()
            .is_none_or(|w| w.sysroot.replace(true))
            && macros.load_scope(source, location)?
            && let Some(graph) = macros.graph()
        {
            if let Some(ty) = &ty {
                graph.observe_paths(location, ty.syntax());
            }
            if let Some(container) = graph.scope().container(location, ty.as_ref(), root, |arg| {
                resolve::retarget_type(source, location, location, arg, root).map(|t| t.to_string())
            }) {
                return Ok(container);
            }
        }
        let name = ty.map_or_else(|| location.node.to_string(), |ty| ty.to_string());
        Err(format!("cannot propagate through `{name}`; supply its Result, Option or ControlFlow declaration").into())
    }

    fn ty(&self, root: &str, output: &str) -> String {
        match self {
            Self::Result(error) => format!("{root}::result::Result<{output}, {error}>"),
            Self::Option => format!("{root}::option::Option<{output}>"),
            Self::ControlFlow(exit) => format!("{root}::ops::ControlFlow<{exit}, {output}>"),
        }
    }

    fn wrap(&self, root: &str, value: &str) -> String {
        let constructor = match self {
            Self::Result(_) => "result::Result::Ok",
            Self::Option => "option::Option::Some",
            Self::ControlFlow(_) => "ops::ControlFlow::Continue",
        };
        format!("{root}::{constructor}({value})")
    }
}

pub(crate) struct Transformed {
    pub body: ast::Expr,
    pub call: ast::Expr,
    pub binding: Option<ast::Pat>,
    pub return_type: Option<ast::Type>,
    pub declaration: Option<ast::Enum>,
    pub retained: Vec<ast::Use>,
}

fn exposes<'a>(
    macros: &mut Macros,
    source: &Source,
    at: &Location,
    nodes: impl Iterator<Item = &'a SyntaxNode>,
) -> Result<bool> {
    for n in nodes {
        let exposes = if let Some(call) = symbol::statement_macro(n.clone()) {
            if !at.available(call.syntax()) {
                continue;
            }
            macros.exposes_declarations(source, 0, &at.at(call.syntax().clone()), &call)?
        } else {
            ast::Item::can_cast(n.kind()) && at.available(n)
        };
        if exposes {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default)]
pub(crate) struct Analysis {
    macros: Macros,
    jumps: Vec<Jump>,
    exits: Vec<Exit>,
    container: Option<Container>,
    uses: Vec<String>,
    retained: Vec<ast::Use>,
    imports: Vec<(TextRange, String)>,
    bindings: Vec<(String, ast::Pat)>,
    facts: std::collections::BTreeMap<String, bool>,
    world: Option<std::rc::Rc<crate::condition::Case>>,
    names: Option<HashSet<String>>,
    direct: bool,
}

impl Analysis {
    fn new(
        source: &Source,
        location: &Location,
        region: &[SyntaxElement],
        signature: &ast::Fn,
        selected: &Selected<'_>,
        library: &mut Option<library::Library>,
    ) -> Result<Self> {
        let options = &selected.flow;
        let facts = source
            .world
            .as_deref()
            .map(|c| c.caller_facts())
            .unwrap_or_default();
        let edition = source.edition();
        let tail = crate::region::tail(region);
        let mut scope = location.clone();
        scope.region = Some(region.to_vec());
        let list = region
            .first()
            .and_then(SyntaxElement::parent)
            .and_then(ast::StmtList::cast);
        let direct = tail
            && *options == Options::default()
            && list
                .as_ref()
                .and_then(|l| l.syntax().parent())
                .and_then(|b| b.parent())
                .is_some_and(|f| ast::Fn::can_cast(f.kind()));
        let outside: Vec<_> = list
            .iter()
            .flat_map(|list| list.syntax().children())
            .filter(|n| {
                !scope.contains(&location.at(n.clone())) && !ast::AnyAttr::can_cast(n.kind())
            })
            .collect();
        let mut macros = Macros::default();
        let split = !outside.is_empty()
            && exposes(
                &mut macros,
                source,
                location,
                region.iter().filter_map(SyntaxElement::as_node),
            )?;
        if direct && !split && !exposes(&mut macros, source, location, outside.iter())? {
            return Ok(Self {
                facts,
                world: source.world.clone(),
                direct: true,
                ..Self::default()
            });
        }
        #[cfg(feature = "build")]
        let discovering = || {
            source.world.as_ref().is_some_and(|w| {
                !w.has_cargo_site() && w.sites.get().is_some_and(|s| !s.is_empty())
            })
        };
        #[cfg(feature = "build")]
        if discovering() {
            return Ok(Self::default());
        }
        let tail = tail && options.outputs.is_empty();
        let mut bindings: Vec<(String, ast::Pat)> = Vec::new();
        if !options.outputs.is_empty() {
            let end = region
                .last()
                .and_then(SyntaxElement::next_sibling_or_token)
                .ok_or("output bindings have no enclosing continuation")?;
            let mut context = location.at(end.parent().ok_or("output bindings have no scope")?);
            context.region = Some(vec![end]);
            let definitions = resolve::declarations(source)
                .into_iter()
                .map(|(_, location)| location)
                .collect::<Vec<_>>();
            for pattern in &options.outputs {
                let binding = fragment::binding(pattern, edition)?;
                if binding.ref_token().is_some() || binding.pat().is_some() {
                    return Err("an output must be a name or mutable binding".into());
                }
                let name = binding.name().ok_or("output binding has no name")?;
                let declaration = symbol::binding(&definitions, &context, name.text())?;
                if !scope.range().contains_range(declaration.range()) {
                    return Err(
                        format!("output `{name}` is declared outside the selected region").into(),
                    );
                }
                bindings.push((name.text().to_owned(), binding.into()));
            }
        }
        let imports = Imports::new(source, &scope, signature, &mut macros)?;
        #[cfg(feature = "build")]
        if discovering() {
            return Ok(Self::default());
        }
        let Exits {
            mut macros,
            jumps,
            tries,
            mut imports,
            definitions,
            ..
        } = Exits::collect(
            source,
            location,
            region,
            if split { &outside } else { &[] },
            imports,
            macros,
            !direct,
        )?;
        let root = if (!tries.is_empty() && options.propagate)
            || (!jumps.is_empty() && options.control_flow)
        {
            if library.is_none() {
                *library = Some(library::Library::for_source(
                    selected.source,
                    &selected.location,
                )?);
            }
            library.as_ref().unwrap().path.as_str()
        } else {
            "::core"
        };
        let container = if !tries.is_empty() && options.propagate {
            let [target] = tries.as_slice() else {
                return Err("selected region has several external return contexts".into());
            };
            Some(Container::of(source, target, &mut macros, root)?)
        } else {
            None
        };
        if !tries.is_empty()
            && !options.propagate
            && (!tail || options.control_flow && !jumps.is_empty())
        {
            return Err("? leaves the selected region; enable propagate".into());
        }
        if !options.control_flow
            && let Some(jump) = jumps
                .iter()
                .find(|jump| !matches!(jump.action, Action::Return) || !tail || container.is_some())
        {
            let site = macros.parents(jump.view).last().unwrap_or(&jump.location);
            return Err(format!(
                "`{}` at {:?} can {} outside the selected region; enable control_flow",
                site.node,
                site.range(),
                jump.action.expression(None)
            )
            .into());
        }
        let mut exits = Vec::<Exit>::new();
        if options.control_flow {
            for jump in &jumps {
                if !exits.iter().any(|e| e.matches(&jump.action, &jump.target)) {
                    let ty = jump
                        .value_type(source, &jumps, &mut macros, &imports, root)?
                        .map(|ty| {
                            lifetime::output(ty, signature, &jump.location).map_err(|e| {
                                let sites = jumps
                                    .iter()
                                    .filter(|j| jump.same_exit(j))
                                    .map(|j| {
                                        let at =
                                            macros.parents(j.view).last().unwrap_or(&j.location);
                                        format!("`{}` at {:?}", at.node, at.range())
                                    })
                                    .collect::<Vec<_>>();
                                format!("{}: {e}", sites.join(", "))
                            })
                        })
                        .transpose()?;
                    exits.push(Exit {
                        action: jump.action.clone(),
                        target: jump.target.clone(),
                        ty,
                        guard: String::new(),
                    });
                }
            }
        }
        let mut changes = Vec::new();
        let retained = imports.partition(region, &mut changes, &definitions)?;
        let (macros, names) = {
            let names = region
                .first()
                .filter(|_| needs_names(!exits.is_empty(), !bindings.is_empty(), region))
                .map(|first| macros.binding_names(source, location, first.text_range()))
                .transpose()?;
            macros.finish();
            (macros, names)
        };
        Ok(Self {
            facts,
            world: source.world.clone(),
            macros,
            jumps,
            exits,
            container,
            uses: imports.uses,
            retained,
            imports: changes,
            bindings,
            names,
            direct: false,
        })
    }

    fn encode(&self, contract: &Contract) -> Result<Vec<Vec<Edit>>> {
        let mut views = vec![Vec::new()];
        for jump in &self.jumps {
            let Some(exit) = contract
                .exits
                .iter()
                .find(|e| e.matches(&jump.action, &jump.target))
            else {
                continue;
            };
            if views.len() <= jump.view {
                views.resize_with(jump.view + 1, Vec::new);
            }
            let edits = &mut views[jump.view];
            let node = &jump.location.node;
            let keyword = node
                .children_with_tokens()
                .filter_map(|e| e.into_token())
                .find(|t| {
                    matches!(
                        t.kind(),
                        ra_ap_syntax::T![return]
                            | ra_ap_syntax::T![break]
                            | ra_ap_syntax::T![continue]
                    )
                })
                .ok_or("control-flow expression has no keyword")?;
            let operand = node.children().find_map(ast::Expr::cast);
            let wrapped = contract.wrap_exit(exit, "#");
            if let Some(label) = node.children().find_map(ast::Lifetime::cast) {
                for token in label
                    .syntax()
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                {
                    Edit::at(edits, token).value.clear();
                }
            }
            if let Some(operand) = operand {
                if keyword.kind() != ra_ap_syntax::T![return] {
                    Edit::at(edits, keyword).value = "return".to_owned();
                }
                let (open, close) = wrapped
                    .split_once('#')
                    .ok_or("exit variant has no value slot")?;
                let first = operand
                    .syntax()
                    .first_token()
                    .ok_or("exit value has no tokens")?;
                let last = operand
                    .syntax()
                    .last_token()
                    .ok_or("exit value has no tokens")?;
                Edit::at(edits, first).before.push_str(open);
                Edit::at(edits, last).after.insert_str(0, close);
            } else {
                Edit::at(edits, keyword).value = format!("return {}", wrapped.replace('#', "()"));
            }
        }
        Ok(views)
    }

    pub fn render(
        &self,
        edition: ra_ap_syntax::Edition,
        region: &[SyntaxElement],
        signature: &ast::Fn,
        call: ast::Expr,
        contract: &Contract,
        writes: &[(TextRange, String)],
    ) -> Result<Transformed> {
        let exits = &contract.exits;
        let container = &contract.container;
        let bindings = &self.bindings;
        if self.direct && contract.uses.is_empty() && writes.is_empty() {
            return Ok(Transformed {
                body: fragment::block(region, edition)?,
                call,
                binding: None,
                return_type: None,
                declaration: None,
                retained: Vec::new(),
            });
        }
        let name = &contract.name;
        let declaration = if exits.len() > 1 {
            let parameters = exits
                .iter()
                .filter(|exit| exit.ty.is_some())
                .map(|exit| format!("{}{}Value", exit.guard, exit.action.name()))
                .collect::<Vec<_>>();
            let generics = if parameters.is_empty() {
                String::new()
            } else {
                format!("<{}>", parameters.join(", "))
            };
            let variants = exits
                .iter()
                .map(|exit| {
                    let variant = exit.action.name();
                    if exit.ty.is_some() {
                        format!("{}{variant}({variant}Value)", exit.guard)
                    } else {
                        format!("{}{variant}", exit.guard)
                    }
                })
                .collect::<Vec<_>>()
                .join(",\n    ");
            let visibility = signature
                .visibility()
                .map(|visibility| format!("{visibility} "))
                .unwrap_or_default();
            Some(fragment::one::<ast::Enum>(&fragment::file(
                &format!("{visibility}enum {name}{generics} {{\n    {variants},\n}}"),
                edition,
            )?)?)
        } else {
            None
        };
        let prefix = if region.first().is_some_and(|element| {
            element.kind() == SyntaxKind::WHITESPACE && element.to_string().contains('\n')
        }) {
            String::new()
        } else {
            let indentation = region
                .iter()
                .find_map(SyntaxElement::as_node)
                .map(fragment::indentation)
                .unwrap_or_default();
            format!("\n{indentation}")
        };
        let mut contents = region.iter().map(ToString::to_string).collect::<String>();
        let mut edits = self.imports.clone();
        edits.extend_from_slice(writes);
        let start = region
            .first()
            .ok_or("empty extraction region")?
            .text_range()
            .start();
        edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start()));
        for (r, text) in edits {
            contents.replace_range(std::ops::Range::<usize>::from(r - start), &text);
        }
        let uses = contract.uses.join("\n");
        let body = fragment::expression(&format!("{{{uses}{prefix}{contents}}}"), edition)?;
        let elements = body
            .syntax()
            .children()
            .find_map(ast::StmtList::cast)
            .ok_or("extracted body has no statements")?
            .syntax()
            .children_with_tokens()
            .skip(1)
            .take_while(|element| element.kind() != ra_ap_syntax::T!['}'])
            .collect::<Vec<_>>();
        let mut body = fragment::block(&elements, edition)?;
        let mut output = signature
            .ret_type()
            .and_then(|ret| ret.ty())
            .map(|ty| ty.to_string())
            .unwrap_or_else(|| "()".to_owned());
        let block =
            ast::BlockExpr::cast(body.syntax().clone()).ok_or("extracted body is not a block")?;
        let list = block
            .stmt_list()
            .ok_or("extracted body has no statements")?;
        let mut value = list
            .tail_expr()
            .map(|expression| fragment::indent(expression.syntax(), "").to_string())
            .unwrap_or_else(|| "()".to_owned());
        let result = has_tail_value(region);
        if !bindings.is_empty() {
            let mut values = Vec::new();
            if result {
                values.push(fragment::expression(&value, edition)?);
            }
            values.extend(
                bindings
                    .iter()
                    .map(|(name, _)| fragment::expression(name, edition))
                    .collect::<Result<Vec<_>>>()?,
            );
            value = match values.as_slice() {
                [value] => value.to_string(),
                _ => make::expr_tuple(values).to_string(),
            };
        }
        let root = contract.root();
        let mut call = call.to_string();
        if !exits.is_empty() {
            let ty = &contract.ty;
            output = format!("{root}::ops::ControlFlow<{ty}, {output}>");
            value = format!("{root}::ops::ControlFlow::Continue({value})");
        }
        if let Some(container) = container {
            output = container.ty(root, &output);
            value = container.wrap(root, &value);
            call.push('?');
        }
        let mut fresh = contract.names.bindings();
        let val = fresh("value");
        if !exits.is_empty() {
            let mut arms = vec![format!(
                "{root}::ops::ControlFlow::Continue({val}) => {val}"
            )];
            for exit in exits {
                let binding = exit.ty.as_ref().map(|_| val.as_str());
                let pattern = if declaration.is_some() {
                    let variant = format!("{name}::{}", exit.action.name());
                    if binding.is_some() {
                        format!("{variant}({val})")
                    } else {
                        variant
                    }
                } else if binding.is_some() {
                    val.clone()
                } else {
                    "()".to_owned()
                };
                arms.push(format!(
                    "{}{root}::ops::ControlFlow::Break({pattern}) => {}",
                    exit.guard,
                    exit.action.expression(binding)
                ));
            }
            call = format!("match {call} {{\n    {},\n}}", arms.join(",\n    "));
        }
        let transformed = !exits.is_empty() || container.is_some();
        if (transformed || !bindings.is_empty()) && !diverges(block.syntax()) {
            let (editor, _) = SyntaxEditor::new(body.syntax().clone());
            let value = fragment::expression(&value, edition)?;
            let value = fragment::indent(value.syntax(), "    ");
            if let Some(tail) = list.tail_expr()
                && (bindings.is_empty() || result)
            {
                editor.replace(tail.syntax(), value);
            } else {
                if let Some(tail) = list.tail_expr() {
                    editor.replace(tail.syntax(), make::expr_stmt(tail.clone()).syntax());
                }
                let close = list
                    .r_curly_token()
                    .ok_or("extracted body has no closing brace")?;
                if let Some(space) = close
                    .prev_sibling_or_token()
                    .filter(|element| element.kind() == SyntaxKind::WHITESPACE)
                {
                    editor.delete(space);
                }
                editor.insert_all(
                    Position::before(close),
                    vec![
                        make::tokens::whitespace("\n    ").into(),
                        value.into(),
                        make::tokens::whitespace("\n").into(),
                    ],
                );
            }
            body = ast::Expr::cast(editor.finish().new_root().clone())
                .ok_or("extracted body is not an expression")?;
        }
        let binding = if bindings.is_empty() {
            None
        } else if result {
            let patterns = bindings
                .iter()
                .map(|(name, _)| fresh(&format!("_{}", name.trim_start_matches("r#"))))
                .collect::<Vec<_>>()
                .join(", ");
            call = format!("match {call} {{ ({val}, {patterns}) => {val} }}");
            None
        } else {
            Some(match bindings.as_slice() {
                [(_, binding)] => binding.clone(),
                _ => make::tuple_pat(bindings.iter().map(|(_, binding)| binding.clone())).into(),
            })
        };
        Ok(Transformed {
            retained: self.retained.clone(),
            body,
            call: fragment::expression(&call, edition)?,
            binding,
            return_type: transformed
                .then(|| fragment::ty(&output, edition))
                .transpose()?,
            declaration,
        })
    }
}

pub(super) fn has_tail_value(region: &[SyntaxElement]) -> bool {
    region
        .iter()
        .rfind(|element| !element.kind().is_trivia())
        .and_then(SyntaxElement::as_node)
        .is_some_and(|node| ast::Expr::can_cast(node.kind()) && !diverges(node))
}

fn needs_names(exits: bool, outputs: bool, region: &[SyntaxElement]) -> bool {
    exits || outputs && has_tail_value(region)
}

fn diverges(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::RETURN_EXPR | SyntaxKind::BREAK_EXPR | SyntaxKind::CONTINUE_EXPR => true,
        SyntaxKind::STMT_LIST | SyntaxKind::EXPR_STMT => {
            node.children().last().is_some_and(|node| diverges(&node))
        }
        SyntaxKind::BLOCK_EXPR => ast::BlockExpr::cast(node.clone()).is_some_and(|block| {
            block.modifier().is_none()
                && block
                    .stmt_list()
                    .is_some_and(|list| diverges(list.syntax()))
        }),
        SyntaxKind::IF_EXPR => ast::IfExpr::cast(node.clone()).is_some_and(|expression| {
            expression
                .then_branch()
                .is_some_and(|branch| diverges(branch.syntax()))
                && expression.else_branch().is_some_and(|branch| match branch {
                    ast::ElseBranch::Block(block) => diverges(block.syntax()),
                    ast::ElseBranch::IfExpr(expression) => diverges(expression.syntax()),
                })
        }),
        SyntaxKind::MATCH_EXPR => ast::MatchExpr::cast(node.clone())
            .and_then(|expression| expression.match_arm_list())
            .is_some_and(|list| {
                list.arms().next().is_some()
                    && list.arms().all(|arm| {
                        arm.expr()
                            .is_some_and(|expression| diverges(expression.syntax()))
                    })
            }),
        _ => false,
    }
}

fn return_type(location: &Location) -> Option<ast::Type> {
    if let Some(function) = ast::Fn::cast(location.node.clone()) {
        function
            .ret_type()
            .and_then(|ret| ret.ty())
            .or_else(|| fragment::ty("()", location.edition).ok())
    } else if let Some(closure) = ast::ClosureExpr::cast(location.node.clone()) {
        closure.ret_type().and_then(|ret| ret.ty())
    } else {
        resolve::expected_type(location)
    }
}

fn camel(name: &str) -> String {
    name.trim_start_matches('\'')
        .trim_start_matches("r#")
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut characters = part.chars();
            characters
                .next()
                .map(|first| first.to_uppercase().chain(characters).collect::<String>())
                .unwrap_or_default()
        })
        .collect()
}

impl Exit {
    fn matches(&self, action: &Action, target: &Location) -> bool {
        std::mem::discriminant(&self.action) == std::mem::discriminant(action)
            && self.target.same(target)
    }
}

#[derive(Default)]
pub(crate) struct Contract {
    root: String,
    pub(crate) import: Option<String>,
    name: String,
    ty: String,
    exits: Vec<Exit>,
    container: Option<Container>,
    uses: Vec<String>,
    names: Names,
}

impl Contract {
    fn root(&self) -> &str {
        if self.root.is_empty() {
            "::core"
        } else {
            &self.root
        }
    }

    fn wrap_exit(&self, exit: &Exit, operand: &str) -> String {
        let value = if self.exits.len() == 1 {
            operand.into()
        } else {
            let variant = format!("{}::{}", self.name, exit.action.name());
            if exit.ty.is_some() {
                format!("{variant}({operand})")
            } else {
                variant
            }
        };
        let root = self.root();
        let jump = format!("{root}::ops::ControlFlow::Break({value})");
        self.container
            .as_ref()
            .map_or_else(|| jump.clone(), |c| c.wrap(root, &jump))
    }
}

#[derive(Default)]
struct Names(HashSet<String>);

impl Names {
    fn collect(&mut self, node: &SyntaxNode) {
        self.0.extend(
            node.descendants_with_tokens()
                .filter_map(|e| e.into_token())
                .filter(|t| t.kind() == SyntaxKind::IDENT)
                .map(|t| resolve::ident(t.text()).to_owned()),
        );
    }

    fn sources(&mut self, source: &Source) {
        let mut pending = vec![source];
        let mut seen = HashSet::new();
        while let Some(source) = pending.pop() {
            if seen.insert(std::ptr::from_ref(source)) {
                for root in source.roots() {
                    self.collect(&root.node);
                }
                pending.extend(source.dependencies.iter().map(|(_, dep)| dep.as_ref()));
            }
        }
    }

    fn bindings(&self) -> impl FnMut(&str) -> String {
        let mut bound = HashSet::new();
        move |base| {
            let mut name = base.to_owned();
            while self.0.contains(&name) || !bound.insert(name.clone()) {
                name.insert(0, '_');
            }
            name
        }
    }
}
