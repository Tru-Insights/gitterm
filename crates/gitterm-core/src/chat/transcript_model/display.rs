//! Native message layout, parsed in core with the desktop's GFM policy.
use super::{interactions::http_link, markdown::Parsed};
use markdown::mdast::Node;
use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: SpanStyle,
    pub link: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageBlock {
    Paragraph {
        spans: Vec<Span>,
    },
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    List {
        ordered: bool,
        items: Vec<Vec<MessageBlock>>,
    },
    Quote {
        blocks: Vec<MessageBlock>,
    },
    Code {
        language: Option<String>,
        text: String,
    },
    Table {
        header: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    Rule,
}

/// The prepared source preserves desktop image/HTML policy. Parse that source
/// again so image replacements and reference definitions follow the same path.
pub fn message_blocks(source: &str) -> Vec<MessageBlock> {
    let parsed = Parsed::new(source);
    let prepared = parsed.assistant_source();
    let Ok(ast) = markdown::to_mdast(prepared, &markdown::ParseOptions::gfm()) else {
        return vec![MessageBlock::Paragraph {
            spans: vec![Span {
                text: source.into(),
                style: SpanStyle::default(),
                link: None,
            }],
        }];
    };
    let mut refs = HashMap::new();
    fn definitions(node: &Node, refs: &mut HashMap<String, String>) {
        if let Node::Definition(def) = node {
            refs.entry(def.identifier.clone())
                .or_insert_with(|| def.url.clone());
        }
        for child in node.children().into_iter().flatten() {
            definitions(child, refs);
        }
    }
    definitions(&ast, &mut refs);
    blocks(&ast, &refs)
}
fn spans(node: &Node, refs: &HashMap<String, String>) -> Vec<Span> {
    fn walk(
        node: &Node,
        refs: &HashMap<String, String>,
        mut style: SpanStyle,
        mut link: Option<String>,
        out: &mut Vec<Span>,
    ) {
        let text = match node {
            Node::Text(n) => Some(n.value.clone()),
            Node::InlineCode(n) => {
                style.code = true;
                Some(n.value.clone())
            }
            Node::Html(n) => Some(n.value.clone()),
            Node::Break(_) => Some("\n".into()),
            Node::Strong(_) => {
                style.bold = true;
                None
            }
            Node::Emphasis(_) => {
                style.italic = true;
                None
            }
            Node::Delete(_) => {
                style.strike = true;
                None
            }
            Node::Link(n) => {
                link = http_link(&n.url).then(|| n.url.clone());
                None
            }
            Node::LinkReference(n) => {
                link = refs
                    .get(&n.identifier)
                    .filter(|url| http_link(url))
                    .cloned();
                None
            }
            _ => None,
        };
        if let Some(text) = text {
            if let Some(last) = out
                .last_mut()
                .filter(|s| s.style == style && s.link == link)
            {
                last.text.push_str(&text);
            } else {
                out.push(Span {
                    text,
                    style: style.clone(),
                    link: link.clone(),
                });
            }
        }
        for child in node.children().into_iter().flatten() {
            walk(child, refs, style.clone(), link.clone(), out);
        }
    }
    let mut out = vec![];
    walk(node, refs, SpanStyle::default(), None, &mut out);
    out
}
fn blocks(node: &Node, refs: &HashMap<String, String>) -> Vec<MessageBlock> {
    let block = match node {
        Node::Paragraph(_) => MessageBlock::Paragraph {
            spans: spans(node, refs),
        },
        Node::Heading(n) => MessageBlock::Heading {
            level: n.depth,
            spans: spans(node, refs),
        },
        Node::List(n) => MessageBlock::List {
            ordered: n.ordered,
            items: n
                .children
                .iter()
                .map(|item| {
                    let mut content = blocks(item, refs);
                    if let Node::ListItem(item) = item {
                        if let Some(checked) = item.checked {
                            if let Some(MessageBlock::Paragraph { spans }) = content.first_mut() {
                                spans.insert(
                                    0,
                                    Span {
                                        text: if checked { "☑ " } else { "☐ " }.into(),
                                        style: SpanStyle::default(),
                                        link: None,
                                    },
                                );
                            }
                        }
                    }
                    content
                })
                .collect(),
        },
        Node::Blockquote(_) => MessageBlock::Quote {
            blocks: children(node, refs),
        },
        Node::Code(n) => MessageBlock::Code {
            language: n.lang.clone(),
            text: n.value.clone(),
        },
        Node::Table(n) => {
            let mut rows = n.children.iter().map(|row| {
                row.children()
                    .into_iter()
                    .flatten()
                    .map(|cell| spans(cell, refs))
                    .collect::<Vec<_>>()
            });
            MessageBlock::Table {
                header: rows.next().unwrap_or_default(),
                rows: rows.collect(),
            }
        }
        Node::ThematicBreak(_) => MessageBlock::Rule,
        Node::Html(n) => MessageBlock::Paragraph {
            spans: vec![Span {
                text: n.value.clone(),
                style: SpanStyle::default(),
                link: None,
            }],
        },
        _ => return children(node, refs),
    };
    vec![block]
}
fn children(node: &Node, refs: &HashMap<String, String>) -> Vec<MessageBlock> {
    node.children()
        .into_iter()
        .flatten()
        .flat_map(|n| blocks(n, refs))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gfm_blocks_preserve_structure_styles_and_safe_links() {
        let blocks = message_blocks("# **Title**\n\n| A | B |\n| - | - |\n| `x` | ~~gone~~ |\n\nhttps://github.com/a/b [bad](javascript:evil) ![pic](https://example.com/p)\n\n> - *item*\n\n```rust\nlet a = 1;\n```\n\n---");
        assert!(
            matches!(&blocks[0], MessageBlock::Heading { level: 1, spans } if spans[0].style.bold)
        );
        assert!(
            matches!(&blocks[1], MessageBlock::Table { header, rows } if header.len()==2 && rows[0][0][0].style.code && rows[0][1][0].style.strike)
        );
        let MessageBlock::Paragraph { spans } = &blocks[2] else {
            panic!("paragraph")
        };
        assert!(spans
            .iter()
            .any(|s| s.link.as_deref() == Some("https://github.com/a/b")));
        assert!(spans
            .iter()
            .any(|s| s.text == "pic" && s.link.as_deref() == Some("https://example.com/p")));
        assert!(!spans.iter().any(|s| s
            .link
            .as_deref()
            .is_some_and(|l| l.starts_with("javascript:"))));
        assert!(
            matches!(&blocks[3], MessageBlock::Quote { blocks } if matches!(&blocks[0], MessageBlock::List { ordered:false, .. }))
        );
        assert!(
            matches!(&blocks[4], MessageBlock::Code { language:Some(l), text } if l=="rust" && text=="let a = 1;")
        );
        assert_eq!(blocks[5], MessageBlock::Rule);
    }
    #[test]
    fn reference_links_filter_schemes_and_code_remains_literal() {
        let blocks = message_blocks(
            "[ok][a] [mail](mailto:a@b.c) `https://github.com/x`\n\n[a]: https://github.com/a",
        );
        let MessageBlock::Paragraph { spans } = &blocks[0] else {
            panic!()
        };
        assert_eq!(spans.iter().filter(|s| s.link.is_some()).count(), 1);
        assert!(spans.iter().any(|s| s.style.code && s.link.is_none()));
    }
}
