//! 原稿に書かれたHTMLタグの読み取り
//!
//! Markdownの原稿には `<sup>` や `<span style="color: red">` のようなHTMLがよく混ざる
//! （GitHub等で書かれた原稿を持ち込んだ場合など）。HTMLをそのまま出せるのはHTML出力だけなので、
//! よく使うタグと `style` の指定だけをここで内部文書モデルへ変換し、PDF・HTML・Wordの
//! 3形式で同じ見た目にする。
//!
//! - 行内のタグ（`Event::InlineHtml`）は1つずつ届くため、[`classify_inline_html`] で種類を判定し、
//!   開始タグと終了タグの対応付けはパーサー側（`parser.rs`）で行う
//! - ブロックのHTML（`Event::Html`。`<div>` で始まる行など）は [`parse_block_fragment`] で
//!   まとめて読み、ブロックの列にする。閉じタグが別のHTMLブロックにある場合
//!   （`<div align="center">` 〜 空行 〜 Markdown 〜 空行 〜 `</div>`）は、開始・終了の印を返す
//!
//! 対応しないタグは中の文字だけを残し（`<script>` などは中身ごと捨てる）、
//! [`lint_html_line`] で原稿の書き間違いとして警告する。

use crate::model::{
    Alignment, Block, BlockAttributes, CellMerge, Inline, InlineStyle, ListItem, TableMerges,
};
use crate::parser::normalize_color;

// ---------------------------------------------------------------------------
// タグの字句解析
// ---------------------------------------------------------------------------

/// 1つのHTMLタグ
#[derive(Debug, Clone, PartialEq)]
pub struct HtmlTag {
    /// 小文字にしたタグ名
    pub name: String,
    /// 属性（名前は小文字。値は実体参照を戻したもの）
    pub attrs: Vec<(String, String)>,
    /// `</name>`
    pub closing: bool,
    /// `<name/>`
    pub self_closing: bool,
}

impl HtmlTag {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

enum Token {
    Text(String),
    Tag(HtmlTag),
}

/// `s` の先頭（`<`）からタグを1つ読む。読めたらタグと消費したバイト数を返す。
/// コメント（`<!-- -->`）・`<!DOCTYPE>`・`<?xml?>` は `Ok(None)` として読み飛ばす
fn parse_tag_at(s: &str) -> Option<(Option<HtmlTag>, usize)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    if let Some(rest) = s.strip_prefix("<!--") {
        let end = rest.find("-->")?;
        return Some((None, 4 + end + 3));
    }
    if s.starts_with("<!") || s.starts_with("<?") {
        let end = s.find('>')?;
        return Some((None, end + 1));
    }
    let mut i = 1;
    let closing = bytes.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let name_start = i;
    if !bytes.get(i).is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    while bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        i += 1;
    }
    let name = s[name_start..i].to_ascii_lowercase();
    // `<https://...>` のような自動リンクや `<a@b>` をタグと誤認しない
    if !matches!(bytes.get(i), Some(b) if b.is_ascii_whitespace() || *b == b'>' || *b == b'/') {
        return None;
    }
    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        match bytes.get(i)? {
            b'>' => {
                i += 1;
                break;
            }
            b'/' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    self_closing = true;
                    i += 2;
                    break;
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        let key_start = i;
        while bytes
            .get(i)
            .is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'>' | b'/'))
        {
            i += 1;
        }
        if i == key_start {
            // `=` だけが残っているなど。1文字進めて読み続ける
            i += 1;
            continue;
        }
        let key = s[key_start..i].to_ascii_lowercase();
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        let mut value = String::new();
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
                i += 1;
            }
            match bytes.get(i) {
                Some(q @ (b'"' | b'\'')) => {
                    let q = *q as char;
                    let rest = &s[i + 1..];
                    let end = rest.find(q)?;
                    value = decode_entities(&rest[..end]);
                    i += 1 + end + 1;
                }
                Some(_) => {
                    let start = i;
                    while bytes
                        .get(i)
                        .is_some_and(|b| !b.is_ascii_whitespace() && *b != b'>')
                    {
                        i += 1;
                    }
                    value = decode_entities(&s[start..i]);
                }
                None => return None,
            }
        }
        attrs.push((key, value));
    }
    Some((
        Some(HtmlTag {
            name,
            attrs,
            closing,
            self_closing,
        }),
        i,
    ))
}

/// `s` の先頭がHTMLのタグかコメントなら、その長さ（バイト数）と、コメントかどうかを返す。
/// エディタの色分けに使う
pub fn tag_len_at(s: &str) -> Option<(usize, bool)> {
    let (tag, len) = parse_tag_at(s)?;
    Some((len, tag.is_none()))
}

/// HTML断片をタグと文字に分ける。タグとして読めない `<` は文字として残す
fn tokenize(html: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut text = String::new();
    let mut rest = html;
    while let Some(pos) = rest.find('<') {
        text.push_str(&rest[..pos]);
        rest = &rest[pos..];
        match parse_tag_at(rest) {
            Some((tag, len)) => {
                if !text.is_empty() {
                    tokens.push(Token::Text(decode_entities(&std::mem::take(&mut text))));
                }
                if let Some(tag) = tag {
                    // `<script>` 等の中身はタグとして読まず、閉じタグまで丸ごと読み飛ばす
                    if is_raw_text_tag(&tag.name) && !tag.closing && !tag.self_closing {
                        let after = &rest[len..];
                        let close = format!("</{}", tag.name);
                        let skip = after
                            .to_ascii_lowercase()
                            .find(&close)
                            .map_or(after.len(), |p| {
                                p + after[p..].find('>').map_or(after.len() - p, |q| q + 1)
                            });
                        tokens.push(Token::Tag(tag));
                        rest = &after[skip..];
                        continue;
                    }
                    tokens.push(Token::Tag(tag));
                }
                rest = &rest[len..];
            }
            None => {
                text.push('<');
                rest = &rest[1..];
            }
        }
    }
    text.push_str(rest);
    if !text.is_empty() {
        tokens.push(Token::Text(decode_entities(&text)));
    }
    tokens
}

/// 文字実体参照・数値文字参照を戻す（よく使うものだけ。知らないものはそのまま残す）
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..semi];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            "copy" => Some('©'),
            "reg" => Some('®'),
            "trade" => Some('™'),
            "times" => Some('×'),
            "divide" => Some('÷'),
            "yen" => Some('¥'),
            "hellip" => Some('…'),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "deg" => Some('°'),
            "plusmn" => Some('±'),
            _ => name
                .strip_prefix("#x")
                .or_else(|| name.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| name.strip_prefix('#').and_then(|d| d.parse::<u32>().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// タグの分類
// ---------------------------------------------------------------------------

/// 中身ごと捨てるタグ（出力できない・してはいけないもの）
fn is_dropped_tag(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "iframe"
            | "video"
            | "audio"
            | "object"
            | "embed"
            | "canvas"
            | "svg"
            | "form"
            | "input"
            | "button"
            | "select"
            | "textarea"
            | "noscript"
            | "template"
            | "head"
            | "meta"
            | "link"
            | "title"
    )
}

/// 中身をタグとして読まないタグ
fn is_raw_text_tag(name: &str) -> bool {
    matches!(name, "script" | "style" | "textarea" | "title")
}

/// 終了タグを持たないタグ
fn is_void_tag(name: &str) -> bool {
    matches!(
        name,
        "br" | "hr"
            | "img"
            | "wbr"
            | "col"
            | "input"
            | "meta"
            | "link"
            | "source"
            | "area"
            | "base"
    )
}

/// ブロックとして扱うタグ
fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "center"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "aside"
            | "nav"
            | "figure"
            | "figcaption"
            | "address"
            | "details"
            | "summary"
            | "blockquote"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "caption"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "colgroup"
            | "col"
            | "hr"
            | "pre"
    )
}

/// 中の文字だけを残す行内タグ（見た目を変えないもの）
fn is_transparent_inline_tag(name: &str) -> bool {
    matches!(
        name,
        "abbr" | "q" | "bdi" | "bdo" | "time" | "data" | "label" | "rb" | "nobr"
    )
}

/// 対応しているタグか（警告を出すかの判定用）
fn is_supported_tag(name: &str) -> bool {
    is_block_tag(name)
        || is_transparent_inline_tag(name)
        || matches!(
            name,
            "br" | "wbr"
                | "img"
                | "a"
                | "b"
                | "strong"
                | "i"
                | "em"
                | "cite"
                | "dfn"
                | "var"
                | "s"
                | "del"
                | "strike"
                | "u"
                | "ins"
                | "mark"
                | "span"
                | "font"
                | "small"
                | "big"
                | "code"
                | "kbd"
                | "samp"
                | "tt"
                | "sup"
                | "sub"
                | "ruby"
                | "rt"
                | "rp"
        )
}

/// `style` で対応しているプロパティ
const SUPPORTED_CSS: &[&str] = &[
    "color",
    "background-color",
    "background",
    "font-size",
    "font-family",
    "font-weight",
    "font-style",
    "text-decoration",
    "text-decoration-line",
    "vertical-align",
    "text-align",
    "line-height",
    "width",
    "margin-left",
    "margin-right",
    "padding-left",
    "padding-right",
    "page-break-before",
    "break-before",
];

/// 行内タグの効果
#[derive(Debug, Clone, PartialEq)]
pub enum InlineKind {
    Strong,
    Emphasis,
    Strikethrough,
    Superscript,
    Subscript,
    Code,
    Link(String),
    /// 色・サイズ等（`<span style>` / `<font>` / `<u>` / `<mark>` など）
    Styled(CssInline),
    Ruby,
    /// ルビの振り仮名（`<rt>`）
    RubyText,
    /// 中身ごと捨てる（`<rp>`・`<script>` など）
    Discard,
    /// 中の文字だけを残す
    Transparent,
}

/// `style` 属性等から読み取った行内の書式
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CssInline {
    pub style: InlineStyle,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub sup: bool,
    pub sub: bool,
}

/// 段落の中に書かれた1つのHTMLタグの意味
#[derive(Debug, Clone, PartialEq)]
pub enum InlineHtml {
    /// 開始タグ。対応する終了タグ（または段落の終わり）までの中身に効果を付ける
    Open { name: String, kind: InlineKind },
    /// 終了タグ
    Close(String),
    /// 終了タグを持たない要素（`<br>` `<img>`）
    Void(Inline),
    /// 何もしない（コメントや `<wbr>`、読めないタグ）
    Ignore,
}

/// `Event::InlineHtml` で届いたタグ1つを判定する
pub fn classify_inline_html(html: &str) -> InlineHtml {
    let html = html.trim();
    let Some((Some(tag), _)) = parse_tag_at(html) else {
        return InlineHtml::Ignore;
    };
    if tag.closing {
        return InlineHtml::Close(tag.name);
    }
    match tag.name.as_str() {
        "br" => return InlineHtml::Void(Inline::HardBreak),
        "img" => {
            return match image_from_tag(&tag) {
                Some(img) => InlineHtml::Void(img),
                None => InlineHtml::Ignore,
            };
        }
        "wbr" => return InlineHtml::Ignore,
        _ => {}
    }
    if tag.self_closing || is_void_tag(&tag.name) {
        return InlineHtml::Ignore;
    }
    let kind = inline_kind(&tag);
    InlineHtml::Open {
        name: tag.name,
        kind,
    }
}

/// 行内タグの効果を決める（対応しないタグは中の文字だけを残す）
fn inline_kind(tag: &HtmlTag) -> InlineKind {
    let mut css = tag.attr("style").map(parse_css_inline).unwrap_or_default();
    let base = match tag.name.as_str() {
        "b" | "strong" => Some(InlineKind::Strong),
        "i" | "em" | "cite" | "dfn" | "var" => Some(InlineKind::Emphasis),
        "s" | "del" | "strike" => Some(InlineKind::Strikethrough),
        "sup" => Some(InlineKind::Superscript),
        "sub" => Some(InlineKind::Subscript),
        "code" | "kbd" | "samp" | "tt" => Some(InlineKind::Code),
        "a" => tag
            .attr("href")
            .filter(|h| !h.trim().is_empty())
            .map(|h| InlineKind::Link(h.trim().to_string())),
        "ruby" => Some(InlineKind::Ruby),
        "rt" => Some(InlineKind::RubyText),
        "rp" => Some(InlineKind::Discard),
        "u" | "ins" => {
            css.style.underline = true;
            None
        }
        "mark" => {
            css.style.bg.get_or_insert_with(|| "#fff59d".to_string());
            None
        }
        "small" => {
            css.style.size.get_or_insert_with(|| "0.85em".to_string());
            None
        }
        "big" => {
            css.style.size.get_or_insert_with(|| "1.2em".to_string());
            None
        }
        "font" => {
            if let Some(c) = tag.attr("color").and_then(css_color) {
                css.style.color = Some(c);
            }
            if let Some(size) = tag.attr("size").and_then(font_tag_size) {
                css.style.size = Some(size);
            }
            if let Some(face) = tag.attr("face").and_then(first_font_family) {
                css.style.font = Some(face);
            }
            None
        }
        name if is_dropped_tag(name) => Some(InlineKind::Discard),
        _ => None,
    };
    let has_css = css != CssInline::default();
    match base {
        // `<b style="color: red">` のように、タグ自体の効果と `style` の両方があるとき
        Some(kind) if has_css => match kind {
            InlineKind::Strong => {
                css.bold = true;
                InlineKind::Styled(css)
            }
            InlineKind::Emphasis => {
                css.italic = true;
                InlineKind::Styled(css)
            }
            InlineKind::Strikethrough => {
                css.strike = true;
                InlineKind::Styled(css)
            }
            InlineKind::Superscript => {
                css.sup = true;
                InlineKind::Styled(css)
            }
            InlineKind::Subscript => {
                css.sub = true;
                InlineKind::Styled(css)
            }
            other => other,
        },
        Some(kind) => kind,
        None if has_css => InlineKind::Styled(css),
        None => InlineKind::Transparent,
    }
}

/// 行内タグの中身に効果を付ける
pub fn wrap_inline(kind: InlineKind, inner: Vec<Inline>) -> Vec<Inline> {
    match kind {
        InlineKind::Strong => vec![Inline::Strong(inner)],
        InlineKind::Emphasis => vec![Inline::Emphasis(inner)],
        InlineKind::Strikethrough => vec![Inline::Strikethrough(inner)],
        InlineKind::Superscript => vec![Inline::Superscript(inner)],
        InlineKind::Subscript => vec![Inline::Subscript(inner)],
        InlineKind::Code => vec![Inline::Code(crate::parser::inlines_to_plain_text(&inner))],
        InlineKind::Link(url) => vec![Inline::Link { text: inner, url }],
        InlineKind::Styled(css) => {
            let mut content = inner;
            if css.sup {
                content = vec![Inline::Superscript(content)];
            }
            if css.sub {
                content = vec![Inline::Subscript(content)];
            }
            if css.strike {
                content = vec![Inline::Strikethrough(content)];
            }
            if css.italic {
                content = vec![Inline::Emphasis(content)];
            }
            if css.bold {
                content = vec![Inline::Strong(content)];
            }
            if css.style != InlineStyle::default() {
                content = vec![Inline::Styled {
                    content,
                    style: css.style,
                }];
            }
            content
        }
        // 振り仮名は、`<ruby>` を閉じるときに直前の親文字と組み合わせる。
        // ここでは親文字が空のルビとして目印にしておく
        InlineKind::RubyText => vec![Inline::Ruby {
            base: String::new(),
            text: crate::parser::inlines_to_plain_text(&inner)
                .trim()
                .to_string(),
        }],
        InlineKind::Ruby => combine_ruby(inner),
        InlineKind::Discard => Vec::new(),
        InlineKind::Transparent => inner,
    }
}

/// `<ruby>漢<rt>かん</rt>字<rt>じ</rt></ruby>` の中身を、親文字と振り仮名の組にする
fn combine_ruby(inner: Vec<Inline>) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut base: Vec<Inline> = Vec::new();
    for inline in inner {
        match inline {
            Inline::Ruby { base: b, text } if b.is_empty() => {
                let base_text = crate::parser::inlines_to_plain_text(&base)
                    .trim()
                    .to_string();
                base.clear();
                if base_text.is_empty() {
                    continue;
                }
                if text.is_empty() {
                    out.push(Inline::Text(base_text));
                } else {
                    out.push(Inline::Ruby {
                        base: base_text,
                        text,
                    });
                }
            }
            other => base.push(other),
        }
    }
    // 振り仮名の付かなかった残りの文字はそのまま出す
    out.extend(base);
    out
}

// ---------------------------------------------------------------------------
// CSS（`style` 属性）
// ---------------------------------------------------------------------------

fn css_declarations(style: &str) -> impl Iterator<Item = (String, String)> + '_ {
    style.split(';').filter_map(|decl| {
        let (k, v) = decl.split_once(':')?;
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_end_matches("!important").trim().to_string();
        (!key.is_empty() && !val.is_empty()).then_some((key, val))
    })
}

fn parse_css_inline(style: &str) -> CssInline {
    let mut css = CssInline::default();
    for (key, val) in css_declarations(style) {
        let low = val.to_ascii_lowercase();
        match key.as_str() {
            "color" => css.style.color = css_color(&val).or(css.style.color),
            "background-color" | "background" => {
                if let Some(c) = css_color(&val) {
                    css.style.bg = Some(c);
                }
            }
            "font-size" => css.style.size = css_font_size(&val).or(css.style.size),
            "font-family" => css.style.font = first_font_family(&val).or(css.style.font),
            "font-weight" => {
                css.bold =
                    low == "bold" || low == "bolder" || low.parse::<u32>().is_ok_and(|w| w >= 600);
            }
            "font-style" => css.italic = low == "italic" || low == "oblique",
            "text-decoration" | "text-decoration-line" => {
                if low.contains("underline") {
                    css.style.underline = true;
                }
                if low.contains("line-through") {
                    css.strike = true;
                }
            }
            "vertical-align" => match low.as_str() {
                "super" => css.sup = true,
                "sub" => css.sub = true,
                _ => {}
            },
            _ => {}
        }
    }
    css
}

/// ブロックのタグ（`<p>` `<div>` など）の `align` 属性と `style` から段落の書式を読む。
/// 2つ目の値は改ページの指定（`page-break-before: always`）があるか
fn block_attrs_from_tag(tag: &HtmlTag) -> (BlockAttributes, bool) {
    let mut attrs = BlockAttributes::default();
    let mut page_break = false;
    if let Some(a) = tag.attr("align").and_then(parse_align) {
        attrs.align = Some(a);
    }
    if tag.name == "center" {
        attrs.align = Some(Alignment::Center);
    }
    if let Some(style) = tag.attr("style") {
        for (key, val) in css_declarations(style) {
            let low = val.to_ascii_lowercase();
            match key.as_str() {
                "text-align" => attrs.align = parse_align(&val).or(attrs.align),
                "line-height" => attrs.line_height = css_line_height(&val).or(attrs.line_height),
                "font-size" => attrs.font_size = css_font_size(&val).or(attrs.font_size.take()),
                "color" => attrs.color = css_color(&val).or(attrs.color.take()),
                "width" => attrs.block_width = css_length(&val).or(attrs.block_width.take()),
                "margin-left" | "padding-left" => {
                    attrs.indent_left = css_length(&val).or(attrs.indent_left.take())
                }
                "margin-right" | "padding-right" => {
                    attrs.indent_right = css_length(&val).or(attrs.indent_right.take())
                }
                "page-break-before" | "break-before" => {
                    page_break = matches!(low.as_str(), "always" | "page" | "left" | "right");
                }
                _ => {}
            }
        }
    }
    (attrs, page_break)
}

fn parse_align(val: &str) -> Option<Alignment> {
    match val.trim().to_ascii_lowercase().as_str() {
        "center" => Some(Alignment::Center),
        "right" | "end" => Some(Alignment::Right),
        "left" | "start" | "justify" => Some(Alignment::Left),
        _ => None,
    }
}

/// CSSの色。`{red}` と同じ色名は同じ色にし、それ以外はCSSの代表的な色名・`rgb()`・16進を読む
pub fn css_color(val: &str) -> Option<String> {
    let v = val.trim();
    if let Some(c) = normalize_color(v) {
        return Some(c);
    }
    let low = v.to_ascii_lowercase();
    if let Some(args) = low
        .strip_prefix("rgb(")
        .or_else(|| low.strip_prefix("rgba("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<u8> = args
            .split([',', ' ', '/'])
            .filter(|p| !p.is_empty())
            .take(3)
            .filter_map(|p| p.trim().parse::<f32>().ok())
            .map(|n| n.clamp(0.0, 255.0) as u8)
            .collect();
        if parts.len() == 3 {
            return Some(format!("#{:02x}{:02x}{:02x}", parts[0], parts[1], parts[2]));
        }
        return None;
    }
    let hex = match low.as_str() {
        "white" => "#ffffff",
        "yellow" => "#fbc02d",
        "navy" => "#000080",
        "maroon" => "#800000",
        "teal" => "#008080",
        "olive" => "#808000",
        "silver" => "#c0c0c0",
        "pink" => "#e91e63",
        "brown" => "#795548",
        "lime" => "#00c853",
        "aqua" | "cyan" => "#00acc1",
        "magenta" | "fuchsia" => "#d500f9",
        "gold" => "#ffc107",
        "darkred" => "#8b0000",
        "darkblue" => "#00008b",
        "darkgreen" => "#006400",
        "darkgray" | "darkgrey" => "#5f6368",
        "lightgray" | "lightgrey" => "#d3d3d3",
        _ => return None,
    };
    Some(hex.to_string())
}

/// CSSの長さを、Typstでも使える単位（pt / mm / cm / in / em / %）に直す。`px` は96dpiとしてptへ
fn css_length(val: &str) -> Option<String> {
    let v = val.trim().to_ascii_lowercase();
    let num = |s: &str| {
        s.trim()
            .parse::<f32>()
            .ok()
            .filter(|n| *n > 0.0 && *n <= 2000.0)
    };
    if let Some(n) = v.strip_suffix("px").and_then(num) {
        return Some(format!("{}pt", (n * 0.75 * 100.0).round() / 100.0));
    }
    if let Some(n) = v.strip_suffix("rem").and_then(num) {
        return Some(format!("{n}em"));
    }
    for unit in ["pt", "mm", "cm", "in", "em", "%"] {
        if let Some(n) = v.strip_suffix(unit).and_then(num) {
            return Some(format!("{n}{unit}"));
        }
    }
    None
}

fn css_font_size(val: &str) -> Option<String> {
    let low = val.trim().to_ascii_lowercase();
    let keyword = match low.as_str() {
        "xx-small" => Some("7pt"),
        "x-small" => Some("8pt"),
        "small" => Some("9pt"),
        "medium" => Some("10.5pt"),
        "large" => Some("13pt"),
        "x-large" => Some("16pt"),
        "xx-large" => Some("20pt"),
        "smaller" => Some("0.85em"),
        "larger" => Some("1.2em"),
        _ => None,
    };
    keyword.map(str::to_string).or_else(|| css_length(&low))
}

/// `<font size="1〜7">`
fn font_tag_size(val: &str) -> Option<String> {
    let size = match val.trim() {
        "1" => "7.5pt",
        "2" => "10pt",
        "3" => "12pt",
        "4" => "13.5pt",
        "5" => "18pt",
        "6" => "24pt",
        "7" => "36pt",
        "+1" => "1.2em",
        "+2" => "1.5em",
        "-1" => "0.85em",
        "-2" => "0.7em",
        _ => return None,
    };
    Some(size.to_string())
}

/// `line-height`。倍率（`1.5`）・百分率（`150%`）・`em` を倍率として読む
fn css_line_height(val: &str) -> Option<f32> {
    let v = val.trim().to_ascii_lowercase();
    let n = if let Some(p) = v.strip_suffix('%') {
        p.trim().parse::<f32>().ok()? / 100.0
    } else if let Some(e) = v.strip_suffix("em") {
        e.trim().parse::<f32>().ok()?
    } else {
        v.parse::<f32>().ok()?
    };
    Some(n.clamp(0.8, 4.0))
}

/// `font-family: "Yu Gothic", sans-serif` の最初のフォント名
fn first_font_family(val: &str) -> Option<String> {
    let first = val
        .split(',')
        .next()?
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    let generic = matches!(
        first.to_ascii_lowercase().as_str(),
        "serif" | "sans-serif" | "monospace" | "cursive" | "fantasy" | "system-ui" | "inherit"
    );
    (!first.is_empty() && !generic).then(|| first.to_string())
}

fn image_from_tag(tag: &HtmlTag) -> Option<Inline> {
    let src = tag.attr("src")?.trim();
    if src.is_empty() {
        return None;
    }
    let style_width = tag.attr("style").and_then(|s| {
        css_declarations(s)
            .find(|(k, _)| k == "width")
            .and_then(|(_, v)| css_length(&v))
    });
    let width = style_width.or_else(|| {
        tag.attr("width").and_then(|w| {
            let w = w.trim();
            // `width="200"` は単位なしのピクセル
            if w.chars().all(|c| c.is_ascii_digit() || c == '.') {
                css_length(&format!("{w}px"))
            } else {
                css_length(w)
            }
        })
    });
    Some(Inline::Image {
        alt: tag.attr("alt").unwrap_or("").to_string(),
        url: src.to_string(),
        width,
        float: false,
        offset_x: None,
        offset_y: None,
    })
}

// ---------------------------------------------------------------------------
// ブロックのHTML
// ---------------------------------------------------------------------------

/// HTMLブロック1つを読んだ結果の1項目
#[derive(Debug, Clone, PartialEq)]
pub enum FragmentItem {
    /// 完結したブロック
    Block(Block),
    /// このHTMLブロックの中では閉じていない入れ物（`<div align="center">` だけの行など）。
    /// 対応する [`FragmentItem::Close`] までに続くMarkdownのブロックへ書式を付ける
    Open {
        name: String,
        attrs: BlockAttributes,
        /// `<blockquote>` のように、中身を引用ブロックとしてまとめる
        quote: bool,
    },
    /// 開始タグがこのHTMLブロックにない終了タグ（`</div>` だけの行など）
    Close(String),
    /// 改ページ（`<div style="page-break-before: always">`）
    PageBreak,
}

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Element {
        tag: HtmlTag,
        children: Vec<Node>,
        closed: bool,
    },
}

enum TopItem {
    Node(Node),
    StrayClose(String),
}

/// 新しい開始タグ `open` が、開いている `top` を暗黙に閉じるか（`<li>` の終了タグ省略など）
fn implicitly_closes(open: &str, top: &str) -> bool {
    match top {
        "p" => is_block_tag(open),
        "li" => open == "li",
        "dt" | "dd" => open == "dt" || open == "dd",
        "td" | "th" => matches!(open, "td" | "th" | "tr" | "tbody" | "thead" | "tfoot"),
        "tr" => matches!(open, "tr" | "tbody" | "thead" | "tfoot"),
        "thead" | "tbody" | "tfoot" => matches!(open, "tbody" | "thead" | "tfoot"),
        _ => false,
    }
}

fn build_tree(html: &str) -> Vec<TopItem> {
    let mut root: Vec<TopItem> = Vec::new();
    let mut stack: Vec<(HtmlTag, Vec<Node>)> = Vec::new();

    fn push_node(stack: &mut [(HtmlTag, Vec<Node>)], root: &mut Vec<TopItem>, node: Node) {
        match stack.last_mut() {
            Some((_, children)) => children.push(node),
            None => root.push(TopItem::Node(node)),
        }
    }
    fn pop_one(stack: &mut Vec<(HtmlTag, Vec<Node>)>, root: &mut Vec<TopItem>, closed: bool) {
        if let Some((tag, children)) = stack.pop() {
            push_node(
                stack,
                root,
                Node::Element {
                    tag,
                    children,
                    closed,
                },
            );
        }
    }

    for token in tokenize(html) {
        match token {
            Token::Text(t) => push_node(&mut stack, &mut root, Node::Text(t)),
            Token::Tag(tag) if tag.closing => {
                if let Some(pos) = stack.iter().rposition(|(t, _)| t.name == tag.name) {
                    while stack.len() > pos {
                        pop_one(&mut stack, &mut root, true);
                    }
                } else if stack.is_empty() {
                    root.push(TopItem::StrayClose(tag.name));
                }
                // 開いていないタグの終了タグ（入れ物の中）は無視する
            }
            Token::Tag(tag) => {
                while stack
                    .last()
                    .is_some_and(|(top, _)| implicitly_closes(&tag.name, &top.name))
                {
                    pop_one(&mut stack, &mut root, true);
                }
                if tag.self_closing || is_void_tag(&tag.name) || is_raw_text_tag(&tag.name) {
                    push_node(
                        &mut stack,
                        &mut root,
                        Node::Element {
                            tag,
                            children: Vec::new(),
                            closed: true,
                        },
                    );
                } else {
                    stack.push((tag, Vec::new()));
                }
            }
        }
    }
    while !stack.is_empty() {
        pop_one(&mut stack, &mut root, false);
    }
    root
}

/// HTMLブロック（`Event::Html` を連結したもの）をブロックの列にする
pub fn parse_block_fragment(html: &str) -> Vec<FragmentItem> {
    let mut items = Vec::new();
    let mut inline_run: Vec<Node> = Vec::new();
    for top in build_tree(html) {
        match top {
            TopItem::StrayClose(name) => {
                flush_inline_run(&mut inline_run, &mut items);
                items.push(FragmentItem::Close(name));
            }
            TopItem::Node(node) => top_node_items(node, &mut inline_run, &mut items),
        }
    }
    flush_inline_run(&mut inline_run, &mut items);
    items
}

fn flush_inline_run(run: &mut Vec<Node>, items: &mut Vec<FragmentItem>) {
    if run.is_empty() {
        return;
    }
    let content = nodes_to_inlines(&std::mem::take(run));
    if !content.is_empty() {
        items.push(FragmentItem::Block(Block::Paragraph {
            content,
            attrs: BlockAttributes::default(),
        }));
    }
}

fn top_node_items(node: Node, inline_run: &mut Vec<Node>, items: &mut Vec<FragmentItem>) {
    match node {
        Node::Element {
            tag,
            children,
            closed: false,
        } if is_open_container(&tag.name) => {
            flush_inline_run(inline_run, items);
            let (attrs, page_break) = if tag.name == "span" || tag.name == "font" {
                (span_block_attrs(&tag), false)
            } else {
                block_attrs_from_tag(&tag)
            };
            if page_break {
                items.push(FragmentItem::PageBreak);
            }
            items.push(FragmentItem::Open {
                name: tag.name.clone(),
                attrs,
                quote: tag.name == "blockquote",
            });
            // 閉じていない入れ物の中に書かれた部分（`<details>` の直後の `<summary>` など）
            let mut inner_run = Vec::new();
            for child in children {
                top_node_items(child, &mut inner_run, items);
            }
            flush_inline_run(&mut inner_run, items);
        }
        node if is_block_node(&node) => {
            flush_inline_run(inline_run, items);
            let mut blocks = Vec::new();
            node_to_blocks(&node, &mut blocks);
            items.extend(blocks.into_iter().map(|b| match b {
                Block::PageBreak => FragmentItem::PageBreak,
                other => FragmentItem::Block(other),
            }));
        }
        node => inline_run.push(node),
    }
}

/// 閉じタグが後のHTMLブロックに来てもよい入れ物
fn is_open_container(name: &str) -> bool {
    matches!(
        name,
        "div"
            | "center"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "aside"
            | "nav"
            | "figure"
            | "details"
            | "blockquote"
            | "p"
            | "span"
            | "font"
            | "dd"
    )
}

/// 行を丸ごと囲む `<span style="color: red">` 〜 `</span>` は、段落の色・サイズとして扱う
fn span_block_attrs(tag: &HtmlTag) -> BlockAttributes {
    let css = match inline_kind(tag) {
        InlineKind::Styled(css) => css,
        _ => CssInline::default(),
    };
    BlockAttributes {
        color: css.style.color,
        font_size: css.style.size,
        ..BlockAttributes::default()
    }
}

fn is_block_node(node: &Node) -> bool {
    match node {
        Node::Element { tag, .. } => is_block_tag(&tag.name) || is_dropped_tag(&tag.name),
        Node::Text(_) => false,
    }
}

/// 子ノードの列をブロックの列にする（続いた行内要素は1つの段落にまとめる）
fn children_to_blocks(children: &[Node], out: &mut Vec<Block>) {
    let mut run: Vec<Node> = Vec::new();
    let flush = |run: &mut Vec<Node>, out: &mut Vec<Block>| {
        if run.is_empty() {
            return;
        }
        let content = nodes_to_inlines(&std::mem::take(run));
        if !content.is_empty() {
            out.push(Block::Paragraph {
                content,
                attrs: BlockAttributes::default(),
            });
        }
    };
    for child in children {
        if is_block_node(child) {
            flush(&mut run, out);
            node_to_blocks(child, out);
        } else {
            run.push(child.clone());
        }
    }
    flush(&mut run, out);
}

fn node_to_blocks(node: &Node, out: &mut Vec<Block>) {
    let Node::Element { tag, children, .. } = node else {
        let content = nodes_to_inlines(std::slice::from_ref(node));
        if !content.is_empty() {
            out.push(Block::Paragraph {
                content,
                attrs: BlockAttributes::default(),
            });
        }
        return;
    };
    let name = tag.name.as_str();
    if is_dropped_tag(name) {
        return;
    }
    let (attrs, page_break) = block_attrs_from_tag(tag);
    if page_break {
        out.push(Block::PageBreak);
    }
    match name {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = name[1..].parse::<u8>().unwrap_or(1);
            let content = nodes_to_inlines(children);
            if !content.is_empty() {
                out.push(Block::Heading {
                    level,
                    content,
                    attrs,
                });
            }
        }
        "hr" => out.push(Block::HorizontalRule),
        "blockquote" => {
            let mut blocks = Vec::new();
            children_to_blocks(children, &mut blocks);
            out.push(Block::BlockQuote { blocks, attrs });
        }
        "ul" | "ol" => out.push(list_block(tag, children, attrs)),
        "table" => table_blocks(children, attrs, out),
        "pre" => {
            let mut code = String::new();
            collect_raw_text(children, &mut code);
            let code = code.strip_prefix('\n').unwrap_or(&code).to_string();
            out.push(Block::CodeBlock {
                lang: None,
                code: if code.ends_with('\n') {
                    code
                } else {
                    format!("{code}\n")
                },
                attrs,
            });
        }
        "summary" | "dt" | "caption" => {
            let content = nodes_to_inlines(children);
            if !content.is_empty() {
                out.push(Block::Paragraph {
                    content: vec![Inline::Strong(content)],
                    attrs,
                });
            }
        }
        // 表の部品だけが表の外に書かれた場合などは、中身を段落として残す
        _ => {
            let mut blocks = Vec::new();
            children_to_blocks(children, &mut blocks);
            let mut attrs = attrs;
            if name == "dd" && attrs.indent_left.is_none() {
                attrs.indent_left = Some("2em".to_string());
            }
            for mut block in blocks {
                apply_container_attrs(&mut block, &attrs);
                out.push(block);
            }
        }
    }
}

fn list_block(tag: &HtmlTag, children: &[Node], attrs: BlockAttributes) -> Block {
    let ordered = tag.name == "ol";
    let start = tag
        .attr("start")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1);
    let mut items = Vec::new();
    for child in children {
        let Node::Element {
            tag: li,
            children: li_children,
            ..
        } = child
        else {
            continue;
        };
        if li.name != "li" {
            continue;
        }
        let mut blocks = Vec::new();
        children_to_blocks(li_children, &mut blocks);
        let mut item = ListItem::default();
        let mut iter = blocks.into_iter();
        match iter.next() {
            Some(Block::Paragraph { content, .. }) => item.content = content,
            Some(other) => item.children.push(other),
            None => {}
        }
        item.children.extend(iter);
        items.push(item);
    }
    Block::List {
        ordered,
        start,
        items,
        attrs,
    }
}

/// 升目1つ分：中身と結合の指定
type GridCell = (Vec<Inline>, CellMerge);

struct HtmlCell {
    content: Vec<Inline>,
    colspan: usize,
    rowspan: usize,
    align: Option<Alignment>,
    header: bool,
}

fn table_blocks(children: &[Node], attrs: BlockAttributes, out: &mut Vec<Block>) {
    let mut rows: Vec<Vec<HtmlCell>> = Vec::new();
    let mut caption: Option<Vec<Inline>> = None;
    fn collect_rows(
        nodes: &[Node],
        rows: &mut Vec<Vec<HtmlCell>>,
        caption: &mut Option<Vec<Inline>>,
    ) {
        for node in nodes {
            let Node::Element { tag, children, .. } = node else {
                continue;
            };
            match tag.name.as_str() {
                "thead" | "tbody" | "tfoot" => collect_rows(children, rows, caption),
                "caption" => *caption = Some(nodes_to_inlines(children)),
                "tr" => {
                    let mut row = Vec::new();
                    for cell in children {
                        let Node::Element {
                            tag: cell_tag,
                            children: cell_children,
                            ..
                        } = cell
                        else {
                            continue;
                        };
                        if cell_tag.name != "td" && cell_tag.name != "th" {
                            continue;
                        }
                        let span = |key: &str| {
                            cell_tag
                                .attr(key)
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(1)
                                .clamp(1, 50)
                        };
                        let (cell_attrs, _) = block_attrs_from_tag(cell_tag);
                        row.push(HtmlCell {
                            content: nodes_to_inlines(cell_children),
                            colspan: span("colspan"),
                            rowspan: span("rowspan"),
                            align: cell_attrs.align,
                            header: cell_tag.name == "th",
                        });
                    }
                    rows.push(row);
                }
                _ => {}
            }
        }
    }
    collect_rows(children, &mut rows, &mut caption);
    if let Some(caption) = caption.filter(|c| !c.is_empty()) {
        out.push(Block::Paragraph {
            content: vec![Inline::Strong(caption)],
            attrs: BlockAttributes {
                align: Some(Alignment::Center),
                ..BlockAttributes::default()
            },
        });
    }
    rows.retain(|r| !r.is_empty());
    if rows.is_empty() {
        return;
    }

    // 結合セルを含めた升目に並べ直す。結合で覆われる升目には `<`（左と結合）/ `^`（上と結合）を置く
    let row_count = rows.len();
    let mut grid: Vec<Vec<Option<GridCell>>> = vec![Vec::new(); row_count];
    let mut alignments: Vec<Option<Alignment>> = Vec::new();
    for (r, row) in rows.into_iter().enumerate() {
        let mut c = 0;
        for cell in row {
            while grid[r].get(c).is_some_and(Option::is_some) {
                c += 1;
            }
            if alignments.len() <= c {
                alignments.resize(c + 1, None);
            }
            if alignments[c].is_none() && !cell.header {
                alignments[c] = cell.align;
            }
            let mut content = Some(cell.content);
            for dr in 0..cell.rowspan.min(row_count - r) {
                for dc in 0..cell.colspan {
                    let target = &mut grid[r + dr];
                    if target.len() <= c + dc {
                        target.resize(c + dc + 1, None);
                    }
                    let merge = match (dr, dc) {
                        (0, 0) => CellMerge::None,
                        (_, 0) => CellMerge::Up,
                        _ => CellMerge::Left,
                    };
                    let cell_content = if merge == CellMerge::None {
                        content.take().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    target[c + dc] = Some((cell_content, merge));
                }
            }
            c += cell.colspan;
        }
    }
    let col_count = grid.iter().map(Vec::len).max().unwrap_or(0).max(1);
    alignments.resize(col_count, None);
    let mut merges = TableMerges::default();
    let mut all_rows: Vec<Vec<Vec<Inline>>> = Vec::new();
    for row in grid {
        let mut cells = Vec::with_capacity(col_count);
        let mut row_merges = Vec::with_capacity(col_count);
        for c in 0..col_count {
            let (content, merge) = row.get(c).cloned().flatten().unwrap_or_default();
            cells.push(content);
            row_merges.push(merge);
        }
        all_rows.push(cells);
        merges.rows.push(row_merges);
    }
    // Markdownの表と同じく、1行目を見出し行にする
    let headers = all_rows.remove(0);
    merges.header = merges.rows.remove(0);
    out.push(Block::Table {
        headers,
        alignments,
        rows: all_rows,
        attrs,
        merges,
    });
}

fn collect_raw_text(nodes: &[Node], out: &mut String) {
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(t),
            Node::Element { tag, children, .. } => {
                if tag.name == "br" {
                    out.push('\n');
                }
                collect_raw_text(children, out);
            }
        }
    }
}

/// 子ノードの列を行内要素の列にする（空白をまとめ、前後の空白を除く）
fn nodes_to_inlines(nodes: &[Node]) -> Vec<Inline> {
    let mut out = Vec::new();
    for node in nodes {
        node_to_inlines(node, &mut out);
    }
    trim_inline_edges(out)
}

fn node_to_inlines(node: &Node, out: &mut Vec<Inline>) {
    match node {
        Node::Text(t) => push_collapsed_text(t, out),
        Node::Element { tag, children, .. } => {
            let name = tag.name.as_str();
            match name {
                "br" => out.push(Inline::HardBreak),
                "img" => out.extend(image_from_tag(tag)),
                "wbr" => {}
                _ if is_dropped_tag(name) => {}
                // 行内に書かれたブロックのタグは、中身だけを並べる
                _ if is_block_tag(name) => {
                    for child in children {
                        node_to_inlines(child, out);
                    }
                }
                _ => {
                    let mut inner = Vec::new();
                    for child in children {
                        node_to_inlines(child, &mut inner);
                    }
                    out.extend(wrap_inline(inline_kind(tag), inner));
                }
            }
        }
    }
}

/// HTMLの空白の扱い：連続する空白は1つにまとめ、改行を含むものは改行（`SoftBreak`）にする
fn push_collapsed_text(text: &str, out: &mut Vec<Inline>) {
    let mut buf = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() && c != '\u{a0}' {
            let mut newline = c == '\n';
            while let Some(&n) = chars.peek() {
                if n.is_whitespace() && n != '\u{a0}' {
                    newline |= n == '\n';
                    chars.next();
                } else {
                    break;
                }
            }
            if newline {
                if !buf.is_empty() {
                    out.push(Inline::Text(std::mem::take(&mut buf)));
                }
                out.push(Inline::SoftBreak);
            } else {
                buf.push(' ');
            }
        } else {
            buf.push(c);
        }
    }
    if !buf.is_empty() {
        out.push(Inline::Text(buf));
    }
}

fn trim_inline_edges(mut inlines: Vec<Inline>) -> Vec<Inline> {
    loop {
        match inlines.first_mut() {
            Some(Inline::SoftBreak) => {
                inlines.remove(0);
            }
            Some(Inline::Text(t)) => {
                let trimmed = t.trim_start_matches(' ');
                if trimmed.is_empty() {
                    inlines.remove(0);
                } else {
                    *t = trimmed.to_string();
                    break;
                }
            }
            _ => break,
        }
    }
    loop {
        match inlines.last_mut() {
            Some(Inline::SoftBreak) => {
                inlines.pop();
            }
            Some(Inline::Text(t)) => {
                let trimmed = t.trim_end_matches(' ');
                if trimmed.is_empty() {
                    inlines.pop();
                } else {
                    *t = trimmed.to_string();
                    break;
                }
            }
            _ => break,
        }
    }
    inlines
}

/// 入れ物（`<div align="center">` など）の書式を中のブロックへ付ける。
/// ブロック自身に同じ指定があればそちらを優先する
pub fn apply_container_attrs(block: &mut Block, container: &BlockAttributes) {
    let Some(attrs) = block_attrs_mut(block) else {
        return;
    };
    macro_rules! inherit {
        ($($field:ident),*) => {
            $(if attrs.$field.is_none() {
                attrs.$field = container.$field.clone();
            })*
        };
    }
    inherit!(
        align,
        line_height,
        font_size,
        color,
        block_width,
        indent_left,
        indent_right
    );
    attrs.boxed |= container.boxed;
}

pub fn block_attrs_mut(block: &mut Block) -> Option<&mut BlockAttributes> {
    match block {
        Block::Heading { attrs, .. }
        | Block::Paragraph { attrs, .. }
        | Block::List { attrs, .. }
        | Block::Table { attrs, .. }
        | Block::BlockQuote { attrs, .. }
        | Block::CodeBlock { attrs, .. }
        | Block::RawTypst { attrs, .. } => Some(attrs),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 書き間違いの検出
// ---------------------------------------------------------------------------

/// 原稿1行の中のHTMLタグを調べ、出力に反映されないものを警告文にする
pub fn lint_html_line(line: &str) -> Vec<String> {
    let mut messages = Vec::new();
    let mut rest = line;
    while let Some(pos) = rest.find('<') {
        rest = &rest[pos..];
        let Some((tag, len)) = parse_tag_at(rest) else {
            rest = &rest[1..];
            continue;
        };
        rest = &rest[len..];
        let Some(tag) = tag else {
            continue;
        };
        if tag.closing {
            continue;
        }
        let name = tag.name.as_str();
        if is_dropped_tag(name) {
            messages.push(format!(
                "HTMLの <{name}> は出力できないため、中身ごと省かれます"
            ));
            continue;
        }
        if !is_supported_tag(name) {
            messages.push(format!(
                "HTMLの <{name}> には対応していません（タグは無視され、中の文字だけが表示されます）"
            ));
        }
        if tag.attr("class").is_some() {
            messages.push(format!(
                "<{name}> の class は反映されません（style=\"...\" で直接指定してください）"
            ));
        }
        if let Some(style) = tag.attr("style") {
            for (key, val) in css_declarations(style) {
                if !SUPPORTED_CSS.contains(&key.as_str()) {
                    messages.push(format!(
                        "<{name}> の style「{key}」には対応していません（使える指定はマニュアル9.19を参照）"
                    ));
                    continue;
                }
                let ok = match key.as_str() {
                    "color" | "background-color" => css_color(&val).is_some(),
                    "font-size" => css_font_size(&val).is_some(),
                    "width" | "margin-left" | "margin-right" | "padding-left" | "padding-right" => {
                        css_length(&val).is_some()
                    }
                    "line-height" => css_line_height(&val).is_some(),
                    _ => true,
                };
                if !ok {
                    messages.push(format!(
                        "<{name}> の style「{key}: {val}」の値を読み取れません"
                    ));
                }
            }
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Inline {
        Inline::Text(s.to_string())
    }

    fn blocks(html: &str) -> Vec<Block> {
        parse_block_fragment(html)
            .into_iter()
            .filter_map(|i| match i {
                FragmentItem::Block(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn classifies_inline_tags() {
        assert_eq!(
            classify_inline_html("<sup>"),
            InlineHtml::Open {
                name: "sup".into(),
                kind: InlineKind::Superscript
            }
        );
        assert_eq!(
            classify_inline_html("</SPAN>"),
            InlineHtml::Close("span".into())
        );
        assert_eq!(
            classify_inline_html("<br/>"),
            InlineHtml::Void(Inline::HardBreak)
        );
        assert_eq!(classify_inline_html("<!-- memo -->"), InlineHtml::Ignore);
        let InlineHtml::Open {
            kind: InlineKind::Styled(css),
            ..
        } = classify_inline_html("<span style=\"color: red; font-size: 16px; font-weight: bold\">")
        else {
            panic!("styled span expected");
        };
        assert_eq!(css.style.color.as_deref(), Some("#c5221f"));
        assert_eq!(css.style.size.as_deref(), Some("12pt"));
        assert!(css.bold);
    }

    #[test]
    fn autolinks_are_not_tags() {
        assert_eq!(
            classify_inline_html("<https://example.com>"),
            InlineHtml::Ignore
        );
    }

    #[test]
    fn ruby_pairs_bases_with_readings() {
        let inner = vec![
            text("漢"),
            Inline::Ruby {
                base: String::new(),
                text: "かん".into(),
            },
            text("字"),
            Inline::Ruby {
                base: String::new(),
                text: "じ".into(),
            },
        ];
        assert_eq!(
            combine_ruby(inner),
            vec![
                Inline::Ruby {
                    base: "漢".into(),
                    text: "かん".into()
                },
                Inline::Ruby {
                    base: "字".into(),
                    text: "じ".into()
                },
            ]
        );
    }

    #[test]
    fn self_contained_div_becomes_paragraph() {
        let b = blocks("<div align=\"center\">中央の<b>太字</b></div>\n");
        assert_eq!(
            b,
            vec![Block::Paragraph {
                content: vec![text("中央の"), Inline::Strong(vec![text("太字")])],
                attrs: BlockAttributes {
                    align: Some(Alignment::Center),
                    ..BlockAttributes::default()
                },
            }]
        );
    }

    #[test]
    fn unclosed_container_and_stray_close() {
        let items = parse_block_fragment("<div style=\"text-align: right; color: navy\">\n");
        assert!(matches!(
            &items[..],
            [FragmentItem::Open { name, attrs, quote: false }]
                if name == "div" && attrs.align == Some(Alignment::Right)
                    && attrs.color.as_deref() == Some("#000080")
        ));
        assert_eq!(
            parse_block_fragment("</div>\n"),
            vec![FragmentItem::Close("div".into())]
        );
    }

    #[test]
    fn details_with_summary_opens_container() {
        let items = parse_block_fragment("<details>\n<summary>詳細</summary>\n");
        assert!(matches!(&items[0], FragmentItem::Open { name, .. } if name == "details"));
        assert_eq!(
            items[1],
            FragmentItem::Block(Block::Paragraph {
                content: vec![Inline::Strong(vec![text("詳細")])],
                attrs: BlockAttributes::default(),
            })
        );
    }

    #[test]
    fn html_table_with_spans() {
        let b = blocks(
            "<table>\n<tr><th colspan=\"2\">A</th></tr>\n<tr><td rowspan=\"2\">B</td><td>C</td></tr>\n<tr><td>D</td></tr>\n</table>\n",
        );
        let [
            Block::Table {
                headers,
                rows,
                merges,
                ..
            },
        ] = &b[..]
        else {
            panic!("table expected: {b:?}");
        };
        assert_eq!(headers, &vec![vec![text("A")], vec![]]);
        assert_eq!(merges.header, vec![CellMerge::None, CellMerge::Left]);
        assert_eq!(rows[0], vec![vec![text("B")], vec![text("C")]]);
        assert_eq!(rows[1], vec![vec![], vec![text("D")]]);
        assert_eq!(merges.rows[1], vec![CellMerge::Up, CellMerge::None]);
    }

    #[test]
    fn html_lists_and_headings() {
        let b = blocks("<ol start=\"3\"><li>一</li><li>二<ul><li>子</li></ul></li></ol>\n");
        let [
            Block::List {
                ordered: true,
                start: 3,
                items,
                ..
            },
        ] = &b[..]
        else {
            panic!("list expected: {b:?}");
        };
        assert_eq!(items[0].content, vec![text("一")]);
        assert!(matches!(
            &items[1].children[0],
            Block::List { ordered: false, .. }
        ));

        let b = blocks("<h2 style=\"color: #188038\">見出し</h2>\n");
        assert!(
            matches!(&b[0], Block::Heading { level: 2, attrs, .. } if attrs.color.as_deref() == Some("#188038"))
        );
    }

    #[test]
    fn scripts_are_dropped() {
        assert!(blocks("<script>alert('<b>')</script>\n").is_empty());
    }

    #[test]
    fn entities_and_whitespace() {
        let b = blocks("<p>A&amp;B   C\n  D&#x3042;</p>\n");
        assert_eq!(
            b,
            vec![Block::Paragraph {
                content: vec![text("A&B C"), Inline::SoftBreak, text("Dあ")],
                attrs: BlockAttributes::default(),
            }]
        );
    }

    #[test]
    fn lint_reports_unsupported_tags_and_css() {
        assert!(lint_html_line("<sup>2</sup> と <span style=\"color: red\">赤</span>").is_empty());
        let m = lint_html_line("<marquee>流れる</marquee>");
        assert!(m[0].contains("marquee"), "{m:?}");
        let m = lint_html_line("<div style=\"display: flex\">");
        assert!(m[0].contains("display"), "{m:?}");
        let m = lint_html_line("<iframe src=\"x\"></iframe>");
        assert!(m[0].contains("省かれます"), "{m:?}");
        assert!(lint_html_line("比較 a < b と <https://example.com>").is_empty());
    }

    /// `docs/html-check/sample.md` を3形式で書き出す（目で確かめる用）。
    /// `$env:TYPER_EXPORT_DIR = "出力先"; cargo test export_html_check_sample -- --ignored`
    #[test]
    #[ignore]
    fn export_html_check_sample() {
        let out_dir = std::path::PathBuf::from(
            std::env::var("TYPER_EXPORT_DIR").expect("set TYPER_EXPORT_DIR"),
        );
        std::fs::create_dir_all(&out_dir).unwrap();
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/html-check");
        let src = std::fs::read_to_string(
            std::env::var("TYPER_SAMPLE")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| base.join("sample.md")),
        )
        .unwrap();
        for w in crate::lint::lint_markdown(&src) {
            println!("warning line {}: {}", w.line, w.message);
        }
        let doc = crate::parser::parse_document(&src);
        let docx = crate::docx_export::generate_docx_bytes_with_base(&doc, Some(&base)).unwrap();
        std::fs::write(out_dir.join("sample.docx"), docx).unwrap();
        let html = crate::html_export::generate_html_with_base(&doc, Some(&base));
        std::fs::write(out_dir.join("sample.html"), html).unwrap();
        let code = crate::typst_gen::generate_typst_source_with_base(&doc, Some(&base));
        let pdf = crate::typst_engine::TypstEngine::new()
            .export_pdf(&code)
            .unwrap();
        std::fs::write(out_dir.join("sample.pdf"), pdf).unwrap();
    }
}
