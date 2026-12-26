use std::borrow::Cow;

use crate::fast_writer::{
    write_csv_escaped_bytes, write_html_escaped_into, write_json_escaped_bytes,
};
use crate::models::{Emoji, image_cdn};
use crate::snowflake::Snowflake;
use crate::time::write_discord_timestamp_into;
use crate::url_util;

const MAX_DEPTH: usize = 32;

const FULL_SPECIAL_LUT: [u8; 256] = {
    let mut lut = [0u8; 256];
    lut[b'\\' as usize] = 1;
    lut[b'`' as usize] = 1;
    lut[b'*' as usize] = 1;
    lut[b'_' as usize] = 1;
    lut[b'~' as usize] = 1;
    lut[b'|' as usize] = 1;
    lut[b'[' as usize] = 1;
    lut[b'<' as usize] = 1;
    lut[b'h' as usize] = 1;
    lut[b'@' as usize] = 1;
    lut[b':' as usize] = 1;
    lut[b'\n' as usize] = 2;
    let mut i = 128usize;
    while i < 256 {
        lut[i] = 1;
        i += 1;
    }
    lut
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormattingKind {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Quote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionKind {
    Everyone,
    Here,
    User,
    Channel,
    Role,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownNode {
    Text(String),
    Formatting {
        kind: FormattingKind,
        children: Vec<MarkdownNode>,
    },
    Heading {
        level: u8,
        children: Vec<MarkdownNode>,
    },
    List(Vec<Vec<MarkdownNode>>),
    InlineCode(String),
    MultiLineCode {
        language: String,
        code: String,
    },
    Mention {
        target_id: Option<Snowflake>,
        kind: MentionKind,
    },
    Link {
        url: String,
        children: Vec<MarkdownNode>,
    },
    Emoji {
        id: Option<Snowflake>,
        name: String,
        is_animated: bool,
    },
    Timestamp {
        unix: Option<i64>,
        style: Option<char>,
    },
}

#[inline]
pub fn is_http_url(raw: &str) -> bool {
    url_util::is_http_url(raw)
}

pub fn parse(input: &str) -> Vec<MarkdownNode> {
    parse_inner(input, 0, false)
}

pub fn parse_minimal(input: &str) -> Vec<MarkdownNode> {
    parse_inner(input, 0, true)
}

pub fn extract_links(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_link(input, &mut |url| out.push(url.to_string()));
    out
}

pub fn extract_emojis(input: &str) -> Vec<Emoji> {
    let mut out = Vec::new();
    for_each_inline_emoji(input, |id, name, is_animated| {
        out.push(Emoji {
            id,
            name: name.to_string(),
            is_animated,
        });
    });
    out
}

pub fn has_any_http_link(input: &str) -> bool {
    let mut found = false;
    for_each_link_early(input, &mut |_| {
        found = true;
        true
    });
    found
}

pub fn has_any_invite_link(input: &str) -> bool {
    let mut found = false;
    for_each_link_early(input, &mut |url| {
        if url_util::try_extract_invite_code(url).is_some() {
            found = true;
            return true;
        }
        false
    });
    found
}

fn for_each_link(input: &str, cb: &mut impl FnMut(&str)) {
    for_each_link_early(input, &mut |u| {
        cb(u);
        false
    });
}

fn for_each_link_early(input: &str, cb: &mut impl FnMut(&str) -> bool) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let Some(off) = memchr::memchr3(b':', b'[', b'`', &bytes[i..]) else {
            return;
        };
        let pos = i + off;
        match bytes[pos] {
            b'`' => {
                let rest = &input[pos..];
                if rest.starts_with("```")
                    && let Some((_, _, consumed)) = try_parse_fenced_code(rest)
                {
                    i = pos + consumed;
                    continue;
                }
                if let Some((_, consumed)) = try_parse_inline_code(rest) {
                    i = pos + consumed;
                    continue;
                }
                i = pos + 1;
            }
            b'[' => {
                let rest = &input[pos..];
                if let Some((_, url, consumed)) = try_parse_masked_link(rest) {
                    if cb(url) {
                        return;
                    }
                    i = pos + consumed;
                    continue;
                }
                i = pos + 1;
            }
            _ => {
                if pos + 2 < len && bytes[pos + 1] == b'/' && bytes[pos + 2] == b'/' {
                    let start = if pos >= 5 && &bytes[pos - 5..pos] == b"https" {
                        Some(pos - 5)
                    } else if pos >= 4 && &bytes[pos - 4..pos] == b"http" {
                        Some(pos - 4)
                    } else {
                        None
                    };
                    if let Some(s) = start {
                        if s > 0 && bytes[s - 1] == b'<' {
                            let rest = &input[s - 1..];
                            if let Some(end) = memchr::memchr(b'>', rest.as_bytes()) {
                                let url = &rest[1..end];
                                if !url.bytes().any(|c| c.is_ascii_whitespace()) {
                                    if cb(url) {
                                        return;
                                    }
                                    i = s - 1 + end + 1;
                                    continue;
                                }
                            }
                        }
                        let rest = &input[s..];
                        let end = scan_auto_link_end(rest);
                        if end > 7 {
                            if cb(&rest[..end]) {
                                return;
                            }
                            i = s + end;
                            continue;
                        }
                    }
                }
                i = pos + 1;
            }
        }
    }
}

pub fn for_each_inline_emoji<F>(input: &str, mut cb: F)
where
    F: FnMut(Option<Snowflake>, &str, bool),
{
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let is_ascii = input.is_ascii();
    if is_ascii {
        while i < len {
            let Some(off) = memchr::memchr3(b':', b'<', b'`', &bytes[i..]) else {
                return;
            };
            i += off;
            let rest = &input[i..];
            match bytes[i] {
                b'`' => {
                    if rest.starts_with("```")
                        && let Some((_, _, consumed)) = try_parse_fenced_code(rest)
                    {
                        i += consumed;
                        continue;
                    }
                    if let Some((_, consumed)) = try_parse_inline_code(rest) {
                        i += consumed;
                        continue;
                    }
                    i += 1;
                }
                b'<' => {
                    if let Some((id, name, is_animated, consumed)) = try_parse_angle_emoji(rest) {
                        cb(id, name, is_animated);
                        i += consumed;
                        continue;
                    }
                    i += 1;
                }
                _ => {
                    if let Some((unicode, consumed)) = try_parse_coded_emoji(rest) {
                        cb(None, unicode, false);
                        i += consumed;
                        continue;
                    }
                    i += 1;
                }
            }
        }
        return;
    }

    while i < len {
        let b = bytes[i];
        if b < 128 {
            match b {
                b'`' => {
                    let rest = &input[i..];
                    if rest.starts_with("```")
                        && let Some((_, _, consumed)) = try_parse_fenced_code(rest)
                    {
                        i += consumed;
                        continue;
                    }
                    if let Some((_, consumed)) = try_parse_inline_code(rest) {
                        i += consumed;
                        continue;
                    }
                    i += 1;
                }
                b'<' => {
                    let rest = &input[i..];
                    if let Some((id, name, is_animated, consumed)) = try_parse_angle_emoji(rest) {
                        cb(id, name, is_animated);
                        i += consumed;
                        continue;
                    }
                    i += 1;
                }
                b':' => {
                    let rest = &input[i..];
                    if let Some((unicode, consumed)) = try_parse_coded_emoji(rest) {
                        cb(None, unicode, false);
                        i += consumed;
                        continue;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        } else {
            let rest = &input[i..];
            let ch = rest.chars().next().unwrap();
            if is_unicode_emoji_start(ch) {
                let end = scan_unicode_emoji_end(rest, ch);
                cb(None, &rest[..end], false);
                i += end;
            } else {
                i += ch.len_utf8();
            }
        }
    }
}

#[inline]
fn push_text(nodes: &mut Vec<MarkdownNode>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(MarkdownNode::Text(prev)) = nodes.last_mut() {
        prev.push_str(s);
    } else {
        nodes.push(MarkdownNode::Text(s.to_string()));
    }
}

fn parse_inner(input: &str, depth: usize, minimal: bool) -> Vec<MarkdownNode> {
    if depth >= MAX_DEPTH || input.is_empty() {
        return if input.is_empty() {
            Vec::new()
        } else {
            vec![MarkdownNode::Text(input.to_string())]
        };
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut text_start = 0usize;
    let mut nodes: Vec<MarkdownNode> = Vec::with_capacity(if depth == 0 { 16 } else { 4 });

    if minimal {
        while i < len {
            let Some(off) = memchr::memchr2(b'@', b'<', &bytes[i..]) else {
                break;
            };
            i += off;
            let rest = &input[i..];
            if bytes[i] == b'@' {
                if rest.starts_with("@everyone") {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Mention {
                        target_id: None,
                        kind: MentionKind::Everyone,
                    });
                    i += 9;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("@here") {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Mention {
                        target_id: None,
                        kind: MentionKind::Here,
                    });
                    i += 5;
                    text_start = i;
                    continue;
                }
            } else if let Some((node, consumed)) = try_parse_angle_token(rest) {
                push_text(&mut nodes, &input[text_start..i]);
                nodes.push(node);
                i += consumed;
                text_start = i;
                continue;
            }
            i += 1;
        }
        if text_start < len {
            push_text(&mut nodes, &input[text_start..len]);
        }
        return nodes;
    }

    let mut check_line_start = true;

    while i < len {
        if check_line_start {
            check_line_start = false;
            let b0 = bytes[i];
            if matches!(b0, b'>' | b'#' | b'-' | b'*' | b' ') {
                let rest = &input[i..];
                if b0 == b'>' {
                    if let Some(after) = rest.strip_prefix(">>> ") {
                        push_text(&mut nodes, &input[text_start..i]);
                        nodes.push(MarkdownNode::Formatting {
                            kind: FormattingKind::Quote,
                            children: parse_inner(after, depth + 1, false),
                        });
                        text_start = len;
                        break;
                    }
                    if rest.starts_with("> ") {
                        push_text(&mut nodes, &input[text_start..i]);
                        let mut quote_buf = String::new();
                        let mut cursor = i;
                        while cursor < len && input[cursor..].starts_with("> ") {
                            let line_start = cursor + 2;
                            let line_end = memchr::memchr(b'\n', &bytes[line_start..])
                                .map(|off| line_start + off + 1)
                                .unwrap_or(len);
                            quote_buf.push_str(&input[line_start..line_end]);
                            cursor = line_end;
                        }
                        nodes.push(MarkdownNode::Formatting {
                            kind: FormattingKind::Quote,
                            children: parse_inner(&quote_buf, depth + 1, false),
                        });
                        i = cursor;
                        text_start = i;
                        check_line_start = true;
                        continue;
                    }
                } else if b0 == b'#' {
                    if let Some((level, content, consumed)) = try_parse_heading(rest) {
                        push_text(&mut nodes, &input[text_start..i]);
                        nodes.push(MarkdownNode::Heading {
                            level,
                            children: parse_inner(content, depth + 1, false),
                        });
                        i += consumed;
                        text_start = i;
                        check_line_start = true;
                        continue;
                    }
                } else if let Some((items, consumed)) = try_parse_list(rest) {
                    push_text(&mut nodes, &input[text_start..i]);
                    let parsed_items = items
                        .into_iter()
                        .map(|item| parse_inner(item, depth + 1, false))
                        .collect();
                    nodes.push(MarkdownNode::List(parsed_items));
                    i += consumed;
                    text_start = i;
                    check_line_start = true;
                    continue;
                }
            }
        }

        let b = bytes[i];
        let tag = FULL_SPECIAL_LUT[b as usize];
        if tag == 0 {
            i += 1;
            continue;
        }
        if tag == 2 {
            i += 1;
            check_line_start = true;
            continue;
        }

        let rest = &input[i..];

        match b {
            b'\\' => {
                if i + 1 < len
                    && matches!(
                        bytes[i + 1],
                        b'*' | b'_' | b'~' | b'|' | b'`' | b'>' | b'#' | b'[' | b']' | b'(' | b')' | b'\\' | b'<' | b':'
                    )
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    push_text(&mut nodes, &input[i + 1..i + 2]);
                    i += 2;
                    text_start = i;
                    continue;
                }
            }
            b'`' => {
                if rest.starts_with("```")
                    && let Some((lang, code, consumed)) = try_parse_fenced_code(rest)
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::MultiLineCode {
                        language: lang.to_string(),
                        code: code.to_string(),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if let Some((code, consumed)) = try_parse_inline_code(rest) {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::InlineCode(code.to_string()));
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'*' => {
                if rest.starts_with("***")
                    && let Some((inner, consumed)) = find_delimited(rest, "***")
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Italic,
                        children: vec![MarkdownNode::Formatting {
                            kind: FormattingKind::Bold,
                            children: parse_inner(inner, depth + 1, false),
                        }],
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("**")
                    && let Some((inner, consumed)) = find_delimited(rest, "**")
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Bold,
                        children: parse_inner(inner, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if i + 1 < len
                    && !bytes[i + 1].is_ascii_whitespace()
                    && let Some((inner, consumed)) = find_single_asterisk(rest)
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Italic,
                        children: parse_inner(inner, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'_' => {
                if rest.starts_with("___")
                    && let Some((inner, consumed)) = find_delimited(rest, "___")
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Italic,
                        children: vec![MarkdownNode::Formatting {
                            kind: FormattingKind::Underline,
                            children: parse_inner(inner, depth + 1, false),
                        }],
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("__")
                    && let Some((inner, consumed)) = find_delimited(rest, "__")
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Underline,
                        children: parse_inner(inner, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if let Some((inner, consumed)) = find_single_underscore(rest) {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Italic,
                        children: parse_inner(inner, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'~' => {
                if i + 1 < len
                    && bytes[i + 1] == b'~'
                    && let Some((inner, consumed)) = find_delimited(rest, "~~")
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Strikethrough,
                        children: parse_inner(inner, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'|' => {
                if i + 1 < len
                    && bytes[i + 1] == b'|'
                    && let Some((inner, consumed)) = find_delimited(rest, "||")
                {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Formatting {
                        kind: FormattingKind::Spoiler,
                        children: parse_inner(inner, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'[' => {
                if let Some((label, url, consumed)) = try_parse_masked_link(rest) {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Link {
                        url: url.to_string(),
                        children: parse_inner(label, depth + 1, false),
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'h' => {
                if i + 7 < len
                    && bytes[i + 1] == b't'
                    && (rest.starts_with("https://") || rest.starts_with("http://"))
                {
                    let end = scan_auto_link_end(rest);
                    if end > 7 {
                        push_text(&mut nodes, &input[text_start..i]);
                        let url = &rest[..end];
                        nodes.push(MarkdownNode::Link {
                            url: url.to_string(),
                            children: vec![MarkdownNode::Text(url.to_string())],
                        });
                        i += end;
                        text_start = i;
                        continue;
                    }
                }
            }
            b':' => {
                if let Some((unicode, consumed)) = try_parse_coded_emoji(rest) {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Emoji {
                        id: None,
                        name: unicode.to_string(),
                        is_animated: false,
                    });
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'@' => {
                if rest.starts_with("@everyone") {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Mention {
                        target_id: None,
                        kind: MentionKind::Everyone,
                    });
                    i += 9;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("@here") {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Mention {
                        target_id: None,
                        kind: MentionKind::Here,
                    });
                    i += 5;
                    text_start = i;
                    continue;
                }
            }
            b'<' => {
                if (rest.starts_with("<https://") || rest.starts_with("<http://"))
                    && let Some(end) = memchr::memchr(b'>', rest.as_bytes())
                {
                    let url = &rest[1..end];
                    if !url.bytes().any(|c| c.is_ascii_whitespace()) {
                        push_text(&mut nodes, &input[text_start..i]);
                        nodes.push(MarkdownNode::Link {
                            url: url.to_string(),
                            children: vec![MarkdownNode::Text(url.to_string())],
                        });
                        i += end + 1;
                        text_start = i;
                        continue;
                    }
                }
                if let Some((node, consumed)) = try_parse_angle_token(rest) {
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(node);
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            0xc2 if rest.starts_with("¯\\_(ツ)_/¯") => {
                push_text(&mut nodes, &input[text_start..i]);
                push_text(&mut nodes, "¯\\_(ツ)_/¯");
                i += "¯\\_(ツ)_/¯".len();
                text_start = i;
                continue;
            }
            _ if b >= 128 => {
                let ch = rest.chars().next().unwrap();
                if is_unicode_emoji_start(ch) {
                    let end = scan_unicode_emoji_end(rest, ch);
                    push_text(&mut nodes, &input[text_start..i]);
                    nodes.push(MarkdownNode::Emoji {
                        id: None,
                        name: rest[..end].to_string(),
                        is_animated: false,
                    });
                    i += end;
                    text_start = i;
                    continue;
                }
                i += ch.len_utf8();
                continue;
            }
            _ => {}
        }

        i += 1;
    }

    if text_start < len {
        push_text(&mut nodes, &input[text_start..len]);
    }
    nodes
}

#[inline]
fn scan_unicode_emoji_end(rest: &str, ch: char) -> usize {
    let mut end = ch.len_utf8();
    while end < rest.len() {
        let next = rest[end..].chars().next().unwrap();
        if matches!(next as u32, 0xfe0f | 0x200d | 0x1f3fb..=0x1f3ff) {
            end += next.len_utf8();
            if next as u32 == 0x200d && end < rest.len() {
                let joined = rest[end..].chars().next().unwrap();
                end += joined.len_utf8();
            }
        } else {
            break;
        }
    }
    end
}

fn try_parse_heading(rest: &str) -> Option<(u8, &str, usize)> {
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if !(1..=3).contains(&hashes) || bytes.get(hashes) != Some(&b' ') {
        return None;
    }
    let after = &rest[hashes + 1..];
    let nl = memchr::memchr(b'\n', after.as_bytes())?;
    if nl == 0 {
        return None;
    }
    Some((hashes as u8, &after[..nl], hashes + 1 + nl + 1))
}

fn try_parse_list(rest: &str) -> Option<(Vec<&str>, usize)> {
    let bytes = rest.as_bytes();
    let mut items = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let slice = &bytes[cursor..];
        let indent = slice.iter().take_while(|&&b| b == b' ').count();
        let after = &slice[indent..];
        if after.len() < 2 || !((after[0] == b'-' || after[0] == b'*') && after[1] == b' ') {
            break;
        }
        let item_start = cursor + indent + 2;
        let line_end = memchr::memchr(b'\n', &bytes[item_start..])
            .map(|off| item_start + off)
            .unwrap_or(bytes.len());
        items.push(&rest[item_start..line_end]);
        cursor = if line_end < bytes.len() {
            line_end + 1
        } else {
            bytes.len()
        };
    }
    if items.is_empty() {
        None
    } else {
        Some((items, cursor))
    }
}

fn try_parse_fenced_code(rest: &str) -> Option<(&str, &str, usize)> {
    let body = &rest[3..];
    let end = body.find("```")?;
    let raw = &body[..end];
    let (lang, code) = if let Some(nl) = memchr::memchr(b'\n', raw.as_bytes()) {
        let maybe_lang = &raw[..nl];
        if maybe_lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'+' || b == b'#')
        {
            (
                maybe_lang,
                raw[nl + 1..].trim_matches(|c| c == '\r' || c == '\n'),
            )
        } else {
            ("", raw.trim_matches(|c| c == '\r' || c == '\n'))
        }
    } else {
        ("", raw.trim_matches(|c| c == '\r' || c == '\n'))
    };
    Some((lang, code, 3 + end + 3))
}

#[inline]
fn try_parse_inline_code(rest: &str) -> Option<(&str, usize)> {
    let bytes = rest.as_bytes();
    let ticks = if bytes.len() >= 2 && bytes[1] == b'`' {
        2
    } else {
        1
    };
    let body = &rest[ticks..];
    if ticks == 1 {
        let end = memchr::memchr(b'`', body.as_bytes())?;
        if end == 0 {
            return None;
        }
        Some((&body[..end], 1 + end + 1))
    } else {
        let end = body.find("``")?;
        if end == 0 || memchr::memchr(b'`', &body.as_bytes()[..end]).is_some() {
            return None;
        }
        Some((&body[..end], 2 + end + 2))
    }
}

#[inline]
fn find_delimited<'a>(rest: &'a str, delim: &str) -> Option<(&'a str, usize)> {
    let dlen = delim.len();
    let body = &rest[dlen..];
    let bbytes = body.as_bytes();
    let first = delim.as_bytes()[0];
    let mut search_from = 0usize;
    while let Some(off) = memchr::memchr(first, &bbytes[search_from..]) {
        let abs = search_from + off;
        if abs + dlen <= bbytes.len() && &bbytes[abs..abs + dlen] == delim.as_bytes() {
            let after = abs + dlen;
            let same_next = bbytes.get(after) == Some(&first);
            if abs > 0 && !same_next {
                return Some((&body[..abs], dlen + abs + dlen));
            }
        }
        search_from = abs + 1;
    }
    None
}

#[inline]
fn find_single_asterisk(rest: &str) -> Option<(&str, usize)> {
    let body = &rest[1..];
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    while let Some(off) = memchr::memchr(b'*', &bytes[pos..]) {
        let idx = pos + off;
        let prev_ok = idx > 0 && !bytes[idx - 1].is_ascii_whitespace() && bytes[idx - 1] != b'*';
        let next_ok = bytes.get(idx + 1) != Some(&b'*');
        if prev_ok && next_ok {
            return Some((&body[..idx], idx + 2));
        }
        pos = idx + 1;
    }
    None
}

#[inline]
fn find_single_underscore(rest: &str) -> Option<(&str, usize)> {
    let body = &rest[1..];
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    while let Some(off) = memchr::memchr(b'_', &bytes[pos..]) {
        let idx = pos + off;
        let next_ok = bytes
            .get(idx + 1)
            .map(|b| !b.is_ascii_alphanumeric() && *b != b'_')
            .unwrap_or(true);
        if idx > 0 && next_ok {
            return Some((&body[..idx], idx + 2));
        }
        pos = idx + 1;
    }
    None
}

fn try_parse_masked_link(rest: &str) -> Option<(&str, &str, usize)> {
    let close_bracket = rest[1..].find("](")? + 1;
    let label = &rest[1..close_bracket];
    if label.is_empty() {
        return None;
    }
    let after_open = &rest[close_bracket + 2..];
    let close_paren = memchr::memchr(b')', after_open.as_bytes())?;
    let url = &after_open[..close_paren];
    if url.is_empty() || url.bytes().any(|c| c.is_ascii_whitespace()) {
        return None;
    }
    Some((label, url, close_bracket + 2 + close_paren + 1))
}

#[inline]
fn scan_auto_link_end(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut end = 0usize;
    while end < bytes.len() {
        let b = bytes[end];
        if b <= b' ' || matches!(b, b'<' | b'>' | b'"' | b'\'') {
            break;
        }
        end += 1;
    }
    while end > 0 {
        let last = bytes[end - 1];
        if matches!(last, b'.' | b',' | b';' | b':' | b'!' | b'?' | b')') {
            end -= 1;
        } else {
            break;
        }
    }
    end
}

enum AngleToken<'a> {
    Mention(Option<Snowflake>, MentionKind),
    Timestamp(Option<i64>, Option<char>),
    Emoji(Option<Snowflake>, &'a str, bool),
}

#[inline]
fn try_parse_angle_emoji(rest: &str) -> Option<(Option<Snowflake>, &str, bool, usize)> {
    let end = memchr::memchr(b'>', rest.as_bytes())?;
    let inner = &rest[1..end];
    let (is_animated, emoji_body) = if let Some(b) = inner.strip_prefix("a:") {
        (true, b)
    } else {
        let b = inner.strip_prefix(':')?;
        (false, b)
    };
    let (name, id_str) = emoji_body.split_once(':')?;
    if id_str.contains(':') || name.is_empty() || id_str.is_empty() {
        return None;
    }
    if !id_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((
        id_str.parse::<u64>().ok().map(Snowflake),
        name,
        is_animated,
        end + 1,
    ))
}

#[inline]
fn try_parse_angle_token_borrowed(rest: &str) -> Option<(AngleToken<'_>, usize)> {
    let end = memchr::memchr(b'>', rest.as_bytes())?;
    let inner = &rest[1..end];
    let consumed = end + 1;

    if let Some(id_str) = inner.strip_prefix("@&") {
        if !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit()) {
            return Some((
                AngleToken::Mention(id_str.parse::<u64>().ok().map(Snowflake), MentionKind::Role),
                consumed,
            ));
        }
    } else if let Some(id_str) = inner
        .strip_prefix("@!")
        .or_else(|| inner.strip_prefix('@'))
    {
        if !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit()) {
            return Some((
                AngleToken::Mention(id_str.parse::<u64>().ok().map(Snowflake), MentionKind::User),
                consumed,
            ));
        }
    } else if let Some(id_str) = inner
        .strip_prefix("#!")
        .or_else(|| inner.strip_prefix('#'))
    {
        if !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit()) {
            return Some((
                AngleToken::Mention(
                    id_str.parse::<u64>().ok().map(Snowflake),
                    MentionKind::Channel,
                ),
                consumed,
            ));
        }
    } else if let Some(ts_body) = inner.strip_prefix("t:") {
        let mut parts = ts_body.split(':');
        let unix_str = parts.next()?;
        let style = parts.next().and_then(|s| s.chars().next());
        let unix = unix_str.parse::<i64>().ok();
        return Some((AngleToken::Timestamp(unix, style), consumed));
    } else if let Some(emoji_body) = inner.strip_prefix("a:").or_else(|| inner.strip_prefix(':')) {
        let is_animated = inner.starts_with("a:");
        let (name, id_str) = emoji_body.split_once(':')?;
        if !id_str.contains(':')
            && !name.is_empty()
            && !id_str.is_empty()
            && id_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Some((
                AngleToken::Emoji(id_str.parse::<u64>().ok().map(Snowflake), name, is_animated),
                consumed,
            ));
        }
    }

    None
}

fn try_parse_angle_token(rest: &str) -> Option<(MarkdownNode, usize)> {
    let (tok, consumed) = try_parse_angle_token_borrowed(rest)?;
    let node = match tok {
        AngleToken::Mention(target_id, kind) => MarkdownNode::Mention { target_id, kind },
        AngleToken::Timestamp(unix, style) => MarkdownNode::Timestamp { unix, style },
        AngleToken::Emoji(id, name, is_animated) => MarkdownNode::Emoji {
            id,
            name: name.to_string(),
            is_animated,
        },
    };
    Some((node, consumed))
}

#[inline]
fn try_parse_coded_emoji(rest: &str) -> Option<(&'static str, usize)> {
    let body = &rest[1..];
    let limit = body.len().min(33);
    let end = memchr::memchr(b':', &body.as_bytes()[..limit])?;
    if end == 0 || end > 32 {
        return None;
    }
    let code = &body[..end];
    let unicode = match code {
        "smile" => "😄",
        "grinning" => "😀",
        "joy" => "😂",
        "heart" => "❤️",
        "fire" => "🔥",
        "thumbsup" | "+1" => "👍",
        "thumbsdown" | "-1" => "👎",
        "thinking" => "🤔",
        "tada" => "🎉",
        "rocket" => "🚀",
        "check" | "white_check_mark" => "✅",
        "x" => "❌",
        "warning" => "⚠️",
        "eyes" => "👀",
        "100" => "💯",
        _ => return None,
    };
    Some((unicode, end + 2))
}

#[inline]
fn is_unicode_emoji_start(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1f300..=0x1faff | 0x2600..=0x27bf | 0x231a..=0x231b | 0x23e9..=0x23f3
    )
}

pub trait MentionResolver {
    fn resolve_user_name(&self, id: Snowflake) -> Option<&str>;
    fn resolve_channel_name(&self, id: Snowflake) -> Option<&str>;
    fn resolve_role_name(&self, id: Snowflake) -> Option<&str>;
    fn resolve_role_color(&self, id: Snowflake) -> Option<u32>;
    fn resolve_asset_url<'a>(&'a self, url: &'a str) -> Cow<'a, str>;
    fn use_utc(&self) -> bool;
}

#[derive(Clone, Copy)]
enum PlainEscMode {
    Raw,
    Json,
    Csv,
}

#[inline]
fn emit_plain_slice(bytes: &[u8], mode: PlainEscMode, out: &mut Vec<u8>) {
    match mode {
        PlainEscMode::Raw => out.extend_from_slice(bytes),
        PlainEscMode::Json => write_json_escaped_bytes(bytes, out),
        PlainEscMode::Csv => write_csv_escaped_bytes(bytes, out),
    }
}

fn write_plain_streaming<R: MentionResolver>(
    input: &str,
    resolver: &R,
    mode: PlainEscMode,
    out: &mut Vec<u8>,
) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let Some(first_off) = memchr::memchr2(b'@', b'<', bytes) else {
        emit_plain_slice(bytes, mode, out);
        return;
    };
    let mut i = first_off;
    let mut start = 0usize;
    let mut ts_scratch = Vec::new();
    let mut first_iter = true;

    while i < len {
        if first_iter {
            first_iter = false;
        } else {
            let Some(off) = memchr::memchr2(b'@', b'<', &bytes[i..]) else {
                break;
            };
            i += off;
        }
        let rest = &input[i..];
        if bytes[i] == b'@' {
            if rest.starts_with("@everyone") {
                if i > start {
                    emit_plain_slice(&bytes[start..i], mode, out);
                }
                emit_plain_slice(b"@everyone", mode, out);
                i += 9;
                start = i;
                continue;
            }
            if rest.starts_with("@here") {
                if i > start {
                    emit_plain_slice(&bytes[start..i], mode, out);
                }
                emit_plain_slice(b"@here", mode, out);
                i += 5;
                start = i;
                continue;
            }
        } else if let Some((tok, consumed)) = try_parse_angle_token_borrowed(rest) {
            if i > start {
                emit_plain_slice(&bytes[start..i], mode, out);
            }
            match tok {
                AngleToken::Mention(target_id, kind) => match kind {
                    MentionKind::Everyone => emit_plain_slice(b"@everyone", mode, out),
                    MentionKind::Here => emit_plain_slice(b"@here", mode, out),
                    MentionKind::User => {
                        out.push(b'@');
                        let name = target_id
                            .and_then(|id| resolver.resolve_user_name(id))
                            .unwrap_or("Unknown");
                        emit_plain_slice(name.as_bytes(), mode, out);
                    }
                    MentionKind::Channel => {
                        out.push(b'#');
                        let name = target_id
                            .and_then(|id| resolver.resolve_channel_name(id))
                            .unwrap_or("deleted-channel");
                        emit_plain_slice(name.as_bytes(), mode, out);
                    }
                    MentionKind::Role => {
                        out.push(b'@');
                        let name = target_id
                            .and_then(|id| resolver.resolve_role_name(id))
                            .unwrap_or("deleted-role");
                        emit_plain_slice(name.as_bytes(), mode, out);
                    }
                },
                AngleToken::Emoji(_, name, _) => {
                    out.push(b':');
                    emit_plain_slice(name.as_bytes(), mode, out);
                    out.push(b':');
                }
                AngleToken::Timestamp(unix, style) => {
                    ts_scratch.clear();
                    write_discord_timestamp_into(unix, style, resolver.use_utc(), &mut ts_scratch);
                    emit_plain_slice(&ts_scratch, mode, out);
                }
            }
            i += consumed;
            start = i;
            continue;
        }
        i += 1;
    }

    if start < len {
        emit_plain_slice(&bytes[start..len], mode, out);
    }
}

pub fn write_plain_text_into<R: MentionResolver>(input: &str, resolver: &R, out: &mut Vec<u8>) {
    write_plain_streaming(input, resolver, PlainEscMode::Raw, out);
}

pub fn write_plain_text_json_into<R: MentionResolver>(
    input: &str,
    resolver: &R,
    out: &mut Vec<u8>,
) {
    write_plain_streaming(input, resolver, PlainEscMode::Json, out);
}

pub fn write_plain_text_csv_into<R: MentionResolver>(
    input: &str,
    resolver: &R,
    out: &mut Vec<u8>,
) {
    write_plain_streaming(input, resolver, PlainEscMode::Csv, out);
}

pub fn render_plain_text<R: MentionResolver>(input: &str, resolver: &R) -> String {
    let mut out = Vec::with_capacity(input.len());
    write_plain_text_into(input, resolver, &mut out);
    unsafe { String::from_utf8_unchecked(out) }
}

pub fn write_html_into<R: MentionResolver>(input: &str, resolver: &R, out: &mut Vec<u8>) {
    let mut scratch = Vec::new();
    write_html_into_with_scratch(input, resolver, &mut scratch, out);
}

pub fn write_html_into_with_scratch<R: MentionResolver>(
    input: &str,
    resolver: &R,
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let is_jumbo = is_jumbo_emoji_only(input);
    render_html_direct(input, 0, resolver, is_jumbo, scratch, out);
}

pub fn render_html<R: MentionResolver>(input: &str, resolver: &R) -> String {
    let mut out = Vec::with_capacity(input.len() + 64);
    write_html_into(input, resolver, &mut out);
    unsafe { String::from_utf8_unchecked(out) }
}

fn is_jumbo_emoji_only(input: &str) -> bool {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut emoji_count = 0usize;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'<' {
            if let Some((_, _, _, consumed)) = try_parse_angle_emoji(&input[i..]) {
                emoji_count += 1;
                i += consumed;
                continue;
            }
            return false;
        }
        if b == b':' {
            if let Some((_, consumed)) = try_parse_coded_emoji(&input[i..]) {
                emoji_count += 1;
                i += consumed;
                continue;
            }
            return false;
        }
        if b >= 128 {
            let rest = &input[i..];
            let ch = rest.chars().next().unwrap();
            if is_unicode_emoji_start(ch) {
                emoji_count += 1;
                i += scan_unicode_emoji_end(rest, ch);
                continue;
            }
        }
        return false;
    }
    emoji_count > 0
}

#[inline]
fn emit_html_emoji<R: MentionResolver>(
    id: Option<Snowflake>,
    name: &str,
    is_animated: bool,
    resolver: &R,
    is_jumbo: bool,
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    scratch.clear();
    match id {
        Some(eid) => image_cdn::write_custom_emoji_url_into(eid, is_animated, scratch),
        None => image_cdn::write_standard_emoji_url_into(name, scratch),
    }
    let raw_url = unsafe { std::str::from_utf8_unchecked(scratch.as_slice()) };
    let resolved = resolver.resolve_asset_url(raw_url);
    out.extend_from_slice(b"<img loading=\"lazy\" class=\"chatlog__emoji");
    if is_jumbo {
        out.extend_from_slice(b" chatlog__emoji--large");
    }
    out.extend_from_slice(b"\" alt=\"");
    write_html_escaped_into(name.as_bytes(), out);
    out.extend_from_slice(b"\" title=\"");
    write_html_escaped_into(name.as_bytes(), out);
    out.extend_from_slice(b"\" src=\"");
    write_html_escaped_into(resolved.as_bytes(), out);
    out.extend_from_slice(b"\">");
}

fn render_html_direct<R: MentionResolver>(
    input: &str,
    depth: usize,
    resolver: &R,
    is_jumbo: bool,
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    if input.is_empty() {
        return;
    }
    if depth >= MAX_DEPTH {
        write_html_escaped_into(input.as_bytes(), out);
        return;
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut text_start = 0usize;
    let mut check_line_start = true;

    while i < len {
        if check_line_start {
            check_line_start = false;
            let b0 = bytes[i];
            if matches!(b0, b'>' | b'#' | b'-' | b'*' | b' ') {
                let rest = &input[i..];
                if b0 == b'>' {
                    if let Some(after) = rest.strip_prefix(">>> ") {
                        if i > text_start {
                            write_html_escaped_into(&bytes[text_start..i], out);
                        }
                        out.extend_from_slice(b"<div class=\"chatlog__markdown-quote\"><div class=\"chatlog__markdown-quote-border\"></div><div class=\"chatlog__markdown-quote-content\">");
                        render_html_direct(after, depth + 1, resolver, false, scratch, out);
                        out.extend_from_slice(b"</div></div>");
                        text_start = len;
                        break;
                    }
                    if rest.starts_with("> ") {
                        if i > text_start {
                            write_html_escaped_into(&bytes[text_start..i], out);
                        }
                        let mut quote_buf = String::new();
                        let mut cursor = i;
                        while cursor < len && input[cursor..].starts_with("> ") {
                            let line_start = cursor + 2;
                            let line_end = memchr::memchr(b'\n', &bytes[line_start..])
                                .map(|off| line_start + off + 1)
                                .unwrap_or(len);
                            quote_buf.push_str(&input[line_start..line_end]);
                            cursor = line_end;
                        }
                        out.extend_from_slice(b"<div class=\"chatlog__markdown-quote\"><div class=\"chatlog__markdown-quote-border\"></div><div class=\"chatlog__markdown-quote-content\">");
                        render_html_direct(&quote_buf, depth + 1, resolver, false, scratch, out);
                        out.extend_from_slice(b"</div></div>");
                        i = cursor;
                        text_start = i;
                        check_line_start = true;
                        continue;
                    }
                } else if b0 == b'#' {
                    if let Some((level, content, consumed)) = try_parse_heading(rest) {
                        if i > text_start {
                            write_html_escaped_into(&bytes[text_start..i], out);
                        }
                        let lvl = b'0' + level;
                        out.extend_from_slice(&[b'<', b'h', lvl, b'>']);
                        render_html_direct(content, depth + 1, resolver, false, scratch, out);
                        out.extend_from_slice(&[b'<', b'/', b'h', lvl, b'>']);
                        i += consumed;
                        text_start = i;
                        check_line_start = true;
                        continue;
                    }
                } else if let Some((items, consumed)) = try_parse_list(rest) {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<ul>");
                    for item in items {
                        out.extend_from_slice(b"<li>");
                        render_html_direct(item, depth + 1, resolver, false, scratch, out);
                        out.extend_from_slice(b"</li>");
                    }
                    out.extend_from_slice(b"</ul>");
                    i += consumed;
                    text_start = i;
                    check_line_start = true;
                    continue;
                }
            }
        }

        let b = bytes[i];
        let tag = FULL_SPECIAL_LUT[b as usize];
        if tag == 0 {
            i += 1;
            continue;
        }
        if tag == 2 {
            i += 1;
            check_line_start = true;
            continue;
        }

        let rest = &input[i..];

        match b {
            b'\\' => {
                if i + 1 < len
                    && matches!(
                        bytes[i + 1],
                        b'*' | b'_' | b'~' | b'|' | b'`' | b'>' | b'#' | b'[' | b']' | b'(' | b')' | b'\\' | b'<' | b':'
                    )
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    write_html_escaped_into(&bytes[i + 1..i + 2], out);
                    i += 2;
                    text_start = i;
                    continue;
                }
            }
            b'`' => {
                if rest.starts_with("```")
                    && let Some((lang, code, consumed)) = try_parse_fenced_code(rest)
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(
                        b"<code class=\"chatlog__markdown-pre chatlog__markdown-pre--multiline\"",
                    );
                    if !lang.is_empty() {
                        out.extend_from_slice(b" data-lang=\"");
                        write_html_escaped_into(lang.as_bytes(), out);
                        out.push(b'"');
                    }
                    out.push(b'>');
                    write_html_escaped_into(code.as_bytes(), out);
                    out.extend_from_slice(b"</code>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if let Some((code, consumed)) = try_parse_inline_code(rest) {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(
                        b"<code class=\"chatlog__markdown-pre chatlog__markdown-pre--inline\">",
                    );
                    write_html_escaped_into(code.as_bytes(), out);
                    out.extend_from_slice(b"</code>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'*' => {
                if rest.starts_with("***")
                    && let Some((inner, consumed)) = find_delimited(rest, "***")
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<em><strong>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</strong></em>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("**")
                    && let Some((inner, consumed)) = find_delimited(rest, "**")
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<strong>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</strong>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if i + 1 < len
                    && !bytes[i + 1].is_ascii_whitespace()
                    && let Some((inner, consumed)) = find_single_asterisk(rest)
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<em>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</em>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'_' => {
                if rest.starts_with("___")
                    && let Some((inner, consumed)) = find_delimited(rest, "___")
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<em><u>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</u></em>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("__")
                    && let Some((inner, consumed)) = find_delimited(rest, "__")
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<u>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</u>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
                if let Some((inner, consumed)) = find_single_underscore(rest) {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<em>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</em>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'~' => {
                if i + 1 < len
                    && bytes[i + 1] == b'~'
                    && let Some((inner, consumed)) = find_delimited(rest, "~~")
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<s>");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</s>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'|' => {
                if i + 1 < len
                    && bytes[i + 1] == b'|'
                    && let Some((inner, consumed)) = find_delimited(rest, "||")
                {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<span class=\"chatlog__markdown-spoiler chatlog__markdown-spoiler--hidden\" onclick=\"showSpoiler(event, this)\">");
                    render_html_direct(inner, depth + 1, resolver, false, scratch, out);
                    out.extend_from_slice(b"</span>");
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'[' => {
                if let Some((label, url, consumed)) = try_parse_masked_link(rest) {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    if is_http_url(url) {
                        out.extend_from_slice(b"<a href=\"");
                        write_html_escaped_into(url.as_bytes(), out);
                        out.extend_from_slice(b"\" rel=\"noopener noreferrer\" target=\"_blank\">");
                        render_html_direct(label, depth + 1, resolver, false, scratch, out);
                        out.extend_from_slice(b"</a>");
                    } else {
                        render_html_direct(label, depth + 1, resolver, false, scratch, out);
                    }
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'h' => {
                if i + 7 < len
                    && bytes[i + 1] == b't'
                    && (rest.starts_with("https://") || rest.starts_with("http://"))
                {
                    let end = scan_auto_link_end(rest);
                    if end > 7 {
                        if i > text_start {
                            write_html_escaped_into(&bytes[text_start..i], out);
                        }
                        let url = &rest[..end];
                        if is_http_url(url) {
                            out.extend_from_slice(b"<a href=\"");
                            write_html_escaped_into(url.as_bytes(), out);
                            out.extend_from_slice(
                                b"\" rel=\"noopener noreferrer\" target=\"_blank\">",
                            );
                            write_html_escaped_into(url.as_bytes(), out);
                            out.extend_from_slice(b"</a>");
                        } else {
                            write_html_escaped_into(url.as_bytes(), out);
                        }
                        i += end;
                        text_start = i;
                        continue;
                    }
                }
            }
            b':' => {
                if let Some((unicode, consumed)) = try_parse_coded_emoji(rest) {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    emit_html_emoji(None, unicode, false, resolver, is_jumbo, scratch, out);
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            b'@' => {
                if rest.starts_with("@everyone") {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(
                        b"<span class=\"chatlog__markdown-mention\">@everyone</span>",
                    );
                    i += 9;
                    text_start = i;
                    continue;
                }
                if rest.starts_with("@here") {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    out.extend_from_slice(b"<span class=\"chatlog__markdown-mention\">@here</span>");
                    i += 5;
                    text_start = i;
                    continue;
                }
            }
            b'<' => {
                if (rest.starts_with("<https://") || rest.starts_with("<http://"))
                    && let Some(end) = memchr::memchr(b'>', rest.as_bytes())
                {
                    let url = &rest[1..end];
                    if !url.bytes().any(|c| c.is_ascii_whitespace()) {
                        if i > text_start {
                            write_html_escaped_into(&bytes[text_start..i], out);
                        }
                        if is_http_url(url) {
                            out.extend_from_slice(b"<a href=\"");
                            write_html_escaped_into(url.as_bytes(), out);
                            out.extend_from_slice(
                                b"\" rel=\"noopener noreferrer\" target=\"_blank\">",
                            );
                            write_html_escaped_into(url.as_bytes(), out);
                            out.extend_from_slice(b"</a>");
                        } else {
                            write_html_escaped_into(url.as_bytes(), out);
                        }
                        i += end + 1;
                        text_start = i;
                        continue;
                    }
                }
                if let Some((tok, consumed)) = try_parse_angle_token_borrowed(rest) {
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    match tok {
                        AngleToken::Mention(target_id, kind) => match kind {
                            MentionKind::Everyone => out.extend_from_slice(
                                b"<span class=\"chatlog__markdown-mention\">@everyone</span>",
                            ),
                            MentionKind::Here => out.extend_from_slice(
                                b"<span class=\"chatlog__markdown-mention\">@here</span>",
                            ),
                            MentionKind::User => {
                                let name = target_id
                                    .and_then(|id| resolver.resolve_user_name(id))
                                    .unwrap_or("Unknown");
                                out.extend_from_slice(
                                    b"<span class=\"chatlog__markdown-mention\">@",
                                );
                                write_html_escaped_into(name.as_bytes(), out);
                                out.extend_from_slice(b"</span>");
                            }
                            MentionKind::Channel => {
                                let name = target_id
                                    .and_then(|id| resolver.resolve_channel_name(id))
                                    .unwrap_or("deleted-channel");
                                out.extend_from_slice(
                                    b"<span class=\"chatlog__markdown-mention\">#",
                                );
                                write_html_escaped_into(name.as_bytes(), out);
                                out.extend_from_slice(b"</span>");
                            }
                            MentionKind::Role => {
                                let name = target_id
                                    .and_then(|id| resolver.resolve_role_name(id))
                                    .unwrap_or("deleted-role");
                                let color =
                                    target_id.and_then(|id| resolver.resolve_role_color(id));
                                if let Some(c) = color {
                                    out.extend_from_slice(
                                        b"<span class=\"chatlog__markdown-mention\" style=\"color:",
                                    );
                                    crate::fast_writer::write_hex_color_into(c, out);
                                    out.extend_from_slice(b"\">@");
                                } else {
                                    out.extend_from_slice(
                                        b"<span class=\"chatlog__markdown-mention\">@",
                                    );
                                }
                                write_html_escaped_into(name.as_bytes(), out);
                                out.extend_from_slice(b"</span>");
                            }
                        },
                        AngleToken::Emoji(id, name, is_animated) => {
                            emit_html_emoji(
                                id,
                                name,
                                is_animated,
                                resolver,
                                is_jumbo,
                                scratch,
                                out,
                            );
                        }
                        AngleToken::Timestamp(unix, style) => {
                            out.extend_from_slice(
                                b"<span class=\"chatlog__markdown-timestamp\">",
                            );
                            write_discord_timestamp_into(unix, style, resolver.use_utc(), out);
                            out.extend_from_slice(b"</span>");
                        }
                    }
                    i += consumed;
                    text_start = i;
                    continue;
                }
            }
            0xc2 if rest.starts_with("¯\\_(ツ)_/¯") => {
                if i > text_start {
                    write_html_escaped_into(&bytes[text_start..i], out);
                }
                out.extend_from_slice("¯\\_(ツ)_/¯".as_bytes());
                i += "¯\\_(ツ)_/¯".len();
                text_start = i;
                continue;
            }
            _ if b >= 128 => {
                let ch = rest.chars().next().unwrap();
                if is_unicode_emoji_start(ch) {
                    let end = scan_unicode_emoji_end(rest, ch);
                    if i > text_start {
                        write_html_escaped_into(&bytes[text_start..i], out);
                    }
                    emit_html_emoji(
                        None,
                        &rest[..end],
                        false,
                        resolver,
                        is_jumbo,
                        scratch,
                        out,
                    );
                    i += end;
                    text_start = i;
                    continue;
                }
                i += ch.len_utf8();
                continue;
            }
            _ => {}
        }

        i += 1;
    }

    if text_start < len {
        write_html_escaped_into(&bytes[text_start..len], out);
    }
}

pub fn html_escape(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    write_html_escaped_into(input.as_bytes(), &mut out);
    unsafe { String::from_utf8_unchecked(out) }
}
