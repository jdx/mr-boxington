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

/// Whether `contents` may hold some path as UTF-16 or UTF-32: a run of at least
/// four characters up to a terminating zero, with two separators in it, or with
/// one and nothing but ASCII.
///
/// Code and tables can look the same, so this suits only a caller for which a
/// wrong yes is cheap. Asking for less than this flagged two in five of the
/// objects ordinary C dependencies compile to.
pub(crate) fn may_hold_wide_path(contents: &[u8]) -> bool {
    [2, 4]
        .into_iter()
        .any(|width| holds_path_of_width(contents, width))
}

fn holds_path_of_width(contents: &[u8], width: usize) -> bool {
    let unit = |at: usize| {
        contents.get(at..at + width).map(|unit| {
            unit.iter()
                .rev()
                .fold(0_u32, |value, byte| value << 8 | u32::from(*byte))
        })
    };
    // Surrogates count: they are how UTF-16 spells the rarer characters.
    let text = |at: usize| {
        unit(at).filter(|unit| matches!(unit, 0x09 | 0x0a | 0x0d | 0x20..=0x7e | 0x80..=0x10_ffff))
    };
    b"/\\".iter().any(|separator| {
        let mut wide = vec![0; width];
        wide[0] = *separator;
        memchr::memmem::find_iter(contents, &wide).any(|at| {
            let mut start = at;
            while let Some(before) = start.checked_sub(width)
                && text(before).is_some()
            {
                start = before;
            }
            let run = (start..).step_by(width).map_while(text).collect::<Vec<_>>();
            let separators = run
                .iter()
                .filter(|unit| matches!(**unit, 0x2f | 0x5c))
                .count();
            run.len() >= 4
                && unit(start + run.len() * width) == Some(0)
                && (separators >= 2 || run.iter().all(|unit| *unit < 0x80))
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
            [utf16, utf32]
                .map(|text| may_hold_wide_path(&[b"\x01", &text[..], b"\0\0\0\0"].concat()))
        };
        assert_eq!(holds("/work/main.c"), [true, true]);
        assert_eq!(holds("C:\\work\\main.c"), [true, true]);
        assert_eq!(holds("/é/ø/å.c"), [true, true]);
        assert_eq!(holds("/e\u{301}/𠮷"), [true, true]);
        assert_eq!(holds("/work"), [true, true]);
        assert_eq!(holds("failed at /work/main.c\n"), [true, true]);
        assert_eq!(holds("no path here"), [false, false]);
        assert!(!may_hold_wide_path(b"/work/main.c"));
        assert!(!may_hold_wide_path(&[0x2f, 0, 0, 0, 0, 0, 0, 0]));
        // From the line table of an ordinary object.
        assert!(!may_hold_wide_path(b"\0\x70\x2f\0\0\x35\x36\x3c"));
    }

    #[test]
    fn lto_data_may_hide_text() {
        for marker in LTO_MARKERS {
            assert!(may_hide_text(&[b"\0\0\xff\xff", *marker].concat()));
        }
    }
}
