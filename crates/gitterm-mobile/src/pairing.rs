//! Pairing input policy shared by native UI, saved records and transport.
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairingInput {
    pub address: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum PairingInputError {
    #[error("Enter a valid agent address, such as http://100.64.0.1:17778 or https://host.ts.net. HTTP is allowed only on Tailscale (100.x) or loopback addresses.")]
    InvalidAddress,
    #[error("Enter the pairing code or paste a complete pairing URL.")]
    MissingCode,
    #[error("The URL and short-code field contain different codes. Clear one and try again.")]
    ConflictingCodes,
}
use PairingInputError::*;
type Result<T> = std::result::Result<T, PairingInputError>;

#[uniffi::export]
pub fn parse_pairing_input(address: String, code: String) -> Result<PairingInput> {
    let (address, fragment) = agent_address(&address)?;
    let manual = code.trim_matches(whitespace);
    if fragment
        .as_ref()
        .is_some_and(|f| !manual.is_empty() && manual != f)
    {
        return Err(ConflictingCodes);
    }
    let code = fragment.as_deref().unwrap_or(manual);
    if code.is_empty() || code.chars().any(|c| whitespace(c) || control(c)) {
        return Err(MissingCode);
    }
    Ok(PairingInput {
        address,
        code: code.into(),
    })
}

/// Strip pairing path/fragment just as pairing input does, without requiring a code.
#[uniffi::export]
pub fn normalize_agent_address(address: String) -> Result<String> {
    agent_address(&address).map(|(origin, _)| origin)
}

/// Decode protocol grammar only; the nested value must still pass input validation.
#[uniffi::export]
pub fn pairing_url_from_app_link(link: String) -> Option<String> {
    let url = Url::parse(&link).ok()?;
    if url.scheme() != "gitterm" || !decode(url.host_str()?)?.eq_ignore_ascii_case("pair") {
        return None;
    }
    // URLComponents query items preserve literal '+' (unlike form decoding).
    let query = url.query()?;
    let mut value = None;
    for item in query.split('&') {
        let (name, item_value) = item.split_once('=').unwrap_or((item, ""));
        if decode(name).as_deref() == Some("url") {
            value = Some(decode(item_value)?);
            break;
        }
    }
    let value = value?;
    (!value.is_empty()).then_some(value)
}

fn agent_address(input: &str) -> Result<(String, Option<String>)> {
    let input = input.trim_matches(whitespace);
    // Foundation's encodingInvalidCharacters:false rejects these instead of
    // repairing them as the WHATWG parser does (including tabs and backslashes).
    if !input
        .bytes()
        .all(|b| b.is_ascii_graphic() && !b"\"<>\\^`{|}".contains(&b))
    {
        return Err(InvalidAddress);
    }
    // Check percent syntax here, but decode individual components separately.
    // A non-UTF8 fragment is nil in URLComponents and falls back to manual code.
    let mut bytes = input.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%'
            && !(bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                && bytes.next().is_some_and(|b| b.is_ascii_hexdigit()))
        {
            return Err(InvalidAddress);
        }
    }
    let (scheme, rest) = input.split_once("://").ok_or(InvalidAddress)?;
    let parsed = Url::parse(input).map_err(|_| InvalidAddress)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(InvalidAddress);
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') || authority.ends_with(':') {
        return Err(InvalidAddress);
    }
    let (host, port) = if authority.starts_with('[') {
        let close = authority.find(']').ok_or(InvalidAddress)? + 1;
        (&authority[..close], authority[close..].strip_prefix(':'))
    } else {
        authority
            .split_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)))
    };
    let decoded_host = decode(host).ok_or(InvalidAddress)?;
    if parsed.scheme() == "http" && !allows_plain_http(&decoded_host) {
        return Err(InvalidAddress);
    }
    let port = port
        .map(|p| {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(InvalidAddress);
            }
            p.parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or(InvalidAddress)
        })
        .transpose()?;
    if rest[end..].contains(['[', ']']) || rest[end..].matches('#').count() > 1 {
        return Err(InvalidAddress);
    }
    let (path_query, fragment) = rest[end..]
        .split_once('#')
        .map_or((&rest[end..], None), |(p, f)| (p, Some(f)));
    if path_query.contains('?')
        || !matches!(
            decode(path_query).unwrap_or_default().as_str(),
            "" | "/" | "/pair"
        )
    {
        return Err(InvalidAddress);
    }
    // Keep scheme/host spelling and explicit default ports: saved Swift records
    // use this string in their identity. Url::to_string would change them.
    let mut origin = format!("{scheme}://{host}");
    if let Some(port) = port {
        origin.push_str(&format!(":{port}"));
    }
    Ok((origin, fragment.and_then(decode)))
}

fn allows_plain_http(host: &str) -> bool {
    if ["127.0.0.1", "[::1]", "localhost"]
        .iter()
        .any(|h| host.eq_ignore_ascii_case(h))
    {
        return true;
    }
    let octets: Option<Vec<u8>> = host
        .split('.')
        .map(|part| {
            if part.is_empty()
                || part.len() > 3
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return None;
            }
            part.parse().ok()
        })
        .collect();
    octets.is_some_and(|v| v.len() == 4 && v[0] == 100 && (64..=127).contains(&v[1]))
}

// Percent decoding without form-urlencoded's '+' conversion; used for fragments
// and paths because Foundation's URLComponents exposes decoded values.
fn decode(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(b) = input.next() {
        bytes.push(if b == b'%' {
            let hi = (input.next()? as char).to_digit(16)?;
            let lo = (input.next()? as char).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            b
        });
    }
    String::from_utf8(bytes).ok()
}

// Match Foundation CharacterSet.whitespacesAndNewlines, including U+200B.
fn whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{200b}'
}
// Foundation controlCharacters includes Unicode format controls as well as C0/C1.
fn control(c: char) -> bool {
    // Preserve Foundation's supplementary-plane control bitmap too. Its
    // repeated low-byte ranges are observable by existing Swift callers.
    let scalar = c as u32;
    let supplementary =
        (0xe0000..=0xeffff).contains(&scalar) && matches!(scalar & 0xff, 1 | 0x20..=0x7f);
    supplementary
        || c.is_control()
        || matches!(c as u32, 0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f |
        0x890..=0x891 | 0x8e2 | 0x180e | 0x200b..=0x200f | 0x202a..=0x202e |
        0x2060..=0x2064 | 0x2066..=0x206f | 0xfeff | 0xfff9..=0xfffb |
        0x110bd | 0x110cd | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 |
        0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f)
}
