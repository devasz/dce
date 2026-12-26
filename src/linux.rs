use std::env;
use std::path::PathBuf;
use std::sync::OnceLock;

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

unsafe extern "C" {
    fn getrandom(buf: *mut u8, buflen: usize, flags: u32) -> isize;
    fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
}

pub fn fill_random(dest: &mut [u8]) -> std::io::Result<()> {
    let mut off = 0usize;
    while off < dest.len() {
        let n = unsafe { getrandom(dest.as_mut_ptr().add(off), dest.len() - off, 0) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        off += n as usize;
    }
    Ok(())
}

pub fn local_utc_offset_secs(unix_secs: i64) -> i32 {
    let mut tm = std::mem::MaybeUninit::<Tm>::zeroed();
    let ptr = unsafe { localtime_r(&unix_secs, tm.as_mut_ptr()) };
    if ptr.is_null() {
        0
    } else {
        let filled = unsafe { tm.assume_init() };
        filled.tm_gmtoff as i32
    }
}

pub fn cached_local_utc_offset_secs() -> i32 {
    static OFFSET: OnceLock<i32> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        local_utc_offset_secs(now)
    })
}

pub fn xdg_config_dir() -> PathBuf {
    if let Ok(v) = env::var("XDG_CONFIG_HOME")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config");
    }
    PathBuf::from(".")
}

pub fn xdg_data_dir() -> PathBuf {
    if let Ok(v) = env::var("XDG_DATA_HOME")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".local").join("share");
    }
    PathBuf::from(".")
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = vec![0u8; bytes.len() * 2];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = HEX_LOWER[(b >> 4) as usize];
        out[i * 2 + 1] = HEX_LOWER[(b & 0x0f) as usize];
    }
    unsafe { String::from_utf8_unchecked(out) }
}

pub fn hex_encode_upper(bytes: &[u8]) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = vec![0u8; bytes.len() * 2];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = HEX_UPPER[(b >> 4) as usize];
        out[i * 2 + 1] = HEX_UPPER[(b & 0x0f) as usize];
    }
    unsafe { String::from_utf8_unchecked(out) }
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0usize;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
