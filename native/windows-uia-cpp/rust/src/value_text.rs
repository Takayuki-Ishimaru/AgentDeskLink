//! Logical text of a Rich Edit value as UI Automation reports it.

/// Removes the one trailing CR UIA appends to a Rich Edit value only when an
/// independently read native text of the verified Rich Edit window proves it is
/// structural. Anything else is returned as observed.
pub(crate) fn logical_value_text(uia: &[u16], native: &[u16], verified_rich_edit: bool) -> Vec<u16> {
    if verified_rich_edit
        && uia
            .split_last()
            .is_some_and(|(&last, text)| last == u16::from(b'\r') && text == native)
    {
        return native.to_vec();
    }
    uia.to_vec()
}
