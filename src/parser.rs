//! 独自マークアップ拡張対応のMarkdownパーサー
//!
//! 標準Markdown (`pulldown-cmark`) をベースにしつつ、以下の拡張構文を解析して
//! 内部文書モデル (`crate::model::Document`) を生成する。
//!
//! 1. 先頭YAML風フロントマター (`---` 〜 `---`)
//! 2. ブロック直前属性行 (`{widths: 20%, 50%, 30%}`, `{align: right}`, `{line-height: 1.2}` 等)
//! 3. 改ページ指定 (`:::pagebreak` または `{pagebreak}`)
//! 4. インライン装飾 (`[重要]{red}`, `[テキスト]{color: red, size: 12pt}`, `{color:red|重要}`)

use crate::model::{
    Alignment, Block, BlockAttributes, CellMerge, Document, DocumentSettings, FontChoice, Inline,
    InlineStyle, ListItem, Orientation, TableMerges,
};
use pulldown_cmark::{Alignment as CmarkAlign, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::fmt::Write;

const ATTR_MARKER_PREFIX: &str = "@@TYPER_ATTR:";
const ATTR_MARKER_SUFFIX: &str = "@@";
const PAGEBREAK_MARKER: &str = "@@TYPER_PAGEBREAK@@";
const TOC_MARKER: &str = "@@TYPER_TOC@@";
const SPACE_MARKER_PREFIX: &str = "@@TYPER_SPACE:";
const SPACE_MARKER_SUFFIX: &str = "@@";
const COLUMNS_START_MARKER_PREFIX: &str = "@@TYPER_COLUMNS_START:";
const COLUMNS_START_MARKER_SUFFIX: &str = "@@";
const COLUMNS_END_MARKER: &str = "@@TYPER_COLUMNS_END@@";

/// フロントマターだけを読み、`{{key}}` を置き換える前の設定を返す。
/// ページ設定バーはこの値をフロントマターへ書き戻すため、置き換え済みの値
/// （`parse_document` の結果）を使うと `{{会社名}}` が実際の値で上書きされてしまう
pub fn parse_settings(input: &str) -> DocumentSettings {
    extract_frontmatter(input).0
}

/// 原稿テキスト全体を解析して内部文書モデル (`Document`) を返す
pub fn parse_document(input: &str) -> Document {
    let (mut settings, body) = extract_frontmatter(input);
    for field in [
        &mut settings.title,
        &mut settings.header_text,
        &mut settings.footer_text,
        &mut settings.watermark,
    ] {
        if let Some(text) = field.as_mut() {
            *text = replace_vars_in_line(text, &settings.custom_vars);
        }
    }
    // `title` は以前は独自変数の1つとして扱われていたため、`{{title}}` での差し込みも引き続き効かせる
    // （タイトル自体の `{{会社名}}` を置き換えた後の値を差し込む）
    let mut vars = settings.custom_vars.clone();
    if let Some(title) = &settings.title {
        vars.entry("title".to_string())
            .or_insert_with(|| title.clone());
    }
    let substituted = substitute_custom_vars(body, &vars);
    let (preprocessed, line_map) = preprocess_block_directives(&substituted);
    // `body` は `input` の末尾部分なので、その手前（フロントマター）の行数を数えれば本文の開始行が分かる。
    // 変数の差し込みは1行ずつ置き換えるだけで行数を変えないため、そのまま対応づけられる
    let body_offset = input[..input.len() - body.len()].matches('\n').count();
    let locator = SourceLineLocator::new(&preprocessed, line_map, body_offset);
    // 段落・見出しは終わりのイベントでブロックを作るため、始まった行を覚えておく
    let mut text_block_line: Option<usize> = None;

    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_MATH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);

    let parser = Parser::new_ext(&preprocessed, options);

    let mut blocks = Vec::new();
    let mut pending_attrs = BlockAttributes::default();

    // 状態管理用スタック・バッファ
    let mut current_inlines: Vec<Inline> = Vec::new();
    let mut inline_stack: Vec<(InlineContainer, Vec<Inline>)> = Vec::new();

    let mut in_heading: Option<u8> = None;

    // 引用・リスト・リスト項目・段組み・脚注定義の入れ子を1本のスタックで管理する。
    // 完成したブロックは常に `emit_block` 経由で「いま開いている一番内側の入れ物」に入る
    let mut stack: Vec<Frame> = Vec::new();
    let mut footnote_defs: std::collections::HashMap<String, Vec<Block>> =
        std::collections::HashMap::new();

    let mut in_code_block: Option<(Option<String>, BlockAttributes)> = None;
    let mut code_buffer = String::new();

    let mut in_table: Option<TableState> = None;

    // HTMLブロック（`<div>` で始まる行など）の中身と、その開始行
    let mut html_block: Option<(String, usize)> = None;

    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(tag) => {
                // リスト項目の地の文（空行なしのリストでは段落で囲まれない）は、
                // 項目内で次のブロックが始まる前に項目の本文として確定させる
                if is_block_tag(&tag) {
                    unwind_html_inlines(&mut inline_stack, &mut current_inlines);
                    flush_tight_item_text(&mut stack, &mut blocks, &mut current_inlines);
                }
                let line = locator.line_at(range.start);
                match tag {
                    Tag::HtmlBlock => {
                        html_block = Some((String::new(), line));
                    }
                    Tag::Heading { level, .. } => {
                        in_heading = Some(heading_level_to_u8(level));
                        text_block_line = Some(line);
                        current_inlines.clear();
                    }
                    Tag::Paragraph => {
                        text_block_line = Some(line);
                        current_inlines.clear();
                    }
                    Tag::BlockQuote(_) => {
                        stack.push(Frame::Quote {
                            blocks: Vec::new(),
                            attrs: take_attrs_at(&mut pending_attrs, line),
                        });
                    }
                    Tag::List(start_num) => {
                        stack.push(Frame::List {
                            ordered: start_num.is_some(),
                            start: start_num.unwrap_or(1),
                            attrs: take_attrs_at(&mut pending_attrs, line),
                            items: Vec::new(),
                        });
                    }
                    Tag::Item => {
                        current_inlines.clear();
                        stack.push(Frame::Item(ListItem {
                            source_line: Some(line),
                            ..ListItem::default()
                        }));
                    }
                    Tag::FootnoteDefinition(label) => {
                        stack.push(Frame::Footnote {
                            label: label.to_string(),
                            blocks: Vec::new(),
                        });
                    }
                    Tag::CodeBlock(kind) => {
                        let lang = match kind {
                            pulldown_cmark::CodeBlockKind::Fenced(l) if !l.is_empty() => {
                                Some(l.to_string())
                            }
                            _ => None,
                        };
                        let attrs = take_attrs_at(&mut pending_attrs, line);
                        in_code_block = Some((lang, attrs));
                        code_buffer.clear();
                    }
                    Tag::Table(alignments) => {
                        let mapped_aligns = alignments
                            .into_iter()
                            .map(|a| match a {
                                CmarkAlign::None => None,
                                CmarkAlign::Left => Some(Alignment::Left),
                                CmarkAlign::Center => Some(Alignment::Center),
                                CmarkAlign::Right => Some(Alignment::Right),
                            })
                            .collect();
                        let attrs = take_attrs_at(&mut pending_attrs, line);
                        in_table = Some(TableState {
                            alignments: mapped_aligns,
                            headers: Vec::new(),
                            rows: Vec::new(),
                            current_row: Vec::new(),
                            in_header: false,
                            attrs,
                            current_merges: Vec::new(),
                            merges: TableMerges::default(),
                        });
                    }
                    Tag::TableHead => {
                        if let Some(t) = &mut in_table {
                            t.in_header = true;
                            t.current_row.clear();
                            t.current_merges.clear();
                        }
                    }
                    Tag::TableRow => {
                        if let Some(t) = &mut in_table {
                            t.current_row.clear();
                            t.current_merges.clear();
                        }
                    }
                    Tag::TableCell => {
                        current_inlines.clear();
                        // 結合の指定は原稿の文字そのもので判定する（解析後の文字では
                        // `\<`（記号としての `<`）と区別できないため）
                        if let Some(t) = &mut in_table {
                            let merge = match preprocessed[range.clone()].trim() {
                                "<" => CellMerge::Left,
                                "^" => CellMerge::Up,
                                _ => CellMerge::None,
                            };
                            t.current_merges.push(merge);
                        }
                    }
                    Tag::Strong => {
                        let prev = std::mem::take(&mut current_inlines);
                        inline_stack.push((InlineContainer::Strong, prev));
                    }
                    Tag::Emphasis => {
                        let prev = std::mem::take(&mut current_inlines);
                        inline_stack.push((InlineContainer::Emphasis, prev));
                    }
                    Tag::Strikethrough => {
                        let prev = std::mem::take(&mut current_inlines);
                        inline_stack.push((InlineContainer::Strikethrough, prev));
                    }
                    Tag::Link { dest_url, .. } => {
                        let prev = std::mem::take(&mut current_inlines);
                        inline_stack.push((InlineContainer::Link(dest_url.to_string()), prev));
                    }
                    Tag::Image { dest_url, .. } => {
                        let prev = std::mem::take(&mut current_inlines);
                        inline_stack.push((InlineContainer::Image(dest_url.to_string()), prev));
                    }
                    _ => {}
                }
            }
            Event::End(tag_end) => {
                // 閉じ忘れの行内HTMLタグは、段落・見出し・セルの終わり、
                // またはそれを含むMarkdownの書式（`**...**` など）の終わりで閉じる
                unwind_html_inlines(&mut inline_stack, &mut current_inlines);
                match tag_end {
                    TagEnd::HtmlBlock => {
                        if let Some((html, line)) = html_block.take() {
                            let container_attrs = std::mem::take(&mut pending_attrs);
                            for item in crate::html_input::parse_block_fragment(&html) {
                                handle_html_fragment_item(
                                    item,
                                    line,
                                    &container_attrs,
                                    &mut stack,
                                    &mut blocks,
                                    &mut footnote_defs,
                                );
                            }
                        }
                    }
                    TagEnd::Heading(_) => {
                        if let Some(level) = in_heading.take() {
                            let content =
                                expand_custom_inlines(std::mem::take(&mut current_inlines));
                            let mut attrs = std::mem::take(&mut pending_attrs);
                            attrs.source_line = text_block_line.take();
                            let block = Block::Heading {
                                level,
                                content,
                                attrs,
                            };
                            emit_block(&mut stack, &mut blocks, block);
                        }
                    }
                    TagEnd::Paragraph => {
                        let raw_inlines = std::mem::take(&mut current_inlines);
                        // マーカー段落かどうか判定
                        if let Some(single_text) = as_single_plain_text(&raw_inlines) {
                            let trimmed = single_text.trim();
                            if trimmed == PAGEBREAK_MARKER {
                                pending_attrs = BlockAttributes::default();
                                emit_block(&mut stack, &mut blocks, Block::PageBreak);
                                continue;
                            }
                            if trimmed == TOC_MARKER {
                                pending_attrs = BlockAttributes::default();
                                emit_block(&mut stack, &mut blocks, Block::TableOfContents);
                                continue;
                            }
                            if let Some(attr_str) = trimmed
                                .strip_prefix(ATTR_MARKER_PREFIX)
                                .and_then(|s| s.strip_suffix(ATTR_MARKER_SUFFIX))
                            {
                                parse_block_attributes_into(attr_str, &mut pending_attrs);
                                continue;
                            }
                            if let Some(height) = trimmed
                                .strip_prefix(SPACE_MARKER_PREFIX)
                                .and_then(|s| s.strip_suffix(SPACE_MARKER_SUFFIX))
                            {
                                emit_block(
                                    &mut stack,
                                    &mut blocks,
                                    Block::Spacer {
                                        height: height.to_string(),
                                    },
                                );
                                continue;
                            }
                            if let Some(count_str) = trimmed
                                .strip_prefix(COLUMNS_START_MARKER_PREFIX)
                                .and_then(|s| s.strip_suffix(COLUMNS_START_MARKER_SUFFIX))
                            {
                                let count = count_str.parse::<u8>().unwrap_or(2).clamp(2, 4);
                                stack.push(Frame::Columns {
                                    count,
                                    blocks: Vec::new(),
                                });
                                continue;
                            }
                            if trimmed == COLUMNS_END_MARKER {
                                // 段組みは、いま一番内側で開いているものだけを閉じる
                                // （引用の中など、段組みの外側で書かれた終了指定は無視する）
                                if matches!(stack.last(), Some(Frame::Columns { .. })) {
                                    close_top_frame(&mut stack, &mut blocks, &mut footnote_defs);
                                }
                                continue;
                            }
                        }

                        let content = expand_custom_inlines(raw_inlines);
                        let mut attrs = std::mem::take(&mut pending_attrs);
                        attrs.source_line = text_block_line.take();
                        let block = Block::Paragraph { content, attrs };
                        emit_block(&mut stack, &mut blocks, block);
                    }
                    TagEnd::BlockQuote(_) => {
                        close_through(&mut stack, &mut blocks, &mut footnote_defs, |f| {
                            matches!(f, Frame::Quote { .. })
                        });
                    }
                    TagEnd::Item => {
                        flush_tight_item_text(&mut stack, &mut blocks, &mut current_inlines);
                        close_through(&mut stack, &mut blocks, &mut footnote_defs, |f| {
                            matches!(f, Frame::Item(_))
                        });
                    }
                    TagEnd::List(_) => {
                        close_through(&mut stack, &mut blocks, &mut footnote_defs, |f| {
                            matches!(f, Frame::List { .. })
                        });
                    }
                    TagEnd::FootnoteDefinition => {
                        close_through(&mut stack, &mut blocks, &mut footnote_defs, |f| {
                            matches!(f, Frame::Footnote { .. })
                        });
                    }
                    TagEnd::CodeBlock => {
                        if let Some((lang, attrs)) = in_code_block.take() {
                            let code = std::mem::take(&mut code_buffer);
                            let block = if lang.as_deref() == Some("typst") {
                                Block::RawTypst { code, attrs }
                            } else {
                                Block::CodeBlock { lang, code, attrs }
                            };
                            emit_block(&mut stack, &mut blocks, block);
                        }
                    }
                    TagEnd::TableCell => {
                        if let Some(t) = &mut in_table {
                            let cell_inlines =
                                expand_custom_inlines(std::mem::take(&mut current_inlines));
                            t.current_row.push(cell_inlines);
                        }
                    }
                    TagEnd::TableHead => {
                        if let Some(t) = &mut in_table {
                            t.headers = std::mem::take(&mut t.current_row);
                            t.merges.header = std::mem::take(&mut t.current_merges);
                            t.in_header = false;
                        }
                    }
                    TagEnd::TableRow => {
                        if let Some(t) = &mut in_table {
                            let row = std::mem::take(&mut t.current_row);
                            let merges = std::mem::take(&mut t.current_merges);
                            if !row.is_empty() {
                                t.rows.push(row);
                                t.merges.rows.push(merges);
                            }
                        }
                    }
                    TagEnd::Table => {
                        if let Some(t) = in_table.take() {
                            let block = Block::Table {
                                headers: t.headers,
                                alignments: t.alignments,
                                rows: t.rows,
                                attrs: t.attrs,
                                merges: t.merges,
                            };
                            emit_block(&mut stack, &mut blocks, block);
                        }
                    }
                    TagEnd::Strong
                    | TagEnd::Emphasis
                    | TagEnd::Strikethrough
                    | TagEnd::Link
                    | TagEnd::Image => {
                        if let Some((container, mut parent_inlines)) = inline_stack.pop() {
                            let inner = expand_custom_inlines(std::mem::take(&mut current_inlines));
                            let wrapped = match container {
                                InlineContainer::Strong => Inline::Strong(inner),
                                InlineContainer::Emphasis => Inline::Emphasis(inner),
                                InlineContainer::Strikethrough => Inline::Strikethrough(inner),
                                InlineContainer::Link(url) => Inline::Link { text: inner, url },
                                InlineContainer::Image(url) => {
                                    let alt = inlines_to_plain_text(&inner);
                                    Inline::Image {
                                        alt,
                                        url,
                                        width: None,
                                        float: false,
                                        offset_x: None,
                                        offset_y: None,
                                    }
                                }
                                // 行内HTMLはこの終わりのイベントの手前ですべて閉じているため、ここには来ない
                                InlineContainer::Html(_, kind) => {
                                    parent_inlines
                                        .extend(crate::html_input::wrap_inline(kind, inner));
                                    current_inlines = parent_inlines;
                                    continue;
                                }
                            };
                            parent_inlines.push(wrapped);
                            current_inlines = parent_inlines;
                        }
                    }
                    _ => {}
                }
            }
            Event::Html(html) => {
                if let Some((buf, _)) = &mut html_block {
                    buf.push_str(&html);
                }
            }
            Event::Text(text) => {
                if in_code_block.is_some() {
                    code_buffer.push_str(&text);
                } else {
                    current_inlines.push(Inline::Text(text.to_string()));
                }
            }
            Event::Code(code) => {
                current_inlines.push(Inline::Code(code.to_string()));
            }
            Event::InlineMath(tex) => {
                let followed_by_digit = preprocessed[range.end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
                current_inlines.push(math_or_literal_dollars(&tex, false, followed_by_digit));
            }
            Event::DisplayMath(tex) => {
                current_inlines.push(math_or_literal_dollars(&tex, true, false));
            }
            Event::SoftBreak => {
                current_inlines.push(Inline::SoftBreak);
            }
            Event::HardBreak => {
                current_inlines.push(Inline::HardBreak);
            }
            Event::InlineHtml(html) => {
                // `<br>` は表のセルなど1行でしか書けない箇所での改行にも使える
                // （物理行をまたげる `\` 改行の代替）
                use crate::html_input::{InlineHtml, classify_inline_html};
                match classify_inline_html(&html) {
                    InlineHtml::Void(inline) => current_inlines.push(inline),
                    InlineHtml::Open { name, kind } => {
                        let prev = std::mem::take(&mut current_inlines);
                        inline_stack.push((InlineContainer::Html(name, kind), prev));
                    }
                    InlineHtml::Close(name) => {
                        close_html_inline(&mut inline_stack, &mut current_inlines, &name);
                    }
                    InlineHtml::Ignore => {}
                }
            }
            Event::TaskListMarker(checked) => {
                if let Some(Frame::Item(item)) = stack.last_mut() {
                    item.checked = Some(checked);
                }
            }
            Event::FootnoteReference(label) => {
                current_inlines.push(Inline::FootnoteRef(label.to_string()));
            }
            Event::Rule => {
                flush_tight_item_text(&mut stack, &mut blocks, &mut current_inlines);
                pending_attrs = BlockAttributes::default();
                emit_block(&mut stack, &mut blocks, Block::HorizontalRule);
            }
        }
    }

    // 閉じ忘れの `:::columns` などが残っていれば、文書末で閉じる（中身を失わないように）
    while !stack.is_empty() {
        close_top_frame(&mut stack, &mut blocks, &mut footnote_defs);
    }

    resolve_footnotes(&mut blocks, &footnote_defs);

    Document { settings, blocks }
}

/// 直前の属性行で指定された属性を取り出し、ブロックの開始行を記録して返す
fn take_attrs_at(pending: &mut BlockAttributes, line: usize) -> BlockAttributes {
    let mut attrs = std::mem::take(pending);
    attrs.source_line = Some(line);
    attrs
}

/// ブロックの入れ子を管理するスタックの1段
enum Frame {
    Quote {
        blocks: Vec<Block>,
        attrs: BlockAttributes,
    },
    List {
        ordered: bool,
        start: u64,
        attrs: BlockAttributes,
        items: Vec<ListItem>,
    },
    Item(ListItem),
    Columns {
        count: u8,
        blocks: Vec<Block>,
    },
    Footnote {
        label: String,
        blocks: Vec<Block>,
    },
    /// 閉じタグが後のHTMLブロックにある `<div align="center">` などの入れ物
    Html {
        name: String,
        attrs: BlockAttributes,
        /// `<blockquote>`：中身を引用ブロックとしてまとめる
        quote: bool,
        blocks: Vec<Block>,
    },
}

/// 完成したブロックを、いま開いている一番内側の入れ物へ追加する
fn emit_block(stack: &mut [Frame], blocks: &mut Vec<Block>, block: Block) {
    match stack.last_mut() {
        Some(Frame::Quote { blocks: b, .. })
        | Some(Frame::Columns { blocks: b, .. })
        | Some(Frame::Footnote { blocks: b, .. })
        | Some(Frame::Html { blocks: b, .. }) => b.push(block),
        Some(Frame::Item(item)) => {
            // 項目の最初の段落はその項目の本文、2つ目以降のブロックは子として持つ
            match block {
                Block::Paragraph { content, .. }
                    if item.content.is_empty() && item.children.is_empty() =>
                {
                    item.content = content;
                }
                other => item.children.push(other),
            }
        }
        // リストの直下に項目以外のブロックが来ることはないが、念のため捨てずに外へ出す
        Some(Frame::List { .. }) | None => blocks.push(block),
    }
}

/// スタックの一番上を閉じ、出来上がったブロックを1つ外側の入れ物へ渡す
fn close_top_frame(
    stack: &mut Vec<Frame>,
    blocks: &mut Vec<Block>,
    footnote_defs: &mut std::collections::HashMap<String, Vec<Block>>,
) {
    let Some(frame) = stack.pop() else {
        return;
    };
    match frame {
        Frame::Quote { blocks: b, attrs } => {
            emit_block(stack, blocks, Block::BlockQuote { blocks: b, attrs });
        }
        Frame::List {
            ordered,
            start,
            attrs,
            items,
        } => emit_block(
            stack,
            blocks,
            Block::List {
                ordered,
                start,
                items,
                attrs,
            },
        ),
        Frame::Item(item) => match stack.last_mut() {
            Some(Frame::List { items, .. }) => items.push(item),
            // 項目がリストの外に取り残されることはないが、念のため本文として残す
            _ => {
                emit_block(
                    stack,
                    blocks,
                    Block::Paragraph {
                        content: item.content,
                        attrs: BlockAttributes::default(),
                    },
                );
                for child in item.children {
                    emit_block(stack, blocks, child);
                }
            }
        },
        Frame::Columns { count, blocks: b } => {
            emit_block(stack, blocks, Block::Columns { count, blocks: b });
        }
        Frame::Footnote { label, blocks: b } => {
            footnote_defs.entry(label).or_insert(b);
        }
        Frame::Html {
            attrs,
            quote: true,
            blocks: b,
            ..
        } => emit_block(stack, blocks, Block::BlockQuote { blocks: b, attrs }),
        Frame::Html {
            attrs, blocks: b, ..
        } => {
            for mut block in b {
                crate::html_input::apply_container_attrs(&mut block, &attrs);
                emit_block(stack, blocks, block);
            }
        }
    }
}

/// `is_target` に当てはまる段までスタックを閉じる（途中で閉じ忘れの段組み等があれば一緒に閉じる）。
/// 当てはまる段がなければ何もしない
fn close_through(
    stack: &mut Vec<Frame>,
    blocks: &mut Vec<Block>,
    footnote_defs: &mut std::collections::HashMap<String, Vec<Block>>,
    is_target: impl Fn(&Frame) -> bool,
) {
    if !stack.iter().any(&is_target) {
        return;
    }
    while let Some(top) = stack.last() {
        let done = is_target(top);
        close_top_frame(stack, blocks, footnote_defs);
        if done {
            break;
        }
    }
}

/// 段落で囲まれていないリスト項目の地の文を、項目の本文（または続きの段落）として確定させる
fn flush_tight_item_text(stack: &mut [Frame], blocks: &mut Vec<Block>, inlines: &mut Vec<Inline>) {
    if !matches!(stack.last(), Some(Frame::Item(_))) {
        return;
    }
    let raw = std::mem::take(inlines);
    let content = expand_custom_inlines(raw);
    let only_whitespace = content.iter().all(|i| match i {
        Inline::Text(t) => t.trim().is_empty(),
        Inline::SoftBreak | Inline::HardBreak => true,
        _ => false,
    });
    if only_whitespace {
        return;
    }
    emit_block(
        stack,
        blocks,
        Block::Paragraph {
            content: trim_trailing_breaks(content),
            attrs: BlockAttributes::default(),
        },
    );
}

/// 地の文の末尾に残った改行（次のブロック直前の改行）を取り除く
fn trim_trailing_breaks(mut content: Vec<Inline>) -> Vec<Inline> {
    while matches!(content.last(), Some(Inline::SoftBreak | Inline::HardBreak)) {
        content.pop();
    }
    content
}

fn is_block_tag(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::List(_)
            | Tag::CodeBlock(_)
            | Tag::Table(_)
            | Tag::FootnoteDefinition(_)
            | Tag::HtmlBlock
    )
}

/// 脚注参照（`[^ラベル]`）を定義の中身に置き換える。定義がなければ元の表記のまま文字として残す
/// 文書の出現順（＝各出力形式が描画する順）に辿るため、最初に参照された順に通し番号を振れる
fn resolve_footnotes(blocks: &mut [Block], defs: &std::collections::HashMap<String, Vec<Block>>) {
    let mut ids: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for_each_inline_list(blocks, &mut |inlines| {
        resolve_footnotes_in_inlines(inlines, defs, &mut ids);
    });
}

fn resolve_footnotes_in_inlines(
    inlines: &mut [Inline],
    defs: &std::collections::HashMap<String, Vec<Block>>,
    ids: &mut std::collections::HashMap<String, usize>,
) {
    for inline in inlines.iter_mut() {
        match inline {
            Inline::FootnoteRef(label) => {
                *inline = match defs.get(label.as_str()) {
                    Some(def_blocks) => {
                        let mut content = footnote_blocks_to_inlines(def_blocks);
                        // 脚注の中の脚注参照は入れ子にせず、元の表記に戻す
                        unresolve_footnote_refs(&mut content);
                        let next_id = ids.len();
                        let repeat = ids.contains_key(label.as_str());
                        let id = *ids.entry(label.clone()).or_insert(next_id);
                        Inline::Footnote {
                            id,
                            content,
                            repeat,
                        }
                    }
                    None => Inline::Text(format!("[^{label}]")),
                };
            }
            Inline::Strong(c)
            | Inline::Emphasis(c)
            | Inline::Strikethrough(c)
            | Inline::Superscript(c)
            | Inline::Subscript(c)
            | Inline::Styled { content: c, .. }
            | Inline::Link { text: c, .. } => resolve_footnotes_in_inlines(c, defs, ids),
            _ => {}
        }
    }
}

fn unresolve_footnote_refs(inlines: &mut [Inline]) {
    for inline in inlines.iter_mut() {
        match inline {
            Inline::FootnoteRef(label) => *inline = Inline::Text(format!("[^{label}]")),
            Inline::Strong(c)
            | Inline::Emphasis(c)
            | Inline::Strikethrough(c)
            | Inline::Superscript(c)
            | Inline::Subscript(c)
            | Inline::Styled { content: c, .. }
            | Inline::Link { text: c, .. }
            | Inline::Footnote { content: c, .. } => unresolve_footnote_refs(c),
            _ => {}
        }
    }
}

/// 脚注の定義（複数段落・リスト等を含みうる）を、参照位置に置ける1続きのインラインにまとめる。
/// 段落の区切りは改行にする
fn footnote_blocks_to_inlines(blocks: &[Block]) -> Vec<Inline> {
    let mut out = Vec::new();
    let push_part = |out: &mut Vec<Inline>, part: &[Inline]| {
        if part.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push(Inline::HardBreak);
        }
        out.extend(part.iter().cloned());
    };
    fn collect(blocks: &[Block], parts: &mut Vec<Vec<Inline>>) {
        for block in blocks {
            match block {
                Block::Paragraph { content, .. } | Block::Heading { content, .. } => {
                    parts.push(content.clone())
                }
                Block::List { items, .. } => {
                    for item in items {
                        parts.push(item.content.clone());
                        collect(&item.children, parts);
                    }
                }
                Block::BlockQuote { blocks, .. } | Block::Columns { blocks, .. } => {
                    collect(blocks, parts)
                }
                Block::CodeBlock { code, .. } => {
                    parts.push(vec![Inline::Code(code.trim_end().to_string())])
                }
                _ => {}
            }
        }
    }
    let mut parts = Vec::new();
    collect(blocks, &mut parts);
    for part in &parts {
        push_part(&mut out, part);
    }
    out
}

/// 文書中のすべてのインライン列（見出し・段落・リスト項目・表のセル。入れ子の中も含む）に `f` を適用する
pub(crate) fn for_each_inline_list(blocks: &mut [Block], f: &mut dyn FnMut(&mut Vec<Inline>)) {
    for block in blocks {
        match block {
            Block::Heading { content, .. } | Block::Paragraph { content, .. } => f(content),
            Block::List { items, .. } => {
                for item in items {
                    f(&mut item.content);
                    for_each_inline_list(&mut item.children, f);
                }
            }
            Block::Table { headers, rows, .. } => {
                for cell in headers.iter_mut() {
                    f(cell);
                }
                for row in rows.iter_mut() {
                    for cell in row.iter_mut() {
                        f(cell);
                    }
                }
            }
            Block::BlockQuote { blocks, .. } | Block::Columns { blocks, .. } => {
                for_each_inline_list(blocks, f)
            }
            _ => {}
        }
    }
}

/// GUIの設定バーで変更された `DocumentSettings` を原稿先頭のフロントマターに反映した文字列を返す
pub fn update_document_settings_in_markdown(input: &str, settings: &DocumentSettings) -> String {
    let (_, body) = extract_frontmatter(input);
    let orient = match settings.orientation {
        Orientation::Portrait => "portrait",
        Orientation::Landscape => "landscape",
    };
    let font = match &settings.font_choice {
        FontChoice::Gothic => "gothic".to_string(),
        FontChoice::Mincho => "mincho".to_string(),
        FontChoice::Custom(name) => name.clone(),
    };
    let paper = settings.paper.to_ascii_uppercase();
    let trimmed_body = body.trim_start_matches(['\r', '\n']);

    let mut frontmatter = String::from("---\n");
    // 未指定でも空の `title:` 行を残す（空なら最初の見出しがタイトルになるので害はなく、
    // 「ここに書けばタイトルを変えられる」という目印になる）
    match settings.title.as_deref() {
        Some(title) => {
            let _ = writeln!(frontmatter, "title: {title}");
        }
        None => frontmatter.push_str("title:\n"),
    }
    let _ = write!(
        frontmatter,
        "paper: {}\norientation: {}\nmargin: {}\nfont-size: {}\nline-height: {:.1}\nfont: {}\n",
        paper, orient, settings.margin, settings.font_size, settings.line_height, font,
    );
    if let Some(latin) = &settings.latin_font {
        let _ = writeln!(frontmatter, "font-latin: {latin}");
    }
    let _ = writeln!(frontmatter, "accent-color: {}", settings.accent_color);
    if let Some(header) = &settings.header_text {
        let _ = writeln!(frontmatter, "header: {header}");
    }
    if let Some(footer) = &settings.footer_text {
        let _ = writeln!(frontmatter, "footer: {footer}");
    }
    if !settings.show_page_number {
        frontmatter.push_str("page-number: off\n");
    }
    if settings.columns > 1 {
        let _ = writeln!(frontmatter, "columns: {}", settings.columns);
    }
    if let Some(watermark) = &settings.watermark {
        let _ = writeln!(frontmatter, "watermark: {watermark}");
    }
    for (key, val) in &settings.custom_vars {
        let _ = writeln!(frontmatter, "{key}: {val}");
    }
    frontmatter.push_str("---\n\n");
    frontmatter.push_str(trimmed_body);
    frontmatter
}

/// 文書のタイトル。フロントマターの `title`、なければ最初の見出しの文字列。
/// どちらも無ければ `None`（呼び出し側でファイル名などを補う）
pub fn document_title(doc: &Document) -> Option<String> {
    if let Some(title) = doc.settings.title.as_deref().map(str::trim) {
        if !title.is_empty() {
            return Some(title.to_string());
        }
    }
    first_heading_text(&doc.blocks)
}

fn first_heading_text(blocks: &[Block]) -> Option<String> {
    for block in blocks {
        let found = match block {
            Block::Heading { content, .. } => {
                let text = inlines_to_plain_text(content);
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                (!text.is_empty()).then_some(text)
            }
            Block::Columns { blocks, .. } => first_heading_text(blocks),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// `$100 と $200` のような金額表記を数式と誤認識しないよう、Pandocと同じく
/// 開き `$` の直後・閉じ `$` の直前が空白の場合や、閉じ `$` の直後が数字の場合は
/// 数式とみなさず、元の文字列に戻す
/// （独立行の `$$ ... $$` は中に空白があるのが普通なので対象外）
fn math_or_literal_dollars(tex: &str, display: bool, followed_by_digit: bool) -> Inline {
    let padded = tex.starts_with(char::is_whitespace) || tex.ends_with(char::is_whitespace);
    if !display && (padded || followed_by_digit) {
        return Inline::Text(format!("${tex}$"));
    }
    Inline::Math {
        tex: tex.to_string(),
        display,
    }
}

pub(crate) fn inlines_to_plain_text(inlines: &[Inline]) -> String {
    let mut s = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(t) | Inline::Code(t) | Inline::Math { tex: t, .. } => s.push_str(t),
            Inline::Strong(c)
            | Inline::Emphasis(c)
            | Inline::Strikethrough(c)
            | Inline::Superscript(c)
            | Inline::Subscript(c)
            | Inline::Styled { content: c, .. }
            | Inline::Link { text: c, .. } => s.push_str(&inlines_to_plain_text(c)),
            Inline::Image { alt, .. } => s.push_str(alt),
            Inline::Ruby { base, .. } => s.push_str(base),
            Inline::Footnote { .. } | Inline::FootnoteRef(_) => {}
            Inline::SoftBreak | Inline::HardBreak => s.push(' '),
        }
    }
    s
}

enum InlineContainer {
    Strong,
    Emphasis,
    Strikethrough,
    Link(String),
    Image(String),
    /// 段落の中に書かれたHTMLの開始タグ（タグ名と効果）
    Html(String, crate::html_input::InlineKind),
}

/// いちばん上に積まれたHTMLの行内タグを1つ閉じ、中身に効果を付けて1つ外側へ戻す
fn pop_html_inline(
    inline_stack: &mut Vec<(InlineContainer, Vec<Inline>)>,
    current: &mut Vec<Inline>,
) -> bool {
    if !matches!(inline_stack.last(), Some((InlineContainer::Html(..), _))) {
        return false;
    }
    let Some((InlineContainer::Html(_, kind), mut parent)) = inline_stack.pop() else {
        return false;
    };
    let inner = expand_custom_inlines(std::mem::take(current));
    parent.extend(crate::html_input::wrap_inline(kind, inner));
    *current = parent;
    true
}

/// 閉じ忘れのHTMLの行内タグを、すべて閉じる（Markdownの書式の内側にあるものだけ）
fn unwind_html_inlines(
    inline_stack: &mut Vec<(InlineContainer, Vec<Inline>)>,
    current: &mut Vec<Inline>,
) {
    while pop_html_inline(inline_stack, current) {}
}

/// `</name>` に対応する開始タグまで閉じる。対応する開始タグがなければ何もしない
fn close_html_inline(
    inline_stack: &mut Vec<(InlineContainer, Vec<Inline>)>,
    current: &mut Vec<Inline>,
    name: &str,
) {
    let found = inline_stack
        .iter()
        .rev()
        .take_while(|(c, _)| matches!(c, InlineContainer::Html(..)))
        .position(|(c, _)| matches!(c, InlineContainer::Html(n, _) if n == name));
    if let Some(depth) = found {
        for _ in 0..=depth {
            pop_html_inline(inline_stack, current);
        }
    }
}

/// HTMLブロックを読んだ結果の1項目を、文書のブロックの入れ子に反映する
fn handle_html_fragment_item(
    item: crate::html_input::FragmentItem,
    line: usize,
    container_attrs: &BlockAttributes,
    stack: &mut Vec<Frame>,
    blocks: &mut Vec<Block>,
    footnote_defs: &mut std::collections::HashMap<String, Vec<Block>>,
) {
    use crate::html_input::{FragmentItem, apply_container_attrs, block_attrs_mut};
    match item {
        FragmentItem::Block(mut block) => {
            // 直前の属性行（`{align: right}`）は、HTMLの指定より優先する
            if let Some(attrs) = block_attrs_mut(&mut block) {
                let own = std::mem::take(attrs);
                *attrs = container_attrs.clone();
                attrs.source_line = None;
                apply_container_attrs(&mut block, &own);
            }
            if let Some(attrs) = block_attrs_mut(&mut block) {
                attrs.source_line.get_or_insert(line);
            }
            emit_block(stack, blocks, block);
        }
        FragmentItem::PageBreak => emit_block(stack, blocks, Block::PageBreak),
        FragmentItem::Open { name, attrs, quote } => {
            let mut attrs = attrs;
            attrs.source_line = Some(line);
            stack.push(Frame::Html {
                name,
                attrs,
                quote,
                blocks: Vec::new(),
            });
        }
        FragmentItem::Close(name) => {
            close_through(
                stack,
                blocks,
                footnote_defs,
                |f| matches!(f, Frame::Html { name: n, .. } if *n == name),
            );
        }
    }
}

struct TableState {
    alignments: Vec<Option<Alignment>>,
    headers: Vec<Vec<Inline>>,
    rows: Vec<Vec<Vec<Inline>>>,
    current_row: Vec<Vec<Inline>>,
    in_header: bool,
    attrs: BlockAttributes,
    /// いま読んでいる行の、セルごとの結合の指定
    current_merges: Vec<CellMerge>,
    merges: TableMerges,
}

fn heading_level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn as_single_plain_text(inlines: &[Inline]) -> Option<&str> {
    if inlines.len() == 1 {
        if let Inline::Text(s) = &inlines[0] {
            return Some(s.as_str());
        }
    }
    None
}

/// 先頭の `---` 〜 `---` フロントマターを抽出し、`DocumentSettings` と残りの本文を返す
fn extract_frontmatter(input: &str) -> (DocumentSettings, &str) {
    let mut settings = DocumentSettings::default();
    let trimmed = input.trim_start_matches('\u{feff}');

    if !trimmed.starts_with("---") {
        return (settings, input);
    }

    let mut lines = trimmed.lines();
    let first = lines.next().unwrap_or("");
    if first.trim() != "---" {
        return (settings, input);
    }

    let mut byte_offset = first.len();
    if trimmed[byte_offset..].starts_with("\r\n") {
        byte_offset += 2;
    } else if trimmed[byte_offset..].starts_with('\n') {
        byte_offset += 1;
    }

    let mut found_end = false;
    let mut fm_lines = Vec::new();

    for line in lines {
        let line_len = line.len();
        byte_offset += line_len;
        if trimmed[byte_offset..].starts_with("\r\n") {
            byte_offset += 2;
        } else if trimmed[byte_offset..].starts_with('\n') {
            byte_offset += 1;
        }

        if line.trim() == "---" {
            found_end = true;
            break;
        }
        fm_lines.push(line);
    }

    if !found_end {
        return (settings, input);
    }

    for line in fm_lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = clean_frontmatter_value(v);
            match key.as_str() {
                "paper" => {
                    if !val.is_empty() {
                        settings.paper = val.to_ascii_lowercase();
                    }
                }
                "orientation" => {
                    let v_low = val.to_ascii_lowercase();
                    if v_low == "landscape" || val == "横" || val == "横向き" {
                        settings.orientation = Orientation::Landscape;
                    } else {
                        settings.orientation = Orientation::Portrait;
                    }
                }
                "margin" => {
                    if !val.is_empty() {
                        settings.margin = val.to_string();
                    }
                }
                "font-size" | "fontsize" | "size" => {
                    if !val.is_empty() {
                        settings.font_size = val.to_string();
                    }
                }
                "line-height" | "lineheight" => {
                    if let Ok(lh) = val.parse::<f32>() {
                        settings.line_height = lh.clamp(0.8, 4.0);
                    }
                }
                "title" => {
                    settings.title = (!val.is_empty()).then(|| val.to_string());
                }
                "font-latin" | "latin-font" => {
                    settings.latin_font = (!val.is_empty()).then(|| val.to_string());
                }
                "font" | "font-family" => {
                    let v_low = val.to_ascii_lowercase();
                    // 完全一致のみをプリセットとして扱う（`.contains()` だと「BIZ UDGothic」
                    // 「MS Gothic」「Yu Gothic」など "gothic" を名前に含む実在のフォント名を
                    // すべてゴシック体プリセットに丸められてしまい、カスタムで選んだ特定の
                    // フォントが無視されてプリセット側の優先順位（BIZ UDPGothic優先）に
                    // 強制的に差し替わってしまう。明朝側の "mincho" / "明朝" も同様）
                    if v_low == "mincho" || val == "明朝" || val == "明朝体" {
                        settings.font_choice = FontChoice::Mincho;
                    } else if v_low == "gothic" || val == "ゴシック" || val == "ゴシック体"
                    {
                        settings.font_choice = FontChoice::Gothic;
                    } else {
                        // 空文字列もここに含める：カスタム入力欄を全消去して打ち直している途中の
                        // 状態であり、ゴシック体に戻してしまうとUIの入力欄自体が消えて
                        // 再入力できなくなるため、空のカスタム値として保持する
                        settings.font_choice = FontChoice::Custom(val.to_string());
                    }
                }
                "accent-color" | "accent" => {
                    if let Some(c) = normalize_color(val) {
                        settings.accent_color = c;
                    }
                }
                "header" => {
                    if !val.is_empty() {
                        settings.header_text = Some(val.to_string());
                    }
                }
                "footer" => {
                    if !val.is_empty() {
                        settings.footer_text = Some(val.to_string());
                    }
                }
                "page-number" | "page-numbering" | "numbering" => {
                    let v_low = val.to_ascii_lowercase();
                    settings.show_page_number =
                        !matches!(v_low.as_str(), "off" | "false" | "no" | "none" | "0");
                }
                "columns" | "column" => {
                    if let Ok(n) = val.parse::<u8>() {
                        settings.columns = n.clamp(1, 4);
                    }
                }
                "watermark" => {
                    let v_low = val.to_ascii_lowercase();
                    if val.is_empty() || matches!(v_low.as_str(), "off" | "false" | "no" | "none") {
                        settings.watermark = None;
                    } else {
                        settings.watermark = Some(val.to_string());
                    }
                }
                _ => {
                    if !key.is_empty() && !val.is_empty() {
                        settings.custom_vars.insert(key, val.to_string());
                    }
                }
            }
        }
    }

    (settings, &trimmed[byte_offset..])
}

/// フロントマターの値から、行末のコメントと値を囲む引用符を取り除く。
///
/// マニュアルの例のように `font: gothic   # 説明` と書いた行や、YAMLの書き方に合わせて
/// `accent-color: "#1a73e8"` と引用符で囲んだ値も読めるようにする。コメントは
/// 「空白・`#`・空白（または行末）」で始まるものだけを対象にし、`#1a73e8` や
/// `第 #1 報` のように `#` の直後に文字が続くものは値の一部として残す
pub(crate) fn clean_frontmatter_value(raw: &str) -> &str {
    let mut val = raw.trim();
    let bytes = val.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#'
            && i > 0
            && bytes[i - 1].is_ascii_whitespace()
            && bytes.get(i + 1).is_none_or(|n| n.is_ascii_whitespace())
        {
            val = val[..i].trim_end();
            break;
        }
    }
    for quote in ['"', '\''] {
        if val.len() >= 2 && val.starts_with(quote) && val.ends_with(quote) {
            return &val[1..val.len() - 1];
        }
    }
    val
}

/// 本文中の `{{key}}` をフロントマターで定義された変数の値に置換する。
/// フェンスコード内（``` ... ```）は置換対象から除外する。
fn substitute_custom_vars(body: &str, vars: &std::collections::BTreeMap<String, String>) -> String {
    if vars.is_empty() {
        return body.to_string();
    }

    let mut out = String::with_capacity(body.len());
    let mut in_fenced_code = false;

    for line in body.lines() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_fenced_code = !in_fenced_code;
            out.push_str(line);
            out.push('\n');
            continue;
        }

        if in_fenced_code {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        out.push_str(&replace_vars_in_line(line, vars));
        out.push('\n');
    }

    // 入力が末尾改行を持たない場合、追加した余分な改行を取り除く
    if !body.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

fn replace_vars_in_line(line: &str, vars: &std::collections::BTreeMap<String, String>) -> String {
    let mut result = String::with_capacity(line.len());
    let mut rest = line;

    while let Some(start) = rest.find("{{") {
        let Some(end_rel) = rest[start + 2..].find("}}") else {
            result.push_str(rest);
            return result;
        };
        let key = rest[start + 2..start + 2 + end_rel].trim();
        result.push_str(&rest[..start]);
        if let Some(val) = vars.get(key) {
            result.push_str(val);
        } else {
            result.push_str(&rest[start..start + 2 + end_rel + 2]);
        }
        rest = &rest[start + 2 + end_rel + 2..];
    }
    result.push_str(rest);
    result
}

/// 単独行のブロック属性 `{widths: ...}`, `{align: ...}` や `:::pagebreak` を
/// 前後に空行を持つ独立マーカーに変換し、直後の表や段落と混ざらないようにする
///
/// 指示行は前後の空行を含む3行に展開されるため、変換後の各行が元の本文の何行目
/// （0始まり）に由来するかの対応表も一緒に返す（組版エラーを原稿の行へ戻すのに使う）
fn preprocess_block_directives(body: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(body.len() + 128);
    let mut line_map: Vec<usize> = Vec::new();
    let mut in_fenced_code = false;

    // 指示行を「空行・マーカー行・空行」の3行に展開する
    let push_marker = |out: &mut String, line_map: &mut Vec<usize>, marker: &str, src: usize| {
        out.push('\n');
        out.push_str(marker);
        out.push_str("\n\n");
        line_map.extend([src, src, src]);
    };

    for (src, line) in body.lines().enumerate() {
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fenced_code = !in_fenced_code;
            out.push_str(line);
            out.push('\n');
            line_map.push(src);
            continue;
        }

        if in_fenced_code {
            out.push_str(line);
            out.push('\n');
            line_map.push(src);
            continue;
        }

        if trimmed.eq_ignore_ascii_case(":::pagebreak")
            || trimmed.eq_ignore_ascii_case("{pagebreak}")
            || trimmed.eq_ignore_ascii_case("::: pagebreak")
        {
            push_marker(&mut out, &mut line_map, PAGEBREAK_MARKER, src);
            continue;
        }

        if trimmed.eq_ignore_ascii_case(":::toc")
            || trimmed.eq_ignore_ascii_case("{toc}")
            || trimmed.eq_ignore_ascii_case("::: toc")
        {
            push_marker(&mut out, &mut line_map, TOC_MARKER, src);
            continue;
        }

        if let Some(count) = parse_columns_start_directive(trimmed) {
            let marker =
                format!("{COLUMNS_START_MARKER_PREFIX}{count}{COLUMNS_START_MARKER_SUFFIX}");
            push_marker(&mut out, &mut line_map, &marker, src);
            continue;
        }

        if is_columns_end_directive(trimmed) {
            push_marker(&mut out, &mut line_map, COLUMNS_END_MARKER, src);
            continue;
        }

        if let Some(height) = parse_space_directive(trimmed) {
            let marker = format!("{SPACE_MARKER_PREFIX}{height}{SPACE_MARKER_SUFFIX}");
            push_marker(&mut out, &mut line_map, &marker, src);
            continue;
        }

        if is_standalone_block_attr_line(trimmed) {
            let inner = &trimmed[1..trimmed.len() - 1];
            let marker = format!("{ATTR_MARKER_PREFIX}{}{ATTR_MARKER_SUFFIX}", inner.trim());
            push_marker(&mut out, &mut line_map, &marker, src);
            continue;
        }

        out.push_str(line);
        out.push('\n');
        line_map.push(src);
    }

    (out, line_map)
}

/// 前処理後の本文のバイト位置から、原稿全体での行番号（1始まり）を求める
struct SourceLineLocator {
    /// 前処理後の本文の各行の先頭バイト位置
    line_starts: Vec<usize>,
    /// 前処理後の行 → 本文の行（0始まり）
    line_map: Vec<usize>,
    /// 本文より前にある行数（フロントマター）
    body_offset: usize,
}

impl SourceLineLocator {
    fn new(preprocessed: &str, line_map: Vec<usize>, body_offset: usize) -> Self {
        let line_starts = std::iter::once(0)
            .chain(preprocessed.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            line_starts,
            line_map,
            body_offset,
        }
    }

    fn line_at(&self, byte_offset: usize) -> usize {
        let idx = self
            .line_starts
            .partition_point(|&start| start <= byte_offset)
            .saturating_sub(1);
        let body_line = self
            .line_map
            .get(idx)
            .copied()
            .or_else(|| self.line_map.last().copied())
            .unwrap_or(0);
        self.body_offset + body_line + 1
    }
}

/// `:::columns 2` のような範囲指定段組み開始行を解析し、段数を返す（値省略時は既定で2段）
pub(crate) fn parse_columns_start_directive(trimmed: &str) -> Option<u8> {
    let rest = trimmed
        .strip_prefix(":::columns")
        .or_else(|| trimmed.strip_prefix("::: columns"))?;
    // `:::columns-end` 等の終了行は別処理のため、直後に "-" が続く場合はここでは扱わない
    if rest.starts_with('-') {
        return None;
    }
    let val = rest.trim();
    if val.is_empty() {
        Some(2)
    } else {
        val.parse::<u8>().ok().map(|n| n.clamp(2, 4))
    }
}

/// `:::columns-end` / `:::end-columns` のような範囲指定段組みの終了行かどうかを判定する
pub(crate) fn is_columns_end_directive(trimmed: &str) -> bool {
    let normalized = trimmed.to_ascii_lowercase().replace(' ', "");
    matches!(
        normalized.as_str(),
        ":::columns-end" | ":::end-columns" | ":::columnsend" | ":::endcolumns"
    )
}

/// `:::space 1em` のような明示的な垂直空白指定行を解析し、高さの文字列を返す
/// （値省略時は既定で "1em"）
pub(crate) fn parse_space_directive(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix(":::space")
        .or_else(|| trimmed.strip_prefix("::: space"))?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let val = rest.trim();
    if val.is_empty() {
        Some("1em".to_string())
    } else {
        Some(val.to_string())
    }
}

/// 単独行が `{widths: ...}` や `{align: right}` のようなブロック属性指定行かどうかを判定する
pub(crate) fn is_standalone_block_attr_line(trimmed: &str) -> bool {
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') || trimmed.len() < 4 {
        return false;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    // インライン構文 `{color:red|重要}` のようにパイプを含むものや、途中に `}` があるものは除外
    if inner.contains('|') || inner.contains('{') || inner.contains('}') {
        return false;
    }
    // 単独のフラグ属性（コロンを持たないキーワード、例: `{box}`）
    if inner.trim().eq_ignore_ascii_case("box") {
        return true;
    }

    // 先頭のキーを取り出してブロック属性キーワードかどうか確認
    let first_pair = inner.split(',').next().unwrap_or("");
    if let Some((k, _)) = first_pair.split_once(':') {
        let key = k.trim().to_ascii_lowercase();
        matches!(
            key.as_str(),
            "widths"
                | "width"
                | "align"
                | "line-height"
                | "lineheight"
                | "size"
                | "font-size"
                | "color"
                | "c"
                | "header-bg"
                | "row-padding"
                | "block-width"
                | "indent"
                | "indent-left"
                | "indent-right"
        )
    } else {
        false
    }
}

/// `widths: 20%, 50%, 30%` や `align: right, line-height: 1.2` を解析して `BlockAttributes` に格納する
fn parse_block_attributes_into(attr_str: &str, attrs: &mut BlockAttributes) {
    // widths はカンマ区切りのリストを持つため、キー単位で切り出す
    // 例: "widths: 20%, 50%, 30%" または "align: right, line-height: 1.2, size: 12pt"
    let lower = attr_str.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("widths:")
        .or_else(|| lower.strip_prefix("width:"))
    {
        let items: Vec<String> = rest
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !items.is_empty() {
            attrs.widths = Some(items);
        }
        return;
    }

    for part in attr_str.split(',') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "align" => {
                    let v_low = val.to_ascii_lowercase();
                    attrs.align = match v_low.as_str() {
                        "center" | "中央" => Some(Alignment::Center),
                        "right" | "右" => Some(Alignment::Right),
                        "left" | "左" => Some(Alignment::Left),
                        _ => None,
                    };
                }
                "line-height" | "lineheight" => {
                    if let Ok(lh) = val.parse::<f32>() {
                        attrs.line_height = Some(lh.clamp(0.8, 4.0));
                    }
                }
                "size" | "font-size" => {
                    if !val.is_empty() {
                        attrs.font_size = Some(val.to_string());
                    }
                }
                "color" | "c" => {
                    if let Some(c) = normalize_color(val) {
                        attrs.color = Some(c);
                    }
                }
                "header-bg" => {
                    if let Some(c) = normalize_color(val) {
                        attrs.header_bg = Some(c);
                    }
                }
                "row-padding" => {
                    if !val.is_empty() {
                        attrs.row_padding = Some(val.to_string());
                    }
                }
                "block-width" => {
                    if !val.is_empty() {
                        attrs.block_width = Some(val.to_string());
                    }
                }
                "indent" => {
                    if !val.is_empty() {
                        attrs.indent_left = Some(val.to_string());
                    }
                }
                "indent-left" => {
                    if !val.is_empty() {
                        attrs.indent_left = Some(val.to_string());
                    }
                }
                "indent-right" => {
                    if !val.is_empty() {
                        attrs.indent_right = Some(val.to_string());
                    }
                }
                _ => {}
            }
        } else if part.eq_ignore_ascii_case("box") {
            attrs.boxed = true;
        }
    }
}

/// 原稿テキストから見出し一覧を抽出する（アウトラインパネル用）。
/// フェンスコードブロック内の `#` はコメント扱いで見出しとして拾わない。
/// 戻り値は `(見出しレベル, 見出しテキスト, 行頭の文字インデックス)` のリスト。
pub fn extract_headings_outline(text: &str) -> Vec<(u8, String, usize)> {
    let mut result = Vec::new();
    let mut in_fenced_code = false;
    let mut char_offset = 0usize;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let trimmed_start = trimmed.trim_start();

        if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
            in_fenced_code = !in_fenced_code;
        } else if !in_fenced_code && trimmed_start.starts_with('#') {
            let level = trimmed_start.chars().take_while(|&c| c == '#').count();
            if level >= 1
                && level <= 6
                && trimmed_start[level..].starts_with(|c: char| c == ' ' || c == '\t')
            {
                let title = trimmed_start[level..].trim().to_string();
                if !title.is_empty() {
                    result.push((level as u8, title, char_offset));
                }
            }
        }

        char_offset += line.chars().count();
    }

    result
}

/// インライン列の中の `Inline::Text` に含まれる独自インライン構文
/// 1) `[テキスト]{red}` / `[テキスト]{color: red, size: 12pt}`
/// 2) `{color:red|テキスト}` / `{red:テキスト}`
/// を展開する
fn expand_custom_inlines(inlines: Vec<Inline>) -> Vec<Inline> {
    // pulldown-cmark は `[重要]{red}` のような連続したテキストを `[重要]` と `{red}` のように
    // 複数の `Event::Text` へ分割することがあるため、独自記法の境界をまたいで見失わないよう、
    // 隣接する `Inline::Text` をいったん1つの文字列へ結合してから走査する
    //
    // 数式・インラインコードは `[赤字の中 $x$]{red}` のように独自記法の内側にも書かれるため、
    // ここで区切らず私用領域の目印1文字に置き換えてテキストに含め、解析後に元へ戻す
    let mut out = Vec::with_capacity(inlines.len());
    let mut text_buf = String::new();
    let mut atoms: Vec<Option<Inline>> = Vec::new();

    for inline in inlines {
        match inline {
            Inline::Text(s) => {
                text_buf.push_str(&s);
            }
            atom @ (Inline::Math { .. } | Inline::Code(_) | Inline::FootnoteRef(_)) => {
                match char::from_u32(ATOM_PLACEHOLDER_BASE + atoms.len() as u32) {
                    Some(marker) => {
                        text_buf.push(marker);
                        atoms.push(Some(atom));
                    }
                    None => {
                        flush_custom_spans(&mut text_buf, &mut out);
                        out.push(atom);
                    }
                }
            }
            other => {
                flush_custom_spans(&mut text_buf, &mut out);
                out.push(other);
            }
        }
    }
    flush_custom_spans(&mut text_buf, &mut out);
    let out = if atoms.is_empty() {
        out
    } else {
        restore_atoms(out, &mut atoms)
    };
    attach_image_size_attrs(out)
}

/// 補助私用領域（U+F0000〜）。原稿本文に現れることはまずない
const ATOM_PLACEHOLDER_BASE: u32 = 0xF0000;

fn flush_custom_spans(text_buf: &mut String, out: &mut Vec<Inline>) {
    if !text_buf.is_empty() {
        parse_inline_custom_spans(text_buf, out);
        text_buf.clear();
    }
}

fn atom_index(c: char) -> Option<usize> {
    (c as u32)
        .checked_sub(ATOM_PLACEHOLDER_BASE)
        .filter(|i| *i < 0x10000)
        .map(|i| i as usize)
}

/// 目印の文字を元の数式・コードに戻す（色付け等の `Styled` の内側も含めて）
fn restore_atoms(inlines: Vec<Inline>, atoms: &mut [Option<Inline>]) -> Vec<Inline> {
    let mut out = Vec::with_capacity(inlines.len());
    for inline in inlines {
        match inline {
            Inline::Text(text) => {
                let mut plain = String::new();
                for c in text.chars() {
                    match atom_index(c)
                        .and_then(|i| atoms.get_mut(i))
                        .and_then(Option::take)
                    {
                        Some(atom) => {
                            if !plain.is_empty() {
                                out.push(Inline::Text(std::mem::take(&mut plain)));
                            }
                            out.push(atom);
                        }
                        // 属性指定の中などに紛れ込んだ目印は捨てる
                        None if atom_index(c).is_some() => {}
                        None => plain.push(c),
                    }
                }
                if !plain.is_empty() {
                    out.push(Inline::Text(plain));
                }
            }
            Inline::Styled { content, style } => out.push(Inline::Styled {
                content: restore_atoms(content, atoms),
                style,
            }),
            other => out.push(other),
        }
    }
    out
}

/// `![alt](url){width: 50%, float: true, dx: 10mm, dy: -5mm}` のように画像直後に置かれた
/// 属性指定を画像ノードへ取り込む。この時点では画像と属性指定のテキストは別々の `Inline` として
/// 隣接しているため、直後のテキストが `{...}` で始まっていれば取り込んで消費する。
fn attach_image_size_attrs(inlines: Vec<Inline>) -> Vec<Inline> {
    let mut out = Vec::with_capacity(inlines.len());
    let mut iter = inlines.into_iter().peekable();

    while let Some(inline) = iter.next() {
        let Inline::Image {
            alt,
            url,
            width,
            float,
            offset_x,
            offset_y,
        } = inline
        else {
            out.push(inline);
            continue;
        };

        let mut new_width = width;
        let mut new_float = float;
        let mut new_offset_x = offset_x;
        let mut new_offset_y = offset_y;
        let mut remainder = None;
        if let Some(Inline::Text(next_text)) = iter.peek() {
            if let Some((parsed, consumed)) = try_parse_image_attrs(next_text) {
                if parsed.width.is_some() {
                    new_width = parsed.width;
                }
                new_float = parsed.float;
                if parsed.offset_x.is_some() {
                    new_offset_x = parsed.offset_x;
                }
                if parsed.offset_y.is_some() {
                    new_offset_y = parsed.offset_y;
                }
                let rest = next_text[consumed..].to_string();
                remainder = Some(rest);
            }
        }
        if remainder.is_some() {
            iter.next(); // 属性指定を含んでいたテキストノードを消費する
        }

        out.push(Inline::Image {
            alt,
            url,
            width: new_width,
            float: new_float,
            offset_x: new_offset_x,
            offset_y: new_offset_y,
        });
        if let Some(rest) = remainder {
            if !rest.is_empty() {
                out.push(Inline::Text(rest));
            }
        }
    }

    out
}

/// `![alt](url){...}` の属性指定部分を解析した結果
struct ImageAttrs {
    width: Option<String>,
    float: bool,
    offset_x: Option<String>,
    offset_y: Option<String>,
}

/// 先頭が `{width: ...}` / `{float: true, dx: ..., dy: ...}` のような画像属性指定であれば、
/// 解析結果と消費したバイト数を返す。
fn try_parse_image_attrs(text: &str) -> Option<(ImageAttrs, usize)> {
    if !text.starts_with('{') {
        return None;
    }
    let close = text.find('}')?;
    let inner = &text[1..close];

    let mut attrs = ImageAttrs {
        width: None,
        float: false,
        offset_x: None,
        offset_y: None,
    };
    let mut matched = false;

    for part in inner.split(',') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "width" | "w" => {
                    if !val.is_empty() {
                        attrs.width = Some(val.to_string());
                        matched = true;
                    }
                }
                "float" => {
                    attrs.float = val.eq_ignore_ascii_case("true");
                    matched = true;
                }
                "dx" => {
                    if !val.is_empty() {
                        attrs.offset_x = Some(val.to_string());
                        matched = true;
                    }
                }
                "dy" => {
                    if !val.is_empty() {
                        attrs.offset_y = Some(val.to_string());
                        matched = true;
                    }
                }
                _ => {}
            }
        } else if part.eq_ignore_ascii_case("float") {
            attrs.float = true;
            matched = true;
        }
    }

    if !matched {
        return None;
    }
    Some((attrs, close + 1))
}

fn parse_inline_custom_spans(text: &str, out: &mut Vec<Inline>) {
    let mut rest = text;

    while !rest.is_empty() {
        // 次の `[` または `{` を探す
        let next_special = rest.find(['[', '{']);
        let Some(pos) = next_special else {
            push_plain_text(out, rest);
            break;
        };

        if pos > 0 {
            push_plain_text(out, &rest[..pos]);
            rest = &rest[pos..];
        }

        if rest.starts_with('[') {
            // `[テキスト]{属性}` パターンの試行
            if let Some((span_text, attr_spec, consumed)) = try_parse_bracket_span(rest) {
                if let Some(style) = parse_inline_style(attr_spec) {
                    out.push(Inline::Styled {
                        content: vec![Inline::Text(span_text.to_string())],
                        style,
                    });
                    rest = &rest[consumed..];
                    continue;
                }
            }
            // マッチしなければ先頭の1文字を通常テキストとして進める
            let ch_len = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            push_plain_text(out, &rest[..ch_len]);
            rest = &rest[ch_len..];
        } else if rest.starts_with('{') {
            // `{color:red|テキスト}` パターンの試行
            if let Some((style, span_text, consumed)) = try_parse_brace_inline(rest) {
                out.push(Inline::Styled {
                    content: vec![Inline::Text(span_text.to_string())],
                    style,
                });
                rest = &rest[consumed..];
                continue;
            }
            let ch_len = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            push_plain_text(out, &rest[..ch_len]);
            rest = &rest[ch_len..];
        }
    }
}

fn push_plain_text(out: &mut Vec<Inline>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(Inline::Text(prev)) = out.last_mut() {
        prev.push_str(s);
    } else {
        out.push(Inline::Text(s.to_string()));
    }
}

/// `[テキスト]{属性}` の形式を切り出す
fn try_parse_bracket_span(s: &str) -> Option<(&str, &str, usize)> {
    let close_bracket = s.find("]{")?;
    let span_text = &s[1..close_bracket];
    if span_text.is_empty() || span_text.contains('[') || span_text.contains(']') {
        return None;
    }
    let after_brace_start = close_bracket + 2;
    let rel_close_brace = s[after_brace_start..].find('}')?;
    let attr_spec = &s[after_brace_start..after_brace_start + rel_close_brace];
    let total_consumed = after_brace_start + rel_close_brace + 1;
    Some((span_text, attr_spec, total_consumed))
}

/// `{color:red|重要事項}` の形式を切り出す
fn try_parse_brace_inline(s: &str) -> Option<(InlineStyle, &str, usize)> {
    let close_brace = s.find('}')?;
    let inner = &s[1..close_brace];
    let (spec, span_text) = inner.split_once('|')?;
    if span_text.is_empty() {
        return None;
    }
    let style = parse_inline_style(spec)?;
    Some((style, span_text, close_brace + 1))
}

/// `red`, `blue`, `color: red, size: 12pt` などを `InlineStyle` に変換する
fn parse_inline_style(spec: &str) -> Option<InlineStyle> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }

    let mut style = InlineStyle::default();

    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "color" | "c" => {
                    if let Some(c) = normalize_color(val) {
                        style.color = Some(c);
                    }
                }
                "size" | "font-size" => {
                    if !val.is_empty() {
                        style.size = Some(val.to_string());
                    }
                }
                "bg" | "highlight" => {
                    if let Some(c) = normalize_color(val) {
                        style.bg = Some(c);
                    }
                }
                _ => {}
            }
        } else {
            // ショートハンド: `{red}` や `{14pt}` / `{underline}`
            let part_low = part.to_ascii_lowercase();
            if part_low == "underline" || part_low == "u" || part == "下線" {
                style.underline = true;
            } else if let Some(c) = normalize_color(part) {
                style.color = Some(c);
            } else if part.ends_with("pt") {
                style.size = Some(part.to_string());
            }
        }
    }

    if style.color.is_some() || style.size.is_some() || style.bg.is_some() || style.underline {
        Some(style)
    } else {
        None
    }
}

pub(crate) fn normalize_color(raw: &str) -> Option<String> {
    let low = raw.trim().to_ascii_lowercase();
    match low.as_str() {
        "red" | "赤" => Some("#c5221f".to_string()),
        "blue" | "青" => Some("#1a73e8".to_string()),
        "green" | "緑" => Some("#188038".to_string()),
        "orange" | "橙" => Some("#e37400".to_string()),
        "purple" | "紫" => Some("#8430ce".to_string()),
        "gray" | "grey" | "灰" => Some("#5f6368".to_string()),
        "black" | "黒" => Some("#202124".to_string()),
        s if s.starts_with('#') && (s.len() == 4 || s.len() == 7) => Some(s.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nested_list_items_are_captured_as_children_not_lost() {
        let src = "- 親1\n  - 子1-1\n  - 子1-2\n- 親2\n";
        let doc = parse_document(src);
        let list = doc
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::List { items, .. } => Some(items),
                _ => None,
            })
            .expect("トップレベルのリストが1つ見つかるはず");
        assert_eq!(list.len(), 2, "外側のリスト項目は2つ（親1, 親2）のはず");

        let child_list = list[0]
            .children
            .iter()
            .find_map(|b| match b {
                Block::List { items, .. } => Some(items),
                _ => None,
            })
            .expect("親1の子として入れ子リストが見つかるはず");
        assert_eq!(
            child_list.len(),
            2,
            "入れ子リストの項目は2つ（子1-1, 子1-2）のはず"
        );
        assert!(list[1].children.is_empty(), "親2には子リストがない");
    }

    #[test]
    fn test_frontmatter_font_arbitrary_name_becomes_custom_choice() {
        let src = "---\nfont: Meiryo UI\n---\n\n本文\n";
        let doc = parse_document(src);
        assert_eq!(
            doc.settings.font_choice,
            FontChoice::Custom("Meiryo UI".to_string())
        );
    }

    #[test]
    fn test_frontmatter_font_names_containing_gothic_or_mincho_stay_custom() {
        // "BIZ UDGothic" 等、実在のフォント名に "gothic"/"mincho" という文字列が含まれるのは
        // ごく普通（MS Gothic, Yu Gothic, BIZ UDPGothic, Yu Mincho...）。部分一致でプリセットに
        // 丸めてしまうと、カスタムで選んだ特定のフォントが無視され、常にプリセット優先順位
        // （BIZ UDPGothic等）に差し替わってしまうため、完全一致でなければCustomのまま保持する
        for name in [
            "BIZ UDGothic",
            "BIZ UDPGothic",
            "MS Gothic",
            "Yu Gothic",
            "Yu Mincho",
            "MS Mincho",
            "BIZ UDPMincho",
        ] {
            let src = format!("---\nfont: {name}\n---\n\n本文\n");
            let doc = parse_document(&src);
            assert_eq!(
                doc.settings.font_choice,
                FontChoice::Custom(name.to_string()),
                "font name {name:?} should stay as a distinct custom choice, not collapse to a preset"
            );
        }
    }

    fn first_paragraph(src: &str) -> Vec<Inline> {
        match parse_document(src).blocks.into_iter().next() {
            Some(Block::Paragraph { content, .. }) => content,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_inline_and_display_math_are_recognized() {
        let inline = first_paragraph(r"問1 $4 \times 6 + 18 =$");
        assert!(inline.contains(&Inline::Math {
            tex: r"4 \times 6 + 18 =".to_string(),
            display: false
        }));
        let display = first_paragraph("$$\n\\frac{1}{2}\n$$\n");
        assert!(display.iter().any(
            |i| matches!(i, Inline::Math { display: true, tex } if tex.contains(r"\frac{1}{2}"))
        ));
    }

    #[test]
    fn test_math_and_code_inside_color_span_are_kept_inside_the_span() {
        let content = first_paragraph(r"前 [赤字の中 $\pi r^2$ と `code`]{red} 後");
        let styled = content
            .iter()
            .find_map(|i| match i {
                Inline::Styled { content, .. } => Some(content),
                _ => None,
            })
            .expect("color span should be parsed");
        assert!(styled.contains(&Inline::Math {
            tex: r"\pi r^2".to_string(),
            display: false
        }));
        assert!(styled.contains(&Inline::Code("code".to_string())));
        assert!(!format!("{content:?}").contains("{red}"));
    }

    #[test]
    fn test_custom_vars_apply_to_header_footer_and_watermark_but_not_raw_settings() {
        let src = "---\n会社名: 株式会社サンプル\nheader: {{会社名}} 社内資料\nfooter: {{会社名}}\nwatermark: {{会社名}}\n---\n\n本文\n";
        let s = parse_document(src).settings;
        assert_eq!(s.header_text.as_deref(), Some("株式会社サンプル 社内資料"));
        assert_eq!(s.footer_text.as_deref(), Some("株式会社サンプル"));
        assert_eq!(s.watermark.as_deref(), Some("株式会社サンプル"));
        // ページ設定バーが書き戻す値は、置き換え前のテンプレートのまま
        let raw = parse_settings(src);
        assert_eq!(raw.header_text.as_deref(), Some("{{会社名}} 社内資料"));
        let rewritten = update_document_settings_in_markdown(src, &raw);
        assert!(rewritten.contains("header: {{会社名}} 社内資料"));
    }

    #[test]
    fn test_money_amounts_are_not_treated_as_math() {
        for src in [
            "価格は $100 と $200 です",
            "価格は$100と$200です",
            "$5 and $10",
        ] {
            let content = parse_document(src).blocks;
            let has_math = format!("{content:?}").contains("Math");
            assert!(!has_math, "{src:?} should stay plain text: {content:?}");
        }
    }

    #[test]
    fn test_document_title_prefers_frontmatter_then_first_heading() {
        let with_title = parse_document("---\ntitle: 月次報告\n---\n\n# 見出し\n");
        assert_eq!(document_title(&with_title).as_deref(), Some("月次報告"));
        let heading_only = parse_document("本文\n\n## 最初の **見出し**\n\n# 次\n");
        assert_eq!(
            document_title(&heading_only).as_deref(),
            Some("最初の 見出し")
        );
        assert_eq!(document_title(&parse_document("本文だけ\n")), None);
    }

    #[test]
    fn test_empty_title_line_is_kept_and_falls_back_to_first_heading() {
        let src = "---\ntitle:\nfont: gothic\n---\n\n# 実践ガイド\n";
        let doc = parse_document(src);
        assert_eq!(doc.settings.title, None);
        assert!(
            doc.settings.custom_vars.is_empty(),
            "empty title must not become a variable"
        );
        assert_eq!(document_title(&doc).as_deref(), Some("実践ガイド"));
        // 書き戻しでも空の title: 行が先頭に1つだけ残る
        let rewritten = update_document_settings_in_markdown(src, &parse_settings(src));
        assert!(rewritten.starts_with("---\ntitle:\npaper:"));
        assert_eq!(rewritten.matches("title:").count(), 1);
        // title: が無い文書でも、書き戻すと空の title: 行が入る
        let added = update_document_settings_in_markdown("本文\n", &parse_settings("本文\n"));
        assert!(added.starts_with("---\ntitle:\n"));
    }

    #[test]
    fn test_title_supports_vars_and_legacy_title_placeholder() {
        let doc = parse_document(
            "---\n会社名: 株式会社サンプル\ntitle: {{会社名}} 月次報告\n---\n\n件名: {{title}}\n",
        );
        assert_eq!(
            doc.settings.title.as_deref(),
            Some("株式会社サンプル 月次報告")
        );
        // 以前は独自変数扱いだったため、本文の {{title}} も差し込まれ続けること
        assert!(format!("{:?}", doc.blocks).contains("件名: 株式会社サンプル 月次報告"));
        // ページ設定バーの書き戻しで title 行が失われず、変数もテンプレートのまま残ること
        let src = "---\n会社名: 株式会社サンプル\ntitle: {{会社名}} 月次報告\n---\n\n本文\n";
        let rewritten = update_document_settings_in_markdown(src, &parse_settings(src));
        assert!(rewritten.starts_with("---\ntitle: {{会社名}} 月次報告\n"));
        assert_eq!(rewritten.matches("title:").count(), 1);
    }

    #[test]
    fn test_frontmatter_latin_font_roundtrip() {
        let doc = parse_document("---\nfont: mincho\nfont-latin: Times New Roman\n---\n\n本文\n");
        assert_eq!(doc.settings.latin_font.as_deref(), Some("Times New Roman"));
        let regenerated = update_document_settings_in_markdown("---\n---\n\n本文\n", &doc.settings);
        assert_eq!(
            parse_document(&regenerated).settings.latin_font.as_deref(),
            Some("Times New Roman")
        );
        assert!(
            regenerated.contains("font: mincho\nfont-latin: Times New Roman\naccent-color:"),
            "font-latin should sit right after font: {regenerated}"
        );
        assert!(parse_document(&regenerated).settings.custom_vars.is_empty());
    }

    #[test]
    fn test_frontmatter_font_exact_preset_keywords_still_map_to_presets() {
        assert_eq!(
            parse_document("---\nfont: gothic\n---\n\n本文\n")
                .settings
                .font_choice,
            FontChoice::Gothic
        );
        assert_eq!(
            parse_document("---\nfont: Gothic\n---\n\n本文\n")
                .settings
                .font_choice,
            FontChoice::Gothic
        );
        assert_eq!(
            parse_document("---\nfont: ゴシック体\n---\n\n本文\n")
                .settings
                .font_choice,
            FontChoice::Gothic
        );
        assert_eq!(
            parse_document("---\nfont: mincho\n---\n\n本文\n")
                .settings
                .font_choice,
            FontChoice::Mincho
        );
        assert_eq!(
            parse_document("---\nfont: 明朝\n---\n\n本文\n")
                .settings
                .font_choice,
            FontChoice::Mincho
        );
    }

    #[test]
    fn test_frontmatter_font_empty_value_stays_custom_instead_of_reverting_to_gothic() {
        // カスタムフォント入力欄を全消去して打ち直している最中（font: が空）でも
        // ゴシック体に戻ってUIの入力欄が消えてしまわないことを確認する
        let src = "---\nfont: \n---\n\n本文\n";
        let doc = parse_document(src);
        assert_eq!(doc.settings.font_choice, FontChoice::Custom(String::new()));
    }

    #[test]
    fn test_update_document_settings_in_markdown_roundtrips_custom_font() {
        let mut settings = DocumentSettings::default();
        settings.font_choice = FontChoice::Custom("Noto Sans JP".to_string());
        let updated = update_document_settings_in_markdown("---\n---\n\n本文\n", &settings);
        let doc = parse_document(&updated);
        assert_eq!(
            doc.settings.font_choice,
            FontChoice::Custom("Noto Sans JP".to_string())
        );
    }

    #[test]
    fn test_columns_directive_wraps_enclosed_blocks_only() {
        let src = "本文A\n\n:::columns 3\n## 見出し\n本文B\n:::columns-end\n\n本文C\n";
        let doc = parse_document(src);
        assert_eq!(doc.blocks.len(), 3);
        assert!(matches!(&doc.blocks[0], Block::Paragraph { .. }));
        match &doc.blocks[1] {
            Block::Columns { count, blocks } => {
                assert_eq!(*count, 3);
                assert_eq!(blocks.len(), 2);
                assert!(matches!(&blocks[0], Block::Heading { level: 2, .. }));
                assert!(matches!(&blocks[1], Block::Paragraph { .. }));
            }
            other => panic!("Expected Columns block, got {other:?}"),
        }
        assert!(matches!(&doc.blocks[2], Block::Paragraph { .. }));
    }

    #[test]
    fn test_columns_directive_default_count_and_clamp() {
        let default_doc = parse_document(":::columns\n本文\n:::columns-end\n");
        match &default_doc.blocks[0] {
            Block::Columns { count, .. } => assert_eq!(*count, 2),
            other => panic!("Expected Columns block, got {other:?}"),
        }

        let clamped_doc = parse_document(":::columns 9\n本文\n:::columns-end\n");
        match &clamped_doc.blocks[0] {
            Block::Columns { count, .. } => assert_eq!(*count, 4),
            other => panic!("Expected Columns block, got {other:?}"),
        }
    }

    #[test]
    fn test_frontmatter_and_table_widths() {
        let src = r#"---
paper: A4
margin: 15mm
line-height: 1.4
---

{widths: 20%, 80%}
| 項目 | 内容 |
| :--- | :--- |
| [重要]{red} | テスト内容 |
"#;
        let doc = parse_document(src);
        assert_eq!(doc.settings.margin, "15mm");
        assert!((doc.settings.line_height - 1.4).abs() < 0.001);
        assert_eq!(doc.blocks.len(), 1);
        match &doc.blocks[0] {
            Block::Table { attrs, rows, .. } => {
                assert_eq!(
                    attrs.widths,
                    Some(vec!["20%".to_string(), "80%".to_string()])
                );
                assert_eq!(rows.len(), 1);
            }
            _ => panic!("Expected Table block"),
        }
    }

    #[test]
    fn test_typst_fenced_code_block_becomes_raw_typst_block() {
        let doc = parse_document("```typst\n#line(length: 50%)\n```\n");
        assert_eq!(doc.blocks.len(), 1);
        match &doc.blocks[0] {
            Block::RawTypst { code, .. } => {
                assert!(code.contains("#line(length: 50%)"));
            }
            other => panic!("Expected RawTypst block, got {other:?}"),
        }
    }

    #[test]
    fn test_frontmatter_accent_color_roundtrip() {
        let src = "---\naccent-color: #e37400\n---\n\n本文\n";
        let doc = parse_document(src);
        assert_eq!(doc.settings.accent_color, "#e37400");

        let regenerated = update_document_settings_in_markdown(src, &doc.settings);
        assert!(regenerated.contains("accent-color: #e37400"));
    }

    #[test]
    fn test_frontmatter_custom_var_substitution() {
        let src = "---\ncompany: 株式会社サンプル\ntitle: 見積書\n---\n\n# {{title}}\n\n発行元: {{company}}\n";
        let doc = parse_document(src);
        assert_eq!(
            doc.settings.custom_vars.get("company").map(String::as_str),
            Some("株式会社サンプル")
        );

        let text = inlines_to_plain_text(match &doc.blocks[0] {
            Block::Heading { content, .. } => content,
            other => panic!("unexpected block: {other:?}"),
        });
        assert_eq!(text, "見積書");
    }

    #[test]
    fn test_frontmatter_custom_var_undefined_left_as_is() {
        let src = "---\ntitle: 見積書\n---\n\n{{unknown}}\n";
        let doc = parse_document(src);
        let text = inlines_to_plain_text(match &doc.blocks[0] {
            Block::Paragraph { content, .. } => content,
            other => panic!("unexpected block: {other:?}"),
        });
        assert_eq!(text, "{{unknown}}");
    }

    #[test]
    fn test_frontmatter_custom_var_roundtrip() {
        let src = "---\ncompany: サンプル\n---\n\n本文\n";
        let doc = parse_document(src);
        let regenerated = update_document_settings_in_markdown(src, &doc.settings);
        assert!(regenerated.contains("company: サンプル"));
    }

    #[test]
    fn test_frontmatter_header_and_footer_roundtrip() {
        let src = "---\nheader: 社内限定資料\nfooter: 社外秘\n---\n\n本文\n";
        let doc = parse_document(src);
        assert_eq!(doc.settings.header_text.as_deref(), Some("社内限定資料"));
        assert_eq!(doc.settings.footer_text.as_deref(), Some("社外秘"));

        let regenerated = update_document_settings_in_markdown(src, &doc.settings);
        assert!(regenerated.contains("header: 社内限定資料"));
        assert!(regenerated.contains("footer: 社外秘"));

        // 設定変更の度に再生成されても、未指定ならheader/footer行自体が出ないことを確認する
        let doc_without = parse_document("本文のみ\n");
        let regenerated_without =
            update_document_settings_in_markdown("本文のみ\n", &doc_without.settings);
        assert!(!regenerated_without.contains("header:"));
        assert!(!regenerated_without.contains("footer:"));
    }

    #[test]
    fn test_page_number_defaults_to_shown() {
        let doc = parse_document("本文\n");
        assert!(doc.settings.show_page_number);
    }

    #[test]
    fn test_page_number_off_variants_all_recognized() {
        for variant in ["off", "false", "no", "none", "0", "OFF"] {
            let src = format!("---\npage-number: {variant}\n---\n\n本文\n");
            let doc = parse_document(&src);
            assert!(
                !doc.settings.show_page_number,
                "page-number: {variant} should disable page numbers"
            );
        }
    }

    #[test]
    fn test_page_number_off_roundtrip_through_regeneration() {
        let src = "---\npage-number: off\n---\n\n本文\n";
        let doc = parse_document(src);
        assert!(!doc.settings.show_page_number);

        let regenerated = update_document_settings_in_markdown(src, &doc.settings);
        assert!(regenerated.contains("page-number: off"));

        // 既定（表示する）の場合はpage-number行自体が出ない
        let doc_on = parse_document("本文のみ\n");
        let regenerated_on = update_document_settings_in_markdown("本文のみ\n", &doc_on.settings);
        assert!(!regenerated_on.contains("page-number"));
    }

    #[test]
    fn test_block_color_and_header_bg_attributes_parsed() {
        let src = "{color: red}\n段落本文\n\n{widths: 50%, 50%}\n{header-bg: #fdf0e6}\n| A | B |\n| :--- | :--- |\n| 1 | 2 |\n";
        let doc = parse_document(src);
        match &doc.blocks[0] {
            Block::Paragraph { attrs, .. } => {
                assert_eq!(attrs.color.as_deref(), Some("#c5221f"));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
        match &doc.blocks[1] {
            Block::Table { attrs, .. } => {
                assert_eq!(attrs.header_bg.as_deref(), Some("#fdf0e6"));
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn test_block_width_attribute_parsed_and_not_confused_with_table_width() {
        let doc = parse_document("{align: center, block-width: 60%}\n段落本文\n");
        match &doc.blocks[0] {
            Block::Paragraph { attrs, .. } => {
                assert_eq!(attrs.block_width.as_deref(), Some("60%"));
                assert_eq!(attrs.align, Some(Alignment::Center));
                assert!(attrs.widths.is_none());
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_br_tag_in_table_cell_becomes_hard_break() {
        // 表のセルは1物理行でしか書けないため、`\` 改行の代わりに `<br>` を使えるようにする
        let doc = parse_document("| A |\n| :--- |\n| 1行目<br>2行目 |\n");
        match &doc.blocks[0] {
            Block::Table { rows, .. } => {
                assert_eq!(
                    rows[0][0],
                    vec![
                        Inline::Text("1行目".to_string()),
                        Inline::HardBreak,
                        Inline::Text("2行目".to_string()),
                    ]
                );
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn test_br_tag_variants_all_recognized() {
        for tag in ["<br>", "<br/>", "<br />", "<BR>", "<Br/>"] {
            let src = format!("1行目{tag}2行目\n");
            let doc = parse_document(&src);
            match &doc.blocks[0] {
                Block::Paragraph { content, .. } => {
                    assert!(
                        content.contains(&Inline::HardBreak),
                        "{tag} should become a hard break: {content:?}"
                    );
                }
                other => panic!("expected paragraph, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_toc_directive_variants_parsed_as_table_of_contents_block() {
        for directive in [":::toc", "{toc}", "::: toc", ":::TOC"] {
            let src = format!("# 見出し\n\n{directive}\n\n## 次の見出し\n");
            let doc = parse_document(&src);
            assert!(
                doc.blocks
                    .iter()
                    .any(|b| matches!(b, Block::TableOfContents)),
                "{directive} should produce a TableOfContents block: {:?}",
                doc.blocks
            );
        }
    }

    #[test]
    fn test_underline_shorthand_and_strikethrough() {
        let doc = parse_document("[下線テキスト]{underline}、~~取り消し線~~\n");
        match &doc.blocks[0] {
            Block::Paragraph { content, .. } => {
                let has_underline = content
                    .iter()
                    .any(|i| matches!(i, Inline::Styled { style, .. } if style.underline));
                let has_strike = content
                    .iter()
                    .any(|i| matches!(i, Inline::Strikethrough(_)));
                assert!(
                    has_underline,
                    "underline span should be parsed: {content:?}"
                );
                assert!(has_strike, "strikethrough should be parsed: {content:?}");
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_image_size_attribute_attached_and_remainder_kept() {
        let doc = parse_document("![図1](sample.png){width: 50%} 補足文\n");
        match &doc.blocks[0] {
            Block::Paragraph { content, .. } => {
                assert_eq!(content.len(), 2);
                match &content[0] {
                    Inline::Image { width, .. } => {
                        assert_eq!(width.as_deref(), Some("50%"));
                    }
                    other => panic!("expected image, got {other:?}"),
                }
                match &content[1] {
                    Inline::Text(t) => assert_eq!(t, " 補足文"),
                    other => panic!("expected trailing text, got {other:?}"),
                }
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_image_without_size_attribute_has_no_width() {
        let doc = parse_document("![図1](sample.png)\n");
        match &doc.blocks[0] {
            Block::Paragraph { content, .. } => match &content[0] {
                Inline::Image { width, .. } => assert_eq!(*width, None),
                other => panic!("expected image, got {other:?}"),
            },
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_image_float_attribute_with_offsets_parsed() {
        let doc =
            parse_document("![透かし](logo.png){width: 30%, float: true, dx: 10mm, dy: -5mm}\n");
        match &doc.blocks[0] {
            Block::Paragraph { content, .. } => match &content[0] {
                Inline::Image {
                    width,
                    float,
                    offset_x,
                    offset_y,
                    ..
                } => {
                    assert_eq!(width.as_deref(), Some("30%"));
                    assert!(*float);
                    assert_eq!(offset_x.as_deref(), Some("10mm"));
                    assert_eq!(offset_y.as_deref(), Some("-5mm"));
                }
                other => panic!("expected image, got {other:?}"),
            },
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_image_without_float_attribute_defaults_to_inline_flow() {
        let doc = parse_document("![図1](sample.png){width: 50%}\n");
        match &doc.blocks[0] {
            Block::Paragraph { content, .. } => match &content[0] {
                Inline::Image { float, .. } => assert!(!float),
                other => panic!("expected image, got {other:?}"),
            },
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_space_directive_with_and_without_value() {
        let doc = parse_document(":::space 2em\n本文\n:::space\n");
        match &doc.blocks[0] {
            Block::Spacer { height } => assert_eq!(height, "2em"),
            other => panic!("expected spacer, got {other:?}"),
        }
        match &doc.blocks[2] {
            Block::Spacer { height } => assert_eq!(height, "1em"),
            other => panic!("expected spacer, got {other:?}"),
        }
    }

    #[test]
    fn test_frontmatter_values_accept_quotes_and_trailing_comments() {
        // マニュアルに載せている書き方（行末コメント・引用符付きの色）をそのまま読めること
        let src = "---\ntitle: 月次報告書    # 省略可\nfont: gothic             # gothic / mincho\naccent-color: \"#1a73e8\"\nheader: 第 #1 報\nfooter: '社外秘'\n会社名: 株式会社サンプル   # 独自変数\n---\n\n{{会社名}}\n";
        let doc = parse_document(src);
        assert_eq!(doc.settings.title.as_deref(), Some("月次報告書"));
        assert_eq!(doc.settings.font_choice, FontChoice::Gothic);
        assert_eq!(doc.settings.accent_color, "#1a73e8");
        assert_eq!(doc.settings.header_text.as_deref(), Some("第 #1 報"));
        assert_eq!(doc.settings.footer_text.as_deref(), Some("社外秘"));
        assert_eq!(
            doc.settings.custom_vars.get("会社名").map(String::as_str),
            Some("株式会社サンプル")
        );
        // 引用符のない色指定は従来どおり
        let plain = parse_document("---\naccent-color: #e37400\n---\n本文\n");
        assert_eq!(plain.settings.accent_color, "#e37400");
    }

    #[test]
    fn test_blocks_remember_their_manuscript_line() {
        // フロントマター（3行）と、3行に展開される属性行・改ページ指定があっても、
        // 各ブロックが原稿の何行目から始まるかを正しく覚えていること
        let src = "---\ntitle: t\n---\n# 見出し\n\n{align: right}\n右寄せ\n\n:::pagebreak\n\n- 項目A\n- 項目B\n";
        let doc = parse_document(src);
        let lines: Vec<Option<usize>> = doc
            .blocks
            .iter()
            .map(|b| match b {
                Block::Heading { attrs, .. }
                | Block::Paragraph { attrs, .. }
                | Block::List { attrs, .. } => attrs.source_line,
                _ => None,
            })
            .collect();
        assert_eq!(lines, vec![Some(4), Some(7), None, Some(11)]);
        match &doc.blocks[3] {
            Block::List { items, .. } => {
                assert_eq!(items[0].source_line, Some(11));
                assert_eq!(items[1].source_line, Some(12));
            }
            other => panic!("expected list, got {other:?}"),
        }
        // 位置情報は書式ではないので、属性が空かどうかの判定には影響しない
        match &doc.blocks[0] {
            Block::Heading { attrs, .. } => assert!(attrs.is_empty()),
            other => panic!("expected heading, got {other:?}"),
        }
    }

    #[test]
    fn test_source_lines_with_crlf_and_bom() {
        let src = "\u{feff}---\r\ntitle: t\r\n---\r\n\r\n本文\r\n";
        let doc = parse_document(src);
        match &doc.blocks[0] {
            Block::Paragraph { attrs, .. } => assert_eq!(attrs.source_line, Some(5)),
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn test_boxed_blockquote_attribute() {
        let doc = parse_document("{box}\n> 囲み枠の引用\n");
        match &doc.blocks[0] {
            Block::BlockQuote { attrs, .. } => assert!(attrs.boxed),
            other => panic!("expected blockquote, got {other:?}"),
        }
    }

    #[test]
    fn test_extract_headings_outline_basic() {
        let text =
            "# 見出し1\n本文\n## 見出し2\n```\n# コード内は見出しではない\n```\n### 見出し3\n";
        let headings = extract_headings_outline(text);
        assert_eq!(
            headings,
            vec![
                (1, "見出し1".to_string(), 0),
                (2, "見出し2".to_string(), 10),
                (3, "見出し3".to_string(), 41),
            ]
        );
    }

    #[test]
    fn test_other_fenced_code_block_stays_regular_code_block() {
        let doc = parse_document("```rust\nfn main() {}\n```\n");
        assert_eq!(doc.blocks.len(), 1);
        match &doc.blocks[0] {
            Block::CodeBlock { lang, code, .. } => {
                assert_eq!(lang.as_deref(), Some("rust"));
                assert!(code.contains("fn main()"));
            }
            other => panic!("Expected CodeBlock, got {other:?}"),
        }
    }
}

/// Milestone 13（リスト・引用・段組み・チェックリスト・脚注の構造）のテスト
#[cfg(test)]
mod structure_tests {
    use super::*;

    fn text(s: &str) -> Inline {
        Inline::Text(s.to_string())
    }

    fn fnote(id: usize, repeat: bool, content: Vec<Inline>) -> Inline {
        Inline::Footnote {
            id,
            content,
            repeat,
        }
    }

    fn only_list(doc: &Document) -> (&bool, &u64, &Vec<ListItem>) {
        assert_eq!(
            doc.blocks.len(),
            1,
            "ブロックはリスト1つだけのはず: {:?}",
            doc.blocks
        );
        match &doc.blocks[0] {
            Block::List {
                ordered,
                start,
                items,
                ..
            } => (ordered, start, items),
            other => panic!("リストのはず: {other:?}"),
        }
    }

    fn para_text(block: &Block) -> String {
        match block {
            Block::Paragraph { content, .. } => inlines_to_plain_text(content),
            other => panic!("段落のはず: {other:?}"),
        }
    }

    #[test]
    fn loose_list_keeps_item_text_inside_items() {
        let doc = parse_document("- a\n\n- b\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content, vec![text("a")]);
        assert_eq!(items[1].content, vec![text("b")]);
        assert!(items.iter().all(|i| i.children.is_empty()));
    }

    #[test]
    fn loose_ordered_list_with_three_items() {
        let doc = parse_document("1. 一\n\n2. 二\n\n3. 三\n");
        let (ordered, start, items) = only_list(&doc);
        assert!(*ordered);
        assert_eq!(*start, 1);
        let texts: Vec<_> = items
            .iter()
            .map(|i| inlines_to_plain_text(&i.content))
            .collect();
        assert_eq!(texts, ["一", "二", "三"]);
    }

    #[test]
    fn continuation_paragraph_becomes_child_of_item() {
        let doc = parse_document("- a\n\n  続き段落\n- b\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(items[0].content, vec![text("a")]);
        assert_eq!(items[0].children.len(), 1);
        assert_eq!(para_text(&items[0].children[0]), "続き段落");
        assert_eq!(items[1].content, vec![text("b")]);
    }

    #[test]
    fn code_block_inside_item_stays_in_item_in_order() {
        let doc = parse_document("1. 手順\n   ```\n   cmd\n   ```\n   - 補足\n2. 次\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(items[0].content, vec![text("手順")]);
        assert_eq!(items[0].children.len(), 2);
        match &items[0].children[0] {
            Block::CodeBlock { code, .. } => assert_eq!(code, "cmd\n"),
            other => panic!("コードブロックのはず: {other:?}"),
        }
        assert!(matches!(items[0].children[1], Block::List { .. }));
        assert_eq!(items[1].content, vec![text("次")]);
    }

    #[test]
    fn item_with_only_code_block_has_empty_text() {
        let doc = parse_document("- ```\n  x\n  ```\n");
        let (_, _, items) = only_list(&doc);
        assert!(items[0].content.is_empty());
        assert!(matches!(items[0].children[0], Block::CodeBlock { .. }));
    }

    #[test]
    fn quote_heading_and_table_inside_item() {
        let src = "- 項目\n\n  > 引用\n\n  ### 小見出し\n\n  | A | B |\n  |---|---|\n  | 1 | 2 |\n";
        let doc = parse_document(src);
        let (_, _, items) = only_list(&doc);
        let kinds: Vec<_> = items[0]
            .children
            .iter()
            .map(|b| match b {
                Block::BlockQuote { .. } => "quote",
                Block::Heading { .. } => "heading",
                Block::Table { .. } => "table",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["quote", "heading", "table"]);
    }

    #[test]
    fn nested_list_with_custom_start_number() {
        let doc = parse_document("3. a\n   - x\n4. b\n");
        let (ordered, start, items) = only_list(&doc);
        assert!(*ordered);
        assert_eq!(*start, 3);
        assert_eq!(items[0].content, vec![text("a")]);
        match &items[0].children[0] {
            Block::List { ordered, items, .. } => {
                assert!(!ordered);
                assert_eq!(items[0].content, vec![text("x")]);
            }
            other => panic!("入れ子リストのはず: {other:?}"),
        }
    }

    #[test]
    fn three_level_nesting_mixing_ordered_and_bullets() {
        let doc = parse_document("- 一\n  1. 二\n     - 三\n");
        let (_, _, items) = only_list(&doc);
        let Block::List {
            ordered, items: l2, ..
        } = &items[0].children[0]
        else {
            panic!("2段目のリストがあるはず");
        };
        assert!(*ordered);
        let Block::List { items: l3, .. } = &l2[0].children[0] else {
            panic!("3段目のリストがあるはず");
        };
        assert_eq!(l3[0].content, vec![text("三")]);
    }

    #[test]
    fn nested_quote_keeps_outer_text() {
        let doc = parse_document("> 外\n>\n> > 内\n");
        assert_eq!(doc.blocks.len(), 1, "{:?}", doc.blocks);
        let Block::BlockQuote { blocks, .. } = &doc.blocks[0] else {
            panic!("引用のはず");
        };
        assert_eq!(para_text(&blocks[0]), "外");
        let Block::BlockQuote { blocks: inner, .. } = &blocks[1] else {
            panic!("内側の引用のはず");
        };
        assert_eq!(para_text(&inner[0]), "内");
    }

    #[test]
    fn quote_attributes_still_apply() {
        let doc = parse_document("{box}\n> 囲み\n");
        match &doc.blocks[0] {
            Block::BlockQuote { attrs, blocks } => {
                assert!(attrs.boxed);
                assert_eq!(para_text(&blocks[0]), "囲み");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn quote_inside_columns_stays_inside_columns() {
        let doc = parse_document(":::columns 2\n\n> 引用\n\n本文\n\n:::columns-end\n\n後\n");
        assert_eq!(doc.blocks.len(), 2, "{:?}", doc.blocks);
        let Block::Columns { count, blocks } = &doc.blocks[0] else {
            panic!("段組みのはず");
        };
        assert_eq!(*count, 2);
        match &blocks[0] {
            Block::BlockQuote { blocks, .. } => assert_eq!(para_text(&blocks[0]), "引用"),
            other => panic!("引用のはず: {other:?}"),
        }
        assert_eq!(para_text(&blocks[1]), "本文");
        assert_eq!(para_text(&doc.blocks[1]), "後");
    }

    #[test]
    fn list_inside_columns_stays_inside_columns() {
        let doc = parse_document(":::columns 3\n\n- a\n- b\n\n:::columns-end\n");
        let Block::Columns { blocks, .. } = &doc.blocks[0] else {
            panic!("段組みのはず");
        };
        assert!(matches!(blocks[0], Block::List { .. }));
    }

    #[test]
    fn unclosed_columns_are_closed_at_end_without_losing_text() {
        let doc = parse_document(":::columns 2\n\n本文A\n\n本文B\n");
        assert_eq!(doc.blocks.len(), 1);
        let Block::Columns { blocks, .. } = &doc.blocks[0] else {
            panic!("段組みのはず");
        };
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn columns_end_inside_quote_does_not_close_outer_columns() {
        let doc = parse_document(
            ":::columns 2\n\n> 引用\n>\n> :::columns-end\n\n続き\n\n:::columns-end\n",
        );
        assert_eq!(doc.blocks.len(), 1, "{:?}", doc.blocks);
        let Block::Columns { blocks, .. } = &doc.blocks[0] else {
            panic!("段組みのはず");
        };
        assert_eq!(para_text(blocks.last().unwrap()), "続き");
    }

    #[test]
    fn list_inside_quote_with_nesting() {
        let doc = parse_document("> - a\n>   - b\n");
        let Block::BlockQuote { blocks, .. } = &doc.blocks[0] else {
            panic!("引用のはず");
        };
        let Block::List { items, .. } = &blocks[0] else {
            panic!("リストのはず");
        };
        assert_eq!(items[0].content, vec![text("a")]);
        assert!(matches!(items[0].children[0], Block::List { .. }));
    }

    #[test]
    fn task_list_markers_are_parsed() {
        let doc = parse_document("- [ ] 未\n- [x] 済\n- 普通\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(items[0].checked, Some(false));
        assert_eq!(items[0].content, vec![text("未")]);
        assert_eq!(items[1].checked, Some(true));
        assert_eq!(items[1].content, vec![text("済")]);
        assert_eq!(items[2].checked, None);
    }

    #[test]
    fn loose_and_nested_task_lists() {
        let doc = parse_document("- [X] 大文字\n\n- [ ] 親\n  - [x] 子\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(items[0].checked, Some(true));
        assert_eq!(items[0].content, vec![text("大文字")]);
        assert_eq!(items[1].checked, Some(false));
        let Block::List { items: sub, .. } = &items[1].children[0] else {
            panic!("入れ子のはず");
        };
        assert_eq!(sub[0].checked, Some(true));
    }

    #[test]
    fn ordered_task_list() {
        let doc = parse_document("1. [x] 済\n2. [ ] 未\n");
        let (ordered, _, items) = only_list(&doc);
        assert!(*ordered);
        assert_eq!(items[0].checked, Some(true));
    }

    #[test]
    fn soft_break_inside_tight_item_is_kept() {
        let doc = parse_document("- hello\n  world\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(
            items[0].content,
            vec![text("hello"), Inline::SoftBreak, text("world")]
        );
    }

    #[test]
    fn footnote_reference_is_replaced_with_definition() {
        let doc = parse_document("本文[^1]です。\n\n[^1]: 注記\n");
        assert_eq!(
            doc.blocks.len(),
            1,
            "定義はブロックとして出ないはず: {:?}",
            doc.blocks
        );
        let Block::Paragraph { content, .. } = &doc.blocks[0] else {
            panic!("段落のはず");
        };
        assert_eq!(
            content,
            &vec![
                text("本文"),
                fnote(0, false, vec![text("注記")]),
                text("です。")
            ]
        );
    }

    #[test]
    fn footnote_definition_before_reference_and_named_label() {
        let doc = parse_document("[^memo]: 先に定義\n\n参照[^memo]\n");
        let Block::Paragraph { content, .. } = &doc.blocks[0] else {
            panic!("段落のはず: {:?}", doc.blocks);
        };
        assert_eq!(content[1], fnote(0, false, vec![text("先に定義")]));
    }

    #[test]
    fn undefined_footnote_reference_stays_as_text() {
        let doc = parse_document("本文[^nothing]\n");
        let text_all = match &doc.blocks[0] {
            Block::Paragraph { content, .. } => inlines_to_plain_text(content),
            other => panic!("{other:?}"),
        };
        assert_eq!(text_all, "本文[^nothing]");
    }

    #[test]
    fn multi_paragraph_footnote_is_joined_with_line_breaks() {
        let doc = parse_document("本文[^a]\n\n[^a]: 一段落目\n\n    二段落目\n");
        let Block::Paragraph { content, .. } = &doc.blocks[0] else {
            panic!("段落のはず: {:?}", doc.blocks);
        };
        assert_eq!(
            content[1],
            fnote(
                0,
                false,
                vec![text("一段落目"), Inline::HardBreak, text("二段落目")]
            )
        );
    }

    #[test]
    fn footnote_with_formatting_and_inside_custom_span_and_table_and_list() {
        let src =
            "[赤字[^a]]{red}\n\n| A |\n|---|\n| セル[^a] |\n\n- 項目[^a]\n\n[^a]: **太字**の注\n";
        let doc = parse_document(src);
        let body = vec![Inline::Strong(vec![text("太字")]), text("の注")];
        match &doc.blocks[0] {
            Block::Paragraph { content, .. } => match &content[0] {
                Inline::Styled { content, .. } => {
                    assert_eq!(content[1], fnote(0, false, body.clone()))
                }
                other => panic!("色付きのはず: {other:?}"),
            },
            other => panic!("{other:?}"),
        }
        // 同じ脚注への2回目以降の参照は、同じ通し番号の繰り返しになる
        match &doc.blocks[1] {
            Block::Table { rows, .. } => assert_eq!(rows[0][0][1], fnote(0, true, body.clone())),
            other => panic!("{other:?}"),
        }
        match &doc.blocks[2] {
            Block::List { items, .. } => assert_eq!(items[0].content[1], fnote(0, true, body)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn footnote_ids_follow_first_reference_order() {
        let doc = parse_document("B[^b]、A[^a]、また B[^b]\n\n[^a]: 注A\n\n[^b]: 注B\n");
        let Block::Paragraph { content, .. } = &doc.blocks[0] else {
            panic!();
        };
        let ids: Vec<_> = content
            .iter()
            .filter_map(|i| match i {
                Inline::Footnote { id, repeat, .. } => Some((*id, *repeat)),
                _ => None,
            })
            .collect();
        assert_eq!(ids, [(0, false), (1, false), (0, true)]);
    }

    #[test]
    fn footnote_inside_footnote_is_not_nested() {
        let doc = parse_document("本文[^a]\n\n[^a]: 注[^b]\n\n[^b]: 別の注\n");
        let Block::Paragraph { content, .. } = &doc.blocks[0] else {
            panic!();
        };
        assert_eq!(content[1], fnote(0, false, vec![text("注"), text("[^b]")]));
    }

    #[test]
    fn html_blocks_and_comments_do_not_break_structure() {
        // `<div>` は段落として読み、コメントは出力しない
        let doc = parse_document("<div>HTML</div>\n\n<!-- メモ -->\n\n- a\n- b\n");
        assert_eq!(doc.blocks.len(), 2, "{:?}", doc.blocks);
        assert!(
            matches!(&doc.blocks[0], Block::Paragraph { content, .. } if content == &vec![text("HTML")])
        );
        let Block::List { items, .. } = &doc.blocks[1] else {
            panic!("list expected")
        };
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn horizontal_rule_inside_item_is_child() {
        let doc = parse_document("- a\n\n  ***\n");
        let (_, _, items) = only_list(&doc);
        assert_eq!(items[0].content, vec![text("a")]);
        assert!(matches!(items[0].children[0], Block::HorizontalRule));
    }

    #[test]
    fn existing_markers_still_work_at_top_level() {
        let doc = parse_document("前\n\n:::pagebreak\n\n:::toc\n\n:::space 2em\n\n後\n");
        assert!(matches!(doc.blocks[1], Block::PageBreak));
        assert!(matches!(doc.blocks[2], Block::TableOfContents));
        assert!(matches!(doc.blocks[3], Block::Spacer { .. }));
        assert_eq!(doc.blocks.len(), 5);
    }

    #[test]
    fn list_attributes_line_applies_to_list() {
        let doc = parse_document("{font-size: 9pt}\n- a\n- b\n");
        match &doc.blocks[0] {
            Block::List { attrs, items, .. } => {
                assert_eq!(attrs.font_size.as_deref(), Some("9pt"));
                assert_eq!(items.len(), 2);
            }
            other => panic!("{other:?}"),
        }
    }

    // ---- HTMLタグ（html_input）----

    fn html_first_paragraph(src: &str) -> Vec<Inline> {
        match parse_document(src).blocks.into_iter().next() {
            Some(Block::Paragraph { content, .. }) => content,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn inline_html_sup_sub_and_span() {
        let content = html_first_paragraph(
            "H<sub>2</sub>O と 10<sup>3</sup>、<span style=\"color: red\">赤</span>\n",
        );
        assert_eq!(
            content,
            vec![
                text("H"),
                Inline::Subscript(vec![text("2")]),
                text("O と 10"),
                Inline::Superscript(vec![text("3")]),
                text("、"),
                Inline::Styled {
                    content: vec![text("赤")],
                    style: InlineStyle {
                        color: Some("#c5221f".into()),
                        ..InlineStyle::default()
                    },
                },
            ]
        );
    }

    #[test]
    fn inline_html_nests_with_markdown_and_ruby() {
        let content = html_first_paragraph(
            "<u>**太字**の下線</u>と<ruby>漢字<rp>(</rp><rt>かんじ</rt><rp>)</rp></ruby>\n",
        );
        assert_eq!(
            content,
            vec![
                Inline::Styled {
                    content: vec![Inline::Strong(vec![text("太字")]), text("の下線")],
                    style: InlineStyle {
                        underline: true,
                        ..InlineStyle::default()
                    },
                },
                text("と"),
                Inline::Ruby {
                    base: "漢字".into(),
                    text: "かんじ".into()
                },
            ]
        );
    }

    #[test]
    fn unclosed_inline_html_closes_at_paragraph_end() {
        let content = html_first_paragraph("前 <mark>強調したまま\n");
        assert!(matches!(&content[1], Inline::Styled { style, .. } if style.bg.is_some()));
    }

    #[test]
    fn html_div_wraps_markdown_blocks() {
        let doc = parse_document(
            "<div align=\"right\">\n\n**右寄せ**の段落\n\n# 見出し\n\n</div>\n\n後の段落\n",
        );
        assert_eq!(doc.blocks.len(), 3, "{:?}", doc.blocks);
        assert!(
            matches!(&doc.blocks[0], Block::Paragraph { attrs, .. } if attrs.align == Some(Alignment::Right))
        );
        assert!(
            matches!(&doc.blocks[1], Block::Heading { attrs, .. } if attrs.align == Some(Alignment::Right))
        );
        assert!(matches!(&doc.blocks[2], Block::Paragraph { attrs, .. } if attrs.align.is_none()));
    }

    #[test]
    fn self_contained_html_block_and_page_break() {
        let doc = parse_document(
            "<p align=\"center\">中央の<b>文字</b></p>\n\n<div style=\"page-break-before: always\"></div>\n\n次のページ\n",
        );
        assert!(
            matches!(&doc.blocks[0], Block::Paragraph { attrs, .. } if attrs.align == Some(Alignment::Center))
        );
        assert!(matches!(doc.blocks[1], Block::PageBreak));
        assert!(matches!(doc.blocks[2], Block::Paragraph { .. }));
    }

    #[test]
    fn html_blockquote_container_becomes_quote() {
        let doc = parse_document("<blockquote>\n\n引用の中身\n\n</blockquote>\n");
        assert!(matches!(&doc.blocks[0], Block::BlockQuote { blocks, .. } if blocks.len() == 1));
    }

    #[test]
    fn details_summary_is_expanded() {
        let doc = parse_document("<details>\n<summary>詳細</summary>\n\n中身\n\n</details>\n");
        assert_eq!(doc.blocks.len(), 2, "{:?}", doc.blocks);
        assert_eq!(
            doc.blocks[0],
            Block::Paragraph {
                content: vec![Inline::Strong(vec![text("詳細")])],
                attrs: BlockAttributes {
                    source_line: Some(1),
                    ..BlockAttributes::default()
                },
            }
        );
    }

    #[test]
    fn br_in_table_cell_still_breaks() {
        let doc = parse_document("| a |\n| - |\n| 1<br>2 |\n");
        let Block::Table { rows, .. } = &doc.blocks[0] else {
            panic!()
        };
        assert_eq!(rows[0][0], vec![text("1"), Inline::HardBreak, text("2")]);
    }
}
