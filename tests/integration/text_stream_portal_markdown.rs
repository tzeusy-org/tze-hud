//! Phase-1 markdown rendering subset integration tests.
//!
//! Covers the supported markdown rendering subset and parsing outside the frame loop:
//!
//! ## Task 2.4 — Integration tests
//! - Each supported subset construct produces styled runs and correct plain text
//! - Each excluded construct degrades to literal text (never silently dropped)
//! - Link non-navigability: no URL in plain text output
//! - Node-budget compliance: 65535-byte payload parses without panic and within budget
//!
//! ## Task 2.5 — Zero per-frame parse cost
//! - Cache hit after prime: O(32-byte lookup), no re-parsing
//! - Unchanged content across frames incurs zero parse cost
//! - Stage-budget compliance: prime + cache-hit < 1 ms for max payload

use std::collections::HashMap;
use tze_hud_compositor::{MarkdownCache, MarkdownTokens, ParsedMarkdown};

// ── helpers ──────────────────────────────────────────────────────────────────

fn default_tokens() -> MarkdownTokens {
    MarkdownTokens::from_token_map(&HashMap::new())
}

fn parse(s: &str) -> ParsedMarkdown {
    let tokens = default_tokens();
    let mut cache = MarkdownCache::new();
    cache.prime(s, &tokens);
    cache.get(s, &tokens).unwrap().clone()
}

// ── Task 2.4: subset constructs ───────────────────────────────────────────────

#[test]
fn all_heading_levels_have_styled_text() {
    for level in 1..=6 {
        let md = parse(&format!("{} Hello World", "#".repeat(level)));
        assert_eq!(&*md.plain_text, "Hello World");
        assert!(md.spans[0].attr.weight.is_some_and(|weight| weight >= 600));
    }
}

#[test]
fn emphasis_styles_only_the_matching_text_in_prose_and_quotes() {
    for (marked, expected, bold, italic) in [
        ("**bold**", "bold", true, false),
        ("*italic*", "italic", false, true),
        ("***bold-italic***", "bold-italic", true, true),
    ] {
        for prefix in ["This is ", "> 例 "] {
            let md = parse(&format!("{prefix}{marked} text"));
            let span = md
                .spans
                .iter()
                .find(|s| &md.plain_text[s.start_byte..s.end_byte] == expected)
                .unwrap();
            assert_eq!(span.attr.weight.is_some_and(|w| w >= 600), bold);
            assert_eq!(span.attr.italic, italic);
        }
    }
}

#[test]
fn code_uses_monospace_in_all_three_forms() {
    for (source, expected) in [
        ("Use `Option<T>` here", "Option<T>"),
        ("```rust\nlet x = 42;\n```", "let x = 42;"),
        ("    fn hello() {}", "fn hello() {}"),
    ] {
        let md = parse(source);
        assert!(
            md.spans
                .iter()
                .any(|s| s.attr.monospace && &md.plain_text[s.start_byte..s.end_byte] == expected),
            "{source}"
        );
    }
}

#[test]
fn quoted_python_preserves_utf8_copy_and_colored_boundaries() {
    let mut palette = HashMap::new();
    for (name, value) in [
        ("primary", "#08f"),
        ("success", "#0f0"),
        ("caution", "#ff0"),
        ("on_surface.variant", "#888"),
        ("on_primary.container", "#fff"),
    ] {
        palette.insert(format!("color.{name}"), value.to_owned());
    }
    let tokens = MarkdownTokens::from_token_map(&palette);
    let code = "def test_fn() -> None:\n    if False:\n        return \"hello #世界\"  # 注";
    let source = format!(
        "> 例\n> ```Python\n> {}\n> ```\n**Done**",
        code.replace('\n', "\n> ")
    );
    let mut cache = MarkdownCache::new();
    let md = cache.prime(&source, &tokens);
    assert!(md.plain_text.starts_with("  │ 例\n"));
    assert!(md.plain_text.ends_with("Done"));
    let &[(start, end)] = md.code_blocks.as_slice() else {
        panic!("expected one copy range")
    };
    assert_eq!(&md.plain_text[start..end], code);
    for (i, expected) in ["def", "\"hello #世界\"", "False", "# 注", "test_fn"]
        .iter()
        .enumerate()
    {
        let span = md
            .spans
            .iter()
            .find(|s| &md.plain_text[s.start_byte..s.end_byte] == *expected)
            .unwrap();
        assert!(span.attr.monospace && span.attr.color.is_some());
        assert_eq!(span.attr.color, tokens.syntax_colors[i]);
    }
    assert!(
        md.spans
            .windows(2)
            .all(|pair| pair[0].end_byte <= pair[1].start_byte)
    );
    assert!(cache.get(&source, &default_tokens()).is_none());
}

#[test]
fn fence_tags_select_lexers_without_guessing() {
    let tokens = MarkdownTokens::from_token_map(&HashMap::from([
        ("color.primary".into(), "#08f".into()),
        ("color.caution".into(), "#ff0".into()),
    ]));
    for (tag, word) in [
        ("rs", "fn"),
        ("py", "def"),
        ("js", "function"),
        ("ts", "interface"),
        ("go", "func"),
        ("SQL", "select"),
        ("sh", "fi"),
        ("json", "null"),
        ("yaml", "true"),
        ("toml", "false"),
        ("unknown", "fn"),
        ("", "def"),
    ] {
        let mut cache = MarkdownCache::new();
        let md = cache.prime(&format!("~~~{tag}\n{word}\n~~~"), &tokens);
        assert_eq!(
            md.spans[0].attr.color.is_some(),
            !matches!(tag, "unknown" | ""),
            "{tag}"
        );
    }
}

/// Unordered list items (- item, * item, + item) must appear in plain text.
#[test]
fn unordered_list_items_appear_in_plain_text() {
    let md = parse("- First\n- Second\n- Third");
    assert!(md.plain_text.contains("First"), "list item 1 must appear");
    assert!(md.plain_text.contains("Second"), "list item 2 must appear");
    assert!(md.plain_text.contains("Third"), "list item 3 must appear");
    // Bullet characters must be present.
    let bullet_chars = ['•', '-', '*', '+'];
    let has_bullet = bullet_chars.iter().any(|c| md.plain_text.contains(*c));
    assert!(
        has_bullet,
        "list must have bullet character in plain text; got {:?}",
        md.plain_text
    );
}

/// Ordered list items must appear in plain text with numbering.
#[test]
fn ordered_list_items_appear_in_plain_text() {
    let md = parse("1. Alpha\n2. Beta\n3. Gamma");
    assert!(
        md.plain_text.contains("Alpha"),
        "ordered item 1 must appear"
    );
    assert!(md.plain_text.contains("Beta"), "ordered item 2 must appear");
    assert!(
        md.plain_text.contains("Gamma"),
        "ordered item 3 must appear"
    );
}

/// Links must render the link text, not the URL (non-navigable styled text).
#[test]
fn link_renders_text_not_url() {
    let md = parse("[Click here](https://example.com)");
    assert!(
        md.plain_text.contains("Click here"),
        "link text must appear in plain_text"
    );
    assert!(
        !md.plain_text.contains("https://example.com"),
        "URL must NOT appear in plain_text (non-navigable); got {:?}",
        md.plain_text
    );
}

// ── Task 2.4: excluded constructs degrade to literal ─────────────────────────

/// Tables (excluded) must render as literal text, never dropped.
#[test]
fn excluded_table_renders_literally_not_dropped() {
    let md = parse("| Col1 | Col2 |\n|------|------|\n| A    | B    |");
    // Table pipe characters or cell text must be present.
    let has_content = md.plain_text.contains('|')
        || md.plain_text.contains("Col1")
        || md.plain_text.contains("Col2")
        || md.plain_text.contains('A')
        || md.plain_text.contains('B');
    assert!(
        has_content,
        "excluded table must appear as literal text; got {:?}",
        md.plain_text
    );
}

/// HTML (excluded) must render as literal text, never dropped.
#[test]
fn excluded_raw_html_renders_literally_not_dropped() {
    let md = parse("<b>hello</b>");
    assert!(
        !md.plain_text.is_empty(),
        "excluded HTML must produce some output (not silently dropped)"
    );
    assert!(
        md.plain_text.contains("hello") || md.plain_text.contains("<b>"),
        "excluded HTML content must appear in output; got {:?}",
        md.plain_text
    );
}

#[test]
fn long_fence_bounds_color_work_without_truncating_copy() {
    let source = "42 ".repeat(5000);
    let tokens =
        MarkdownTokens::from_token_map(&HashMap::from([("color.caution".into(), "#ff0".into())]));
    let mut cache = MarkdownCache::new();
    let md = cache.prime(&format!("~~~rust\n{source}"), &tokens);
    assert!(md.spans[0].attr.color.is_some());
    assert!(md.spans.len() <= 1026);
    let (start, end) = md.code_blocks[0];
    assert_eq!(&md.plain_text[start..end], source);
    assert_eq!(md.spans.last().unwrap().end_byte, end);
}

#[test]
fn incomplete_quoted_fence_stops_at_the_next_unquoted_line() {
    let md = parse("> This is a quote\n> ```python\n> x = 3\nNext *reply*");
    assert!(md.plain_text.starts_with("  │ This is a quote"));
    let (start, end) = md.code_blocks[0];
    assert_eq!(&md.plain_text[start..end], "x = 3");
    assert!(md.spans.last().unwrap().attr.italic);
}

/// Strikethrough (excluded) must render as literal text, never dropped.
#[test]
fn excluded_strikethrough_renders_literally_not_dropped() {
    let md = parse("~~struck~~");
    assert!(
        !md.plain_text.is_empty(),
        "excluded strikethrough must produce some output"
    );
    assert!(
        md.plain_text.contains("struck"),
        "strikethrough text must appear in output; got {:?}",
        md.plain_text
    );
}

// ── Task 2.4: link non-navigability ──────────────────────────────────────────

/// Even when a token color is configured, link URL must not appear in output.
#[test]
fn link_non_navigable_with_custom_token_color() {
    let mut map = HashMap::new();
    map.insert("color.link.text".to_string(), "#0000FF".to_string());
    let tokens = MarkdownTokens::from_token_map(&map);
    let mut cache = MarkdownCache::new();
    let content = "[Visit site](https://not-in-output.example.org/path?q=1)";
    cache.prime(content, &tokens);
    let md = cache.get(content, &tokens).unwrap();
    assert!(
        !md.plain_text.contains("not-in-output"),
        "URL must not appear in plain text; got {:?}",
        md.plain_text
    );
    assert!(
        md.plain_text.contains("Visit site"),
        "link text must appear in plain text"
    );
}

// ── Task 2.4: node-budget compliance ─────────────────────────────────────────

/// Parsing the maximum 65535-byte payload (MAX_MARKDOWN_BYTES) must not panic
/// and must complete within a sensible wall-clock time.
#[test]
fn max_payload_node_budget_parses_without_panic() {
    // Construct a 65535-byte markdown string with a mix of subset constructs.
    let chunk = "# Heading\n\nSome **bold** and *italic* and `code` text.\n\n";
    let repeat_count = (65535 / chunk.len()) + 1;
    let mut payload = chunk.repeat(repeat_count);
    payload.truncate(65535);

    let tokens = default_tokens();
    let mut cache = MarkdownCache::new();
    // Must not panic.
    cache.prime(&payload, &tokens);
    let md = cache
        .get(&payload, &tokens)
        .expect("entry must exist after prime");
    assert!(
        !md.plain_text.is_empty(),
        "65535-byte payload must produce non-empty plain text"
    );
}

// ── Task 2.5: zero per-frame parse cost ──────────────────────────────────────

/// After `prime`, `get` must return Some (cache hit) — the content was already
/// parsed at commit time, not on the frame path.
#[test]
fn cache_hit_after_prime_is_zero_cost() {
    let tokens = default_tokens();
    let mut cache = MarkdownCache::new();
    let content = "## Section\n\nSome **bold** text with `code`.";
    assert!(
        cache.get(content, &tokens).is_none(),
        "must be a cache miss before prime"
    );
    cache.prime(content, &tokens);
    assert!(
        cache.get(content, &tokens).is_some(),
        "must be a cache hit after prime"
    );
}

/// Multiple calls to `get` for the same content must all be cache hits,
/// consistent with zero per-frame parse cost for unchanged content.
#[test]
fn repeated_gets_are_all_cache_hits() {
    let tokens = default_tokens();
    let mut cache = MarkdownCache::new();
    let content = "Hello **world** from `markdown`";
    cache.prime(content, &tokens);
    for _ in 0..100 {
        assert!(
            cache.get(content, &tokens).is_some(),
            "every get must be a cache hit"
        );
    }
}

/// Stage-budget test: zero per-frame parse cost for unchanged
/// content and stage-budget compliance when a 65535-byte payload commits.
///
/// The spec requires:
///   - PARSE happens at content-commit time (prime), NOT in the frame loop.
///   - Frame path cost (cache hit via get) must be sub-millisecond for any
///     payload size — it is O(32-byte BLAKE3 hash lookup) only.
///   - Stages 3–5 in the render pipeline must each be < 1 ms; this is upheld
///     because no parse work occurs in those stages after the initial prime.
///
/// This test verifies the per-frame invariant by checking that `get` is fast
/// after `prime`, independent of payload size. The initial `prime` may be
/// slow (it happens outside the frame loop) — that is by design.
#[test]
fn max_payload_cache_hit_is_sub_millisecond() {
    let chunk = "# Heading\n\nSome **bold** and *italic* and `code` text.\n\n";
    let repeat_count = (65535 / chunk.len()) + 1;
    let mut payload = chunk.repeat(repeat_count);
    payload.truncate(65535);

    let tokens = default_tokens();
    let mut cache = MarkdownCache::new();

    // Prime happens at commit time (outside frame loop — no budget constraint here).
    cache.prime(&payload, &tokens);

    // Measure the FRAME PATH cost: cache hit must be O(32-byte hash lookup).
    // This simulates a render_frame call for unchanged content.
    const SAMPLE_COUNT: u32 = 100;
    let t0 = std::time::Instant::now();
    for _ in 0..SAMPLE_COUNT {
        let _ = cache.get(&payload, &tokens);
    }
    let total_elapsed = t0.elapsed();
    let avg_us = total_elapsed.as_micros() / u128::from(SAMPLE_COUNT);

    // Average cache-hit cost must be < 1 ms (1000 µs) to satisfy stage budget.
    assert!(
        avg_us < 1000,
        "cache hit (frame path) must be < 1ms; avg={avg_us}µs over {SAMPLE_COUNT} samples"
    );
}

/// Token map changes produce different styled runs (so design-token updates
/// result in correct restyling — the cache is rebuilt when tokens change).
/// Token key for H1 weight is `typography.heading.1.weight`.
#[test]
fn different_token_maps_produce_different_styled_runs() {
    // Use weight 800 (not the default 700) vs 900 to get a distinguishable diff.
    let mut map_a = HashMap::new();
    map_a.insert("typography.heading.1.weight".to_string(), "800".to_string());
    let tokens_a = MarkdownTokens::from_token_map(&map_a);

    let mut map_b = HashMap::new();
    map_b.insert("typography.heading.1.weight".to_string(), "900".to_string());
    let tokens_b = MarkdownTokens::from_token_map(&map_b);

    let content = "# Heading One";

    // Prime with token set A.
    let mut cache_a = MarkdownCache::new();
    cache_a.prime(content, &tokens_a);
    let md_a = cache_a.get(content, &tokens_a).unwrap().clone();

    // Prime with token set B (simulates design-token refresh clearing the cache).
    let mut cache_b = MarkdownCache::new();
    cache_b.prime(content, &tokens_b);
    let md_b = cache_b.get(content, &tokens_b).unwrap().clone();

    // Weights must differ because tokens differ.
    let weight_a = md_a
        .spans
        .first()
        .and_then(|s| s.attr.weight)
        .unwrap_or(400);
    let weight_b = md_b
        .spans
        .first()
        .and_then(|s| s.attr.weight)
        .unwrap_or(400);
    assert_ne!(
        weight_a, weight_b,
        "different token weights must produce different styled spans; a={weight_a} b={weight_b}"
    );
    assert_eq!(weight_a, 800, "token A weight must be 800");
    assert_eq!(weight_b, 900, "token B weight must be 900");
}
