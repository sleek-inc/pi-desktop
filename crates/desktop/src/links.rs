//! `pidesktop://` links: from a host's QR code or pairing screen, and from a
//! hosted relay's sign-in page.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLink {
    /// `pidesktop://pair?relay=wss://...&code=XXXX-XXXX-XXXX-XXXX`
    Pair { relay: String, code: String },
    /// `pidesktop://auth?relay=wss://...&token=pdt_...`
    Auth { relay: String, token: String },
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse(url: &str) -> Option<DeepLink> {
    let rest = url.strip_prefix("pidesktop://")?;
    let (kind, query) = rest.split_once('?')?;
    let mut relay = None;
    let mut code = None;
    let mut token = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        match k {
            "relay" => relay = Some(decode(v)),
            "code" => code = Some(decode(v)),
            "token" => token = Some(decode(v)),
            _ => {}
        }
    }
    let relay = relay.filter(|r| r.starts_with("ws://") || r.starts_with("wss://"))?;
    match kind.trim_end_matches('/') {
        "pair" => Some(DeepLink::Pair { relay, code: code? }),
        "auth" => Some(DeepLink::Auth {
            relay,
            token: token?,
        }),
        _ => None,
    }
}

/// The sign-in page of a hosted relay, from its WebSocket URL.
pub fn login_url(relay: &str) -> Option<String> {
    let base = relay.strip_suffix("/ws").unwrap_or(relay);
    if let Some(r) = base.strip_prefix("wss://") {
        Some(format!("https://{r}/login"))
    } else {
        base.strip_prefix("ws://")
            .map(|r| format!("http://{r}/login"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_links() {
        assert_eq!(
            parse("pidesktop://pair?relay=wss%3A%2F%2Fr.example%2Fws&code=K7P2-9XQM-4TWD-HC3A"),
            Some(DeepLink::Pair {
                relay: "wss://r.example/ws".into(),
                code: "K7P2-9XQM-4TWD-HC3A".into()
            })
        );
        assert_eq!(
            parse("pidesktop://auth?relay=wss://r.example/ws&token=pdt_abc"),
            Some(DeepLink::Auth {
                relay: "wss://r.example/ws".into(),
                token: "pdt_abc".into()
            })
        );
        assert_eq!(parse("pidesktop://pair?relay=http://x&code=1"), None);
        assert_eq!(parse("https://example.com"), None);
        assert_eq!(
            login_url("wss://r.example/ws").as_deref(),
            Some("https://r.example/login")
        );
    }
}
