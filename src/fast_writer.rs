use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use crate::error::Result;
use crate::linux::cached_local_utc_offset_secs;
use crate::time::{Timestamp, civil_from_days};

const FLUSH_THRESHOLD: usize = 256 * 1024;

const JSON_ESCAPE_LUT: [u8; 256] = {
    let mut lut = [0u8; 256];
    let mut i = 0usize;
    while i < 32 {
        lut[i] = 1;
        i += 1;
    }
    lut[b'"' as usize] = b'"';
    lut[b'\\' as usize] = b'\\';
    lut[b'\n' as usize] = b'n';
    lut[b'\r' as usize] = b'r';
    lut[b'\t' as usize] = b't';
    lut[0x08] = b'b';
    lut[0x0c] = b'f';
    lut
};

const HTML_ESCAPE_LUT: [u8; 256] = {
    let mut lut = [0u8; 256];
    lut[b'&' as usize] = 1;
    lut[b'<' as usize] = 2;
    lut[b'>' as usize] = 3;
    lut[b'"' as usize] = 4;
    lut[b'\'' as usize] = 5;
    lut
};

const TWO_DIGITS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

pub struct FastWriter {
    file: File,
    buf: Vec<u8>,
    written_flushed: u64,
    cached_day: i64,
    cached_ymd: [u8; 10],
}

impl FastWriter {
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let file = File::create(path)?;
        Ok(Self {
            file,
            buf: Vec::with_capacity(FLUSH_THRESHOLD + 32 * 1024),
            written_flushed: 0,
            cached_day: i64::MIN,
            cached_ymd: *b"1970-01-01",
        })
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    #[inline]
    pub fn bytes_written(&self) -> u64 {
        self.written_flushed + self.buf.len() as u64
    }

    #[inline]
    pub fn buf_mut(&mut self) -> &mut Vec<u8> {
        &mut self.buf
    }

    #[inline]
    pub fn maybe_flush(&mut self) -> Result<()> {
        if self.buf.len() >= FLUSH_THRESHOLD {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.file.write_all(&self.buf)?;
            self.written_flushed += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }

    #[inline]
    pub fn push_byte(&mut self, b: u8) {
        self.buf.push(b);
    }

    #[inline]
    pub fn push_bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) {
        self.buf.extend_from_slice(s.as_bytes());
    }

    #[inline]
    pub fn push_line(&mut self, s: &str) {
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(b'\n');
    }

    #[inline]
    pub fn push_u64(&mut self, n: u64) {
        write_u64_into(n, &mut self.buf);
    }

    #[inline]
    pub fn push_i64(&mut self, n: i64) {
        write_i64_into(n, &mut self.buf);
    }

    #[inline]
    pub fn push_hex_color(&mut self, color: u32) {
        write_hex_color_into(color, &mut self.buf);
    }

    #[inline]
    fn ensure_ymd(&mut self, days: i64) {
        if self.cached_day != days {
            let (y, m, d) = civil_from_days(days);
            let yv = y.clamp(0, 9999) as usize;
            let hi = (yv / 100) * 2;
            let lo = (yv % 100) * 2;
            let mi = (m as usize) * 2;
            let di = (d as usize) * 2;
            self.cached_ymd[0] = TWO_DIGITS[hi];
            self.cached_ymd[1] = TWO_DIGITS[hi + 1];
            self.cached_ymd[2] = TWO_DIGITS[lo];
            self.cached_ymd[3] = TWO_DIGITS[lo + 1];
            self.cached_ymd[4] = b'-';
            self.cached_ymd[5] = TWO_DIGITS[mi];
            self.cached_ymd[6] = TWO_DIGITS[mi + 1];
            self.cached_ymd[7] = b'-';
            self.cached_ymd[8] = TWO_DIGITS[di];
            self.cached_ymd[9] = TWO_DIGITS[di + 1];
            self.cached_day = days;
        }
    }

    #[inline]
    pub fn push_rfc3339(&mut self, ts: Timestamp, use_utc: bool) {
        let offset = if use_utc {
            0
        } else {
            cached_local_utc_offset_secs()
        };
        let adj_ms = ts.timestamp_millis().saturating_add(offset as i64 * 1000);
        let secs = adj_ms.div_euclid(1000);
        let ms = adj_ms.rem_euclid(1000) as u32;
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as usize;
        self.ensure_ymd(days);

        let hh = (sod / 3600) * 2;
        let mm = ((sod % 3600) / 60) * 2;
        let ss = (sod % 60) * 2;

        let mut tmp = [0u8; 32];
        tmp[..10].copy_from_slice(&self.cached_ymd);
        tmp[10] = b'T';
        tmp[11] = TWO_DIGITS[hh];
        tmp[12] = TWO_DIGITS[hh + 1];
        tmp[13] = b':';
        tmp[14] = TWO_DIGITS[mm];
        tmp[15] = TWO_DIGITS[mm + 1];
        tmp[16] = b':';
        tmp[17] = TWO_DIGITS[ss];
        tmp[18] = TWO_DIGITS[ss + 1];
        let mut len = 19usize;
        if ms > 0 {
            tmp[19] = b'.';
            tmp[20] = b'0' + (ms / 100) as u8;
            tmp[21] = b'0' + ((ms / 10) % 10) as u8;
            tmp[22] = b'0' + (ms % 10) as u8;
            len = 23;
        }
        if offset == 0 {
            tmp[len] = b'Z';
            len += 1;
        } else {
            let sign = if offset >= 0 { b'+' } else { b'-' };
            let abs = offset.unsigned_abs() as usize;
            let oh = (abs / 3600) * 2;
            let om = ((abs % 3600) / 60) * 2;
            tmp[len] = sign;
            tmp[len + 1] = TWO_DIGITS[oh];
            tmp[len + 2] = TWO_DIGITS[oh + 1];
            tmp[len + 3] = b':';
            tmp[len + 4] = TWO_DIGITS[om];
            tmp[len + 5] = TWO_DIGITS[om + 1];
            len += 6;
        }
        self.buf.extend_from_slice(&tmp[..len]);
    }

    #[inline]
    pub fn push_short_date(&mut self, ts: Timestamp, use_utc: bool) {
        let offset = if use_utc {
            0
        } else {
            cached_local_utc_offset_secs()
        };
        let secs = ts.timestamp_secs().saturating_add(offset as i64);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as usize;
        self.ensure_ymd(days);

        let hh = (sod / 3600) * 2;
        let mm = ((sod % 3600) / 60) * 2;
        let mut tmp = [0u8; 16];
        tmp[..10].copy_from_slice(&self.cached_ymd);
        tmp[10] = b' ';
        tmp[11] = TWO_DIGITS[hh];
        tmp[12] = TWO_DIGITS[hh + 1];
        tmp[13] = b':';
        tmp[14] = TWO_DIGITS[mm];
        tmp[15] = TWO_DIGITS[mm + 1];
        self.buf.extend_from_slice(&tmp);
    }

    #[inline]
    pub fn push_json_str(&mut self, s: &str) {
        write_json_str_into(s, &mut self.buf);
    }

    #[inline]
    pub fn push_html_escaped(&mut self, s: &str) {
        write_html_escaped_into(s.as_bytes(), &mut self.buf);
    }

    #[inline]
    pub fn push_csv_quoted(&mut self, s: &str) {
        write_csv_quoted_into(s.as_bytes(), &mut self.buf);
    }
}

#[inline]
pub fn write_u64_into(mut n: u64, out: &mut Vec<u8>) {
    if n < 10 {
        out.push(b'0' + n as u8);
        return;
    }
    let mut tmp = [0u8; 20];
    let mut idx = 20usize;
    while n >= 100 {
        let rem = ((n % 100) as usize) * 2;
        n /= 100;
        idx -= 2;
        tmp[idx] = TWO_DIGITS[rem];
        tmp[idx + 1] = TWO_DIGITS[rem + 1];
    }
    if n >= 10 {
        let rem = (n as usize) * 2;
        idx -= 2;
        tmp[idx] = TWO_DIGITS[rem];
        tmp[idx + 1] = TWO_DIGITS[rem + 1];
    } else {
        idx -= 1;
        tmp[idx] = b'0' + n as u8;
    }
    out.extend_from_slice(&tmp[idx..]);
}

#[inline]
pub fn write_i64_into(n: i64, out: &mut Vec<u8>) {
    if n < 0 {
        out.push(b'-');
        write_u64_into(n.unsigned_abs(), out);
    } else {
        write_u64_into(n as u64, out);
    }
}

#[inline]
pub fn write_hex_color_into(color: u32, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let buf = [
        b'#',
        HEX[((color >> 20) & 0xf) as usize],
        HEX[((color >> 16) & 0xf) as usize],
        HEX[((color >> 12) & 0xf) as usize],
        HEX[((color >> 8) & 0xf) as usize],
        HEX[((color >> 4) & 0xf) as usize],
        HEX[(color & 0xf) as usize],
    ];
    out.extend_from_slice(&buf);
}

#[inline]
pub fn write_json_str_into(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    write_json_escaped_bytes(s.as_bytes(), out);
    out.push(b'"');
}

#[inline]
fn is_json_clean(b: u8) -> bool {
    b >= 0x20 && b != b'"' && b != b'\\'
}

#[inline]
fn is_html_clean(b: u8) -> bool {
    b != b'&' && b != b'<' && b != b'>' && b != b'"' && b != b'\''
}

#[inline]
pub fn write_json_escaped_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut start = 0usize;
    let mut i = 0usize;
    let len = bytes.len();
    while i < len {
        while i + 32 <= len {
            let chunk = &bytes[i..i + 32];
            if chunk.iter().all(|&b| is_json_clean(b)) {
                i += 32;
            } else {
                break;
            }
        }
        while i < len && is_json_clean(bytes[i]) {
            i += 1;
        }
        if i >= len {
            break;
        }
        if i > start {
            out.extend_from_slice(&bytes[start..i]);
        }
        let b = bytes[i];
        let esc = JSON_ESCAPE_LUT[b as usize];
        if esc == 1 {
            out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0xf) as usize],
            ]);
        } else {
            out.push(b'\\');
            out.push(esc);
        }
        i += 1;
        start = i;
    }
    if start < len {
        out.extend_from_slice(&bytes[start..]);
    }
}

#[inline]
pub fn write_html_escaped_into(bytes: &[u8], out: &mut Vec<u8>) {
    let mut start = 0usize;
    let mut i = 0usize;
    let len = bytes.len();
    while i < len {
        while i + 32 <= len {
            let chunk = &bytes[i..i + 32];
            if chunk.iter().all(|&b| is_html_clean(b)) {
                i += 32;
            } else {
                break;
            }
        }
        while i < len && is_html_clean(bytes[i]) {
            i += 1;
        }
        if i >= len {
            break;
        }
        if i > start {
            out.extend_from_slice(&bytes[start..i]);
        }
        match HTML_ESCAPE_LUT[bytes[i] as usize] {
            1 => out.extend_from_slice(b"&amp;"),
            2 => out.extend_from_slice(b"&lt;"),
            3 => out.extend_from_slice(b"&gt;"),
            4 => out.extend_from_slice(b"&quot;"),
            _ => out.extend_from_slice(b"&#39;"),
        }
        i += 1;
        start = i;
    }
    if start < len {
        out.extend_from_slice(&bytes[start..]);
    }
}

#[inline]
pub fn write_csv_quoted_into(bytes: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    write_csv_escaped_bytes(bytes, out);
    out.push(b'"');
}

#[inline]
pub fn write_csv_escaped_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    let mut start = 0usize;
    while let Some(off) = memchr::memchr(b'"', &bytes[start..]) {
        let idx = start + off;
        if idx > start {
            out.extend_from_slice(&bytes[start..idx]);
        }
        out.extend_from_slice(b"\"\"");
        start = idx + 1;
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
}
