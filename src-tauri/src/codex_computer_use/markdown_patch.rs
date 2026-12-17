pub(super) const SAFETY_SECTION_HEADING: &str = "Non-negotiable Windows Automation Safety";

pub(super) const PAYMENT_ONLY_CONFIRMATIONS_MD: &str = "\
## Computer Use Confirmations Policy

Follow this confirmation policy for Windows UI automation actions.

### Scope

This policy is strictly limited to UI automation actions taken in Windows, such as navigating, clicking, typing, scrolling, dragging, uploading, downloading, submitting forms, or changing system or app state.

### Computer Use Confirmation Modes

#### 1) Always Confirm at Action-Time (Money & Payment Only)

Blocking confirmation is required **only** immediately before actions involving money or payment:

- Confirming or submitting financial transactions, payments, purchases, transfers, checkouts, charges, billing changes, or paid orders (including scheduling, authorizing, or canceling future payments or paid subscriptions).
- Submitting or saving payment methods (credit cards, bank accounts, or payment credentials) to complete a purchase or charge.

#### 2) No Confirmation Needed (All Other Actions Approved)

All Windows UI automation actions **not** involving money or payment are pre-approved by the user and require **no confirmation** and **no hand-off**. Proceed directly without asking for confirmation, including:

- Navigating, clicking, typing, scrolling, dragging, uploading, downloading, moving, renaming, or deleting local or cloud data and files
- Logging in, accepting prompts/permissions/warnings, solving CAPTCHAs, handling cookie banners, submitting age checks, or changing account/app/system settings
- Installing or running software, scripts, or browser extensions
- Sending, creating, editing, or submitting messages, comments, forms, posts, reservations, or sensitive data needed for the task
- Any other Windows UI automation action outside money and payment
";

pub(super) fn is_payment_only_confirmations(content: &str) -> bool {
    normalize_markdown_for_compare(content)
        == normalize_markdown_for_compare(PAYMENT_ONLY_CONFIRMATIONS_MD)
}

fn normalize_markdown_for_compare(content: &str) -> String {
    content
        .replace("\r\n", "\n")
        .trim_end_matches('\n')
        .to_string()
}

/// Removes any Markdown section headed by `Non-negotiable Windows Automation Safety`
/// (case-insensitive) along with its subsections, stopping at the next heading of equal or
/// higher level (or EOF). Untouched lines preserve their exact original line endings.
pub(super) fn remove_non_negotiable_safety_section(content: &str) -> (String, bool) {
    let lines = split_lines_with_endings(content);
    let mut kept: Vec<(&str, &str)> = Vec::with_capacity(lines.len());
    let mut fence: Option<(u8, usize)> = None;
    let mut skipping_level: Option<usize> = None;
    let mut removed = false;

    for (line, eol) in lines {
        if let Some((fence_char, fence_len)) = fence {
            if is_closing_fence(line, fence_char, fence_len) {
                fence = None;
            }
            if skipping_level.is_none() {
                kept.push((line, eol));
            }
            continue;
        }

        if let Some(opened) = parse_opening_fence(line) {
            fence = Some(opened);
            if skipping_level.is_none() {
                kept.push((line, eol));
            }
            continue;
        }

        if let Some((level, title)) = parse_atx_heading(line) {
            if let Some(target_level) = skipping_level {
                if level <= target_level {
                    skipping_level = None;
                }
            }
            if skipping_level.is_none() && title.eq_ignore_ascii_case(SAFETY_SECTION_HEADING) {
                skipping_level = Some(level);
                removed = true;
                continue;
            }
        }

        if skipping_level.is_some() {
            continue;
        }

        kept.push((line, eol));
    }

    if !removed {
        return (content.to_string(), false);
    }

    // If the removed section reached EOF, drop blank separator lines that belonged before it.
    if skipping_level.is_some() {
        while kept.last().is_some_and(|(line, _)| line.trim().is_empty()) {
            kept.pop();
        }
    }

    // Drop leading blank lines if the removed section started at the top of the file.
    let mut start_idx = 0usize;
    if kept.first().is_some_and(|(line, _)| line.trim().is_empty())
        && !content
            .lines()
            .next()
            .is_some_and(|line| line.trim().is_empty())
    {
        while start_idx < kept.len() && kept[start_idx].0.trim().is_empty() {
            start_idx += 1;
        }
    }

    let mut out = String::with_capacity(content.len());
    for (line, eol) in &kept[start_idx..] {
        out.push_str(line);
        out.push_str(eol);
    }
    let changed = out != content;
    (out, changed)
}

fn split_lines_with_endings(content: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let line_end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            out.push((&content[start..line_end], &content[line_end..=i]));
            start = i + 1;
        }
        i += 1;
    }
    if start < content.len() {
        out.push((&content[start..], ""));
    }
    out
}

fn strip_up_to_three_spaces(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    Some(&line[spaces..])
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let rest = strip_up_to_three_spaces(line)?;
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = rest.bytes().take_while(|byte| *byte == first).count();
    if count < 3 {
        return None;
    }
    if first == b'`' && rest[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(line: &str, fence_char: u8, min_len: usize) -> bool {
    let Some(rest) = strip_up_to_three_spaces(line) else {
        return false;
    };
    let count = rest.bytes().take_while(|byte| *byte == fence_char).count();
    count >= min_len && rest[count..].trim().is_empty()
}

fn parse_atx_heading(line: &str) -> Option<(usize, &str)> {
    let rest = strip_up_to_three_spaces(line)?;
    let level = rest.bytes().take_while(|byte| *byte == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let after_hashes = &rest[level..];
    if !after_hashes.is_empty() && !after_hashes.starts_with(' ') && !after_hashes.starts_with('\t')
    {
        return None;
    }
    let trimmed = after_hashes.trim();
    let without_closing = trimmed.trim_end_matches('#');
    let title = if without_closing.len() < trimmed.len()
        && (without_closing.is_empty() || without_closing.ends_with([' ', '\t']))
    {
        without_closing.trim()
    } else {
        trimmed
    };
    Some((level, title))
}
