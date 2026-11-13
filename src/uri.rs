// SPDX-License-Identifier: MIT

//! URI parsing, the part of foot's `uri.c` ST/RS reads: scheme, host and the
//! percent-decoded path, with the `file://` localhost test the callers share
//! (a pasted `text/uri-list`, the `-D` working directory).

/// A parsed URI - the subset foot's `decode_one_uri` reads. `host` is `None` when
/// the URI has no `//` authority (foot leaves `*host = NULL`); `path` is the
/// percent-decoded path, always present (a parsed URI always has a non-empty path).
pub struct ParsedUri<'a> {
    pub scheme: &'a [u8],
    pub host: Option<&'a [u8]>,
    pub path: Vec<u8>,
}

/// Port of foot's `uri.c::uri_parse`, returning `None` for any input foot rejects
/// (its `goto err`). Only scheme / host / path are surfaced, but the user /
/// password / port / query / fragment components are still parsed and validated
/// exactly as foot does, so the accept/reject decision matches.
pub fn uri_parse(uri: &[u8]) -> Option<ParsedUri<'_>> {
    // Scheme: the text up to the first ':', which must be non-empty.
    let colon = uri.iter().position(|&b| b == b':')?;
    if colon == 0 {
        return None;
    }
    let scheme = &uri[..colon];
    let mut start = colon + 1;

    // Authority ("//[user[:password]@]host[:port]"), only when "//" follows the
    // scheme; the path '/' after it is a required component.
    let mut host = None;
    if uri.len() >= start + 2 && uri[start] == b'/' && uri[start + 1] == b'/' {
        start += 2;
        let auth_end = start + uri[start..].iter().position(|&b| b == b'/')?;
        let mut auth = start;
        if let Some(at) = uri[auth..auth_end].iter().position(|&b| b == b'@') {
            let userinfo = &uri[auth..auth + at];
            match userinfo.iter().position(|&b| b == b':') {
                Some(0) => return None,                                  // empty user
                Some(c) if userinfo.len() - (c + 1) == 0 => return None, // empty password
                None if userinfo.is_empty() => return None,              // empty bare user
                _ => {}
            }
            auth += at + 1;
        }
        let hostport = &uri[auth..auth_end];
        if let Some(c) = hostport.iter().position(|&b| b == b':') {
            host = Some(&hostport[..c]);
            let port = &hostport[c + 1..];
            if port.is_empty() || !port.iter().all(u8::is_ascii_digit) {
                return None;
            }
        } else {
            host = Some(hostport);
        }
        start = auth_end;
    }

    // Query/fragment split off the path - skipped for the `file` scheme, and when a
    // fragment precedes a query (foot then folds both into the path).
    let rest = &uri[start..];
    let mut query = rest.iter().position(|&b| b == b'?');
    let mut fragment = rest.iter().position(|&b| b == b'#');
    if scheme == b"file" {
        query = None;
        fragment = None;
    } else if let (Some(q), Some(f)) = (query, fragment)
        && f < q
    {
        query = None;
        fragment = None;
    }
    let path_len = query.or(fragment).unwrap_or(rest.len());
    if path_len == 0 {
        return None;
    }
    let path = percent_decode(&rest[..path_len]);

    // A present query/fragment must be non-empty (foot's err), though unused here.
    if let Some(q) = query {
        let query_end = fragment.unwrap_or(rest.len());
        if query_end - (q + 1) == 0 {
            return None;
        }
    }
    if let Some(f) = fragment
        && rest[f + 1..].is_empty()
    {
        return None;
    }

    Some(ParsedUri { scheme, host, path })
}

/// foot's `uri.c::hostname_is_localhost`: an absent (`None`) host is not localhost;
/// an empty host, "localhost", or the running machine's name are.
pub fn host_is_localhost(host: Option<&[u8]>) -> bool {
    host.is_some_and(|h| h.is_empty() || h == b"localhost" || h == local_hostname().as_bytes())
}

/// Percent-decode (`%XX` -> byte); invalid escapes are left as-is.
fn percent_decode(s: &[u8]) -> Vec<u8> {
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%'
            && let (Some(&a), Some(&b)) = (s.get(i + 1), s.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex(a), hex(b))
        {
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// The machine hostname, for the `file://` localhost check (empty on failure).
fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}
