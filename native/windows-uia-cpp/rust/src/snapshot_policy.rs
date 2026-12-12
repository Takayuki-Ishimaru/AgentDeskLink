const PUBLIC_TEXT_LIMIT: usize = 512;

/// The private, complete state of one observed element.
pub(crate) struct SnapshotElement<'a> {
    pub(crate) identity: &'a [u8],
    pub(crate) automation_id: &'a [u8],
    pub(crate) role: &'a [u8],
    pub(crate) name: &'a [u8],
    pub(crate) value: &'a [u8],
    pub(crate) enabled: bool,
    pub(crate) has_checked: bool,
    pub(crate) checked: bool,
    pub(crate) has_selected: bool,
    pub(crate) selected: bool,
    pub(crate) sensitive: bool,
    pub(crate) is_password: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SnapshotProjection {
    pub(crate) name_bytes: usize,
    pub(crate) value_bytes: usize,
    pub(crate) sensitive: bool,
    pub(crate) redact_name: bool,
    pub(crate) truncated: bool,
}

fn public_prefix(text: &[u8]) -> usize {
    let mut end = PUBLIC_TEXT_LIMIT.min(text.len());
    if end == text.len() {
        return end;
    }
    // The provider adapter supplies UTF-8. Do not include an incomplete scalar.
    while end > 0 && text[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    end
}

/// Capture the complete original state as a length-framed private fingerprint.
/// When projecting a snapshot, apply the same sensitivity and public text
/// bounds to every consumer before the JSON adapter sees its public fields.
pub(crate) fn project_element(
    item: &SnapshotElement<'_>,
    project: bool,
) -> (Vec<u8>, SnapshotProjection) {
    let text = [item.identity, item.automation_id, item.role, item.name, item.value];
    let [_, id, _, name, value] = text;
    let sensitive = item.sensitive
        || (project
            && (item.is_password
                || [id, name, value]
                    .iter()
                    .any(|bytes| crate::is_sensitive_text(bytes))));
    let flags = [
        item.enabled,
        item.has_checked,
        item.checked,
        item.has_selected,
        item.selected,
        sensitive,
        item.is_password,
    ]
    .map(u8::from);

    // Each field has a fixed-width size. Raw strings containing NULs, newlines,
    // punctuation or arbitrary delimiters cannot alias another structured state.
    let mut fingerprint = Vec::with_capacity(
        flags.len() + 8 * text.len() + text.iter().map(|bytes| bytes.len()).sum::<usize>(),
    );
    fingerprint.extend_from_slice(&flags);
    for field in text {
        fingerprint.extend_from_slice(&(field.len() as u64).to_le_bytes());
        fingerprint.extend_from_slice(field);
    }
    let (name_bytes, value_bytes, redact_name) = if !project {
        (name.len(), value.len(), false)
    } else if sensitive {
        (0, 0, !name.is_empty())
    } else {
        (public_prefix(name), public_prefix(value), false)
    };
    (
        fingerprint,
        SnapshotProjection {
            name_bytes,
            value_bytes,
            sensitive,
            redact_name,
            truncated: project
                && !sensitive
                && (name.len() > PUBLIC_TEXT_LIMIT || value.len() > PUBLIC_TEXT_LIMIT),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element<'a>(name: &'a [u8], value: &'a [u8]) -> SnapshotElement<'a> {
        SnapshotElement {
            identity: b"r:same",
            automation_id: b"FixtureText",
            role: b"edit",
            name,
            value,
            enabled: true,
            has_checked: false,
            checked: false,
            has_selected: false,
            selected: false,
            sensitive: false,
            is_password: false,
        }
    }

    fn run(item: &SnapshotElement<'_>, project: bool) -> (Vec<u8>, SnapshotProjection) {
        project_element(item, project)
    }

    #[test]
    fn limits_public_text_without_splitting_a_utf8_scalar() {
        let name = format!("{}界xy", "a".repeat(511));
        let value = "界".repeat(171);
        let (_, shown) = run(&element(name.as_bytes(), value.as_bytes()), true);
        assert_eq!(shown.name_bytes, 511);
        assert_eq!(shown.value_bytes, 510);
        assert!(shown.truncated);
        assert!(!shown.sensitive);
        let exact = "a".repeat(512);
        let (_, shown) = run(&element(exact.as_bytes(), &[]), true);
        assert_eq!(shown.name_bytes, 512);
        assert!(!shown.truncated);
    }

    #[test]
    fn masked_values_still_change_private_fingerprints_but_not_public_truncation() {
        let first = "x".repeat(600);
        let second = "y".repeat(600);
        let (old, shown) = run(&element(b"Password", first.as_bytes()), true);
        let (new, new_shown) = run(&element(b"Password", second.as_bytes()), true);
        assert_ne!(old, new);
        assert_eq!(shown, new_shown);
        assert_eq!(shown.name_bytes, 0);
        assert_eq!(shown.value_bytes, 0);
        assert!(shown.redact_name && shown.sensitive);
        assert!(!shown.truncated);
    }

    #[test]
    fn fingerprints_distinguish_delimiters_and_follow_exact_captured_flags() {
        let (first, shown) = run(&element(b"one\ntwo", b"three"), false);
        let (second, _) = run(&element(b"one", b"two\nthree"), false);
        let mut other = element(b"one\ntwo", b"three");
        other.has_selected = true;
        let (selected, _) = run(&other, false);
        assert_ne!(first, second);
        assert_ne!(first, selected);
        assert!(!shown.sensitive && !shown.truncated);
    }
}
