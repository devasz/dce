#[inline]
pub fn is_http_url(raw: &str) -> bool {
    let b = raw.as_bytes();
    let rest = if b.len() > 8 && b[..8].eq_ignore_ascii_case(b"https://") {
        &raw[8..]
    } else if b.len() > 7 && b[..7].eq_ignore_ascii_case(b"http://") {
        &raw[7..]
    } else {
        return false;
    };
    !rest.is_empty() && !rest.bytes().any(|c| c.is_ascii_whitespace() || c.is_ascii_control())
}

#[inline]
pub fn split_scheme_host_rest(raw: &str) -> Option<(&str, &str, &str)> {
    let sep = raw.find("://")?;
    let scheme = &raw[..sep];
    let after = &raw[sep + 3..];
    let end_auth = after
        .find(['/', '?', '#'])
        .unwrap_or(after.len());
    let authority = &after[..end_auth];
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().unwrap_or(host_port)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host, &after[end_auth..]))
}

pub fn normalize_url(raw_url: &str) -> String {
    let Some((_, host, _)) = split_scheme_host_rest(raw_url) else {
        return raw_url.to_string();
    };
    if !host.eq_ignore_ascii_case("cdn.discordapp.com")
        && !host.eq_ignore_ascii_case("media.discordapp.net")
    {
        return raw_url.to_string();
    }
    let (no_frag, frag) = match raw_url.find('#') {
        Some(idx) => (&raw_url[..idx], Some(&raw_url[idx..])),
        None => (raw_url, None),
    };
    let Some(q_idx) = no_frag.find('?') else {
        return raw_url.to_string();
    };
    let base = &no_frag[..q_idx];
    let query = &no_frag[q_idx + 1..];
    let mut out = String::with_capacity(raw_url.len());
    out.push_str(base);
    let mut first = true;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split('=').next().unwrap_or(pair);
        if matches!(key, "ex" | "is" | "hm") {
            continue;
        }
        if first {
            out.push('?');
            first = false;
        } else {
            out.push('&');
        }
        out.push_str(pair);
    }
    if let Some(f) = frag {
        out.push_str(f);
    }
    out
}

pub fn path_last_segment(raw_url: &str) -> &str {
    let Some((_, _, rest)) = split_scheme_host_rest(raw_url) else {
        return "";
    };
    let path = rest.split(['?', '#']).next().unwrap_or("");
    path.rsplit('/').next().unwrap_or("")
}

pub fn join_base_url(base: &str, relative: &str) -> String {
    let clean_rel = relative.trim_start_matches('/');
    let mut out = String::with_capacity(base.len() + clean_rel.len() + 1);
    out.push_str(base);
    if !out.ends_with('/') {
        out.push('/');
    }
    out.push_str(clean_rel);
    out
}

pub fn extract_youtube_video_id(raw_url: &str) -> Option<String> {
    let (_, host, rest) = split_scheme_host_rest(raw_url)?;
    let (path, query) = match rest.split('#').next().unwrap_or("").split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest.split('#').next().unwrap_or(""), None),
    };
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let candidate = if host.eq_ignore_ascii_case("youtu.be") {
        segs.next()
    } else if host.to_ascii_lowercase().ends_with("youtube.com")
        || host.to_ascii_lowercase().ends_with("youtube-nocookie.com")
    {
        match segs.next() {
            Some("watch") => query.and_then(|q| {
                q.split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .find(|(k, _)| *k == "v")
                    .map(|(_, v)| v)
            }),
            Some("embed" | "shorts" | "live" | "v") => segs.next(),
            _ => None,
        }
    } else {
        None
    }?;
    if candidate.len() == 11
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(candidate.to_string())
    } else {
        None
    }
}

pub fn extract_spotify_track_id(raw_url: &str) -> Option<String> {
    let (_, host, rest) = split_scheme_host_rest(raw_url)?;
    if !host.eq_ignore_ascii_case("open.spotify.com") {
        return None;
    }
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    if segs.next()? == "track" {
        return segs.next().filter(|s| !s.is_empty()).map(ToString::to_string);
    }
    None
}

pub fn extract_twitch_clip_id(raw_url: &str) -> Option<String> {
    let (_, host, rest) = split_scheme_host_rest(raw_url)?;
    if !host.eq_ignore_ascii_case("clips.twitch.tv") {
        return None;
    }
    let path = rest.split(['?', '#']).next().unwrap_or("");
    path.split('/')
        .find(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn try_extract_invite_code(raw_url: &str) -> Option<&str> {
    let (_, host, rest) = split_scheme_host_rest(raw_url)?;
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    if host.eq_ignore_ascii_case("discord.gg") || host.eq_ignore_ascii_case("invite.gg") {
        return segs.next().filter(|s| !s.is_empty());
    }
    if (host.eq_ignore_ascii_case("discord.com") || host.eq_ignore_ascii_case("discordapp.com"))
        && segs.next() == Some("invite")
    {
        return segs.next().filter(|s| !s.is_empty());
    }
    None
}
