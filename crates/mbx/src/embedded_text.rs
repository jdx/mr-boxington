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
/// wide string literal, in the byte order of any target. A wide `__FILE__` is
/// one, and the assertion macros of MSVC's C runtime use it.
pub(crate) fn contains(contents: &[u8], text: &str) -> bool {
    find(contents, text.as_bytes()).is_some()
        || wide_spellings(text).any(|wide| find(contents, &wide).is_some())
}

/// `text` as UTF-16 and UTF-32, each in both byte orders.
fn wide_spellings(text: &str) -> impl Iterator<Item = Vec<u8>> {
    let utf16 = |bytes: fn(u16) -> [u8; 2]| text.encode_utf16().flat_map(bytes).collect();
    let utf32 = |bytes: fn(u32) -> [u8; 4]| text.chars().map(u32::from).flat_map(bytes).collect();
    [
        utf16(u16::to_le_bytes),
        utf32(u32::to_le_bytes),
        utf16(u16::to_be_bytes),
        utf32(u32::to_be_bytes),
    ]
    .into_iter()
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
/// four characters with two separators in it, or with one and nothing but
/// ASCII. It ends in a zero, unless it is ASCII with two separators, which an
/// array without room for the zero can hold.
///
/// Code and tables can look the same, so this suits only a caller for which a
/// wrong yes is cheap. Asking for less than this flagged two in five of the
/// objects ordinary C dependencies compile to.
pub(crate) fn may_hold_wide_path(contents: &[u8]) -> bool {
    let big_endian = is_big_endian(contents);
    [2, 4]
        .into_iter()
        .any(|width| holds_path_in(contents, width, big_endian))
}

/// Whether an object file's header says it is for a big-endian target: ELF,
/// Mach-O, or the XCOFF of AIX.
fn is_big_endian(object: &[u8]) -> bool {
    match object {
        [0x7f, b'E', b'L', b'F', _, order, ..] => *order == 2,
        [0xfe, 0xed, 0xfa, 0xce | 0xcf, ..] | [0x01, 0xdf | 0xf7, ..] => true,
        _ => false,
    }
}

fn holds_path_in(contents: &[u8], width: usize, big_endian: bool) -> bool {
    let unit = |at: usize| {
        contents.get(at..at + width).map(|unit| {
            let append = |value: u32, byte: &u8| value << 8 | u32::from(*byte);
            if big_endian {
                unit.iter().fold(0, append)
            } else {
                unit.iter().rev().fold(0, append)
            }
        })
    };
    // Surrogates count: they are how UTF-16 spells the rarer characters.
    let text = |at: usize| {
        unit(at).filter(|unit| matches!(unit, 0x09 | 0x0a | 0x0d | 0x20..=0x7e | 0x80..=0x10_ffff))
    };
    let is_separator = |unit: &u32| matches!(*unit, 0x2f | 0x5c);
    b"/\\".iter().any(|separator| {
        let mut wide = vec![0; width];
        wide[if big_endian { width - 1 } else { 0 }] = *separator;
        // How far the runs at each alignment have been read, so that one with
        // many separators in it is read once.
        let mut read = vec![0; width];
        memchr::memmem::find_iter(contents, &wide).any(|at| {
            if at < read[at % width] {
                return false;
            }
            let mut start = at;
            while let Some(before) = start.checked_sub(width)
                && text(before).is_some()
            {
                start = before;
            }
            let run = (start..).step_by(width).map_while(text).collect::<Vec<_>>();
            let end = start + run.len() * width;
            read[at % width] = end;
            let separators = run.iter().filter(|unit| is_separator(unit)).count();
            let terminated = run.len() >= 4
                && unit(end) == Some(0)
                && (separators >= 2 || run.iter().all(|unit| *unit < 0x80));
            terminated
                || run.split(|unit| *unit >= 0x80).any(|ascii| {
                    ascii.len() >= 4 && ascii.iter().filter(|unit| is_separator(unit)).count() >= 2
                })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_narrow_and_wide_text() {
        let path = "/work/ł/main.c";
        for stored in wide_spellings(path).chain([path.as_bytes().to_vec()]) {
            let contents = [b"\x01".to_vec(), stored, b"\0\0".to_vec()].concat();
            assert!(contains(&contents, path));
            assert!(!contains(&contents, "/work/other"));
            assert!(!may_hide_text(&contents));
        }
    }

    #[test]
    fn finds_a_wide_path_without_knowing_it() {
        // `Some` when every spelling gives the same answer.
        let holds = |text: &str| {
            let text = format!("{text}\0");
            let headers = [1, 2].map(|order| [b"\x7fELF\x02", &[order][..], &[0; 10]].concat());
            let mut answers = wide_spellings(&text)
                .zip([&headers[0], &headers[0], &headers[1], &headers[1]])
                .map(|(text, header)| may_hold_wide_path(&[&header[..], &text].concat()));
            let first = answers.next()?;
            answers.all(|answer| answer == first).then_some(first)
        };
        assert_eq!(holds("/work/main.c"), Some(true));
        assert_eq!(holds("C:\\work\\main.c"), Some(true));
        assert_eq!(holds("/é/ø/å.c"), Some(true));
        assert_eq!(holds("/e\u{301}/𠮷"), Some(true));
        assert_eq!(holds("/work"), Some(true));
        assert_eq!(holds("failed at /work/main.c\n"), Some(true));
        assert_eq!(holds("no path here"), Some(false));
        // An array without room for the zero, with other data on both sides.
        for path in ["/work/main", "/work/\u{e9}/main"] {
            for text in wide_spellings(path).take(2) {
                let ending = [&[1; 8][..], &text, &[1; 8]].concat();
                assert!(may_hold_wide_path(&ending), "{path}");
            }
        }
        assert!(!may_hold_wide_path(b"/work/main.c"));
        assert!(!may_hold_wide_path(&[0x2f, 0, 0, 0, 0, 0, 0, 0]));
        // A rejected run is read once, not once for each separator in it.
        let slashes = [b"/\0\x80\0".repeat(1 << 20), b"\x7f\0".to_vec()].concat();
        assert!(!may_hold_wide_path(&slashes));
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
