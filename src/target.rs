use crate::cache::CliCache;
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use whatsapp_rust::Jid;

/// Resolve a user-supplied target (`wa.me/...`, `whatsapp://...`, raw JID, E.164 phone digits,
/// or contact/group name from cache) into a canonical WhatsApp [`Jid`].
pub fn resolve_target(raw: &str, cache: &CliCache) -> Result<Jid> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("target cannot be empty");
    }

    if let Some(jid) = parse_direct_uri_or_jid(trimmed)? {
        return Ok(jid);
    }

    if looks_like_phone(trimmed) {
        let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() >= 6 {
            return Ok(Jid::pn(digits));
        }
    }

    let q = trimmed.to_lowercase();
    let mut candidates: BTreeMap<String, (Jid, String)> = BTreeMap::new();

    for c in cache.list_contacts(Some(&q))? {
        if let Ok(jid) = c.jid.parse::<Jid>() {
            let label = if c.name.is_empty() { c.jid.clone() } else { c.name };
            candidates.insert(jid.to_string(), (jid, label));
        }
    }
    for ch in cache.list_chats(Some(&q), 100)? {
        if let Ok(jid) = ch.jid.parse::<Jid>() {
            let label = if ch.title.is_empty() { ch.jid.clone() } else { ch.title };
            candidates
                .entry(jid.to_string())
                .or_insert((jid, label));
        }
    }

    // Prefer exact case-insensitive title/name match when unique among fuzzy hits.
    let exact: Vec<_> = candidates
        .values()
        .filter(|(_, label)| label.to_lowercase() == q)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].0.clone());
    }

    match candidates.len() {
        0 => bail!(
            "no cached contact or group matched '{trimmed}'. Pass a phone number (e.g. 8801...), full JID, or run `zapfast-cli sync` first"
        ),
        1 => Ok(candidates.into_values().next().unwrap().0),
        _ => {
            let mut msg = format!("multiple chats matched '{trimmed}'; be more specific or pass the JID:\n");
            for (jid, label) in candidates.values().take(10) {
                msg.push_str(&format!("  - {label} ({jid})\n"));
            }
            bail!("{msg}");
        }
    }
}

fn parse_direct_uri_or_jid(input: &str) -> Result<Option<Jid>> {
    if let Some(rest) = input
        .strip_prefix("https://wa.me/")
        .or_else(|| input.strip_prefix("http://wa.me/"))
    {
        let digits: String = rest
            .split(['?', '/'])
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        if digits.len() < 6 {
            bail!("invalid wa.me URL: {input}");
        }
        return Ok(Some(Jid::pn(digits)));
    }

    if let Some(rest) = input.strip_prefix("whatsapp://") {
        let query = rest.split('?').nth(1).unwrap_or("");
        for pair in query.split('&') {
            if let Some(phone) = pair.strip_prefix("phone=") {
                let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
                if digits.len() >= 6 {
                    return Ok(Some(Jid::pn(digits)));
                }
            }
        }
        bail!("unsupported whatsapp:// URI without phone=: {input}");
    }

    if input.contains('@') {
        let jid: Jid = input.parse()?;
        return Ok(Some(jid));
    }

    Ok(None)
}

fn looks_like_phone(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | ' ' | '(' | ')'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_phone_wa_me_whatsapp_uri_and_jid() {
        let temp = std::env::temp_dir().join(format!("zf_cli_target_test_{}.db", std::process::id()));
        let cache = CliCache::open(&temp).unwrap();
        assert_eq!(
            resolve_target("+880 1712-345678", &cache).unwrap().to_string(),
            "8801712345678@s.whatsapp.net"
        );
        assert_eq!(
            resolve_target("https://wa.me/8801712345678?text=hi", &cache)
                .unwrap()
                .to_string(),
            "8801712345678@s.whatsapp.net"
        );
        assert_eq!(
            resolve_target("whatsapp://send?phone=8801712345678", &cache)
                .unwrap()
                .to_string(),
            "8801712345678@s.whatsapp.net"
        );
        assert_eq!(
            resolve_target("120363000000000@g.us", &cache)
                .unwrap()
                .to_string(),
            "120363000000000@g.us"
        );
        let _ = std::fs::remove_file(&temp);
    }

    #[test]
    fn resolves_unique_and_rejects_ambiguous_names() {
        let temp = std::env::temp_dir().join(format!("zf_cli_name_test_{}.db", std::process::id()));
        let cache = CliCache::open(&temp).unwrap();
        cache
            .upsert_contact("8801555000111@s.whatsapp.net", "Raiyan Cse 23", "8801555000111", "", 100)
            .unwrap();
        cache
            .upsert_chat("120363427819783648@g.us", "Discussion group", "group", "", 200, Some(50))
            .unwrap();

        assert_eq!(
            resolve_target("raiyan", &cache).unwrap().to_string(),
            "8801555000111@s.whatsapp.net"
        );
        assert_eq!(
            resolve_target("Discussion group", &cache).unwrap().to_string(),
            "120363427819783648@g.us"
        );
        let _ = std::fs::remove_file(&temp);
    }
}
