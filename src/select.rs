use ra_ap_syntax::{
    AstNode, SyntaxKind, SyntaxNode, ast,
    ast::{HasArgList, HasLoopBody, HasName},
};

use crate::{
    Declaration, Result, Source, fragment,
    region::{self, Boundary, Edge},
    resolve,
    source::Location,
};

#[derive(Clone, Debug, Default)]
pub struct Selector {
    steps: Vec<Step>,
}

#[derive(Clone, Debug)]
enum Step {
    Cfg(String),
    Find(Matcher),
    Part(Part),
    Region(Boundary, Boundary),
    Has(Selector),
    And(Selector),
    Not(Selector),
    Or(Selector, Selector),
    Child(Selector),
    Trait(String),
    Type(String),
    References(String),
    Symbol(String),
    Declaration(Declaration),
}

#[derive(Clone, Debug)]
enum Part {
    Field(String),
    Parameter(String),
    Argument(Parameter),
    Attribute(String),
    Body,
    Value,
    Condition,
}

#[derive(Clone, Debug)]
enum Matcher {
    Item(String),
    Import(String),
    Implementation(String),
    Call(String),
    Record(String),
    Pattern(String),
    Arm(String, Option<ast::MatchGuard>),
    Binding(String),
    Macro(String),
    Variant(String),
    Generic(String),
    Kind(SyntaxKind),
}

#[derive(Clone, Debug)]
pub enum Parameter {
    Name(String),
    Declaration(Declaration),
}

impl From<&str> for Parameter {
    fn from(name: &str) -> Self {
        Self::Name(name.into())
    }
}

impl From<&String> for Parameter {
    fn from(name: &String) -> Self {
        Self::Name(name.clone())
    }
}

impl From<&Declaration> for Parameter {
    fn from(declaration: &Declaration) -> Self {
        Self::Declaration(declaration.clone())
    }
}

pub fn root() -> Selector {
    Selector::default()
}
pub fn item(name: &str) -> Selector {
    root().item(name)
}
pub fn call(name: &str) -> Selector {
    root().call(name)
}
pub fn arm(variant: &str) -> Selector {
    root().arm(variant)
}

impl Selector {
    pub fn cfg(self, predicate: &str) -> Self {
        self.step(Step::Cfg(predicate.to_owned()))
    }

    pub(crate) fn conditional(&self) -> bool {
        self.steps.iter().any(|step| match step {
            Step::Cfg(_)
            | Step::Type(_)
            | Step::Trait(_)
            | Step::Symbol(_)
            | Step::Part(Part::Argument(_)) => true,
            Step::Has(s) | Step::And(s) | Step::Not(s) | Step::Child(s) => s.conditional(),
            Step::Or(l, r) => l.conditional() || r.conditional(),
            Step::Region(a, b) => a.conditional() || b.conditional(),
            _ => false,
        })
    }
    fn step(mut self, step: Step) -> Self {
        self.steps.push(step);
        self
    }
    fn find(self, matcher: Matcher) -> Self {
        self.step(Step::Find(matcher))
    }

    pub fn item(self, name: &str) -> Self {
        self.find(Matcher::Item(name.to_owned()))
    }
    pub fn call(self, name: &str) -> Self {
        self.find(Matcher::Call(name.to_owned()))
    }
    pub fn import(self, name: &str) -> Self {
        self.find(Matcher::Import(name.to_owned()))
    }
    pub fn implementation(self, ty: &str) -> Self {
        self.find(Matcher::Implementation(ty.to_owned()))
    }
    pub fn record(self, name: &str) -> Self {
        self.find(Matcher::Record(name.to_owned()))
    }
    pub fn pattern(self, name: &str) -> Self {
        self.find(Matcher::Pattern(name.to_owned()))
    }
    pub fn arm(self, variant: &str) -> Self {
        self.find(Matcher::Arm(variant.to_owned(), None))
    }
    pub fn binding(self, name: &str) -> Self {
        self.find(Matcher::Binding(name.to_owned()))
    }
    pub fn macro_call(self, name: &str) -> Self {
        self.find(Matcher::Macro(name.to_owned()))
    }
    pub fn attribute(self, name: &str) -> Self {
        self.step(Step::Part(Part::Attribute(name.to_owned())))
    }
    pub fn variant(self, name: &str) -> Self {
        self.find(Matcher::Variant(name.to_owned()))
    }
    pub fn generic(self, name: &str) -> Self {
        self.find(Matcher::Generic(name.to_owned()))
    }
    pub fn for_loop(self) -> Self {
        self.find(Matcher::Kind(SyntaxKind::FOR_EXPR))
    }
    pub fn while_loop(self) -> Self {
        self.find(Matcher::Kind(SyntaxKind::WHILE_EXPR))
    }
    pub fn loop_expr(self) -> Self {
        self.find(Matcher::Kind(SyntaxKind::LOOP_EXPR))
    }
    pub fn if_expr(self) -> Self {
        self.find(Matcher::Kind(SyntaxKind::IF_EXPR))
    }
    pub fn match_expr(self) -> Self {
        self.find(Matcher::Kind(SyntaxKind::MATCH_EXPR))
    }
    pub fn closure(self) -> Self {
        self.find(Matcher::Kind(SyntaxKind::CLOSURE_EXPR))
    }
    pub fn field(self, name: &str) -> Self {
        self.step(Step::Part(Part::Field(name.to_owned())))
    }
    pub fn parameter(self, name: &str) -> Self {
        self.step(Step::Part(Part::Parameter(name.to_owned())))
    }
    pub fn argument(self, parameter: impl Into<Parameter>) -> Self {
        self.step(Step::Part(Part::Argument(parameter.into())))
    }
    pub fn body(self) -> Self {
        self.step(Step::Part(Part::Body))
    }
    pub fn condition(self) -> Self {
        self.step(Step::Part(Part::Condition))
    }
    pub fn value(self) -> Self {
        self.step(Step::Part(Part::Value))
    }
    pub fn region(self, start: Boundary, end: Boundary) -> Self {
        self.step(Step::Region(start, end))
    }
    pub fn before(self) -> Boundary {
        Boundary::new(self, Edge::Before)
    }
    pub fn after(self) -> Boundary {
        Boundary::new(self, Edge::After)
    }
    pub fn start(self) -> Boundary {
        Boundary::new(self, Edge::Start)
    }
    pub fn end(self) -> Boundary {
        Boundary::new(self, Edge::End)
    }
    pub fn has(self, query: Selector) -> Self {
        self.step(Step::Has(query))
    }
    pub fn and(self, query: Selector) -> Self {
        self.step(Step::And(query))
    }
    pub fn not(self, query: Selector) -> Self {
        self.step(Step::Not(query))
    }
    pub fn or(self, query: Selector) -> Self {
        root().step(Step::Or(self, query))
    }
    pub fn child(self, query: Selector) -> Self {
        self.step(Step::Child(query))
    }
    pub fn implementing(self, name: &str) -> Self {
        self.step(Step::Trait(name.to_owned()))
    }
    pub fn of_type(self, ty: &str) -> Self {
        self.step(Step::Type(ty.to_owned()))
    }
    pub fn references(self, name: &str) -> Self {
        self.step(Step::References(name.to_owned()))
    }
    pub fn symbol(self, name: &str) -> Self {
        self.step(Step::Symbol(name.to_owned()))
    }
    pub fn declared_by(self, declaration: &Declaration) -> Self {
        self.step(Step::Declaration(declaration.clone()))
    }

    pub(crate) fn resolve(&self, source: &Source, scopes: &[Location]) -> Result<Vec<Location>> {
        if source.world.is_none()
            && (self.conditional() || scopes.iter().any(|s| !s.conditions.is_empty()))
        {
            return in_cases(source, scopes, |s, loc| {
                self.resolve(s, std::slice::from_ref(loc))
            });
        }
        let mut current = scopes.to_vec();
        for step in &self.steps {
            let mut next = Vec::new();
            for scope in &current {
                let within = |query: &Selector| query.resolve(source, std::slice::from_ref(scope));
                if scope.symbol.is_some() && !matches!(step, Step::Declaration(_)) {
                    return Err("a symbol must be the final object in a selector".into());
                }
                match step {
                    Step::Cfg(p) => {
                        let p = crate::condition::Predicate::parse(p, source.edition)?;
                        if source.world.as_ref().unwrap().enabled(&scope.krate, &p) {
                            next.push(scope.clone());
                        }
                    }
                    Step::Find(matcher) => {
                        let matcher = matcher.prepare(source.edition)?;
                        next.extend(
                            scope
                                .descendants()
                                .into_iter()
                                .filter(|n| matcher.matches(n)),
                        );
                    }
                    Step::Part(part) => match &scope.region {
                        Some(range) => {
                            for n in range.iter().filter_map(|e| e.as_node()) {
                                part.select(source, &scope.at(n.clone()), &mut next)?;
                            }
                        }
                        None => part.select(source, scope, &mut next)?,
                    },
                    Step::Region(start, end) => {
                        next.push(region::select(source, scope, start, end)?);
                    }
                    Step::Has(query) => {
                        if !within(query)?.is_empty() {
                            next.push(scope.clone());
                        }
                    }
                    Step::And(query) | Step::Not(query) => {
                        let matches = within(query)?.iter().any(|node| node.same(scope));
                        if matches != matches!(step, Step::Not(_)) {
                            next.push(scope.clone());
                        }
                    }
                    Step::Or(left, right) => {
                        next.extend(within(left)?);
                        next.extend(within(right)?);
                    }
                    Step::Child(query) => {
                        next.extend(within(query)?.into_iter().filter(|node| {
                            node.ancestors()
                                .into_iter()
                                .skip(1)
                                .find(|ancestor| {
                                    ancestor == &scope.node
                                        || (resolve::is_object(ancestor.kind())
                                            && !ast::MacroCall::can_cast(ancestor.kind())
                                            && scope
                                                .range()
                                                .contains_range(node.at(ancestor.clone()).range()))
                                })
                                .is_some_and(|parent| parent == scope.node)
                        }));
                    }
                    Step::Trait(name) => {
                        let expected = fragment::ty(name, source.edition)?;
                        let mut owners = scope.ancestors().into_iter().filter(|node| {
                            ast::Item::can_cast(node.kind())
                                && !ast::MacroCall::can_cast(node.kind())
                        });
                        let implementation = owners.next().and_then(|owner| {
                            ast::Impl::cast(owner)
                                .or_else(|| owners.next().and_then(ast::Impl::cast))
                        });
                        if let Some(implementation) = implementation
                            && let Some(ty) = implementation.trait_()
                            && resolve::types_equal(
                                source,
                                &scope.at(implementation.syntax().clone()),
                                &ty,
                                &expected,
                            )?
                        {
                            next.push(scope.clone());
                        }
                    }
                    Step::Type(text) => {
                        let expected = fragment::ty(text, source.edition)?;
                        if let Some(ty) = scope.object().and_then(resolve::node_type)
                            && resolve::types_equal(source, scope, &ty, &expected)?
                        {
                            next.push(scope.clone());
                        }
                    }
                    Step::References(text) => {
                        let expected = fragment::expression(text, source.edition)?;
                        if !matches!(expected, ast::Expr::PathExpr(_) | ast::Expr::FieldExpr(_)) {
                            return Err("a reference query requires a named path or field".into());
                        }
                        let expected = fragment::spelling(expected.syntax());
                        if scope.descendants().iter().any(|location| {
                            matches!(
                                location.node.kind(),
                                SyntaxKind::PATH_EXPR | SyntaxKind::FIELD_EXPR
                            ) && fragment::spelling(&location.node) == expected
                                && location.available(&location.node)
                        }) {
                            next.push(scope.clone());
                        }
                    }
                    Step::Symbol(name) => {
                        let path = fragment::path(name, source.edition)?;
                        let mut location = scope.clone();
                        location.symbol = Some(resolve::path_name(&path));
                        location.declaration = None;
                        next.push(location);
                    }
                    Step::Declaration(declaration) => {
                        let mut location = if scope.symbol.is_some() {
                            scope.clone()
                        } else if let Some(n) = scope.object().filter(|n| arguments(n).is_some()) {
                            scope.at(n.clone())
                        } else {
                            continue;
                        };
                        location.declaration = Some(Box::new(declaration.location.clone()));
                        next.push(location);
                    }
                }
            }
            current.clear();
            for candidate in next {
                if candidate.available(&candidate.node)
                    && !current.iter_mut().any(|old| old.merge(&candidate))
                {
                    current.push(candidate);
                }
            }
        }
        Ok(current)
    }
}

pub(crate) fn in_cases(
    source: &Source,
    scopes: &[Location],
    mut query: impl FnMut(&Source, &Location) -> Result<Vec<Location>>,
) -> Result<Vec<Location>> {
    let mut found = Vec::<Location>::new();
    for scope in scopes {
        for (facts, locations) in crate::condition::Case::each(&scope.conditions, |case| {
            #[cfg(feature = "build")]
            if !case.discover(source)? {
                return Ok(Vec::new());
            }
            let (source, location) = source.in_case(scope, case);
            let mut matches = query(&source, &location)?;
            for m in &mut matches {
                if m.symbol.is_some() {
                    m.declaration = Some(Box::new(crate::symbol::declaration(&source, m)?));
                }
            }
            Ok(matches)
        })? {
            for mut location in locations {
                location.world = None;
                location.module.clone_from(&scope.module);
                location.edition = scope.edition;
                location.conditions = vec![facts.clone()];
                if !found.iter_mut().any(|m| m.merge(&location)) {
                    found.push(location)
                }
            }
        }
    }
    Ok(found)
}

impl Part {
    fn select(&self, source: &Source, scope: &Location, out: &mut Vec<Location>) -> Result<()> {
        if let Some(expr) = ast::ExprStmt::cast(scope.node.clone()).and_then(|s| s.expr()) {
            return self.select(source, &scope.at(expr.syntax().clone()), out);
        }
        let node = &scope.node;
        match self {
            Self::Body => out.extend(body(node).map(|n| scope.at(n))),
            Self::Value => out.extend(value(node).map(|e| scope.at(e.syntax().clone()))),
            Self::Condition => out.extend(condition(node).map(|e| scope.at(e.syntax().clone()))),
            Self::Field(name) => out.extend(resolve::fields(source, scope, name)?),
            Self::Argument(name) => {
                if arguments(node).is_some() {
                    out.extend(resolve::argument(source, scope, name)?);
                }
            }
            Self::Parameter(name) => {
                if let Some(list) = node.children().find_map(ast::ParamList::cast) {
                    for p in list.params() {
                        if p.pat().is_some_and(|pat| {
                            resolve::pattern_names(&pat)
                                .iter()
                                .any(|n| resolve::ident(n) == resolve::ident(name))
                        }) {
                            out.push(scope.at(p.syntax().clone()));
                        }
                    }
                    if name == "self"
                        && let Some(p) = list.self_param()
                    {
                        out.push(scope.at(p.syntax().clone()));
                    }
                }
            }
            Self::Attribute(text) => {
                let path = fragment::path(text, source.edition)
                    .ok()
                    .map(|p| resolve::path_text(&p));
                let expected = if path.is_none() {
                    let parsed = fragment::file(&format!("#[{text}] struct S;"), source.edition)?;
                    fragment::one::<ast::Attr>(&parsed)?.meta()
                } else {
                    None
                };
                for attr in node.children().filter_map(ast::Attr::cast) {
                    if attr.meta().is_some_and(|m| {
                        expected
                            .as_ref()
                            .is_some_and(|e| fragment::equivalent(m.syntax(), e.syntax()))
                            || path.as_ref().is_some_and(|name| {
                                m.simple_name().is_some_and(|s| s == *name)
                                    || m.path().is_some_and(|p| resolve::matches_path(&p, name))
                            })
                    }) {
                        out.push(scope.at(attr.syntax().clone()));
                    }
                }
            }
        };
        Ok(())
    }
}

impl Matcher {
    fn prepare(&self, edition: ra_ap_syntax::Edition) -> Result<Self> {
        let mut matcher = self.clone();
        match &mut matcher {
            Self::Item(name)
            | Self::Import(name)
            | Self::Call(name)
            | Self::Record(name)
            | Self::Macro(name) => *name = resolve::symbol(name, edition)?,
            Self::Pattern(text) => {
                *text = fragment::pattern(text, edition)
                    .map(|p| fragment::spelling(p.syntax()))
                    .or_else(|_| resolve::symbol(text, edition))?;
            }
            Self::Implementation(ty) => {
                *ty = fragment::spelling(fragment::ty(ty, edition)?.syntax())
            }
            Self::Arm(pattern, guard) => {
                let arm = fragment::arm(&format!("{pattern} => ()"), edition)?;
                *guard = arm.guard();
                *pattern = fragment::spelling(arm.pat().ok_or("arm has no pattern")?.syntax());
            }
            Self::Binding(name) | Self::Variant(name) => {
                *name = fragment::name(name, edition)?.text().to_string()
            }
            Self::Generic(name) => {
                fragment::signature(&format!("fn f<{name}>()"), edition)?;
            }
            Self::Kind(_) => {}
        }
        Ok(matcher)
    }

    fn matches(&self, location: &Location) -> bool {
        let node = &location.node;
        match self {
            Self::Kind(kind) => node.kind() == *kind,
            Self::Item(expected) => {
                ast::Item::can_cast(node.kind())
                    && node
                        .children()
                        .any(|child| ast::Name::can_cast(child.kind()))
                    && resolve::matches_name(&resolve::qualified(location), expected)
            }
            Self::Implementation(expected) => ast::Impl::cast(node.clone())
                .and_then(|implementation| implementation.self_ty())
                .is_some_and(|ty| fragment::spelling(ty.syntax()) == *expected),
            Self::Call(expected) => {
                resolve::call_name(node).is_some_and(|name| resolve::matches_name(&name, expected))
            }
            Self::Import(expected) => ast::UseTree::cast(node.clone()).is_some_and(|tree| {
                resolve::matches_name(&resolve::import_path(&tree), expected)
                    || tree
                        .rename()
                        .and_then(|rename| rename.name())
                        .is_some_and(|name| name.text() == expected)
            }),
            Self::Record(expected) => ast::RecordExpr::cast(node.clone())
                .and_then(|record| record.path())
                .is_some_and(|path| resolve::matches_path(&path, expected)),
            Self::Pattern(expected) => ast::Pat::cast(node.clone()).is_some_and(|pat| {
                fragment::spelling(node) == *expected
                    || match pat {
                        ast::Pat::RecordPat(p) => p.path(),
                        ast::Pat::TupleStructPat(p) => p.path(),
                        ast::Pat::PathPat(p) => p.path(),
                        _ => None,
                    }
                    .is_some_and(|p| resolve::matches_path(&p, expected))
            }),
            Self::Arm(expected, guard) => ast::MatchArm::cast(node.clone())
                .filter(|a| {
                    guard.as_ref().is_none_or(|g| {
                        a.guard()
                            .is_some_and(|actual| fragment::equivalent(actual.syntax(), g.syntax()))
                    })
                })
                .and_then(|arm| arm.pat())
                .is_some_and(|pattern| {
                    fragment::spelling(pattern.syntax()) == *expected
                        || pattern
                            .syntax()
                            .descendants()
                            .filter_map(ast::Path::cast)
                            .any(|path| resolve::matches_path(&path, expected))
                }),
            Self::Binding(name) => ast::IdentPat::cast(node.clone())
                .and_then(|binding| binding.name())
                .is_some_and(|binding| binding.text() == name),
            Self::Macro(expected) => macro_call(node)
                .and_then(|call| call.path())
                .is_some_and(|path| resolve::matches_path(&path, expected)),
            Self::Variant(name) => ast::Variant::cast(node.clone())
                .and_then(|variant| variant.name())
                .is_some_and(|variant| variant.text() == name),
            Self::Generic(name) => {
                matches!(
                    node.kind(),
                    SyntaxKind::TYPE_PARAM | SyntaxKind::CONST_PARAM | SyntaxKind::LIFETIME_PARAM
                ) && node.children().any(|child| {
                    matches!(child.kind(), SyntaxKind::NAME | SyntaxKind::LIFETIME)
                        && child.to_string() == *name
                })
            }
        }
    }
}

pub(crate) fn macro_call(node: &SyntaxNode) -> Option<ast::MacroCall> {
    let wrapped = |kind| {
        matches!(
            kind,
            SyntaxKind::MACRO_EXPR | SyntaxKind::MACRO_PAT | SyntaxKind::MACRO_TYPE
        )
    };
    if wrapped(node.kind()) {
        node.children().find_map(ast::MacroCall::cast)
    } else {
        ast::MacroCall::cast(node.clone())
            .filter(|_| !node.parent().is_some_and(|p| wrapped(p.kind())))
    }
}

pub(crate) fn body(node: &SyntaxNode) -> Option<SyntaxNode> {
    let expr: ast::Expr = ra_ap_syntax::match_ast! {match node {
        ast::Fn(f) => f.body()?.into(),
        ast::AnyHasLoopBody(l) => l.loop_body()?.into(),
        ast::ClosureExpr(c) => c.body()?,
        ast::MatchArm(a) => a.expr()?,
        _ => return None,
    }};
    Some(expr.syntax().clone())
}

pub(crate) fn value(node: &SyntaxNode) -> Option<ast::Expr> {
    ra_ap_syntax::match_ast! {
        match (resolve::binding_owner(node)) {
            ast::RecordExprField(field) => field.expr(),
            ast::ExprStmt(stmt) => stmt.expr(),
            ast::LetStmt(stmt) => stmt.initializer(),
            ast::Const(item) => item.body(),
            ast::Static(item) => item.body(),
            ast::ConstParam(param) => param.default_val()?.expr(),
            ast::Variant(variant) => variant.const_arg()?.expr(),
            _ => None,
        }
    }
}

pub(crate) fn condition(node: &SyntaxNode) -> Option<ast::Expr> {
    ra_ap_syntax::match_ast! {
        match node {
            ast::IfExpr(it) => it.condition(),
            ast::WhileExpr(it) => it.condition(),
            ast::ForExpr(it) => it.iterable(),
            ast::MatchArm(it) => it.guard()?.condition(),
            ast::MatchGuard(it) => it.condition(),
            _ => None,
        }
    }
}

pub(crate) fn arguments(node: &SyntaxNode) -> Option<ast::ArgList> {
    ast::AnyHasArgList::cast(node.clone())?.arg_list()
}

pub(crate) fn tuple(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        SyntaxKind::TUPLE_EXPR | SyntaxKind::TUPLE_PAT | SyntaxKind::TUPLE_TYPE
    )
}

pub(crate) fn field_list(node: &SyntaxNode) -> Option<SyntaxNode> {
    if tuple(node)
        || matches!(
            node.kind(),
            SyntaxKind::TUPLE_STRUCT_PAT | SyntaxKind::SLICE_PAT
        )
    {
        return Some(node.clone());
    }
    node.children()
        .find(|n| {
            ast::FieldList::can_cast(n.kind())
                || matches!(
                    n.kind(),
                    SyntaxKind::RECORD_EXPR_FIELD_LIST | SyntaxKind::RECORD_PAT_FIELD_LIST
                )
        })
        .or_else(|| {
            ast::TypeAlias::cast(node.clone())?
                .ty()
                .filter(|t| matches!(t, ast::Type::TupleType(_)))
                .map(|t| t.syntax().clone())
        })
}

pub(crate) fn item_list(node: &SyntaxNode) -> Option<SyntaxNode> {
    let body = body(node).unwrap_or_else(|| node.clone());
    std::iter::once(body.clone())
        .chain(body.children())
        .find(|n| {
            matches!(
                n.kind(),
                SyntaxKind::SOURCE_FILE
                    | SyntaxKind::ITEM_LIST
                    | SyntaxKind::ASSOC_ITEM_LIST
                    | SyntaxKind::STMT_LIST
            )
        })
}
