//! Find text a compiler wrote into its output, however it stored it.

use memchr::memmem::find;

/// Marks an object that holds LTO data in place of, or beside, machine code:
/// LLVM bitcode, GCC's LTO sections, and the class ID of an MSVC `/GL` object.
const LTO_MARKERS: &[&[u8]] = &[
    b"BC\xc0\xde",
    b".gnu.lto_",
    b"\x38\xfe\xb3\x0c\xa5\xd9\xab\x4d\xac\x9b\xd6\xb6\x22\x26\x53\xc2",
];

/// Whether `contents` holds `text` as UTF-8, or as the UTF-16 or UTF-32 of a
/// wide string literal. A wide `__FILE__` is one, and the assertion macros of
/// MSVC's C runtime use it.
pub(crate) fn contains(contents: &[u8], text: &str) -> bool {
    let utf16 = || {
        text.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let utf32 = || {
        text.chars()
            .flat_map(|character| u32::from(character).to_le_bytes())
            .collect::<Vec<_>>()
    };
    find(contents, text.as_bytes()).is_some()
        || find(contents, &utf16()).is_some()
        || find(contents, &utf32()).is_some()
}

/// Whether `contents` may hold text that [`contains`] cannot find.
///
/// LTO data is packed or compressed, so a string in it is not spelled out. A
/// chance match only ties an output to the paths it was built with.
pub(crate) fn may_hide_text(contents: &[u8]) -> bool {
    LTO_MARKERS
        .iter()
        .any(|marker| find(contents, marker).is_some())
}

/// Whether `contents` may hold some path as UTF-16 or UTF-32: a separator with
/// a printable ASCII character on either side of it.
///
/// Numbers can look the same, so this suits only a caller for which a wrong
/// yes is cheap.
pub(crate) fn may_hold_wide_path(contents: &[u8]) -> bool {
    [2, 4].into_iter().any(|width| {
        let character = |unit: Option<&[u8]>| {
            unit.is_some_and(|unit| {
                unit[0].is_ascii_graphic() && unit[1..].iter().all(|byte| *byte == 0)
            })
        };
        b"/\\".iter().any(|separator| {
            let mut wide = vec![0; width];
            wide[0] = *separator;
            memchr::memmem::find_iter(contents, &wide).any(|at| {
                character(contents.get(at + width..at + 2 * width))
                    || character(
                        at.checked_sub(width)
                            .and_then(|from| contents.get(from..at)),
                    )
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_narrow_and_wide_text() {
        let path = "/work/é/main.c";
        let utf16 = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let utf32 = path
            .chars()
            .flat_map(|character| u32::from(character).to_le_bytes())
            .collect();
        for stored in [path.as_bytes().to_vec(), utf16, utf32] {
            let contents = [b"\x01".to_vec(), stored, b"\0\0".to_vec()].concat();
            assert!(contains(&contents, path));
            assert!(!contains(&contents, "/work/other"));
            assert!(!may_hide_text(&contents));
        }
    }

    #[test]
    fn finds_a_wide_path_without_knowing_it() {
        let holds = |text: &str| {
            let utf16 = text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            let utf32 = text
                .chars()
                .flat_map(|character| u32::from(character).to_le_bytes())
                .collect::<Vec<_>>();
            [utf16, utf32].map(|text| may_hold_wide_path(&[b"\x01", &text[..], b"\0\0"].concat()))
        };
        assert_eq!(holds("/work/main.c"), [true, true]);
        assert_eq!(holds("C:\\work\\main.c"), [true, true]);
        assert_eq!(holds("no path here"), [false, false]);
        assert!(!may_hold_wide_path(b"/work/main.c"));
        assert!(!may_hold_wide_path(&[0x2f, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn lto_data_may_hide_text() {
        for marker in LTO_MARKERS {
            assert!(may_hide_text(&[b"\0\0\xff\xff", *marker].concat()));
        }
    }
}
