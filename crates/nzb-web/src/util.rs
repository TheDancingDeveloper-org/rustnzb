use unicode_normalization::UnicodeNormalization;

/// Normalize a string to Unicode NFC form.
///
/// Used for filenames from sources not covered by nzb-core's parser
/// (e.g. yEnc headers from nzb-decode). NZB-derived names are already
/// normalized by nzb-core v0.1.1+.
pub fn normalize_nfc(s: &str) -> String {
    s.nfc().collect()
}

/// The file name a URL points at: its last non-empty path segment,
/// percent-decoded. The query string and fragment are never part of it.
/// An encoded separator (`%2F`, `%5C`) is reduced away too, so the result is
/// always a single path component. `None` if the path names no file.
pub fn url_file_name(url: &reqwest::Url) -> Option<String> {
    let segment = url.path_segments()?.rfind(|segment| !segment.is_empty())?;
    percent_decode_lossy(segment)
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .filter(|name| !matches!(*name, "." | ".."))
        .map(str::to_string)
}

/// Decode `%XX` escapes, replacing invalid UTF-8 with U+FFFD.
fn percent_decode_lossy(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(byte) = value
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy_owned(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_lossy_replaces_invalid_utf8() {
        // %FF is not valid UTF-8: it becomes U+FFFD, valid bytes are kept.
        assert_eq!(percent_decode_lossy("a%FFb%C3%A9"), "a\u{FFFD}b\u{e9}");
        let bytes = vec![b'a', 0xFF];
        assert_eq!(
            String::from_utf8_lossy_owned(bytes.clone()),
            String::from_utf8_lossy(&bytes)
        );
    }

    #[test]
    fn url_file_name_uses_only_the_parsed_path() {
        for (path, expected) in [
            ("/file.nzb.gz#x", Some("file.nzb.gz")),
            ("/file.nzb.gz?next=/foo/bar", Some("file.nzb.gz")),
            ("/get.zip?path=a/b", Some("get.zip")),
            ("/plain.nzb?x=/a.zip", Some("plain.nzb")),
            ("/get/My%20File.nzb", Some("My File.nzb")),
            ("/Show%7B%7Bpw%7D%7D.nzb", Some("Show{{pw}}.nzb")),
            ("/get/a%2Fb.nzb", Some("b.nzb")),
            ("/get/a%5Cb.nzb", Some("b.nzb")),
            ("/get/file.nzb%2F", Some("file.nzb")),
            ("/get/file.nzb/", Some("file.nzb")),
            ("/get/x%2F..", None),
            ("/", None),
            ("", None),
        ] {
            let url = reqwest::Url::parse(&format!("https://indexer.example{path}")).unwrap();
            assert_eq!(url_file_name(&url).as_deref(), expected, "{path}");
        }
    }

    #[test]
    fn nfc_normalization_composes_decomposed() {
        // "café" in NFD: 'e' + combining acute accent (U+0301)
        let nfd = "caf\u{0065}\u{0301}";
        // "café" in NFC: precomposed 'é' (U+00E9)
        let nfc = "caf\u{00E9}";
        assert_eq!(normalize_nfc(nfd), nfc);
    }

    #[test]
    fn nfc_normalization_preserves_ascii() {
        let ascii = "My.Show.S01E01.720p.mkv";
        assert_eq!(normalize_nfc(ascii), ascii);
    }

    #[test]
    fn nfc_normalization_preserves_already_nfc() {
        let already_nfc = "Stra\u{00DF}e.nzb";
        assert_eq!(normalize_nfc(already_nfc), already_nfc);
    }

    #[test]
    fn nfc_normalization_handles_hangul() {
        // Hangul decomposed: ᄀ (U+1100) + ᅡ (U+1161) → 가 (U+AC00)
        let nfd = "\u{1100}\u{1161}";
        let nfc = "\u{AC00}";
        assert_eq!(normalize_nfc(nfd), nfc);
    }
}
