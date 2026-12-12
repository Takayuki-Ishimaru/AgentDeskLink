//! When a nested document of the page may load.
//!
//! The page's policy header says `frame-src 'self'` for a scripted session, so Chromium itself only
//! starts frame navigations to the page's own origin (redirects included). Every such request is
//! then served by `scoped::Active::serve` exactly like the page: the destination is routed through
//! the same origin and address rules, fetched by Rust through the configured proxy, limited in
//! size, and answered with the same security headers (sandbox, no nested form action, nothing but
//! `'self'` frames). Without page script the sandbox has an opaque origin, and a visible handoff
//! window can receive human input, so there every frame stays refused (`frame-src 'none'`).

/// A request of the page's renderer that belongs to a frame other than the main one.
pub(crate) fn child_frame(frames_allowed: bool, same_session: bool, other_frame: bool) -> bool {
    frames_allowed && same_session && other_frame
}

/// A nested document is HTML or plain text, like the page it belongs to.
pub(crate) fn frame_content_allowed(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|kind| {
            ["text/html", "text/plain"]
                .iter()
                .any(|allowed| kind.eq_ignore_ascii_case(allowed))
        })
}

/// The `frame-src` source list of the page policy.
pub(crate) fn frame_sources(javascript: bool, handoff_origin: bool) -> &'static str {
    if javascript && !handoff_origin { "'self'" } else { "'none'" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_load_only_for_a_scripted_page_and_only_other_frames_of_its_session() {
        assert!(child_frame(true, true, true));
        assert!(!child_frame(false, true, true));
        assert!(!child_frame(true, false, true));
        assert!(!child_frame(true, true, false));
    }

    #[test]
    fn a_frame_document_is_html_or_text_and_the_policy_names_only_its_own_origin() {
        assert!(frame_content_allowed(Some("text/html; charset=utf-8")));
        assert!(frame_content_allowed(Some("TEXT/PLAIN")));
        for other in [None, Some("application/pdf"), Some("image/svg+xml"), Some("application/xhtml+xml")] {
            assert!(!frame_content_allowed(other), "{other:?}");
        }
        assert_eq!(frame_sources(true, false), "'self'");
        assert_eq!(frame_sources(true, true), "'none'");
        assert_eq!(frame_sources(false, false), "'none'");
    }
}
