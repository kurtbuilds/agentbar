use super::*;
use crate::model::{SourceKind, UsageEvent};
use crate::store::{EventRecord, Store};

const TEST_JSON: &str = r#"{
  "anthropic": {"models": {
    "claude-sonnet-9-1": {"id": "claude-sonnet-9-1",
      "cost": {"input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75}},
    "claude-bare-9": {"cost": {"input": 2, "output": 10}},
    "claude-haiku-9-5": {"cost": {"input": 0.1, "output": 0.5, "cache_read": 0.01, "cache_write": 0.125,
      "tiers": [{"input": 0.5, "output": 2.5, "cache_read": 0.05, "cache_write": 0.625,
                 "tier": {"type": "context", "size": 100000}}]}},
    "broken": {"cost": {"input": "free"}},
    "no-cost": {"id": "no-cost"}
  }},
  "openai": {"models": {
    "gpt-9": {"cost": {"input": 1, "output": 8}},
    "gpt-9.5": {"cost": {"input": 5, "output": 30, "cache_read": 0.5,
      "tiers": [{"input": 10, "output": 45, "tier": {"type": "context", "size": 272000}},
                {"bogus": true}]}}
  }},
  "google": {"models": {
    "gemini-9-pro": {"cost": {"input": 2, "output": 12, "cache_read": 0.2,
      "context_over_200k": {"input": 4, "output": 18, "cache_read": 0.4}}}
  }},
  "someone-else": {"models": {"gpt-10": {"cost": {"input": 1, "output": 1}}}}
}"#;

fn test_pricing() -> Pricing {
    Pricing::from_models_dev_json(TEST_JSON).unwrap()
}

fn tb(input: u64, output: u64, reasoning: u64, cr: u64, w5: u64, w1: u64) -> TokenBreakdown {
    TokenBreakdown {
        input,
        output,
        reasoning,
        cache_read: cr,
        cache_write_5m: w5,
        cache_write_1h: w1,
    }
}

fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} != {b}");
}

const M: u64 = 1_000_000;

#[test]
fn parses_only_known_providers_and_valid_entries() {
    let p = test_pricing();
    assert_eq!(p.len(), 6);
    assert!(p.price("gpt-10").is_none());
    assert!(p.price("broken").is_none());
    assert!(p.price("no-cost").is_none());
    assert_eq!(p.price("gpt-9").unwrap().provider, Provider::OpenAi);
    // The malformed tier entry is skipped, the valid one kept.
    assert_eq!(
        p.price("gpt-9.5").unwrap().tier.unwrap().above_tokens,
        272_000
    );
    assert!(matches!(
        Pricing::from_models_dev_json(r#"{"x": {}}"#),
        Err(PricingError::Empty)
    ));
}

#[test]
fn cost_formula_with_published_rates() {
    let p = test_pricing();
    // 1M of each bucket. Reasoning is billed at the output rate; the 1h write
    // is 2× input (Anthropic convention; models.dev has no 1h rate).
    let c = p.cost("claude-sonnet-9-1", &tb(M, M, M, M, M, M)).unwrap();
    close(c, 3.0 + 15.0 * 2.0 + 0.3 + 3.75 + 6.0);
}

#[test]
fn anthropic_default_cache_rates() {
    let p = test_pricing();
    close(p.cost("claude-bare-9", &tb(0, 0, 0, M, 0, 0)).unwrap(), 0.2);
    close(p.cost("claude-bare-9", &tb(0, 0, 0, 0, M, 0)).unwrap(), 2.5);
    close(p.cost("claude-bare-9", &tb(0, 0, 0, 0, 0, M)).unwrap(), 4.0);
}

#[test]
fn non_anthropic_cache_writes_bill_as_input() {
    let p = test_pricing();
    close(p.cost("gpt-9", &tb(0, 0, 0, 0, M, M)).unwrap(), 2.0);
    close(p.cost("gpt-9", &tb(0, 0, 0, M, 0, 0)).unwrap(), 0.1);
}

#[test]
fn priority_tier_doubles_the_base_price() {
    let p = test_pricing();
    let small = tb(100_000, 1000, 0, 0, 0, 0);
    let base = p.cost("gpt-9.5", &small).unwrap();
    close(p.cost("gpt-9.5 (priority)", &small).unwrap(), 2.0 * base);
    // On top of the long-context tier.
    let over = tb(200_001, 1000, 0, 72_000, 0, 0);
    close(
        p.cost("gpt-9.5 (priority)", &over).unwrap(),
        2.0 * p.cost("gpt-9.5", &over).unwrap(),
    );
    assert_eq!(p.resolve("gpt-9.5 (priority)"), p.resolve("gpt-9.5"));
    assert_eq!(p.cost("nope (priority)", &small), None);
}

#[test]
fn long_context_tier_is_request_wide() {
    let p = test_pricing();
    // Prompt exactly at the boundary: base rates.
    let at = tb(200_000, 1000, 0, 72_000, 0, 0);
    close(
        p.cost("gpt-9.5", &at).unwrap(),
        (200_000.0 * 5.0 + 1000.0 * 30.0 + 72_000.0 * 0.5) / 1e6,
    );
    // One token over: every bucket at the tier rate; cache_read falls back to
    // the base rate because the tier doesn't publish one.
    let over = tb(200_001, 1000, 0, 72_000, 0, 0);
    close(
        p.cost("gpt-9.5", &over).unwrap(),
        (200_001.0 * 10.0 + 1000.0 * 45.0 + 72_000.0 * 0.5) / 1e6,
    );
    // Haiku-style 100k tier counts cache reads and writes in the prompt.
    let h = tb(10, 100, 0, 90_000, 5_000, 5_000);
    close(
        p.cost("claude-haiku-9-5", &h).unwrap(),
        (10.0 * 0.5 + 100.0 * 2.5 + 90_000.0 * 0.05 + 5_000.0 * 0.625 + 5_000.0 * 1.0) / 1e6,
    );
    // Google `context_over_200k` without `tiers`.
    let g = tb(150_000, 10, 0, 50_001, 0, 0);
    close(
        p.cost("gemini-9-pro", &g).unwrap(),
        (150_000.0 * 4.0 + 10.0 * 18.0 + 50_001.0 * 0.4) / 1e6,
    );
}

#[test]
fn unknown_models_are_unpriced() {
    let p = test_pricing();
    assert_eq!(p.cost("llama-3-70b", &tb(1, 1, 0, 0, 0, 0)), None);
    assert_eq!(p.cost("<synthetic>", &tb(1, 1, 0, 0, 0, 0)), None);
    assert_eq!(p.cost("", &tb(1, 1, 0, 0, 0, 0)), None);
}

#[test]
fn version_tracks_content() {
    let a = test_pricing();
    assert_eq!(a.version(), test_pricing().version());
    assert!(a.version() > 0);
    let b = Pricing::from_models_dev_json(&TEST_JSON.replace("\"output\": 8", "\"output\": 9"))
        .unwrap();
    assert_ne!(a.version(), b.version());
}

#[test]
fn bundled_snapshot_resolves_agent_model_ids() {
    let p = Pricing::bundled();
    assert!(p.len() > 50);
    let r = |m: &str| p.resolve(m);
    let s = |k: &str| Some(k.to_string());
    // Claude Code: exact, dated, effort/thinking variants, provider-qualified.
    assert_eq!(r("claude-opus-5-5"), s("claude-opus-5-5"));
    assert_eq!(
        r("claude-haiku-4-5-20251001"),
        s("claude-haiku-4-5-20251001")
    );
    assert_eq!(r("claude-opus-5-5-20270101"), s("claude-opus-5-5"));
    assert_eq!(r("claude-opus-5-5-thinking"), s("claude-opus-5-5"));
    assert_eq!(r("Claude-Opus-5.5"), s("claude-opus-5-5"));
    assert_eq!(r("anthropic/claude-sonnet-5"), s("claude-sonnet-5"));
    assert_eq!(r("claude-opus-4-6[1m]"), s("claude-opus-4-6"));
    assert_eq!(r("claude-opus-4-6@20260101"), s("claude-opus-4-6"));
    // Never degrade to a different Claude version.
    assert_eq!(r("claude-opus-9-9"), None);
    assert_eq!(r("claude-opus-4-60"), None);
    // Codex.
    assert_eq!(r("gpt-6.2-astra"), s("gpt-6.2-astra"));
    assert_eq!(r("gpt-5.3-codex"), s("gpt-5.3-codex"));
    assert_eq!(r("gpt-5-codex"), s("gpt-5"));
    assert_eq!(r("gpt-5.1-codex-max-xhigh"), s("gpt-5.1"));
    assert_eq!(r("gpt-5-1-codex"), s("gpt-5.1"));
    assert_eq!(r("gpt-6.2-sol-high"), s("gpt-6.2-sol"));
    assert_eq!(r("daybreak-blue-latest"), s("gpt-5.6-sol"));
    assert_eq!(r("gpt-4o-2024-08-06"), s("gpt-4o-2024-08-06"));
    assert_eq!(r("gpt-4o-2099-01-01"), s("gpt-4o"));
    // Antigravity / Gemini.
    assert_eq!(r("gemini-4-neon"), s("gemini-4-neon"));
    assert_eq!(r("gemini-pro-orchestrator-neon"), s("gemini-4-neon"));
    assert_eq!(r("MODEL_PLACEHOLDER_M669"), s("gemini-4-hydrogen"));
    assert_eq!(r("gemini-3.1-pro-high"), s("gemini-3.1-pro-preview"));
    assert_eq!(r("gemini-3.5-flash-low"), s("gemini-3.5-flash"));
    assert_eq!(r("models/gemini-2.5-pro"), s("gemini-2.5-pro"));
    // No family-only fallbacks.
    assert_eq!(r("gemini-4"), None);
    assert_eq!(r("gpt"), None);
}

#[test]
fn size_words_are_never_stripped() {
    let p = Pricing::bundled();
    let r = |m: &str| p.resolve(m);
    let s = |k: &str| Some(k.to_string());
    // Smaller models must not fall back to their (up to 9x pricier) base.
    assert_eq!(r("o3-mini-high"), None);
    assert_eq!(r("o3-mini"), None);
    assert_eq!(r("gpt-5.6-codex-mini"), None);
    assert_eq!(r("gpt-5.5-mini"), None);
    assert_eq!(r("gpt-5.5-nano"), None);
    assert_eq!(r("gemini-3.6-flash-lite"), None);
    assert_eq!(r("o3-pro-high"), s("o3-pro"));
    // Exact size-variant ids resolve to themselves, with effort suffixes.
    assert_eq!(r("gpt-5-mini"), s("gpt-5-mini"));
    assert_eq!(r("gpt-5.4-mini-high"), s("gpt-5.4-mini"));
    assert_eq!(r("gpt-5.4-nano-2026-03-01"), s("gpt-5.4-nano"));
    assert_eq!(r("gemini-2.5-flash-lite"), s("gemini-2.5-flash-lite"));
    // Effort / variant suffixes are still stripped.
    assert_eq!(r("gpt-5.4-xhigh"), s("gpt-5.4"));
    assert_eq!(r("gpt-5.4-minimal"), s("gpt-5.4"));
    assert_eq!(r("gpt-5.4-medium"), s("gpt-5.4"));
    assert_eq!(r("gpt-5.4-low"), s("gpt-5.4"));
    assert_eq!(r("gpt-5.5-thinking"), s("gpt-5.5"));
    assert_eq!(r("o3-high"), s("o3"));
    // An unknown word stops stripping.
    assert_eq!(r("gpt-5.4-turbo"), None);
}

fn ev(key: &str, model: &str, tokens: TokenBreakdown) -> EventRecord {
    EventRecord {
        event: UsageEvent {
            source: SourceKind::Claude,
            dedup_key: key.into(),
            ts_ms: 1,
            model: model.into(),
            session_id: None,
            cwd: None,
            tokens,
        },
        project: None,
        parser_version: 1,
    }
}

#[test]
fn store_reprice_fills_and_refreshes_costs() {
    let s = Store::open_in_memory().unwrap();
    let p = test_pricing();
    s.upsert_events(&[
        ev("a", "claude-sonnet-9-1", tb(M, 0, 0, 0, 0, 0)),
        ev("b", "mystery-model", tb(M, 0, 0, 0, 0, 0)),
    ])
    .unwrap();
    assert_eq!(s.reprice(&p).unwrap(), 2);
    let a = s.get_event(SourceKind::Claude, "a").unwrap().unwrap();
    close(a.cost_usd.unwrap(), 3.0);
    assert_eq!(a.price_version, Some(p.version()));
    let b = s.get_event(SourceKind::Claude, "b").unwrap().unwrap();
    assert_eq!((b.cost_usd, b.price_version), (None, Some(p.version())));
    // Nothing to do on a second pass.
    assert_eq!(s.reprice(&p).unwrap(), 0);

    // A merge that grows tokens is repriced alone.
    s.upsert_events(&[ev("a", "claude-sonnet-9-1", tb(M, M, 0, 0, 0, 0))])
        .unwrap();
    assert_eq!(s.reprice(&p).unwrap(), 1);
    close(
        s.get_event(SourceKind::Claude, "a")
            .unwrap()
            .unwrap()
            .cost_usd
            .unwrap(),
        18.0,
    );

    // A new price table recomputes everything priced with the old one.
    let p2 = Pricing::from_models_dev_json(&TEST_JSON.replace("\"input\": 3,", "\"input\": 4,"))
        .unwrap();
    assert_eq!(s.reprice(&p2).unwrap(), 2);
    close(
        s.get_event(SourceKind::Claude, "a")
            .unwrap()
            .unwrap()
            .cost_usd
            .unwrap(),
        19.0,
    );
}
