//! String literals and identifiers as every generated language reads them.

/// Quote a string with JSON escaping, which TOML, Python, and JavaScript accept.
#[must_use]
pub(crate) fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    push_quoted(&mut out, value);
    out
}

/// Append `value` quoted with JSON escaping to `out`.
pub(crate) fn push_quoted(out: &mut String, value: &str) {
    if !value
        .bytes()
        .any(|byte| byte < 0x20 || byte == b'"' || byte == b'\\')
    {
        out.push('"');
        out.push_str(value);
        out.push('"');
        return;
    }
    let escaped = serde_json::to_string(value).expect("serializing a string cannot fail");
    out.push_str(&escaped);
}

/// Return whether `value` follows Bimetal's portable ASCII identifier grammar,
/// which Python and JavaScript both accept, keywords aside.
#[must_use]
pub(crate) fn is_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}
