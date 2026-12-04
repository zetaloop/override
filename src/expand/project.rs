use super::{Macros, Position, View, tokens};
use crate::{Result, flow::Edit, fragment};
use hir_expand::tt;
use ra_ap_syntax::{AstNode, Edition, SyntaxKind, SyntaxTreeBuilder, TextRange, TextSize, ast};
use std::{collections::HashMap, ops::Range, rc::Rc};
use syntax_bridge::{DocCommentDesugarMode, SpanMapper};

fn merge(edits: &mut Vec<Edit>, e: Edit) -> Result<()> {
    if let Some(existing) = edits.iter().find(|v| v.token == e.token) {
        if *existing != e {
            return Err("the same argument needs different rewrites".into());
        }
    } else {
        edits.push(e);
    }
    Ok(())
}

struct Changes<'a> {
    file: &'a base_db::VfsPath,
    parts: Vec<(TextRange, TextSize)>,
}
impl<'a> Changes<'a> {
    fn apply(file: &'a base_db::VfsPath, text: &mut String, edits: &[Edit]) -> Self {
        let mut parts = Vec::new();
        let mut old = TextSize::default();
        let mut new = old;
        for e in edits {
            let r = e.token.text_range();
            new += r.start() - old;
            for (value, len, changed) in [
                (&e.before, TextSize::default(), true),
                (&e.value, r.len(), e.token.text() != e.value),
                (&e.after, TextSize::default(), true),
            ] {
                let range = TextRange::at(new, TextSize::of(value));
                if changed && (!range.is_empty() || len != 0.into()) {
                    parts.push((range, len));
                }
                new = range.end();
            }
            old = r.end();
        }
        for e in edits.iter().rev() {
            text.replace_range(Range::<usize>::from(e.token.text_range()), &e.text());
        }
        Self { file, parts }
    }
    fn original(&self, mut p: Position) -> (Position, bool) {
        let mut inserted = false;
        if p.file.as_ref() == self.file {
            for &(r, len) in self.parts.iter().rev() {
                let old = TextRange::at(r.start(), len);
                if p.range.start() >= r.end() {
                    p.range = p.range - r.len() + len;
                } else if p.range.end() > r.start() {
                    if r.contains_range(p.range) {
                        p.range = old;
                        inserted = true;
                    } else {
                        let end = if p.range.end() >= r.end() {
                            p.range.end() - r.len() + len
                        } else {
                            old.end()
                        };
                        p.range = TextRange::new(p.range.start().min(r.start()), end);
                    }
                }
            }
        }
        (p, inserted)
    }
}

impl View {
    fn edits_to_source(
        &self,
        input: &ast::TokenTree,
        file: &Rc<base_db::VfsPath>,
        e: &Edit,
    ) -> Result<Vec<Edit>> {
        let pos = self
            .range(e.token.text_range())
            .filter(|p| p.file == *file && input.syntax().text_range().contains_range(p.range))
            .ok_or_else(|| {
                format!(
                    "`{}` comes from the macro definition or builtin, not the call arguments",
                    e.token
                )
            })?;
        let r = pos.range;
        let start = input.syntax().token_at_offset(r.start()).right_biased();
        let parts = std::iter::successors(start, |t| t.next_token())
            .take_while(|t| r.contains_range(t.text_range()))
            .collect::<Vec<_>>();
        if parts.is_empty() || parts.iter().map(|t| t.text()).collect::<String>() != e.token.text()
        {
            return Err(format!(
                "`{}` does not correspond to its original argument tokens",
                e.token
            )
            .into());
        }
        let last = parts.len() - 1;
        Ok(parts
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let before = if i == 0 {
                    e.before.clone()
                } else {
                    String::new()
                };
                let after = if i == last {
                    e.after.clone()
                } else {
                    String::new()
                };
                let value = if e.value == e.token.text() {
                    t.to_string()
                } else if i == 0 {
                    e.value.clone()
                } else {
                    String::new()
                };
                (!before.is_empty() || !after.is_empty() || value != t.text()).then_some(Edit {
                    token: t,
                    before,
                    value,
                    after,
                })
            })
            .collect())
    }
}

#[derive(Default)]
struct Marks(HashMap<(Option<Position>, bool), u32>);
impl Marks {
    fn span(&mut self, p: Option<Position>, inserted: bool, edition: Edition) -> span::Span {
        let next = self.0.len() as u32;
        let id = *self.0.entry((p, inserted)).or_insert(next);
        span::Span {
            range: TextRange::empty(id.into()),
            anchor: span::SpanAnchor {
                file_id: span::EditionedFileId::new(span::FileId::from_raw(0), edition),
                ast_id: span::ROOT_ERASED_FILE_AST_ID,
            },
            ctx: span::SyntaxContext::root(edition),
        }
    }
}
struct Spans(Vec<(TextSize, span::Span)>);
impl SpanMapper for Spans {
    fn span_for(&self, range: TextRange) -> span::Span {
        self.0[self.0.partition_point(|(end, _)| *end <= range.start())].1
    }
}

fn tree(
    v: &View,
    edits: &[Edit],
    candidate: Option<&Changes<'_>>,
    marks: &mut Marks,
    edition: Edition,
) -> tt::TopSubtree {
    let mut tree = SyntaxTreeBuilder::default();
    tree.start_node(SyntaxKind::TOKEN_TREE);
    let mut ends = Vec::new();
    let mut end = TextSize::default();
    let mut emit = |kind, text: &str, span| {
        tree.token(kind, text);
        end += TextSize::of(text);
        ends.push((end, span));
    };
    for t in tokens(&v.root) {
        let pos = v.range(t.text_range());
        let change = edits.iter().find(|e| e.token == t);
        let (before, value, after) = change.map_or(("", t.text(), ""), |e| {
            (e.before.as_str(), e.value.as_str(), e.after.as_str())
        });
        for (part, text) in [(0, before), (1, value), (2, after)] {
            if text.is_empty() {
                continue;
            }
            if part == 1 && text == t.text() {
                let (p, inserted) = match (candidate, pos.clone()) {
                    (Some(c), Some(p)) => {
                        let (p, n) = c.original(p);
                        (Some(p), n)
                    }
                    (_, p) => (p, false),
                };
                emit(t.kind(), text, marks.span(p, inserted, edition));
            } else {
                let p = pos.clone().map(|mut p| {
                    p.range = match part {
                        0 => TextRange::empty(p.range.start()),
                        2 => TextRange::empty(p.range.end()),
                        _ => p.range,
                    };
                    p
                });
                let span = marks.span(p, true, edition);
                let lex = parser::LexedStr::new(edition, text);
                for i in 0..lex.len() {
                    emit(lex.kind(i), lex.text(i), span);
                }
            }
        }
    }
    tree.finish_node();
    let site = marks.span(None, false, edition);
    syntax_bridge::syntax_node_to_token_tree(
        &tree.finish().syntax_node(),
        Spans(ends),
        site,
        DocCommentDesugarMode::Mbe,
    )
}

impl Macros {
    pub fn project_call(
        &self,
        group: Range<usize>,
        edits: &[Vec<Edit>],
        common: &[Edit],
    ) -> Result<Vec<Edit>> {
        let root = &self.views[group.start - 1];
        let file = self.file.as_ref().unwrap();
        let src = self.source.as_ref().unwrap();
        let mut input = common.to_vec();
        for i in group.clone() {
            for e in edits.get(i).into_iter().flatten() {
                for p in self.views[i - 1].edits_to_source(&root.input, file, e)? {
                    merge(&mut input, p)?;
                }
            }
        }
        if input.is_empty() {
            return Ok(input);
        }
        input.sort_by_key(|e| e.token.text_range().start());
        let mut text = src.to_string();
        let old = TextSize::of(&text);
        let patch = Changes::apply(file, &mut text, &input);
        let end = TextSize::of(&text) - (old - root.site.range().end());
        let mut source = src.clone();
        source.root = fragment::file(&text, src.edition)?;
        let range = TextRange::new(root.site.range().start(), end);
        let call = ra_ap_syntax::algo::find_node_at_range::<ast::MacroCall>(&source.root, range)
            .filter(|m| m.syntax().text_range() == range)
            .ok_or("edited arguments no longer form the original macro call")?;
        let at = crate::source::Location {
            root: source.root.clone(),
            node: call.syntax().clone(),
            ..root.site.clone()
        };
        let mut next = Macros::default();
        for i in group.clone() {
            let v = &self.views[i - 1];
            let (parent, site, call) = if i == group.start {
                (0, at.clone(), call.clone())
            } else {
                let parent = v.parent - group.start + 1;
                let old = &self.views[v.parent - 1];
                let pos = old
                    .root
                    .descendants()
                    .filter_map(ast::MacroCall::cast)
                    .position(|c| c.syntax() == &v.site.node)
                    .ok_or("nested call has no parent expansion")?;
                let c = next.views[parent - 1]
                    .root
                    .descendants()
                    .filter_map(ast::MacroCall::cast)
                    .nth(pos)
                    .ok_or("rewriting arguments removed a nested call")?;
                (parent, at.at(c.syntax().clone()), c)
            };
            let (index, _) = next.expand(&source, parent, &site, &call, None)?;
            let new = &next.views[index - 1];
            if v.definition.krate != new.definition.krate
                || v.definition.module != new.definition.module
                || v.definition_at != patch.original(new.definition_at.clone()).0
                || v.arm != new.arm
            {
                return Err(
                    format!("rewriting `{}` selects a different macro rule", v.site.node).into(),
                );
            }
            if v.observes_input && v.input.to_string() != new.input.to_string() {
                return Err(format!(
                    "rewriting `{}` changes the tokens observed by the builtin",
                    v.site.node
                )
                .into());
            }
            let mut expected = edits.get(i).cloned().unwrap_or_default();
            for c in group.clone().filter_map(|child| {
                let c = &self.views[child - 1];
                (c.parent == i).then_some(c)
            }) {
                for t in tokens(c.input.syntax()) {
                    let Some(p) = v.range(t.text_range()).filter(|p| p.file == *file) else {
                        continue;
                    };
                    if let Some(e) = input
                        .iter()
                        .find(|e| e.token.text_range() == p.range && e.token.text() == t.text())
                    {
                        merge(
                            &mut expected,
                            Edit {
                                token: t,
                                ..e.clone()
                            },
                        )?;
                    }
                }
            }
            let mut marks = Marks::default();
            let expected = tree(v, &expected, None, &mut marks, at.edition);
            let actual = tree(new, &[], Some(&patch), &mut marks, at.edition);
            if !expected
                .as_token_trees()
                .iter_flat_tokens()
                .eq(actual.as_token_trees().iter_flat_tokens())
            {
                return Err(format!(
                    "rewriting `{}` would also change other tokens in its expansion",
                    v.site.node
                )
                .into());
            }
        }
        Ok(input)
    }
}
