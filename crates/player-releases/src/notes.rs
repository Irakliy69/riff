/// Maximum lookahead in bytes when identifying an inline HTML tag.
const MAX_HTML_TAG_LOOKAHEAD: usize = 512;

/// Converts raw GitHub Release notes (Markdown / HTML) into sanitized, bounded plain text.
///
/// - Strips control characters (including ANSI escapes and NUL), Unicode bidirectional
///   override characters, zero-width spoofing characters, HTML comments, `<script>`/`<style>`
///   blocks, and HTML tags.
/// - Simplifies common Markdown syntax (headings, blockquotes, fenced code markers,
///   bullet prefixes, `[label](url)` links, `**bold**`, `~~strike~~`, and `` `code` ``)
///   without mangling filenames such as `Riff_0.2.0_amd64.deb` or globs like `*.deb`.
/// - Collapses redundant blank lines and truncates cleanly on a Unicode scalar boundary
///   to at most `max_chars` characters (appending `'…'` when truncated).
#[must_use]
pub fn sanitize_notes(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 || raw.is_empty() {
        return String::new();
    }

    let stripped_html = strip_html_and_controls(raw, max_chars);
    if stripped_html.is_empty() {
        return String::new();
    }

    let cap = max_chars.saturating_mul(2).min(8192);
    let mut out = String::with_capacity(cap);
    let mut out_chars = 0usize;
    let mut pending_blank_line = false;
    let mut in_code_fence = false;

    for raw_line in stripped_html.split('\n') {
        let trimmed_start = raw_line.trim_start_matches(' ');
        if is_code_fence(trimmed_start) {
            in_code_fence = !in_code_fence;
            continue;
        }

        let cleaned_line = if in_code_fence {
            raw_line.trim_end_matches(' ').to_owned()
        } else {
            clean_markdown_line(raw_line)
        };

        if cleaned_line.is_empty() {
            if !out.is_empty() {
                pending_blank_line = true;
            }
            continue;
        }

        if pending_blank_line {
            if push_bounded_str(&mut out, &mut out_chars, "\n\n", max_chars) {
                return truncate_with_ellipsis(&out, max_chars);
            }
            pending_blank_line = false;
        } else if !out.is_empty() && push_bounded_str(&mut out, &mut out_chars, "\n", max_chars) {
            return truncate_with_ellipsis(&out, max_chars);
        }

        if push_bounded_str(&mut out, &mut out_chars, &cleaned_line, max_chars) {
            return truncate_with_ellipsis(&out, max_chars);
        }
    }

    if out_chars > max_chars {
        truncate_with_ellipsis(&out, max_chars)
    } else {
        out
    }
}

/// Appends `segment` into `out` while tracking `out_chars`.
/// Returns `true` as soon as `out_chars > max_chars` so callers can stop scanning early.
fn push_bounded_str(
    out: &mut String,
    out_chars: &mut usize,
    segment: &str,
    max_chars: usize,
) -> bool {
    for ch in segment.chars() {
        out.push(ch);
        *out_chars += 1;
        if *out_chars > max_chars {
            return true;
        }
    }
    false
}

fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }

    let keep = max_chars - 1;
    let mut prefix: String = text.chars().take(keep).collect();
    let trimmed_len = prefix.trim_end().len();
    prefix.truncate(trimmed_len);
    prefix.push('…');
    prefix
}

fn is_forbidden_char(ch: char) -> bool {
    if ch == '\n' {
        return false;
    }
    if ch.is_control() {
        return true;
    }
    matches!(
        ch,
        '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn strip_html_and_controls(raw: &str, max_chars: usize) -> String {
    // Allow generous slack for markdown syntax before final `max_chars` bound so we still
    // avoid allocating large buffers when a 900 KiB release body is supplied.
    let raw_char_budget = max_chars.saturating_mul(6).saturating_add(256);
    let mut out = String::with_capacity(max_chars.min(4096));
    let mut emitted_chars = 0usize;
    let bytes = raw.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() && emitted_chars <= raw_char_budget {
        let b = bytes[idx];
        if b == b'\r' {
            idx += 1;
            if idx < bytes.len() && bytes[idx] == b'\n' {
                idx += 1;
            }
            out.push('\n');
            emitted_chars += 1;
            continue;
        }
        if b == b'\t' {
            idx += 1;
            out.push(' ');
            emitted_chars += 1;
            continue;
        }
        if b == b'<'
            && let Some((advance, replacement)) = try_consume_html(&raw[idx..])
        {
            idx += advance;
            if let Some(ch) = replacement {
                out.push(ch);
                emitted_chars += 1;
            }
            continue;
        }

        let ch = raw[idx..].chars().next().unwrap_or('\u{FFFD}');
        idx += ch.len_utf8();
        if matches!(ch, '\u{2028}' | '\u{2029}') {
            out.push('\n');
            emitted_chars += 1;
        } else if !is_forbidden_char(ch) {
            out.push(ch);
            emitted_chars += 1;
        }
    }

    out
}

/// Attempts to consume an HTML comment, `<script>`/`<style>` element, or inline HTML tag
/// starting at `slice` (which begins with `'<'`).
fn try_consume_html(slice: &str) -> Option<(usize, Option<char>)> {
    let bytes = slice.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' {
        return None;
    }

    // HTML comment: `<!-- ... -->`
    if let Some(after_open) = slice.strip_prefix("<!--") {
        return match after_open.find("-->") {
            Some(end) => Some((4 + end + 3, None)),
            None => Some((slice.len(), None)),
        };
    }

    // Markup declarations like `<!DOCTYPE ...>`
    if bytes[1] == b'!' && (bytes[2].is_ascii_alphabetic() || bytes[2] == b'[') {
        let search_window = &slice[..slice.floor_char_boundary(MAX_HTML_TAG_LOOKAHEAD)];
        if let Some(gt) = search_window.find('>') {
            return Some((gt + 1, None));
        }
        return None;
    }

    // Standard opening `<tag...>` or closing `</tag>`
    let (is_closing, name_start) = if bytes[1] == b'/' {
        (true, 2)
    } else {
        (false, 1)
    };

    if name_start >= bytes.len() || !bytes[name_start].is_ascii_alphabetic() {
        return None;
    }

    let mut name_end = name_start;
    while name_end < bytes.len()
        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
    {
        name_end += 1;
    }

    let tag_name = &slice[name_start..name_end];
    if name_end >= bytes.len()
        || !matches!(bytes[name_end], b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')
    {
        return None;
    }

    let window = &slice[..slice.floor_char_boundary(MAX_HTML_TAG_LOOKAHEAD)];
    let gt_pos = window.get(name_end..)?.find('>')? + name_end;
    // Reject if another `<` appeared before `>` (not a simple tag).
    if window[1..gt_pos].contains('<') {
        return None;
    }

    let self_closing = window[..gt_pos].trim_end().ends_with('/');

    // Strip full `<script>...</script>` and `<style>...</style>` blocks.
    if !is_closing
        && !self_closing
        && (tag_name.eq_ignore_ascii_case("script") || tag_name.eq_ignore_ascii_case("style"))
    {
        let after_open = &slice[gt_pos + 1..];
        let close_needle = if tag_name.eq_ignore_ascii_case("script") {
            "</script"
        } else {
            "</style"
        };
        if let Some(close_idx) = find_ascii_case_insensitive(after_open, close_needle) {
            let after_close = &after_open[close_idx + close_needle.len()..];
            if let Some(close_gt) = after_close.find('>') {
                return Some((
                    gt_pos + 1 + close_idx + close_needle.len() + close_gt + 1,
                    None,
                ));
            }
        }
        return Some((slice.len(), None));
    }

    let breaks_line = tag_name.eq_ignore_ascii_case("br")
        || tag_name.eq_ignore_ascii_case("hr")
        || (is_closing
            && (tag_name.eq_ignore_ascii_case("p")
                || tag_name.eq_ignore_ascii_case("div")
                || tag_name.eq_ignore_ascii_case("li")
                || tag_name.eq_ignore_ascii_case("tr")
                || matches!(
                    tag_name.to_ascii_lowercase().as_str(),
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                )));

    Some((gt_pos + 1, breaks_line.then_some('\n')))
}

fn find_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

fn is_code_fence(trimmed: &str) -> bool {
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        if b == b' ' {
            continue;
        }
        if matches!(b, b'-' | b'*' | b'_') && (marker.is_none() || marker == Some(b)) {
            marker = Some(b);
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn clean_markdown_line(raw_line: &str) -> String {
    let mut line = raw_line.trim();
    if line.is_empty() || is_horizontal_rule(line) {
        return String::new();
    }

    // Strip leading blockquote prefixes (`> `).
    while let Some(rest) = line.strip_prefix('>') {
        line = rest.trim_start_matches(' ');
    }

    // Strip ATX heading markers (`#`..`######` followed by space).
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&hashes) {
        let after = &line[hashes..];
        if after.is_empty() || after.starts_with(' ') {
            line = after.trim();
            // Strip optional closing ATX hashes (` ##`).
            let trimmed_end = line.trim_end_matches('#');
            if trimmed_end.is_empty() || trimmed_end.ends_with(' ') {
                line = trimmed_end.trim_end();
            }
        }
    }

    // Normalize top-level list bullet prefixes (`* item` / `+ item` -> `- item`).
    let (bullet_prefix, content) = if let Some(rest) = line
        .strip_prefix("* ")
        .or_else(|| line.strip_prefix("+ "))
        .or_else(|| line.strip_prefix("- "))
    {
        ("- ", rest.trim_start())
    } else {
        ("", line)
    };

    let inline = strip_inline_markdown(content);
    let inline_trimmed = inline.trim();
    if inline_trimmed.is_empty() {
        return String::new();
    }

    if bullet_prefix.is_empty() {
        inline_trimmed.to_owned()
    } else {
        let mut s = String::with_capacity(bullet_prefix.len() + inline_trimmed.len());
        s.push_str(bullet_prefix);
        s.push_str(inline_trimmed);
        s
    }
}

fn strip_inline_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Markdown image `![alt](url)` or link `[label](url)`
        if bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if let Some((consumed, label)) = try_parse_markdown_link(&input[i + 1..]) {
                out.push_str(&strip_inline_emphasis(label));
                i += 1 + consumed;
                continue;
            }
        } else if bytes[i] == b'['
            && let Some((consumed, label)) = try_parse_markdown_link(&input[i..])
        {
            out.push_str(&strip_inline_emphasis(label));
            i += consumed;
            continue;
        }

        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }

    strip_inline_emphasis(&out)
}

fn try_parse_markdown_link(slice: &str) -> Option<(usize, &str)> {
    // Keep repeated unmatched opening brackets from causing quadratic work.
    let bytes = &slice.as_bytes()[..slice.len().min(1024)];
    if bytes.first().copied() != Some(b'[') {
        return None;
    }

    let mut depth = 0usize;
    let mut close_bracket = None;
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_bracket = Some(idx);
                    break;
                }
            }
            _ => {}
        }
        idx += 1;
    }

    let close_bracket = close_bracket?;
    let after_bracket = close_bracket + 1;
    if after_bracket >= bytes.len() || bytes[after_bracket] != b'(' {
        return None;
    }

    let mut paren_depth = 0usize;
    let mut close_paren = None;
    let mut j = after_bracket;
    while j < bytes.len() {
        match bytes[j] {
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    close_paren = Some(j);
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }

    let close_paren = close_paren?;
    let label = &slice[1..close_bracket];
    Some((close_paren + 1, label))
}

fn strip_inline_emphasis(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Inline code backticks
        if bytes[i] == b'`' {
            i += 1;
            continue;
        }
        // Paired `**` or `~~`
        if i + 1 < bytes.len()
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'~' && bytes[i + 1] == b'~'))
        {
            i += 2;
            continue;
        }

        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}
