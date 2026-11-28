use ra_ap_syntax::{AstNode, SyntaxKind, SyntaxNode, T, TextRange, TextSize, ast};

use crate::{Result, Selector, Source, select, source::Location};

#[derive(Clone, Debug)]
pub struct Boundary {
    selector: Selector,
    edge: Edge,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Edge {
    Before,
    After,
    Start,
    End,
}

impl Boundary {
    pub(crate) fn conditional(&self) -> bool {
        self.selector.conditional()
    }
    pub(crate) fn new(selector: Selector, edge: Edge) -> Self {
        Self { selector, edge }
    }

    pub(crate) fn target(&self, source: &Source, scope: &Location) -> Result<(Location, Edge)> {
        let matches = self.selector.resolve(source, std::slice::from_ref(scope))?;
        let [location] = matches.as_slice() else {
            return Err(format!("boundary {self:?} matches {} objects", matches.len()).into());
        };
        Ok((location.clone(), self.edge))
    }

    fn resolve(&self, source: &Source, scope: &Location) -> Result<(Location, TextSize)> {
        let (location, edge) = self.target(source, scope)?;
        edge.resolve(&location, None)
    }
}

impl Edge {
    pub(crate) fn resolve(
        self,
        location: &Location,
        members: Option<&SyntaxNode>,
    ) -> Result<(Location, TextSize)> {
        let after = matches!(self, Edge::After | Edge::End);
        if let Some(region) = &location.region {
            let first = region.first().ok_or("selected region is empty")?;
            let last = region.last().ok_or("selected region is empty")?;
            let offset = if after {
                last.text_range().end()
            } else {
                first.text_range().start()
            };
            return Ok(point(location, location.node.clone(), offset));
        }
        let mut node = location.node.clone();
        if matches!(self, Edge::Start | Edge::End) {
            let body = select::body(&location.node).unwrap_or_else(|| location.node.clone());
            let members = members.filter(|list| {
                **list == location.node
                    || list
                        .parent()
                        .is_some_and(|p| p == location.node || p == body)
            });
            if let Some(list) = members
                .cloned()
                .or_else(|| select::item_list(&node))
                .or_else(|| select::field_list(&body))
                .or_else(|| {
                    body.children().find(|n| {
                        matches!(n.kind(), SyntaxKind::ARG_LIST | SyntaxKind::MATCH_ARM_LIST)
                    })
                })
            {
                let offset = if after {
                    list.last_child_or_token()
                        .and_then(|element| element.into_token())
                        .filter(|token| closing(token.kind()))
                        .map_or(list.text_range().end(), |token| token.text_range().start())
                } else {
                    list.children_with_tokens()
                        .filter(|e| {
                            e.kind() == SyntaxKind::SHEBANG
                                || e.as_node()
                                    .and_then(|n| ast::AnyAttr::cast(n.clone()))
                                    .is_some_and(|a| a.kind().is_inner())
                        })
                        .last()
                        .or_else(|| list.children_with_tokens().find(|e| opening(e.kind())))
                        .map_or(list.text_range().start(), |e| e.text_range().end())
                };
                return Ok(point(location, list, offset));
            }
            node = body;
        }
        if ast::IdentPat::can_cast(node.kind()) && node.parent().as_ref() != members {
            node = node
                .ancestors()
                .find(|node| {
                    members.is_some_and(|list| node.parent().as_ref() == Some(list))
                        || ast::Stmt::can_cast(node.kind())
                        || ast::Expr::can_cast(node.kind())
                        || matches!(node.kind(), SyntaxKind::PARAM | SyntaxKind::MATCH_ARM)
                })
                .ok_or("binding has no enclosing declaration")?;
        }
        if let Some(statement) = node
            .parent()
            .filter(|node| ast::ExprStmt::can_cast(node.kind()))
        {
            node = statement;
        }
        Ok(edge(location, node, after))
    }
}

pub(crate) fn opening(k: SyntaxKind) -> bool {
    matches!(k, T!['{'] | T!['('] | T!['['] | T![<] | T![|])
}
pub(crate) fn closing(k: SyntaxKind) -> bool {
    matches!(k, T!['}'] | T![')'] | T![']'] | T![>] | T![|])
}

fn edge(location: &Location, node: SyntaxNode, after: bool) -> (Location, TextSize) {
    let offset = if after {
        node.text_range().end()
    } else {
        node.text_range().start()
    };
    point(location, node.parent().unwrap_or(node), offset)
}

fn point(location: &Location, container: SyntaxNode, offset: TextSize) -> (Location, TextSize) {
    let mut location = location.at(container);
    location.region = None;
    let offset = offset + location.offset();
    (location, offset)
}

pub(crate) fn select(
    source: &Source,
    scope: &Location,
    start: &Boundary,
    end: &Boundary,
) -> Result<Location> {
    let (start, from) = start.resolve(source, scope)?;
    let (end, to) = end.resolve(source, scope)?;
    if from >= to {
        return Err("region end must follow its start".into());
    }
    let container = start
        .ancestors()
        .into_iter()
        .map(|node| start.at(node))
        .find(|location| {
            end.ancestors()
                .into_iter()
                .any(|node| location.same(&end.at(node)))
        })
        .ok_or("region boundaries have no common syntax container")?;
    let offset = container.offset();
    let range = TextRange::new(from - offset, to - offset);
    let mut region = Vec::new();
    for element in container.node.children_with_tokens() {
        if range.contains_range(element.text_range()) {
            region.push(element);
        } else if element
            .text_range()
            .intersect(range)
            .is_some_and(|overlap| !overlap.is_empty())
        {
            return Err("region boundary splits a syntax element".into());
        }
    }
    match region.as_slice() {
        [] => return Err("region contains no syntax elements".into()),
        [ra_ap_syntax::NodeOrToken::Node(node)] => return Ok(container.at(node.clone())),
        _ => {}
    }
    Ok(Location {
        region: Some(region),
        ..container
    })
}

pub(crate) fn tail(region: &[ra_ap_syntax::SyntaxElement]) -> bool {
    let Some(mut node) = region
        .iter()
        .rfind(|e| !e.kind().is_trivia())
        .and_then(|e| e.as_node())
        .cloned()
    else {
        return false;
    };
    while let Some(parent) = node.parent() {
        match parent.kind() {
            SyntaxKind::FN | SyntaxKind::CLOSURE_EXPR => {
                return select::body(&parent) == Some(node);
            }
            SyntaxKind::RETURN_EXPR => {
                // A surrounding try block can receive `?` before the return takes effect.
                return !parent
                    .ancestors()
                    .take_while(|n| {
                        !matches!(n.kind(), SyntaxKind::FN | SyntaxKind::CLOSURE_EXPR)
                            && !ast::BlockExpr::cast(n.clone()).is_some_and(|b| {
                                b.async_token().is_some() || b.gen_token().is_some()
                            })
                    })
                    .any(|n| {
                        ast::BlockExpr::cast(n).is_some_and(|b| b.try_block_modifier().is_some())
                    });
            }
            SyntaxKind::STMT_LIST if parent.children().last().as_ref() == Some(&node) => (),
            SyntaxKind::BLOCK_EXPR if ast::StmtList::can_cast(node.kind()) => {
                let block = ast::BlockExpr::cast(parent.clone()).unwrap();
                if block.async_token().is_some() || block.gen_token().is_some() {
                    return true;
                }
                if block.try_block_modifier().is_some() {
                    return false;
                }
            }
            SyntaxKind::IF_EXPR
                if ast::IfExpr::cast(parent.clone())
                    .and_then(|e| e.condition())
                    .is_some_and(|c| c.syntax() != &node) => {}
            SyntaxKind::MATCH_ARM if select::body(&parent) == Some(node.clone()) => (),
            SyntaxKind::MATCH_ARM_LIST | SyntaxKind::PAREN_EXPR => (),
            SyntaxKind::MATCH_EXPR if ast::MatchArmList::can_cast(node.kind()) => (),
            _ => return false,
        }
        node = parent;
    }
    false
}

pub(crate) fn expression(region: &[ra_ap_syntax::SyntaxElement]) -> bool {
    region
        .iter()
        .rfind(|element| !element.kind().is_trivia())
        .is_some_and(|element| ast::Expr::can_cast(element.kind()))
}
