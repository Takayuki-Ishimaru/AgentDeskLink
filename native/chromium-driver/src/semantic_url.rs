use std::cell::RefCell;

use url::Url;

use crate::scope::Scope;

thread_local! {
    /// The navigation rule of the session whose capture is being read on this thread. It is set
    /// by every capture (`Chromium::capture_live_dom`) right before its rows are built, to the
    /// session's scope or to nothing, so a row can only ever name a destination its own session
    /// may open. Without it (a pinned or strict session, a unit test) links stay same-origin.
    static REACH: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

/// Binds the cross-origin link rule for the rows built next on this thread.
pub(crate) fn bind_reach(scope: Option<&Scope>) {
    REACH.with(|slot| *slot.borrow_mut() = scope.filter(|scope| scope.crosses()).cloned());
}

/// Whether a link to another origin is one the session may follow (see `cross_origin`).
fn reachable(target: &Url) -> bool {
    REACH.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|scope| scope.route_navigation(target.as_str()).is_ok())
    })
}

pub(crate) fn link_destination(document: &Url, href: &str) -> Option<Url> {
    if href.is_empty()
        || href.len() > 4096
        || href.trim() != href
        || href.contains(['#', '\\'])
        || href.chars().any(char::is_control)
    {
        return None;
    }
    let target = if let Some(authority) = href.strip_prefix("//") {
        // Validate the spelling before resolving. URL normalization otherwise hides
        // aliases for e.g. an expressly allowed literal loopback address.
        validate_authority(authority)?;
        crate::scope::parse(&format!("{}:{href}", document.scheme())).ok()?
    } else if href
        .split(['/', '?'])
        .next()
        .is_some_and(|segment| segment.contains(':'))
    {
        let authority = href
            .strip_prefix("http://")
            .or_else(|| href.strip_prefix("https://"))?;
        validate_authority(authority)?;
        crate::scope::parse(href).ok()?
    } else {
        document.join(href).ok()?
    };
    let target = crate::scope::parse(target.as_str()).ok()?;
    if target.origin() != document.origin() && !reachable(&target) {
        return None;
    }
    Some(target)
}

fn validate_authority(url: &str) -> Option<()> {
    let authority = url.split(['/', '?']).next()?;
    (!authority.is_empty()
        && !authority.contains(['@', '%'])
        && !authority.chars().any(char::is_whitespace))
    .then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_url_preserves_relative_and_canonical_destinations() {
        let document = Url::parse("https://example.com/area/page").unwrap();
        for (href, expected) in [
            ("../story", "https://example.com/story"),
            (
                "?key=https://value.example",
                "https://example.com/area/page?key=https://value.example",
            ),
            ("https://example.com:443/a%23b", "https://example.com/a%23b"),
            ("//example.com/path", "https://example.com/path"),
        ] {
            assert_eq!(
                link_destination(&document, href).unwrap().as_str(),
                expected
            );
        }
        let loopback = Url::parse("http://[::1]:8123/").unwrap();
        assert_eq!(
            link_destination(&loopback, "//[::1]:8123/next")
                .unwrap()
                .as_str(),
            "http://[::1]:8123/next"
        );
    }

    #[test]
    fn semantic_url_rejects_credential_scheme_or_origin_changes() {
        let document = Url::parse("https://example.com/").unwrap();
        for href in [
            "https://@example.com/x",
            "//someone@example.com/x",
            "https://example.com:81/",
            "http://example.com/x",
            "https://example.org/",
            "mailto:local@example.com",
            "javascript:0",
            "https:/example.com/",
            ":bad",
        ] {
            assert!(link_destination(&document, href).is_none(), "{href}");
        }
    }

    #[test]
    fn semantic_url_rejects_ambiguous_authorities_and_local_fragments() {
        let document = Url::parse("http://127.0.0.1/").unwrap();
        for href in [
            "",
            "#",
            "/x#",
            "/next#anchor",
            "///127.0.0.1/next",
            "//2130706433/next",
            "http://127.1/next",
            "http://%31%32%37.0.0.1/next",
            " /x",
            "/x\t",
            "\\x",
        ] {
            assert!(link_destination(&document, href).is_none(), "{href}");
        }
        assert!(link_destination(&document, &"a".repeat(4097)).is_none());
    }

    #[test]
    fn semantic_url_names_another_origin_only_inside_the_bound_navigation_reach() {
        let document = Url::parse("https://example.com/").unwrap();
        let options = crate::BrowserOptions {
            allowed_origins: vec!["https://example.com".into()],
            ..Default::default()
        };
        let mut redirect_only = Scope::new(&options).unwrap();
        redirect_only
            .admit_navigation(&["https://www.example.com".into()], false, false)
            .unwrap();
        bind_reach(Some(&redirect_only));
        assert!(link_destination(&document, "https://www.example.com/x").is_none());
        let mut direct = Scope::new(&options).unwrap();
        direct.admit_navigation(&["https://www.example.com".into()], false, true).unwrap();
        bind_reach(Some(&direct));
        assert_eq!(
            link_destination(&document, "https://www.example.com/x?y=1").unwrap().as_str(),
            "https://www.example.com/x?y=1"
        );
        assert_eq!(
            link_destination(&document, "//www.example.com/x").unwrap().as_str(),
            "https://www.example.com/x"
        );
        for href in [
            "https://other.example/",
            "http://www.example.com/",
            "https://user@www.example.com/",
            "https://www.example.com/x#part",
            "mailto:local@www.example.com",
        ] {
            assert!(link_destination(&document, href).is_none(), "{href}");
        }
        let mut any = Scope::new(&options).unwrap();
        any.admit_navigation(&[], true, true).unwrap();
        bind_reach(Some(&any));
        assert!(link_destination(&document, "https://other.example/").is_some());
        for href in ["http://127.0.0.1/", "http://10.0.0.1/", "http://169.254.169.254/latest"] {
            assert!(link_destination(&document, href).is_none(), "{href}");
        }
        // The rule belongs to one capture: the next session's capture replaces it.
        bind_reach(Some(&Scope::new(&options).unwrap()));
        assert!(link_destination(&document, "https://other.example/").is_none());
        bind_reach(None);
        assert!(link_destination(&document, "https://www.example.com/x").is_none());
    }
}
