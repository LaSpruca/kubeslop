use gpui::{App, Font, Global, Hsla, Pixels, font, px, rgb};

use crate::syntax::Highlight;

/// How a full editor looks. Text fields take their font from the surrounding element instead.
#[derive(Clone)]
pub struct EditorStyle {
    pub font: Font,
    pub font_size: Pixels,
    pub line_height: Pixels,
    pub text: Hsla,
    pub muted: Hsla,
    pub active_line: Hsla,
    pub selection: Hsla,
    pub find_match: Hsla,
    pub caret: Hsla,
    pub guide: Hsla,
    pub error: Hsla,
    pub warning: Hsla,
    pub popover: Hsla,
    pub popover_border: Hsla,
    pub popover_selected: Hsla,
    pub syntax: SyntaxColors,
}

#[derive(Clone)]
pub struct SyntaxColors {
    pub key: Hsla,
    pub string: Hsla,
    pub number: Hsla,
    pub constant: Hsla,
    pub comment: Hsla,
    pub reference: Hsla,
    pub keyword: Hsla,
    pub function: Hsla,
    pub variable: Hsla,
    pub punctuation: Hsla,
}

impl SyntaxColors {
    pub(crate) fn get(&self, highlight: Highlight) -> Hsla {
        match highlight {
            Highlight::Key => self.key,
            Highlight::String => self.string,
            Highlight::Number => self.number,
            Highlight::Boolean | Highlight::Null => self.constant,
            Highlight::Comment => self.comment,
            Highlight::Anchor | Highlight::Tag => self.reference,
            Highlight::Keyword => self.keyword,
            Highlight::Function => self.function,
            Highlight::Variable => self.variable,
            Highlight::Punctuation => self.punctuation,
        }
    }
}

impl Default for EditorStyle {
    fn default() -> Self {
        Self::dark()
    }
}

impl EditorStyle {
    pub fn dark() -> Self {
        let muted = rgb(0x7b8291).into();
        Self {
            font: font("Lilex"),
            font_size: px(13.),
            line_height: px(20.),
            text: rgb(0xd7dae0).into(),
            muted,
            active_line: gpui::white().opacity(0.035),
            selection: Hsla::from(rgb(0x3987e5)).opacity(0.32),
            find_match: Hsla::from(rgb(0xe0a83e)).opacity(0.3),
            caret: rgb(0x7fb2f0).into(),
            guide: gpui::white().opacity(0.07),
            error: rgb(0xef6b6b).into(),
            warning: rgb(0xe0a83e).into(),
            popover: rgb(0x22262e).into(),
            popover_border: rgb(0x383e4a).into(),
            popover_selected: rgb(0x2f3a4d).into(),
            syntax: SyntaxColors {
                key: rgb(0x7fb2f0).into(),
                string: rgb(0xa8c99a).into(),
                number: rgb(0xe3b27a).into(),
                constant: rgb(0xd69ad0).into(),
                comment: muted,
                reference: rgb(0x79c7c0).into(),
                keyword: rgb(0xb89cf0).into(),
                function: rgb(0xe6cf86).into(),
                variable: rgb(0xe8998a).into(),
                punctuation: rgb(0x9aa1ad).into(),
            },
        }
    }

    pub fn light() -> Self {
        let muted = rgb(0x737b88).into();
        Self {
            text: rgb(0x1f2329).into(),
            muted,
            active_line: gpui::black().opacity(0.035),
            selection: Hsla::from(rgb(0x3987e5)).opacity(0.22),
            find_match: Hsla::from(rgb(0xe0a83e)).opacity(0.35),
            caret: rgb(0x1f6fd1).into(),
            guide: gpui::black().opacity(0.08),
            error: rgb(0xcc3434).into(),
            warning: rgb(0xa86f00).into(),
            popover: rgb(0xffffff).into(),
            popover_border: rgb(0xd7dbe2).into(),
            popover_selected: rgb(0xdbe7f8).into(),
            syntax: SyntaxColors {
                key: rgb(0x1d5fb5).into(),
                string: rgb(0x3b7628).into(),
                number: rgb(0x9c5410).into(),
                constant: rgb(0x9a3b92).into(),
                comment: muted,
                reference: rgb(0x147a74).into(),
                keyword: rgb(0x6a45bf).into(),
                function: rgb(0x7d6000).into(),
                variable: rgb(0xb0412c).into(),
                punctuation: rgb(0x687180).into(),
            },
            ..Self::dark()
        }
    }
}

impl Global for EditorStyle {}

impl EditorStyle {
    pub fn set(self, cx: &mut App) {
        cx.set_global(self);
    }

    pub(crate) fn get(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }
}
