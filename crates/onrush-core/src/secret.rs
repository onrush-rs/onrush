//! [`Secret`]: a text value that cannot print by accident.

use zeroize::Zeroizing;

/// A text value that must not leak: a password, a token, a one-time code.
///
/// A field of this type in an input struct (`#[derive(ActionInput)]`) is a secret. The type is
/// the flag, so a secret cannot print through `Debug`, `Display` or `format!`, and the edges
/// never show its value.
///
/// - `Debug` prints `[secret]`.
/// - There is no `Clone`, `Display`, `Serialize`, `Deserialize`, `PartialEq` or `Hash`.
/// - [`expose`](Self::expose) is the only way to read the text.
/// - The text is zeroed when the value drops.
///
/// Zeroing is best effort. The cast makes the `Secret` from the request params. After the call,
/// the engine and each edge (JSON, derived HTML pages, admin) zero the secret values in every
/// params map that they own, on success and on error. The JSON edge also tries to zero its request
/// body, but that rarely works behind a real server. A single-frame body is usually a slice of the
/// shared read buffer of hyper, so only a uniquely owned buffer is zeroed. Plan for the body to
/// stay in memory. These copies remain, because onrush cannot reach them: the bytes that a proxy,
/// the server or an earlier layer kept, the parser buffers of a request body, and any copy that
/// your own code made with `expose()`.
///
/// ```
/// use onrush_core::Secret;
///
/// let password = Secret::new("hunter2".to_string());
/// assert_eq!(password.expose(), "hunter2");
/// assert_eq!(format!("{password:?}"), "[secret]");
/// ```
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// Wrap `value`. Use it in tests and in Rust callers. The edges build a `Secret` for you.
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// The text. Pass it to a hash function or a verifier, and never to a log.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the text is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[secret]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_text() {
        let s = Secret::new("hunter2".into());
        assert_eq!(format!("{s:?}"), "[secret]");
        assert_eq!(format!("{:#?}", Some(&s)), "Some(\n    [secret],\n)");
        assert_eq!(s.expose(), "hunter2");
    }
}
