#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Span {
    pub text: String,
    pub style: SpanStyle,
    pub link: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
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

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RecordingRef {
    pub id: String,
    pub label: String,
    pub duration_ms: u64,
}
impl From<gitterm_core::chat::transcript_model::recording::RecordingRef> for RecordingRef {
    fn from(r: gitterm_core::chat::transcript_model::recording::RecordingRef) -> Self {
        Self {
            id: r.id,
            label: r.label,
            duration_ms: r.duration_ms,
        }
    }
}
impl From<gitterm_core::chat::transcript_model::display::Span> for Span {
    fn from(s: gitterm_core::chat::transcript_model::display::Span) -> Self {
        Self {
            text: s.text,
            link: s.link,
            style: SpanStyle {
                bold: s.style.bold,
                italic: s.style.italic,
                code: s.style.code,
                strike: s.style.strike,
            },
        }
    }
}
impl From<gitterm_core::chat::transcript_model::display::MessageBlock> for MessageBlock {
    fn from(b: gitterm_core::chat::transcript_model::display::MessageBlock) -> Self {
        use gitterm_core::chat::transcript_model::display::MessageBlock as B;
        fn spans(s: Vec<gitterm_core::chat::transcript_model::display::Span>) -> Vec<Span> {
            s.into_iter().map(Into::into).collect()
        }
        match b {
            B::Paragraph { spans: s } => Self::Paragraph { spans: spans(s) },
            B::Heading { level, spans: s } => Self::Heading {
                level,
                spans: spans(s),
            },
            B::List { ordered, items } => Self::List {
                ordered,
                items: items
                    .into_iter()
                    .map(|i| i.into_iter().map(Into::into).collect())
                    .collect(),
            },
            B::Quote { blocks } => Self::Quote {
                blocks: blocks.into_iter().map(Into::into).collect(),
            },
            B::Code { language, text } => Self::Code { language, text },
            B::Table { header, rows } => Self::Table {
                header: header.into_iter().map(spans).collect(),
                rows: rows
                    .into_iter()
                    .map(|r| r.into_iter().map(spans).collect())
                    .collect(),
            },
            B::Rule => Self::Rule,
        }
    }
}
