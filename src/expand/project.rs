use ra_ap_syntax::{
    AstNode, Edition, SyntaxKind, SyntaxNode, SyntaxTreeBuilder, TextRange, TextSize,
};
use span::{EditionedFileId, FileId, Span};
use syntax_bridge::{DocCommentDesugarMode, SpanMapper};

use super::{GENERATED, INPUT, Macros, Origin, View, span_at, tokens, transcribe};
use crate::{Result, flow::Edit};
use std::ops::Range;

const INSERTED: u32 = 3;

enum From {
    Token(TextSize),
    Inserted(Span),
}

struct Ranges<'a> {
    original: &'a dyn SpanMapper,
    ends: Vec<(TextSize, From)>,
}

impl SpanMapper for Ranges<'_> {
    fn span_for(&self, range: TextRange) -> Span {
        let i = self.ends.partition_point(|(end, _)| *end <= range.start());
        match self.ends[i].1 {
            From::Inserted(span) => span,
            From::Token(old) => {
                let start = if i == 0 { 0.into() } else { self.ends[i - 1].0 };
                self.original.span_for((range - start) + old)
            }
        }
    }
}

fn edited_tree(
    node: &SyntaxNode,
    edits: &[Edit],
    origins: &dyn SpanMapper,
    site: Span,
    edition: Edition,
) -> tt::TopSubtree {
    let mut tree = SyntaxTreeBuilder::default();
    tree.start_node(SyntaxKind::TOKEN_TREE);
    let mut ends = Vec::new();
    let mut end = TextSize::new(0);
    let mut emit = |kind, text: &str, origin| {
        tree.token(kind, text);
        end += TextSize::of(text);
        ends.push((end, origin));
    };
    for token in tokens(node) {
        let start = token.text_range().start();
        if let Some(edit) = edits.iter().find(|e| e.token == token) {
            let mut span = origins.span_for(token.text_range());
            span.anchor.file_id =
                EditionedFileId::new(FileId::from_raw(INSERTED), span.anchor.file_id.edition());
            for (part, original, range) in [
                (&edit.before, false, TextRange::empty(span.range.start())),
                (&edit.value, edit.value == token.text(), span.range),
                (&edit.after, false, TextRange::empty(span.range.end())),
            ] {
                if original {
                    emit(token.kind(), token.text(), From::Token(start));
                } else {
                    let lexed = parser::LexedStr::new(edition, part);
                    for i in 0..lexed.len() {
                        emit(
                            lexed.kind(i),
                            lexed.text(i),
                            From::Inserted(Span { range, ..span }),
                        );
                    }
                }
            }
        } else {
            emit(token.kind(), token.text(), From::Token(start));
        }
    }
    tree.finish_node();
    syntax_bridge::syntax_node_to_token_tree(
        &tree.finish().syntax_node(),
        Ranges {
            original: origins,
            ends,
        },
        site,
        DocCommentDesugarMode::Mbe,
    )
}

impl View {
    fn input_edits(&self, edit: &Edit) -> Result<Vec<Edit>> {
        let token = &edit.token;
        let range = token.text_range();
        let map = &self.expansion.map;
        let mut spans = map.spans_for_range(range);
        let first = span_at(map, range.start()).ok_or("expanded token has no span")?;
        let last =
            span_at(map, range.end() - TextSize::new(1)).ok_or("expanded token has no span")?;
        if first.anchor.file_id.file_id().index() != INPUT
            || last.anchor.file_id != first.anchor.file_id
            || spans.any(|s| s.anchor.file_id != first.anchor.file_id)
        {
            return Err(format!(
                "`{token}` comes from the macro definition or builtin, not the call arguments"
            )
            .into());
        }
        let input = first.range.cover(last.range);
        let start = self
            .input
            .syntax()
            .token_at_offset(input.start())
            .right_biased();
        let parts = std::iter::successors(start, |t| t.next_token())
            .take_while(|t| input.contains_range(t.text_range()))
            .collect::<Vec<_>>();
        if parts.is_empty() || parts.iter().map(|t| t.text()).collect::<String>() != token.text() {
            return Err(
                format!("`{token}` does not correspond to its original argument tokens").into(),
            );
        }
        let last = parts.len() - 1;
        Ok(parts
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let before = if i == 0 {
                    edit.before.clone()
                } else {
                    String::new()
                };
                let after = if i == last {
                    edit.after.clone()
                } else {
                    String::new()
                };
                let value = if edit.value == token.text() {
                    t.text().to_owned()
                } else if i == 0 {
                    edit.value.clone()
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

impl Macros {
    pub fn project_call(
        &self,
        group: Range<usize>,
        edits: &[Vec<Edit>],
        common: &[Edit],
    ) -> Result<Vec<Edit>> {
        let mut subtree: Vec<_> = group
            .clone()
            .map(|i| edits.get(i).cloned().unwrap_or_default())
            .collect();
        for i in group.clone().rev() {
            let changes = subtree.pop().unwrap();
            let v = &self.views[i - 1];
            let name = v.site.node.to_string();
            let mut input = Vec::<Edit>::new();
            for e in &changes {
                for projected in v
                    .input_edits(e)
                    .map_err(|err| format!("cannot rewrite `{name}`: {err}"))?
                {
                    if let Some(existing) = input.iter().find(|e| e.token == projected.token) {
                        if *existing != projected {
                            return Err(format!(
                                "`{name}` needs different edits to the same input token"
                            )
                            .into());
                        }
                    } else {
                        input.push(projected);
                    }
                }
            }
            if !common.is_empty() {
                for token in tokens(v.input.syntax()) {
                    let Some(range) = self.source_range(v.parent, token.text_range()) else {
                        continue;
                    };
                    let Some(edit) = common
                        .iter()
                        .find(|e| e.token.text_range() == range && e.token.text() == token.text())
                    else {
                        continue;
                    };
                    let projected = Edit {
                        token,
                        ..edit.clone()
                    };
                    if let Some(old) = input.iter().find(|old| old.token == projected.token) {
                        if *old != projected {
                            return Err(format!("common edit conflicts in {name}").into());
                        }
                    } else {
                        input.push(projected)
                    }
                }
            }
            if input.is_empty() {
                if i == group.start {
                    return Ok(input);
                }
                continue;
            }
            if v.expansion.reads_tokens {
                return Err(format!(
                    "rewriting `{name}` changes the tokens observed by the builtin"
                )
                .into());
            }
            let parent = v
                .parent
                .checked_sub(1)
                .map(|p| &self.views[p].expansion.map);
            let origin = Origin {
                file: INPUT,
                edition: v.site.edition,
                parent,
            };
            let path = ra_ap_syntax::ast::MacroCall::cast(v.site.node.clone())
                .and_then(|c| c.path())
                .ok_or("macro call has no path")?;
            let edition = origin
                .span_for(path.syntax().text_range())
                .ctx
                .edition(&self.db);
            let site = Origin {
                file: GENERATED,
                edition,
                parent: None,
            }
            .span_for(path.syntax().text_range());
            let args = edited_tree(v.input.syntax(), &input, &origin, site, edition);
            let actual = transcribe(&self.db, &v.rule, &args, &v.site.node, site)
                .map_err(|e| format!("rewriting `{name}` changes its expansion: {e}"))?;
            if actual.arm != v.expansion.arm {
                return Err(format!("rewriting `{name}` selects a different macro rule").into());
            }
            let expected =
                edited_tree(&v.expansion.root, &changes, &v.expansion.map, site, edition);
            let result = syntax_bridge::syntax_node_to_token_tree(
                &actual.root,
                &actual.map,
                site,
                DocCommentDesugarMode::Mbe,
            );
            if !result
                .as_token_trees()
                .iter_flat_tokens()
                .eq(expected.as_token_trees().iter_flat_tokens())
            {
                return Err(format!(
                    "rewriting `{name}` would also change other tokens in its expansion"
                )
                .into());
            }
            if i == group.start {
                return Ok(input);
            }
            subtree[v.parent - group.start].extend(input);
        }
        unreachable!("a macro expansion has a root view")
    }
}
