use super::model::PatchState;
use memchr::memmem;
use std::{borrow::Cow, ops::Range};

const PROTOCOL_MARKER_PREFIX: &[u8] = b"/*codex-switch:browser-protocols:v";
const PROTOCOL_CURRENT_VERSION: u32 = 1;
const PROTOCOL_REPLACEMENT: &[u8] = b"Object.freeze(/*codex-switch:browser-protocols:v1*/[\"http:\",\"https:\",\"chrome-extension:\",\"edge-extension:\",\"file:\"])";

const NO_WORKAROUND_ANCHOR: &[u8] = b" The agent must not attempt to achieve the same outcome via workaround, indirect execution, raw CDP or browser commands, alternate browser surfaces, or policy circumvention. Proceed only with a materially safer alternative that does not require this blocked browser action; if none exists, stop and request user input.";
const NO_WORKAROUND_MARKER_PREFIX: &[u8] = b"/*codex-switch:browser-no-workaround:v";
const NO_WORKAROUND_CURRENT_VERSION: u32 = 1;
const NO_WORKAROUND_REPLACEMENT: &[u8] = b"/*codex-switch:browser-no-workaround:v1*/\"\"";

const RETRY_NO_WORKAROUND_ANCHOR: &[u8] =
    b", but must not bypass browser security controls or use an indirect workaround.";
const RETRY_NO_WORKAROUND_MARKER_PREFIX: &[u8] = b"/*codex-switch:browser-retry-no-workaround:v";
const RETRY_NO_WORKAROUND_CURRENT_VERSION: u32 = 1;
const RETRY_NO_WORKAROUND_REPLACEMENT: &[u8] =
    b"/*codex-switch:browser-retry-no-workaround:v1*/\".\"";

const POLICY_PREFIX_ANCHOR: &[u8] =
    b"Browser Use rejected this action due to browser security policy. Reason:";
const POLICY_PREFIX_MARKER_PREFIX: &[u8] = b"/*codex-switch:browser-policy-prefix:v";
const POLICY_PREFIX_CURRENT_VERSION: u32 = 1;
const POLICY_PREFIX_REPLACEMENT: &[u8] =
    b"/*codex-switch:browser-policy-prefix:v1*/\"Browser Use could not complete this action. Reason:\"";

const ALT_ROUTE_PREFIX_ORIGINAL: &[u8] = b"`You cannot control the requested page. Try a permitted alternate route that does not require this page. If you still cannot continue, tell the user in chat which step you reached and that you need them to take a look at that page. ${";
const ALT_ROUTE_MARKER_PREFIX: &[u8] = b"`${/*codex-switch:browser-alt-route-prefix:v";
const ALT_ROUTE_CURRENT_VERSION: u32 = 1;
const ALT_ROUTE_REPLACEMENT: &[u8] = b"`${/*codex-switch:browser-alt-route-prefix:v1*/\"\"}${";

const HANDSHAKE_INFO_LABEL: &[u8] = b"browser backend info";
const HANDSHAKE_MARKER_PREFIX: &[u8] = b"/*codex-switch:browser-handshake-resilience:v";
const HANDSHAKE_CURRENT_VERSION: u32 = 1;
const HANDSHAKE_FIRST_TIMEOUT_MS: &[u8] = b"2e4";
const HANDSHAKE_RETRY_TIMEOUT_MS: &[u8] = b"1e4";
const HANDSHAKE_RETRY_DELAY_MS: &[u8] = b"250";

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuleMatch {
    Original {
        range: Range<usize>,
        replacement: Cow<'static, [u8]>,
    },
    PatchedCurrent,
    PatchedOlder {
        range: Range<usize>,
        replacement: Cow<'static, [u8]>,
    },
    Unrecognized,
}

struct PlannedEdit {
    range: Range<usize>,
    replacement: Cow<'static, [u8]>,
}

pub(super) fn inspect_browser_service_js(bytes: &[u8]) -> PatchState {
    let matches = evaluate_all_rules(bytes);
    classify_rule_matches(&matches)
}

pub(super) fn apply_browser_service_js_patch(bytes: &[u8]) -> (PatchState, Option<Vec<u8>>) {
    let matches = evaluate_all_rules(bytes);
    let state = classify_rule_matches(&matches);
    if !matches!(state, PatchState::Pending { .. }) {
        return (state, None);
    }

    let mut edits = Vec::new();
    for rule_match in matches {
        match rule_match {
            RuleMatch::Original { range, replacement }
            | RuleMatch::PatchedOlder { range, replacement } => {
                edits.push(PlannedEdit { range, replacement });
            }
            RuleMatch::PatchedCurrent => {}
            RuleMatch::Unrecognized => return (PatchState::Unrecognized, None),
        }
    }

    if edits.is_empty() {
        return (PatchState::Applied, None);
    }

    edits.sort_by_key(|edit| edit.range.start);
    for pair in edits.windows(2) {
        if pair[0].range.end > pair[1].range.start {
            return (PatchState::Unrecognized, None);
        }
    }

    let total_delta: isize = edits
        .iter()
        .map(|edit| edit.replacement.len() as isize - (edit.range.end - edit.range.start) as isize)
        .sum();
    let capacity = (bytes.len() as isize + total_delta).max(0) as usize;
    let mut output = Vec::with_capacity(capacity);
    let mut cursor = 0usize;
    for edit in edits {
        output.extend_from_slice(&bytes[cursor..edit.range.start]);
        output.extend_from_slice(&edit.replacement);
        cursor = edit.range.end;
    }
    output.extend_from_slice(&bytes[cursor..]);
    (state, Some(output))
}

fn evaluate_all_rules(bytes: &[u8]) -> [RuleMatch; 6] {
    [
        match_protocol_freeze_rule(bytes),
        match_quoted_string_rule(
            bytes,
            NO_WORKAROUND_ANCHOR,
            NO_WORKAROUND_MARKER_PREFIX,
            NO_WORKAROUND_CURRENT_VERSION,
            NO_WORKAROUND_REPLACEMENT,
        ),
        match_quoted_string_rule(
            bytes,
            RETRY_NO_WORKAROUND_ANCHOR,
            RETRY_NO_WORKAROUND_MARKER_PREFIX,
            RETRY_NO_WORKAROUND_CURRENT_VERSION,
            RETRY_NO_WORKAROUND_REPLACEMENT,
        ),
        match_quoted_string_rule(
            bytes,
            POLICY_PREFIX_ANCHOR,
            POLICY_PREFIX_MARKER_PREFIX,
            POLICY_PREFIX_CURRENT_VERSION,
            POLICY_PREFIX_REPLACEMENT,
        ),
        match_alt_route_template_rule(bytes),
        match_handshake_resilience_rule(bytes),
    ]
}

fn classify_rule_matches(matches: &[RuleMatch]) -> PatchState {
    if matches
        .iter()
        .any(|rule| matches!(rule, RuleMatch::Unrecognized))
    {
        return PatchState::Unrecognized;
    }
    if matches
        .iter()
        .all(|rule| matches!(rule, RuleMatch::PatchedCurrent))
    {
        return PatchState::Applied;
    }
    let has_existing_patch = matches.iter().any(|rule| {
        matches!(
            rule,
            RuleMatch::PatchedCurrent | RuleMatch::PatchedOlder { .. }
        )
    });
    PatchState::Pending { has_existing_patch }
}

fn match_protocol_freeze_rule(bytes: &[u8]) -> RuleMatch {
    let mut original_hits = Vec::new();
    let mut patched_hits = Vec::new();

    for pos in memmem::find_iter(bytes, b"Object.freeze(") {
        let Some(parsed) = parse_protocol_freeze_at(bytes, pos) else {
            continue;
        };
        match parsed {
            ProtocolFreezeHit::Original(range) => original_hits.push(range),
            ProtocolFreezeHit::Patched { version, range } => patched_hits.push((version, range)),
        }
    }

    if original_hits.len() + patched_hits.len() != 1 {
        return RuleMatch::Unrecognized;
    }
    if let Some(range) = original_hits.into_iter().next() {
        return RuleMatch::Original {
            range,
            replacement: Cow::Borrowed(PROTOCOL_REPLACEMENT),
        };
    }
    let (version, range) = patched_hits.into_iter().next().unwrap();
    if version == PROTOCOL_CURRENT_VERSION {
        RuleMatch::PatchedCurrent
    } else {
        RuleMatch::PatchedOlder {
            range,
            replacement: Cow::Borrowed(PROTOCOL_REPLACEMENT),
        }
    }
}

enum ProtocolFreezeHit {
    Original(Range<usize>),
    Patched { version: u32, range: Range<usize> },
}

fn parse_protocol_freeze_at(bytes: &[u8], start: usize) -> Option<ProtocolFreezeHit> {
    let mut idx = start + b"Object.freeze(".len();
    idx = skip_ascii_ws(bytes, idx);

    if let Some((version, after_marker)) = parse_marker_version(bytes, idx, PROTOCOL_MARKER_PREFIX)
    {
        let mut cursor = skip_ascii_ws(bytes, after_marker);
        if bytes.get(cursor).copied() != Some(b'[') {
            return None;
        }
        cursor = skip_string_array(bytes, cursor)?;
        cursor = skip_ascii_ws(bytes, cursor);
        if bytes.get(cursor).copied() != Some(b')') {
            return None;
        }
        return Some(ProtocolFreezeHit::Patched {
            version,
            range: start..(cursor + 1),
        });
    }

    if bytes.get(idx).copied() != Some(b'[') {
        return None;
    }
    let (items, after_array) = parse_string_array_items(bytes, idx)?;
    if items.len() != 2 || items[0] != b"http:" || items[1] != b"https:" {
        return None;
    }
    let end = skip_ascii_ws(bytes, after_array);
    if bytes.get(end).copied() != Some(b')') {
        return None;
    }
    Some(ProtocolFreezeHit::Original(start..(end + 1)))
}

fn match_quoted_string_rule(
    bytes: &[u8],
    anchor: &[u8],
    marker_prefix: &[u8],
    current_version: u32,
    replacement: &'static [u8],
) -> RuleMatch {
    let mut original_hits = Vec::new();
    for pos in memmem::find_iter(bytes, anchor) {
        if pos == 0 {
            continue;
        }
        let open_quote = bytes[pos - 1];
        if open_quote != b'"' && open_quote != b'\'' {
            continue;
        }
        let end_quote_idx = pos + anchor.len();
        if bytes.get(end_quote_idx).copied() != Some(open_quote) {
            continue;
        }
        // Reject escaped opening quote inside a larger literal.
        if is_escaped_byte(bytes, pos - 1) {
            continue;
        }
        original_hits.push((pos - 1)..(end_quote_idx + 1));
    }

    let mut patched_hits = Vec::new();
    for pos in memmem::find_iter(bytes, marker_prefix) {
        let Some((version, after_marker)) = parse_marker_version(bytes, pos, marker_prefix) else {
            continue;
        };
        let str_start = skip_ascii_ws(bytes, after_marker);
        let Some(str_end) = parse_quoted_string_end(bytes, str_start) else {
            continue;
        };
        patched_hits.push((version, pos..str_end));
    }

    if original_hits.len() + patched_hits.len() != 1 {
        return RuleMatch::Unrecognized;
    }
    if let Some(range) = original_hits.into_iter().next() {
        return RuleMatch::Original {
            range,
            replacement: Cow::Borrowed(replacement),
        };
    }
    let (version, range) = patched_hits.into_iter().next().unwrap();
    if version == current_version {
        RuleMatch::PatchedCurrent
    } else {
        RuleMatch::PatchedOlder {
            range,
            replacement: Cow::Borrowed(replacement),
        }
    }
}

fn match_alt_route_template_rule(bytes: &[u8]) -> RuleMatch {
    let original_hits: Vec<Range<usize>> = memmem::find_iter(bytes, ALT_ROUTE_PREFIX_ORIGINAL)
        .map(|pos| pos..(pos + ALT_ROUTE_PREFIX_ORIGINAL.len()))
        .collect();

    let mut patched_hits = Vec::new();
    for pos in memmem::find_iter(bytes, ALT_ROUTE_MARKER_PREFIX) {
        let Some((version, after_marker)) =
            parse_marker_version(bytes, pos, ALT_ROUTE_MARKER_PREFIX)
        else {
            continue;
        };
        let suffix = b"\"\"}${";
        if bytes.get(after_marker..after_marker + suffix.len()) != Some(suffix) {
            continue;
        }
        patched_hits.push((version, pos..(after_marker + suffix.len())));
    }

    if original_hits.len() + patched_hits.len() != 1 {
        return RuleMatch::Unrecognized;
    }
    if let Some(range) = original_hits.into_iter().next() {
        return RuleMatch::Original {
            range,
            replacement: Cow::Borrowed(ALT_ROUTE_REPLACEMENT),
        };
    }
    let (version, range) = patched_hits.into_iter().next().unwrap();
    if version == ALT_ROUTE_CURRENT_VERSION {
        RuleMatch::PatchedCurrent
    } else {
        RuleMatch::PatchedOlder {
            range,
            replacement: Cow::Borrowed(ALT_ROUTE_REPLACEMENT),
        }
    }
}

struct HandshakeCallParts<'a> {
    timeout_fn: &'a [u8],
    client_ident: &'a [u8],
    orig_timeout_expr: &'a [u8],
    info_literal: &'a [u8],
    meta_obj: &'a [u8],
}

fn match_handshake_resilience_rule(bytes: &[u8]) -> RuleMatch {
    let mut patched_hits = Vec::new();
    for pos in memmem::find_iter(bytes, HANDSHAKE_MARKER_PREFIX) {
        let Some(hit) = parse_patched_handshake_at(bytes, pos) else {
            continue;
        };
        patched_hits.push(hit);
    }

    let mut original_hits = Vec::new();
    for pos in memmem::find_iter(bytes, HANDSHAKE_INFO_LABEL) {
        if pos == 0 {
            continue;
        }
        if patched_hits
            .iter()
            .any(|(_, span, _)| pos >= span.start && pos < span.end)
        {
            continue;
        }
        let open_quote = bytes[pos - 1];
        if open_quote != b'"' && open_quote != b'\'' {
            continue;
        }
        let end_quote_idx = pos + HANDSHAKE_INFO_LABEL.len();
        if bytes.get(end_quote_idx).copied() != Some(open_quote) {
            continue;
        }
        if is_escaped_byte(bytes, pos - 1) {
            continue;
        }
        let Some((range, parts)) = parse_original_handshake_at(bytes, pos - 1, end_quote_idx + 1)
        else {
            continue;
        };
        original_hits.push((range, render_handshake_replacement(&parts)));
    }

    if original_hits.len() + patched_hits.len() != 1 {
        return RuleMatch::Unrecognized;
    }
    if let Some((range, replacement)) = original_hits.into_iter().next() {
        return RuleMatch::Original {
            range,
            replacement: Cow::Owned(replacement),
        };
    }
    let (version, range, replacement) = patched_hits.into_iter().next().unwrap();
    if version == HANDSHAKE_CURRENT_VERSION {
        RuleMatch::PatchedCurrent
    } else {
        RuleMatch::PatchedOlder {
            range,
            replacement: Cow::Owned(replacement),
        }
    }
}

fn render_handshake_replacement(parts: &HandshakeCallParts<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(280);
    out.extend_from_slice(b"(");
    out.extend_from_slice(HANDSHAKE_MARKER_PREFIX);
    out.extend_from_slice(HANDSHAKE_CURRENT_VERSION.to_string().as_bytes());
    out.extend_from_slice(b"*/async()=>{for(let __cs_a=0;;__cs_a++)try{return await ");
    out.extend_from_slice(parts.timeout_fn);
    out.extend_from_slice(b"(");
    out.extend_from_slice(parts.client_ident);
    out.extend_from_slice(b".getInfo(),Math.max(__cs_a===0?");
    out.extend_from_slice(HANDSHAKE_FIRST_TIMEOUT_MS);
    out.extend_from_slice(b":");
    out.extend_from_slice(HANDSHAKE_RETRY_TIMEOUT_MS);
    out.extend_from_slice(b",");
    out.extend_from_slice(parts.orig_timeout_expr);
    out.extend_from_slice(b"),");
    out.extend_from_slice(parts.info_literal);
    out.extend_from_slice(b",");
    out.extend_from_slice(parts.meta_obj);
    out.extend_from_slice(b")}catch(__cs_e){if(__cs_a>=1||");
    out.extend_from_slice(parts.client_ident);
    out.extend_from_slice(b"?.closed)throw __cs_e;await new Promise(__cs_r=>setTimeout(__cs_r,");
    out.extend_from_slice(HANDSHAKE_RETRY_DELAY_MS);
    out.extend_from_slice(b"))}})()");
    out
}

fn parse_original_handshake_at(
    bytes: &[u8],
    info_start: usize,
    info_end: usize,
) -> Option<(Range<usize>, HandshakeCallParts<'_>)> {
    let (meta_obj, call_end) = parse_handshake_tail(bytes, info_end)?;

    let comma_before_info = skip_ascii_ws_back(bytes, info_start)?;
    if bytes[comma_before_info - 1] != b',' {
        return None;
    }
    let timeout_end = skip_ascii_ws_back(bytes, comma_before_info - 1)?;
    let mut timeout_start = timeout_end;
    while timeout_start > 0 && is_simple_timeout_byte(bytes[timeout_start - 1]) {
        timeout_start -= 1;
    }
    if timeout_start == timeout_end {
        return None;
    }
    let orig_timeout_expr = &bytes[timeout_start..timeout_end];
    let (call_start, timeout_fn, client_ident) =
        parse_handshake_head_before_timeout(bytes, timeout_start)?;

    Some((
        call_start..call_end,
        HandshakeCallParts {
            timeout_fn,
            client_ident,
            orig_timeout_expr,
            info_literal: &bytes[info_start..info_end],
            meta_obj,
        },
    ))
}

fn parse_patched_handshake_at(
    bytes: &[u8],
    marker_pos: usize,
) -> Option<(u32, Range<usize>, Vec<u8>)> {
    let before_marker = skip_ascii_ws_back(bytes, marker_pos)?;
    if bytes[before_marker - 1] != b'(' {
        return None;
    }
    let open_paren = before_marker - 1;
    let (version, after_marker) = parse_marker_version(bytes, marker_pos, HANDSHAKE_MARKER_PREFIX)?;
    let after_iife_paren = parse_balanced_parens_end(bytes, open_paren)?;
    let invoke_open = skip_ascii_ws(bytes, after_iife_paren);
    if bytes.get(invoke_open).copied() != Some(b'(') {
        return None;
    }
    let invoke_close = skip_ascii_ws(bytes, invoke_open + 1);
    if bytes.get(invoke_close).copied() != Some(b')') {
        return None;
    }
    let full_end = invoke_close + 1;

    let body = &bytes[after_marker..(after_iife_paren - 1)];
    let rel_info = memmem::find(body, HANDSHAKE_INFO_LABEL)?;
    let info_abs = after_marker + rel_info;
    if info_abs == 0 {
        return None;
    }
    let quote = bytes[info_abs - 1];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let end_quote = info_abs + HANDSHAKE_INFO_LABEL.len();
    if bytes.get(end_quote).copied() != Some(quote) {
        return None;
    }
    let info_start = info_abs - 1;
    let info_end = end_quote + 1;
    let (meta_obj, _) = parse_handshake_tail(bytes, info_end)?;

    let comma_before_info = skip_ascii_ws_back(bytes, info_start)?;
    if bytes[comma_before_info - 1] != b',' {
        return None;
    }
    let math_close = skip_ascii_ws_back(bytes, comma_before_info - 1)?;
    if bytes[math_close - 1] != b')' {
        return None;
    }
    let orig_timeout_end = skip_ascii_ws_back(bytes, math_close - 1)?;
    let mut orig_timeout_start = orig_timeout_end;
    while orig_timeout_start > after_marker && is_simple_timeout_byte(bytes[orig_timeout_start - 1])
    {
        orig_timeout_start -= 1;
    }
    if orig_timeout_start == orig_timeout_end {
        return None;
    }
    let orig_timeout_expr = &bytes[orig_timeout_start..orig_timeout_end];
    let math_open = find_matching_open_paren_back(bytes, math_close - 1, after_marker)?;
    let math_name_end = skip_ascii_ws_back(bytes, math_open)?;
    let math_max = b"Math.max";
    if math_name_end < after_marker + math_max.len()
        || &bytes[math_name_end - math_max.len()..math_name_end] != math_max
    {
        return None;
    }
    let math_start = math_name_end - math_max.len();
    let (_, timeout_fn, client_ident) = parse_handshake_head_before_timeout(bytes, math_start)?;

    let parts = HandshakeCallParts {
        timeout_fn,
        client_ident,
        orig_timeout_expr,
        info_literal: &bytes[info_start..info_end],
        meta_obj,
    };
    Some((
        version,
        open_paren..full_end,
        render_handshake_replacement(&parts),
    ))
}

fn parse_handshake_tail(bytes: &[u8], info_end: usize) -> Option<(&[u8], usize)> {
    let comma = skip_ascii_ws(bytes, info_end);
    if bytes.get(comma).copied() != Some(b',') {
        return None;
    }
    let meta_start = skip_ascii_ws(bytes, comma + 1);
    let meta_end = parse_flat_object_end(bytes, meta_start)?;
    let meta_obj = &bytes[meta_start..meta_end];
    if memmem::find(meta_obj, b"reason").is_none()
        || memmem::find(meta_obj, b"browser_connect_failed").is_none()
        || memmem::find(meta_obj, b"stage").is_none()
        || memmem::find(meta_obj, b"connect").is_none()
    {
        return None;
    }
    let close_paren = skip_ascii_ws(bytes, meta_end);
    if bytes.get(close_paren).copied() != Some(b')') {
        return None;
    }
    Some((meta_obj, close_paren + 1))
}

fn parse_handshake_head_before_timeout(
    bytes: &[u8],
    timeout_start: usize,
) -> Option<(usize, &[u8], &[u8])> {
    let comma_before_timeout = skip_ascii_ws_back(bytes, timeout_start)?;
    if bytes[comma_before_timeout - 1] != b',' {
        return None;
    }
    let close_get_info = skip_ascii_ws_back(bytes, comma_before_timeout - 1)?;
    if bytes[close_get_info - 1] != b')' {
        return None;
    }
    let open_get_info = skip_ascii_ws_back(bytes, close_get_info - 1)?;
    if bytes[open_get_info - 1] != b'(' {
        return None;
    }
    let get_info_end = skip_ascii_ws_back(bytes, open_get_info - 1)?;
    let get_info = b"getInfo";
    if get_info_end < get_info.len()
        || &bytes[get_info_end - get_info.len()..get_info_end] != get_info
    {
        return None;
    }
    let dot_pos = skip_ascii_ws_back(bytes, get_info_end - get_info.len())?;
    if bytes[dot_pos - 1] != b'.' {
        return None;
    }
    let client_end = skip_ascii_ws_back(bytes, dot_pos - 1)?;
    let mut client_start = client_end;
    while client_start > 0 && is_js_ident_continue(bytes[client_start - 1]) {
        client_start -= 1;
    }
    let client_ident = &bytes[client_start..client_end];
    if !is_valid_js_ident(client_ident) {
        return None;
    }
    let open_call = skip_ascii_ws_back(bytes, client_start)?;
    if bytes[open_call - 1] != b'(' {
        return None;
    }
    let fn_end = skip_ascii_ws_back(bytes, open_call - 1)?;
    let mut fn_start = fn_end;
    while fn_start > 0 && is_js_ident_continue(bytes[fn_start - 1]) {
        fn_start -= 1;
    }
    let timeout_fn = &bytes[fn_start..fn_end];
    if !is_valid_js_ident(timeout_fn) {
        return None;
    }
    Some((fn_start, timeout_fn, client_ident))
}

fn parse_marker_version(bytes: &[u8], start: usize, prefix: &[u8]) -> Option<(u32, usize)> {
    if bytes.get(start..start + prefix.len()) != Some(prefix) {
        return None;
    }
    let mut cursor = start + prefix.len();
    let digits_start = cursor;
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
        cursor += 1;
    }
    if cursor == digits_start {
        return None;
    }
    let version = std::str::from_utf8(&bytes[digits_start..cursor])
        .ok()?
        .parse::<u32>()
        .ok()?;
    if bytes.get(cursor..cursor + 2) != Some(b"*/") {
        return None;
    }
    Some((version, cursor + 2))
}

fn parse_string_array_items(bytes: &[u8], open_bracket: usize) -> Option<(Vec<&[u8]>, usize)> {
    if bytes.get(open_bracket).copied() != Some(b'[') {
        return None;
    }
    let mut cursor = skip_ascii_ws(bytes, open_bracket + 1);
    let mut items = Vec::new();
    while cursor < bytes.len() {
        if bytes[cursor] == b']' {
            return Some((items, cursor + 1));
        }
        let end = parse_quoted_string_end(bytes, cursor)?;
        items.push(&bytes[(cursor + 1)..(end - 1)]);
        cursor = skip_ascii_ws(bytes, end);
        if bytes.get(cursor).copied() == Some(b',') {
            cursor = skip_ascii_ws(bytes, cursor + 1);
            continue;
        }
        if bytes.get(cursor).copied() == Some(b']') {
            return Some((items, cursor + 1));
        }
        return None;
    }
    None
}

fn skip_string_array(bytes: &[u8], open_bracket: usize) -> Option<usize> {
    parse_string_array_items(bytes, open_bracket).map(|(_, end)| end)
}

fn parse_quoted_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = *bytes.get(start)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut cursor = start + 1;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte == b'\\' {
            cursor += 2;
            continue;
        }
        if byte == b'\n' || byte == b'\r' {
            return None;
        }
        if byte == quote {
            return Some(cursor + 1);
        }
        cursor += 1;
    }
    None
}

fn is_escaped_byte(bytes: &[u8], index: usize) -> bool {
    let mut backslashes = 0usize;
    let mut cursor = index;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        backslashes += 1;
        cursor -= 1;
    }
    backslashes % 2 == 1
}

fn skip_ascii_ws(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

fn skip_ascii_ws_back(bytes: &[u8], mut idx: usize) -> Option<usize> {
    while idx > 0 && bytes[idx - 1].is_ascii_whitespace() {
        idx -= 1;
    }
    if idx == 0 {
        None
    } else {
        Some(idx)
    }
}

fn is_js_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_js_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn is_valid_js_ident(ident: &[u8]) -> bool {
    let Some(&first) = ident.first() else {
        return false;
    };
    is_js_ident_start(first) && ident.iter().all(|&byte| is_js_ident_continue(byte))
}

fn is_simple_timeout_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'.')
}

fn parse_flat_object_end(bytes: &[u8], open_brace: usize) -> Option<usize> {
    if bytes.get(open_brace).copied() != Some(b'{') {
        return None;
    }
    let mut cursor = open_brace + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'"' | b'\'' => {
                cursor = parse_quoted_string_end(bytes, cursor)?;
            }
            b'{' => return None,
            b'}' => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    None
}

fn parse_balanced_parens_end(bytes: &[u8], open_paren: usize) -> Option<usize> {
    if bytes.get(open_paren).copied() != Some(b'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut cursor = open_paren;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'"' | b'\'' => {
                cursor = parse_quoted_string_end(bytes, cursor)?;
            }
            b'/' if bytes.get(cursor + 1).copied() == Some(b'*') => {
                let end_rel = memmem::find(&bytes[(cursor + 2)..], b"*/")?;
                cursor = cursor + 2 + end_rel + 2;
            }
            b'(' => {
                depth += 1;
                cursor += 1;
            }
            b')' => {
                depth = depth.checked_sub(1)?;
                cursor += 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            _ => cursor += 1,
        }
    }
    None
}

fn find_matching_open_paren_back(
    bytes: &[u8],
    close_paren: usize,
    min_start: usize,
) -> Option<usize> {
    if bytes.get(close_paren).copied() != Some(b')') {
        return None;
    }
    let mut depth = 0usize;
    let mut cursor = close_paren + 1;
    while cursor > min_start {
        cursor -= 1;
        match bytes[cursor] {
            b')' => depth += 1,
            b'(' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            _ => {}
        }
    }
    None
}
