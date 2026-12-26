use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::linux::cached_local_utc_offset_secs;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(pub i64);

impl Timestamp {
    #[inline]
    pub fn from_millis(ms: i64) -> Self {
        Self(ms)
    }

    #[inline]
    pub fn from_secs(secs: i64) -> Self {
        Self(secs.saturating_mul(1000))
    }

    #[inline]
    pub fn timestamp_millis(self) -> i64 {
        self.0
    }

    #[inline]
    pub fn timestamp_secs(self) -> i64 {
        self.0.div_euclid(1000)
    }

    #[inline]
    pub fn add_secs(self, secs: i64) -> Self {
        Self(self.0.saturating_add(secs.saturating_mul(1000)))
    }

    #[inline]
    pub fn now() -> Self {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self(ms)
    }

    pub fn parse_rfc3339(input: &str) -> Option<Self> {
        let b = input.trim().as_bytes();
        if b.len() < 10 {
            return None;
        }
        let year = parse_4(b, 0)?;
        if b[4] != b'-' {
            return None;
        }
        let month = parse_2(b, 5)?;
        if b[7] != b'-' {
            return None;
        }
        let day = parse_2(b, 8)?;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let days = days_from_civil(year, month, day);
        if b.len() == 10 {
            return Some(Self(days.saturating_mul(86_400_000)));
        }
        if b[10] != b'T' && b[10] != b't' && b[10] != b' ' {
            return None;
        }
        if b.len() < 16 {
            return None;
        }
        let hour = parse_2(b, 11)?;
        if b[13] != b':' {
            return None;
        }
        let min = parse_2(b, 14)?;
        let mut pos = 16usize;
        let sec = if pos + 3 <= b.len() && b[pos] == b':' {
            let s = parse_2(b, pos + 1)?;
            pos += 3;
            s
        } else {
            0
        };
        if hour > 23 || min > 59 || sec > 60 {
            return None;
        }
        let mut millis = 0i64;
        if pos < b.len() && b[pos] == b'.' {
            pos += 1;
            let mut scale = 100i64;
            while pos < b.len() && b[pos].is_ascii_digit() {
                if scale > 0 {
                    millis += (b[pos] - b'0') as i64 * scale;
                    scale /= 10;
                }
                pos += 1;
            }
        }
        let mut tz_offset_secs = 0i64;
        if pos < b.len() {
            match b[pos] {
                b'Z' | b'z' => {
                    pos += 1;
                }
                b'+' | b'-' => {
                    let sign = if b[pos] == b'+' { 1i64 } else { -1i64 };
                    pos += 1;
                    if pos + 5 > b.len() || b[pos + 2] != b':' {
                        return None;
                    }
                    let oh = parse_2(b, pos)? as i64;
                    let om = parse_2(b, pos + 3)? as i64;
                    pos += 5;
                    tz_offset_secs = sign * (oh * 3600 + om * 60);
                }
                _ => return None,
            }
        }
        if pos != b.len() {
            return None;
        }
        let total_secs = days
            .saturating_mul(86_400)
            .saturating_add(hour as i64 * 3600)
            .saturating_add(min as i64 * 60)
            .saturating_add(sec as i64)
            .saturating_sub(tz_offset_secs);
        Some(Self(total_secs.saturating_mul(1000).saturating_add(millis)))
    }

    pub fn write_rfc3339_into(self, use_utc: bool, out: &mut Vec<u8>) {
        let offset = if use_utc {
            0
        } else {
            cached_local_utc_offset_secs()
        };
        let adj_ms = self.0.saturating_add(offset as i64 * 1000);
        let secs = adj_ms.div_euclid(1000);
        let ms = adj_ms.rem_euclid(1000) as u32;
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        let (y, m, d) = civil_from_days(days);
        let hh = sod / 3600;
        let mm = (sod % 3600) / 60;
        let ss = sod % 60;

        let mut buf = [0u8; 32];
        write_4(&mut buf, 0, y);
        buf[4] = b'-';
        write_2(&mut buf, 5, m);
        buf[7] = b'-';
        write_2(&mut buf, 8, d);
        buf[10] = b'T';
        write_2(&mut buf, 11, hh);
        buf[13] = b':';
        write_2(&mut buf, 14, mm);
        buf[16] = b':';
        write_2(&mut buf, 17, ss);
        let mut len = 19usize;
        if ms > 0 {
            buf[19] = b'.';
            buf[20] = b'0' + (ms / 100) as u8;
            buf[21] = b'0' + ((ms / 10) % 10) as u8;
            buf[22] = b'0' + (ms % 10) as u8;
            len = 23;
        }
        if offset == 0 {
            buf[len] = b'Z';
            len += 1;
        } else {
            let sign = if offset >= 0 { b'+' } else { b'-' };
            let abs = offset.unsigned_abs();
            let oh = abs / 3600;
            let om = (abs % 3600) / 60;
            buf[len] = sign;
            write_2(&mut buf, len + 1, oh);
            buf[len + 3] = b':';
            write_2(&mut buf, len + 4, om);
            len += 6;
        }
        out.extend_from_slice(&buf[..len]);
    }

    pub fn write_short_into(self, use_utc: bool, out: &mut Vec<u8>) {
        let offset = if use_utc {
            0
        } else {
            cached_local_utc_offset_secs()
        };
        let secs = self.0.div_euclid(1000).saturating_add(offset as i64);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        let (y, m, d) = civil_from_days(days);
        let hh = sod / 3600;
        let mm = (sod % 3600) / 60;
        let mut buf = [0u8; 16];
        write_4(&mut buf, 0, y);
        buf[4] = b'-';
        write_2(&mut buf, 5, m);
        buf[7] = b'-';
        write_2(&mut buf, 8, d);
        buf[10] = b' ';
        write_2(&mut buf, 11, hh);
        buf[13] = b':';
        write_2(&mut buf, 14, mm);
        out.extend_from_slice(&buf);
    }

    pub fn format_date_ymd(self, use_utc: bool) -> String {
        let offset = if use_utc {
            0
        } else {
            cached_local_utc_offset_secs()
        };
        let secs = self.0.div_euclid(1000).saturating_add(offset as i64);
        let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
        let mut buf = [0u8; 10];
        write_4(&mut buf, 0, y);
        buf[4] = b'-';
        write_2(&mut buf, 5, m);
        buf[7] = b'-';
        write_2(&mut buf, 8, d);
        unsafe { String::from_utf8_unchecked(buf.to_vec()) }
    }

    pub fn to_rfc3339_utc(self) -> String {
        let mut out = Vec::with_capacity(28);
        self.write_rfc3339_into(true, &mut out);
        unsafe { String::from_utf8_unchecked(out) }
    }

    pub fn format_md_hm_utc(self) -> String {
        let secs = self.0.div_euclid(1000);
        let (_, m, d) = civil_from_days(secs.div_euclid(86_400));
        let sod = secs.rem_euclid(86_400) as u32;
        let hh = sod / 3600;
        let mm = (sod % 3600) / 60;
        let mut buf = [0u8; 11];
        write_2(&mut buf, 0, m);
        buf[2] = b'-';
        write_2(&mut buf, 3, d);
        buf[5] = b' ';
        write_2(&mut buf, 6, hh);
        buf[8] = b':';
        write_2(&mut buf, 9, mm);
        unsafe { String::from_utf8_unchecked(buf.to_vec()) }
    }

    pub fn format_timezone_label(use_utc: bool) -> String {
        if use_utc {
            return "UTC+0".to_string();
        }
        let offset = cached_local_utc_offset_secs();
        let sign = if offset >= 0 { '+' } else { '-' };
        let abs = offset.unsigned_abs();
        format!("UTC{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
    }
}

pub fn write_discord_timestamp_into(unix: Option<i64>, style: Option<char>, use_utc: bool, out: &mut Vec<u8>) {
    let Some(ts) = unix else {
        out.extend_from_slice(b"Invalid Date");
        return;
    };
    let offset = if use_utc {
        0
    } else {
        cached_local_utc_offset_secs()
    };
    let secs = ts.saturating_add(offset as i64);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;

    match style {
        Some('t') => {
            let mut b = [0u8; 5];
            write_2(&mut b, 0, hh);
            b[2] = b':';
            write_2(&mut b, 3, mm);
            out.extend_from_slice(&b);
        }
        Some('T') => {
            let mut b = [0u8; 8];
            write_2(&mut b, 0, hh);
            b[2] = b':';
            write_2(&mut b, 3, mm);
            b[5] = b':';
            write_2(&mut b, 6, ss);
            out.extend_from_slice(&b);
        }
        Some('d') => {
            let mut b = [0u8; 10];
            write_4(&mut b, 0, y);
            b[4] = b'-';
            write_2(&mut b, 5, m);
            b[7] = b'-';
            write_2(&mut b, 8, d);
            out.extend_from_slice(&b);
        }
        Some('D') => {
            out.extend_from_slice(month_name(m).as_bytes());
            out.push(b' ');
            let mut b = [0u8; 8];
            write_2(&mut b, 0, d);
            b[2] = b',';
            b[3] = b' ';
            write_4(&mut b, 4, y);
            out.extend_from_slice(&b);
        }
        Some('F') => {
            out.extend_from_slice(weekday_name(days).as_bytes());
            out.extend_from_slice(b", ");
            out.extend_from_slice(month_name(m).as_bytes());
            out.push(b' ');
            let mut b = [0u8; 14];
            write_2(&mut b, 0, d);
            b[2] = b',';
            b[3] = b' ';
            write_4(&mut b, 4, y);
            b[8] = b' ';
            write_2(&mut b, 9, hh);
            b[11] = b':';
            write_2(&mut b, 12, mm);
            out.extend_from_slice(&b);
        }
        _ => {
            let mut b = [0u8; 16];
            write_4(&mut b, 0, y);
            b[4] = b'-';
            write_2(&mut b, 5, m);
            b[7] = b'-';
            write_2(&mut b, 8, d);
            b[10] = b' ';
            write_2(&mut b, 11, hh);
            b[13] = b':';
            write_2(&mut b, 14, mm);
            out.extend_from_slice(&b);
        }
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_rfc3339_utc())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_rfc3339(&s).ok_or_else(|| serde::de::Error::custom("invalid timestamp"))
    }
}

#[inline]
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[inline]
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

#[inline]
fn parse_2(b: &[u8], i: usize) -> Option<u32> {
    let d0 = b[i].checked_sub(b'0')?;
    let d1 = b[i + 1].checked_sub(b'0')?;
    if d0 > 9 || d1 > 9 {
        return None;
    }
    Some(d0 as u32 * 10 + d1 as u32)
}

#[inline]
fn parse_4(b: &[u8], i: usize) -> Option<i32> {
    let hi = parse_2(b, i)? as i32;
    let lo = parse_2(b, i + 2)? as i32;
    Some(hi * 100 + lo)
}

#[inline]
fn write_2(buf: &mut [u8], pos: usize, val: u32) {
    buf[pos] = b'0' + ((val / 10) % 10) as u8;
    buf[pos + 1] = b'0' + (val % 10) as u8;
}

#[inline]
fn write_4(buf: &mut [u8], pos: usize, val: i32) {
    let v = val.clamp(0, 9999) as u32;
    buf[pos] = b'0' + (v / 1000) as u8;
    buf[pos + 1] = b'0' + ((v / 100) % 10) as u8;
    buf[pos + 2] = b'0' + ((v / 10) % 10) as u8;
    buf[pos + 3] = b'0' + (v % 10) as u8;
}

fn month_name(m: u32) -> &'static str {
    match m {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "Unknown",
    }
}

fn weekday_name(days_since_epoch: i64) -> &'static str {
    match (days_since_epoch + 4).rem_euclid(7) {
        0 => "Sunday",
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        _ => "Saturday",
    }
}
