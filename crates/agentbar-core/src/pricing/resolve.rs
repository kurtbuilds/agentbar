//! Model id → pricing key resolution.
//!
//! Ported (subset: Anthropic, OpenAI and Google ids only) from tokscale
//! (MIT, https://github.com/junhoyeo/tokscale):
//! - `crates/tokscale-core/src/pricing/aliases.rs` (`MODEL_ALIASES`)
//! - `crates/tokscale-core/src/pricing/lookup.rs` (`normalize_model_name`,
//!   `normalize_claude_family_minor`, `normalize_claude_family_bare_major`,
//!   `contains_delimited_major_minor`, `strip_openai_dated_snapshot`,
//!   `normalize_version_separator`, `try_strip_unknown_suffix`).
//!
//! Resolution never "degrades" a Claude id to a different version: an id
//! whose family/version cannot be matched exactly stays unpriced.

/// Agent-specific model ids → canonical model ids. Keys are lowercase.
const ALIASES: &[(&str, &str)] = &[
    // Antigravity IDE placeholders and CLI responseModel aliases.
    ("model_placeholder_m26", "claude-opus-4-6"),
    ("model_placeholder_m35", "claude-sonnet-4-6"),
    ("model_placeholder_m36", "gemini-3.1-pro"),
    ("model_placeholder_m37", "gemini-3.1-pro"),
    ("model_placeholder_m16", "gemini-3.1-pro"),
    ("model_placeholder_m18", "gemini-3-flash-preview"),
    ("model_placeholder_m84", "gemini-3-flash-preview"),
    ("model_placeholder_m132", "gemini-3.5-flash-high"),
    ("model_placeholder_m133", "gemini-3.5-flash-high"),
    ("model_placeholder_m187", "gemini-3.5-flash-extra-low"),
    ("model_placeholder_m20", "gemini-3.5-flash-medium"),
    ("model_placeholder_m47", "gemini-3-flash-preview"),
    ("gemini-pro-default", "gemini-3.1-pro"),
    ("gemini-pro-agent", "gemini-3.1-pro"),
    ("gemini-3-flash-agent", "gemini-3.5-flash-high"),
    ("gemini-3-flash-b", "gemini-3.5-flash-high"),
    ("gemini-3.5-flash-low", "gemini-3.5-flash-medium"),
    // Antigravity Gemini 4 orchestrator / worker ids.
    ("gemini-flash-worker-agy", "gemini-4-hydrogen"),
    ("gemini-pro-orchestrator-neon", "gemini-4-neon"),
    ("gemini-pro-orchestrator-g1-pro", "gemini-4-argon"),
    ("gemini-pro-orchestrator-argon", "gemini-4-argon"),
    ("gemini-pro-orchestrator", "gemini-4-carbon"),
    ("model_placeholder_m669", "gemini-4-hydrogen"),
    ("model_placeholder_m537", "gemini-4-neon"),
    ("model_placeholder_m668", "gemini-4-argon"),
    ("model_placeholder_m681", "gemini-4-argon"),
    ("model_placeholder_m667", "gemini-4-carbon"),
    ("model_placeholder_m532", "gemini-4-neon"),
    ("model_placeholder_m533", "gemini-4-neon"),
    ("model_placeholder_m534", "gemini-4-neon"),
    ("model_placeholder_m535", "gemini-4-neon"),
    ("model_placeholder_m525", "gemini-4-hydrogen"),
    ("model_placeholder_m526", "gemini-4-hydrogen"),
    ("model_placeholder_m527", "gemini-4-hydrogen"),
    ("model_placeholder_m528", "gemini-4-hydrogen"),
    ("model_placeholder_m427", "gemini-4-carbon"),
    ("model_placeholder_m437", "gemini-4-carbon"),
    ("model_placeholder_m438", "gemini-4-carbon"),
    ("model_placeholder_m417", "gemini-4-argon"),
    ("model_placeholder_m418", "gemini-4-argon"),
    ("model_placeholder_m419", "gemini-4-argon"),
    ("gemini-3.1-pro-high", "gemini-3.1-pro"),
    ("gemini-3.1-pro-low", "gemini-3.1-pro"),
    ("gemini-3-pro-high", "gemini-3-pro"),
    ("gemini-3-pro-low", "gemini-3-pro"),
    ("gemini-3-flash", "gemini-3-flash-preview"),
    ("gemini-3-flash-c", "gemini-3-flash-preview"),
    ("gemini-3-flash-a", "gemini-3.5-flash-high"),
    // Anthropic moving aliases.
    ("claude-opus-4-0", "claude-opus-4"),
    ("claude-sonnet-4-0", "claude-sonnet-4"),
    ("claude-opus-41", "claude-opus-4-1"),
    // OpenAI moving alias (Codex records it with the `gpt-` prefix).
    ("daybreak-blue-latest", "gpt-5.6-sol"),
    ("gpt-daybreak-blue-latest", "gpt-5.6-sol"),
];

const CLAUDE_FAMILY_TOKENS: &[&str] = &["opus", "sonnet", "haiku", "fable"];

/// Most trailing `-segment`s stripped when looking for a base model
/// (tier and variant suffixes: `-high`, `-thinking`, `-codex-max-xhigh`).
const MAX_SUFFIX_STRIP_SEGMENTS: usize = 4;

/// Trailing segments that name a reasoning effort or an agent variant billed
/// at the base model's rates, and so may be stripped to find a price.
///
/// This is an allowlist on purpose: size words (`mini`, `nano`, `lite`,
/// `pro`, `flash`, `haiku`, …) name a *different, differently priced* model,
/// so `o3-mini-high` must not fall back to `o3` (up to 9x overpriced). An id
/// whose remaining suffix is not listed here stays unpriced unless it
/// matches exactly. Date stamps are stripped separately (`strip_date_suffix`).
const STRIPPABLE_SUFFIXES: &[&str] = &[
    "high", "low", "medium", "xhigh", "minimal", "none", "extra", "thinking", "codex", "max",
];

fn alias(id: &str) -> Option<&'static str> {
    ALIASES.iter().find(|(k, _)| *k == id).map(|(_, v)| *v)
}

/// Resolve `raw` to a key for which `has(key)` is true.
pub(super) fn resolve(raw: &str, has: &dyn Fn(&str) -> bool) -> Option<String> {
    let mut lower = raw.trim().to_ascii_lowercase();
    // `claude-opus-4-6[1m]` (context-window annotation) → `claude-opus-4-6`.
    if let Some(i) = lower.find('[') {
        lower.truncate(i);
    }
    if lower.is_empty() {
        return None;
    }
    if has(&lower) {
        return Some(lower);
    }
    if let Some(target) = alias(&lower) {
        return resolve_canonical(target, has);
    }
    // Provider-qualified ids: `anthropic/claude-…`, `models/gemini-…`,
    // Vertex `claude-…@20250514`.
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    let bare = bare.split('@').next().unwrap_or(bare);
    if bare != lower
        && let Some(target) = alias(bare)
    {
        return resolve_canonical(target, has);
    }
    resolve_canonical(bare, has)
}

fn resolve_canonical(id: &str, has: &dyn Fn(&str) -> bool) -> Option<String> {
    if has(id) {
        return Some(id.to_string());
    }
    let undated = strip_date_suffix(id);
    if has(undated) {
        return Some(undated.to_string());
    }
    if claude_family(undated).is_some() {
        // Claude: only the canonical `claude-{family}-{major}[-{minor}]` key.
        return normalize_claude_model(undated).filter(|k| has(k));
    }
    let id = normalize_version_separator(undated).unwrap_or_else(|| undated.to_string());
    let parts: Vec<&str> = id.split('-').collect();
    let max_strip = parts.len().saturating_sub(1).min(MAX_SUFFIX_STRIP_SEGMENTS);
    for strip in 0..=max_strip {
        // Only strip known effort/variant words (`high`, `codex`, `thinking`),
        // never version numbers or size words, and never down to a bare
        // family name.
        if strip > 0 && !STRIPPABLE_SUFFIXES.contains(&parts[parts.len() - strip]) {
            break;
        }
        let cand = parts[..parts.len() - strip].join("-");
        if !cand.bytes().any(|b| b.is_ascii_digit()) {
            break;
        }
        if has(&cand) {
            return Some(cand);
        }
        // Preview-only releases: `gemini-3.1-pro` → `gemini-3.1-pro-preview`.
        for suffix in ["-preview", "-latest"] {
            let k = format!("{cand}{suffix}");
            if has(&k) {
                return Some(k);
            }
        }
    }
    None
}

/// Strip a trailing Anthropic (`-20250514`) or OpenAI (`-2024-08-06`) snapshot date.
fn strip_date_suffix(id: &str) -> &str {
    let b = id.as_bytes();
    let digits = |s: &[u8]| s.iter().all(u8::is_ascii_digit);
    if b.len() > 11 && b[b.len() - 11] == b'-' {
        let d = &b[b.len() - 10..];
        if digits(&d[..4]) && d[4] == b'-' && digits(&d[5..7]) && d[7] == b'-' && digits(&d[8..]) {
            return &id[..id.len() - 11];
        }
    }
    if b.len() > 9 && b[b.len() - 9] == b'-' && digits(&b[b.len() - 8..]) {
        return &id[..id.len() - 9];
    }
    id
}

/// `gpt-5-1-codex` → `gpt-5.1-codex`; `None` if nothing changed.
fn normalize_version_separator(id: &str) -> Option<String> {
    let chars: Vec<char> = id.chars().collect();
    let mut out = String::with_capacity(id.len());
    let mut changed = false;
    for i in 0..chars.len() {
        if chars[i] == '-'
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            out.push('.');
            changed = true;
        } else {
            out.push(chars[i]);
        }
    }
    changed.then_some(out)
}

fn claude_family(lower: &str) -> Option<&'static str> {
    CLAUDE_FAMILY_TOKENS
        .iter()
        .copied()
        .find(|f| lower.contains(f))
}

fn is_modern_claude_major(v: &str) -> bool {
    v.len() == 1 && v.as_bytes()[0].is_ascii_digit() && v.as_bytes()[0] >= b'4'
}

fn is_single_digit_minor(v: &str) -> bool {
    v.len() == 1 && v.as_bytes()[0].is_ascii_digit() && v.as_bytes()[0] != b'0'
}

fn alnum_parts(lower: &str) -> Vec<&str> {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Canonical Claude pricing key (`claude-opus-4-5`, `claude-sonnet-5`) for an
/// id naming a Claude family, or `None` if its version cannot be parsed.
pub(super) fn normalize_claude_model(lower: &str) -> Option<String> {
    let family = claude_family(lower)?;
    let parts = alnum_parts(lower);

    // family-major-minor or major-minor-family (claude-sonnet-4-6, 4-8-opus).
    for w in parts.windows(3) {
        if CLAUDE_FAMILY_TOKENS.contains(&w[0])
            && is_modern_claude_major(w[1])
            && is_single_digit_minor(w[2])
        {
            return Some(format!("claude-{}-{}-{}", w[0], w[1], w[2]));
        }
        if is_modern_claude_major(w[0])
            && is_single_digit_minor(w[1])
            && CLAUDE_FAMILY_TOKENS.contains(&w[2])
        {
            return Some(format!("claude-{}-{}-{}", w[2], w[0], w[1]));
        }
    }

    // Never degrade: an unrecognized `major(-|.)minor` (4-60, 5-0, dated
    // 4-20250514) stays unresolved.
    if ('4'..='9').any(|major| contains_delimited_major_minor(lower, major)) {
        return None;
    }

    // Bare modern major adjacent to the family (claude-sonnet-5, 4-opus).
    let all_digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    for (i, part) in parts.iter().enumerate() {
        if !CLAUDE_FAMILY_TOKENS.contains(part) {
            continue;
        }
        if let Some(major) = parts.get(i + 1).filter(|p| is_modern_claude_major(p))
            && parts.get(i + 2).is_none_or(|n| !all_digits(n))
        {
            return Some(format!("claude-{part}-{major}"));
        }
        if i >= 1 && is_modern_claude_major(parts[i - 1]) && (i < 2 || !all_digits(parts[i - 2])) {
            return Some(format!("claude-{part}-{}", parts[i - 1]));
        }
    }

    // Legacy 3.x naming (family after the version, dotted 3.5).
    let frag = |f: &str| contains_delimited_fragment(lower, f);
    match family {
        "sonnet" if frag("3.7") || frag("3-7") => Some("claude-3-7-sonnet".into()),
        "sonnet" | "haiku" if frag("3.5") || frag("3-5") => Some(format!("claude-3-5-{family}")),
        _ => None,
    }
}

fn contains_delimited_fragment(haystack: &str, fragment: &str) -> bool {
    haystack.match_indices(fragment).any(|(pos, _)| {
        let before_ok = pos == 0 || !haystack.as_bytes()[pos - 1].is_ascii_alphanumeric();
        let after = pos + fragment.len();
        let after_ok =
            after == haystack.len() || !haystack.as_bytes()[after].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}

fn contains_delimited_major_minor(haystack: &str, major: char) -> bool {
    let b = haystack.as_bytes();
    haystack.match_indices(major).any(|(pos, _)| {
        let before_ok = pos == 0 || !b[pos - 1].is_ascii_alphanumeric();
        before_ok
            && b.get(pos + 1).is_some_and(|s| matches!(s, b'.' | b'-'))
            && b.get(pos + 2).is_some_and(u8::is_ascii_digit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_stripped() {
        assert_eq!(
            strip_date_suffix("claude-sonnet-4-20250514"),
            "claude-sonnet-4"
        );
        assert_eq!(strip_date_suffix("gpt-4o-2024-08-06"), "gpt-4o");
        assert_eq!(strip_date_suffix("gpt-5.4"), "gpt-5.4");
        assert_eq!(strip_date_suffix("gemini-4-neon"), "gemini-4-neon");
    }

    #[test]
    fn claude_normalization_ported_cases() {
        let n = |s: &str| normalize_claude_model(s);
        assert_eq!(n("claude-sonnet-4-6").as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(n("claude-opus-4.8").as_deref(), Some("claude-opus-4-8"));
        assert_eq!(n("claude-4-6-sonnet").as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(
            n("claude-opus-5-5-thinking").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(n("claude-sonnet-5").as_deref(), Some("claude-sonnet-5"));
        assert_eq!(
            n("anthropic.claude-haiku-4-5-20251001-v1:0").as_deref(),
            Some("claude-haiku-4-5")
        );
        // Never degrade unparseable versions.
        assert_eq!(n("claude-opus-4-60"), None);
        assert_eq!(n("claude-opus-5-0"), None);
        assert_eq!(n("claude-3-5-sonnet").as_deref(), Some("claude-3-5-sonnet"));
        assert_eq!(n("gpt-5"), None);
    }

    #[test]
    fn version_separator() {
        assert_eq!(
            normalize_version_separator("gpt-5-1-codex").as_deref(),
            Some("gpt-5.1-codex")
        );
        assert_eq!(normalize_version_separator("gpt-5.1"), None);
    }
}
