use std::str::FromStr;

use crate::error::{DceError, Result};
use crate::markdown;
use crate::models::Message;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HasKind {
    Link,
    Embed,
    File,
    Video,
    Image,
    Sound,
    Pin,
    Invite,
}

#[derive(Debug, Clone)]
pub struct ContainsMatcher {
    needle_lower: String,
    is_ascii: bool,
    anchor_off: usize,
    anchor_lower: u8,
    anchor_upper: u8,
    starts_word: bool,
    ends_word: bool,
}

#[inline]
fn ascii_byte_rarity(b: u8) -> u8 {
    match b {
        b' ' => 0,
        b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' | b'h' => 1,
        b'l' | b'd' | b'c' | b'u' | b'm' | b'f' | b'p' | b'g' | b'w' | b'y' | b'b' => 2,
        b'v' | b'k' | b'x' | b'j' | b'q' | b'z' => 3,
        b'0'..=b'9' => 4,
        _ => 5,
    }
}

impl ContainsMatcher {
    fn new(raw: &str) -> Self {
        let lower = raw.to_lowercase();
        let is_ascii = lower.is_ascii();
        let mut anchor_off = 0usize;
        let mut best_rarity = 0u8;
        for (idx, &b) in lower.as_bytes().iter().enumerate() {
            let r = ascii_byte_rarity(b);
            if idx == 0 || r > best_rarity {
                best_rarity = r;
                anchor_off = idx;
            }
        }
        let anchor_lower = lower.as_bytes().get(anchor_off).copied().unwrap_or(0);
        let anchor_upper = anchor_lower.to_ascii_uppercase();
        let starts_word = lower.chars().next().is_some_and(is_word_char);
        let ends_word = lower.chars().next_back().is_some_and(is_word_char);
        Self {
            needle_lower: lower,
            is_ascii,
            anchor_off,
            anchor_lower,
            anchor_upper,
            starts_word,
            ends_word,
        }
    }

    #[inline]
    pub fn is_match(&self, haystack: &str) -> bool {
        let nlen = self.needle_lower.len();
        if nlen == 0 {
            return true;
        }
        if self.is_ascii {
            let hb = haystack.as_bytes();
            let nb = self.needle_lower.as_bytes();
            if hb.len() < nlen {
                return false;
            }
            let aoff = self.anchor_off;
            let tail = nlen - aoff;
            let search_end = hb.len() - tail + 1;
            let lo = self.anchor_lower;
            let hi = self.anchor_upper;
            let mut pos = aoff;
            while pos < search_end {
                let rel = if lo != hi {
                    memchr::memchr2(lo, hi, &hb[pos..search_end])
                } else {
                    memchr::memchr(lo, &hb[pos..search_end])
                };
                let Some(off) = rel else {
                    return false;
                };
                let hit = pos + off;
                let i = hit - aoff;
                if hb[i..i + nlen].eq_ignore_ascii_case(nb) {
                    let left_ok = i == 0 || !self.starts_word || !is_word_before(haystack, i);
                    let right_ok = i + nlen == hb.len()
                        || !self.ends_word
                        || !is_word_after(haystack, i + nlen);
                    if left_ok && right_ok {
                        return true;
                    }
                }
                pos = hit + 1;
            }
            false
        } else {
            let hay_lower = haystack.to_lowercase();
            let mut off = 0usize;
            while let Some(pos) = hay_lower[off..].find(&self.needle_lower) {
                let start = off + pos;
                let end = start + nlen;
                let left_ok =
                    start == 0 || !self.starts_word || !is_word_before(&hay_lower, start);
                let right_ok =
                    end == hay_lower.len() || !self.ends_word || !is_word_after(&hay_lower, end);
                if left_ok && right_ok {
                    return true;
                }
                off = start + 1;
                while off < hay_lower.len() && !hay_lower.is_char_boundary(off) {
                    off += 1;
                }
            }
            false
        }
    }
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[inline]
fn is_word_before(s: &str, idx: usize) -> bool {
    let b = s.as_bytes()[idx - 1];
    if b < 128 {
        is_word_byte(b)
    } else {
        s[..idx].chars().next_back().is_some_and(is_word_char)
    }
}

#[inline]
fn is_word_after(s: &str, idx: usize) -> bool {
    let b = s.as_bytes()[idx];
    if b < 128 {
        is_word_byte(b)
    } else {
        s[idx..].chars().next().is_some_and(is_word_char)
    }
}

#[derive(Debug, Clone, Default)]
pub enum MessageFilter {
    #[default]
    Null,
    Contains(ContainsMatcher),
    From { target: String, id: Option<u64> },
    Mentions { target: String, id: Option<u64> },
    Reaction { target: String, id: Option<u64> },
    Has(HasKind),
    Not(Box<MessageFilter>),
    And(Box<MessageFilter>, Box<MessageFilter>),
    Or(Box<MessageFilter>, Box<MessageFilter>),
}

impl MessageFilter {
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(Self::Null);
        }
        let mut parser = Parser::new(trimmed);
        let expr = parser.parse_chain()?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(DceError::InvalidInput(format!(
                "Unexpected token in filter at position {}: '{}'",
                parser.pos,
                &parser.src[parser.pos..]
            )));
        }
        Ok(expr)
    }

    pub fn is_match(&self, msg: &Message) -> bool {
        match self {
            Self::Null => true,
            Self::Contains(matcher) => {
                matcher.is_match(&msg.content)
                    || msg.embeds.iter().any(|e| {
                        e.title.as_deref().is_some_and(|s| matcher.is_match(s))
                            || e.author
                                .as_ref()
                                .and_then(|a| a.name.as_deref())
                                .is_some_and(|s| matcher.is_match(s))
                            || e.description
                                .as_deref()
                                .is_some_and(|s| matcher.is_match(s))
                            || e.footer
                                .as_ref()
                                .is_some_and(|f| matcher.is_match(&f.text))
                            || e.fields
                                .iter()
                                .any(|f| matcher.is_match(&f.name) || matcher.is_match(&f.value))
                    })
                    || msg.poll.as_ref().is_some_and(|p| {
                        matcher.is_match(&p.question)
                            || p.answers.iter().any(|a| matcher.is_match(&a.text))
                    })
            }
            Self::From { target, id } => msg.author.matches_target(target, *id),
            Self::Mentions { target, id } => msg
                .mentioned_users
                .iter()
                .any(|u| u.matches_target(target, *id)),
            Self::Reaction { target, id } => msg.reactions.iter().any(|r| {
                r.emoji.name.eq_ignore_ascii_case(target)
                    || id.is_some_and(|tid| r.emoji.id.is_some_and(|eid| eid.0 == tid))
            }),
            Self::Has(kind) => match kind {
                HasKind::Link => markdown::has_any_http_link(&msg.content),
                HasKind::Embed => !msg.embeds.is_empty(),
                HasKind::File => !msg.attachments.is_empty(),
                HasKind::Video => msg.attachments.iter().any(|a| a.is_video()),
                HasKind::Image => msg.attachments.iter().any(|a| a.is_image()),
                HasKind::Sound => msg.attachments.iter().any(|a| a.is_audio()),
                HasKind::Pin => msg.is_pinned,
                HasKind::Invite => markdown::has_any_invite_link(&msg.content),
            },
            Self::Not(inner) => !inner.is_match(msg),
            Self::And(l, r) => l.is_match(msg) && r.is_match(msg),
            Self::Or(l, r) => l.is_match(msg) || r.is_match(msg),
        }
    }
}

impl FromStr for MessageFilter {
    type Err = DceError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_chain(&mut self) -> Result<MessageFilter> {
        self.skip_ws();
        let mut left = self.parse_operand()?;
        loop {
            let before_ws = self.pos;
            self.skip_ws();
            if self.is_eof() || self.rest().starts_with(')') {
                break;
            }
            let op = if self.rest().starts_with('|') {
                self.pos += 1;
                '|'
            } else if self.rest().starts_with('&') {
                self.pos += 1;
                '&'
            } else if self.pos > before_ws {
                ' '
            } else {
                break;
            };
            self.skip_ws();
            let right = self.parse_operand()?;
            left = match op {
                '|' => MessageFilter::Or(Box::new(left), Box::new(right)),
                _ => MessageFilter::And(Box::new(left), Box::new(right)),
            };
        }
        Ok(left)
    }

    fn parse_operand(&mut self) -> Result<MessageFilter> {
        self.skip_ws();
        if self.rest().starts_with('-') || self.rest().starts_with('~') {
            self.pos += 1;
            let inner = self.parse_grouped_or_primitive()?;
            return Ok(MessageFilter::Not(Box::new(inner)));
        }
        self.parse_grouped_or_primitive()
    }

    fn parse_grouped_or_primitive(&mut self) -> Result<MessageFilter> {
        if self.rest().starts_with('(') {
            self.pos += 1;
            let expr = self.parse_chain()?;
            self.skip_ws();
            if !self.rest().starts_with(')') {
                return Err(DceError::InvalidInput("Missing closing ')' in filter".into()));
            }
            self.pos += 1;
            return Ok(expr);
        }
        self.parse_primitive()
    }

    fn parse_primitive(&mut self) -> Result<MessageFilter> {
        let lower_prefix = self.rest();
        if let Some(len) = starts_with_ignore_ascii_case(lower_prefix, "from:") {
            self.pos += len;
            let target = self.parse_string()?;
            let id = target.parse::<u64>().ok();
            return Ok(MessageFilter::From { target, id });
        }
        if let Some(len) = starts_with_ignore_ascii_case(lower_prefix, "mentions:") {
            self.pos += len;
            let target = self.parse_string()?;
            let id = target.parse::<u64>().ok();
            return Ok(MessageFilter::Mentions { target, id });
        }
        if let Some(len) = starts_with_ignore_ascii_case(lower_prefix, "reaction:") {
            self.pos += len;
            let target = self.parse_string()?;
            let id = target.parse::<u64>().ok();
            return Ok(MessageFilter::Reaction { target, id });
        }
        if let Some(len) = starts_with_ignore_ascii_case(lower_prefix, "has:") {
            self.pos += len;
            let val = self.parse_string()?;
            let kind = match val.to_ascii_lowercase().as_str() {
                "link" => HasKind::Link,
                "embed" => HasKind::Embed,
                "file" => HasKind::File,
                "video" => HasKind::Video,
                "image" => HasKind::Image,
                "sound" => HasKind::Sound,
                "pin" => HasKind::Pin,
                "invite" => HasKind::Invite,
                _ => {
                    return Err(DceError::InvalidInput(format!(
                        "Unknown has: filter value '{val}'"
                    )));
                }
            };
            return Ok(MessageFilter::Has(kind));
        }
        let val = self.parse_string()?;
        Ok(MessageFilter::Contains(ContainsMatcher::new(&val)))
    }

    fn parse_string(&mut self) -> Result<String> {
        if self.rest().starts_with('"') || self.rest().starts_with('\'') {
            let quote = self.rest().chars().next().unwrap();
            self.pos += 1;
            let mut out = String::new();
            while !self.is_eof() {
                let ch = self.rest().chars().next().unwrap();
                self.pos += ch.len_utf8();
                if ch == '\\' && !self.is_eof() {
                    let esc = self.rest().chars().next().unwrap();
                    self.pos += esc.len_utf8();
                    out.push(esc);
                } else if ch == quote {
                    return Ok(out);
                } else {
                    out.push(ch);
                }
            }
            return Err(DceError::InvalidInput(
                "Unterminated quoted string in filter".into(),
            ));
        }

        let mut out = String::new();
        while !self.is_eof() {
            let ch = self.rest().chars().next().unwrap();
            if ch == '\\' && self.pos + 1 < self.src.len() {
                self.pos += 1;
                let esc = self.rest().chars().next().unwrap();
                self.pos += esc.len_utf8();
                out.push(esc);
                continue;
            }
            if matches!(
                ch,
                ' ' | '\t' | '\n' | '\r' | '(' | ')' | '"' | '\'' | '-' | '~' | '|' | '&'
            ) {
                break;
            }
            self.pos += ch.len_utf8();
            out.push(ch);
        }
        if out.is_empty() {
            return Err(DceError::InvalidInput(format!(
                "Expected text string in filter at position {}",
                self.pos
            )));
        }
        Ok(out)
    }
}

fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    let nlen = needle.len();
    if haystack.len() >= nlen
        && haystack.is_char_boundary(nlen)
        && haystack[..nlen].eq_ignore_ascii_case(needle)
    {
        Some(nlen)
    } else {
        None
    }
}
