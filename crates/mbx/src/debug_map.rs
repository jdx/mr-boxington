//! The debug map of a linked macOS program.
//!
//! With `split-debuginfo=unpacked`, which Cargo uses on macOS for profiles
//! with debug info, a program's debug information stays in the object files
//! it was linked from. The program's symbol table names each one in an `OSO`
//! entry, and a symbolizer or debugger opens them from there.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use eyre::{Result, bail};

/// A 64-bit little-endian Mach-O file, the only kind rustc links on macOS.
const MAGIC_64: u32 = 0xfeed_facf;
const HEADER_LEN: u64 = 32;
const LC_SYMTAB: u32 = 0x2;
/// The symbol type of an object file's entry in the debug map.
const N_OSO: u8 = 0x66;
const NLIST_LEN: usize = 16;
/// Far more than any header rustc's linker writes; a larger claim is not one.
const MAX_LOAD_COMMANDS_LEN: u32 = 16 << 20;
/// Longer than any path a file system here accepts, terminator included.
const MAX_NAME_LEN: usize = 16 << 10;

/// The object files `program`'s debug map names beside it, in its own
/// directory: the ones its compilation wrote and its symbolizer reads.
///
/// Members of archives, which the map names as `path(member)`, belong to the
/// libraries linked and are left out, as is anything in another directory.
/// The names are sorted and distinct.
pub(crate) fn objects_beside(program: &Path) -> Result<Vec<PathBuf>> {
    let Some(directory) = program.parent() else {
        bail!("{} has no directory", program.display());
    };
    let resolved = std::fs::canonicalize(directory).ok();
    let mut objects = Vec::new();
    for name in object_names(&mut File::open(program)?)? {
        if name.ends_with(b")") {
            continue;
        }
        let Ok(name) = String::from_utf8(name) else {
            continue;
        };
        let path = Path::new(&name);
        let (Some(parent), Some(file)) = (path.parent(), path.file_name()) else {
            continue;
        };
        // The compiler was given this directory resolved; the caller may hold
        // another spelling of it.
        if parent == directory || resolved.as_deref() == Some(parent) {
            objects.push(directory.join(file));
        }
    }
    objects.sort();
    objects.dedup();
    Ok(objects)
}

/// Every `OSO` name in a thin 64-bit Mach-O file's symbol table.
fn object_names(file: &mut (impl Read + Seek)) -> Result<Vec<Vec<u8>>> {
    let mut header = [0_u8; HEADER_LEN as usize];
    file.read_exact(&mut header)?;
    if u32_at(&header, 0) != MAGIC_64 {
        bail!("not a 64-bit Mach-O file");
    }
    let commands_len = u32_at(&header, 20);
    if commands_len > MAX_LOAD_COMMANDS_LEN {
        bail!("Mach-O load commands are implausibly large");
    }
    let mut commands = vec![0_u8; commands_len as usize];
    file.read_exact(&mut commands)?;
    let mut symbols = None;
    let mut offset = 0_usize;
    for _ in 0..u32_at(&header, 16) {
        let Some(command) = commands.get(offset..).filter(|rest| rest.len() >= 8) else {
            bail!("Mach-O load commands are truncated");
        };
        let size = u32_at(command, 4) as usize;
        if size < 8 || size > command.len() {
            bail!("Mach-O load command has an invalid size");
        }
        if u32_at(command, 0) == LC_SYMTAB {
            if size < 24 {
                bail!("Mach-O symbol table command is truncated");
            }
            symbols = Some((
                u64::from(u32_at(command, 8)),
                u32_at(command, 12),
                u64::from(u32_at(command, 16)),
                u64::from(u32_at(command, 20)),
            ));
        }
        offset += size;
    }
    // A program stripped of its symbols has no debug map to follow.
    let Some((symbols_at, count, strings_at, strings_len)) = symbols else {
        return Ok(Vec::new());
    };

    let mut name_offsets = Vec::new();
    file.seek(SeekFrom::Start(symbols_at))?;
    let mut remaining = count as usize;
    let mut buffer = vec![0_u8; NLIST_LEN * 4096];
    while remaining > 0 {
        let entries = remaining.min(4096);
        let chunk = &mut buffer[..entries * NLIST_LEN];
        file.read_exact(chunk)?;
        for entry in chunk.as_chunks::<NLIST_LEN>().0 {
            if entry[4] == N_OSO {
                name_offsets.push(u64::from(u32_at(entry, 0)));
            }
        }
        remaining -= entries;
    }

    // One read of the string table, however many names are wanted from it: a
    // program names every member of every archive it links, which is
    // thousands of entries for a large one.
    name_offsets.sort_unstable();
    name_offsets.dedup();
    if name_offsets.is_empty() {
        return Ok(Vec::new());
    }
    let length = file.seek(SeekFrom::End(0))?;
    if strings_at
        .checked_add(strings_len)
        .is_none_or(|end| end > length)
    {
        bail!("Mach-O string table lies outside the file");
    }
    let mut strings = vec![0_u8; usize::try_from(strings_len)?];
    file.seek(SeekFrom::Start(strings_at))?;
    file.read_exact(&mut strings)?;
    let mut names = Vec::with_capacity(name_offsets.len());
    for name_offset in name_offsets {
        let Some(rest) = usize::try_from(name_offset)
            .ok()
            .and_then(|offset| strings.get(offset..))
            .filter(|rest| !rest.is_empty())
        else {
            bail!("Mach-O symbol name lies outside the string table");
        };
        // Bounded, so many offsets into one unterminated run cannot each scan
        // the rest of the table.
        let Some(end) = rest.iter().take(MAX_NAME_LEN).position(|byte| *byte == 0) else {
            bail!("Mach-O symbol name is not terminated within {MAX_NAME_LEN} bytes");
        };
        names.push(rest[..end].to_vec());
    }
    Ok(names)
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("four bytes"))
}

/// Whether `name` is how rustc names an object file of the program `program`:
/// `<program>.<codegen unit>.rcgu.o`, the names a debug map can hold for it.
pub(crate) fn is_object_of(name: &str, program: &str) -> bool {
    !program.is_empty()
        && name
            .strip_prefix(program)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".rcgu.o"))
            .is_some_and(|unit| !unit.is_empty() && !unit.contains(['/', '\\']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A Mach-O file with `symbols` as `(type, name)` in its symbol table.
    fn macho(symbols: &[(u8, &str)]) -> Vec<u8> {
        let mut strings = vec![0_u8];
        let mut table = Vec::new();
        for (kind, name) in symbols {
            let offset = strings.len() as u32;
            strings.extend(name.as_bytes());
            strings.push(0);
            table.extend(offset.to_le_bytes());
            table.push(*kind);
            table.extend([0_u8; 3]);
            table.extend(0_u64.to_le_bytes());
        }
        // An unrelated command first, so commands are walked by their sizes.
        let mut commands = Vec::new();
        commands.extend(0x1b_u32.to_le_bytes());
        commands.extend(24_u32.to_le_bytes());
        commands.extend([0_u8; 16]);
        let symbols_at = HEADER_LEN as u32 + 24 + 24;
        commands.extend(LC_SYMTAB.to_le_bytes());
        commands.extend(24_u32.to_le_bytes());
        commands.extend(symbols_at.to_le_bytes());
        commands.extend((symbols.len() as u32).to_le_bytes());
        commands.extend((symbols_at + table.len() as u32).to_le_bytes());
        commands.extend((strings.len() as u32).to_le_bytes());

        let mut file = Vec::new();
        file.extend(MAGIC_64.to_le_bytes());
        file.extend([0_u8; 12]);
        file.extend(2_u32.to_le_bytes());
        file.extend((commands.len() as u32).to_le_bytes());
        file.extend([0_u8; 8]);
        file.extend(commands);
        file.extend(table);
        file.extend(strings);
        file
    }

    #[test]
    fn a_debug_map_names_the_objects_beside_its_program() {
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let object = |name: &str| out.join(name).to_str().unwrap().to_owned();
        let archive = format!("{}(member.rcgu.o)", object("libdep.rlib"));
        let elsewhere = directory.path().join("other/app-1.b.rcgu.o");
        let program = out.join("app-1");
        std::fs::write(
            &program,
            macho(&[
                (0x64, "/work/src/main.rs"),
                (N_OSO, &object("app-1.b.rcgu.o")),
                (0x0f, "_main"),
                (N_OSO, &object("app-1.a.rcgu.o")),
                (N_OSO, &object("app-1.a.rcgu.o")),
                (N_OSO, &archive),
                (N_OSO, elsewhere.to_str().unwrap()),
                (N_OSO, "relative/app-1.c.rcgu.o"),
            ]),
        )
        .unwrap();

        assert_eq!(
            objects_beside(&program).unwrap(),
            [out.join("app-1.a.rcgu.o"), out.join("app-1.b.rcgu.o")]
        );

        // More entries than one read holds, and a program without a table.
        let many = (0..5000)
            .map(|index| object(&format!("app-1.{index:04}.rcgu.o")))
            .collect::<Vec<_>>();
        let symbols = many
            .iter()
            .map(|name| (N_OSO, name.as_str()))
            .collect::<Vec<_>>();
        std::fs::write(&program, macho(&symbols)).unwrap();
        assert_eq!(objects_beside(&program).unwrap().len(), 5000);
    }

    #[test]
    fn a_file_that_is_not_a_program_is_refused_rather_than_read_as_empty() {
        assert!(
            object_names(&mut Cursor::new(
                b"#!/bin/sh\necho not a program, just a script\n"
            ))
            .is_err()
        );
        let mut truncated = macho(&[(N_OSO, "/out/app-1.a.rcgu.o")]);
        truncated.truncate(truncated.len() - 4);
        assert!(object_names(&mut Cursor::new(truncated)).is_err());
        // A name offset past the string table is a claim, not a name.
        let mut wild = macho(&[(N_OSO, "/out/app-1.a.rcgu.o")]);
        let entry = HEADER_LEN as usize + 48;
        wild[entry..entry + 4].copy_from_slice(&10_000_u32.to_le_bytes());
        assert!(object_names(&mut Cursor::new(wild)).is_err());
        // A name is bounded even when the table terminates it further on.
        let longest = "a".repeat(MAX_NAME_LEN - 1);
        let names = object_names(&mut Cursor::new(macho(&[(N_OSO, &longest)]))).unwrap();
        assert_eq!(names, [longest.as_bytes()]);
        let overlong = "a".repeat(MAX_NAME_LEN);
        assert!(object_names(&mut Cursor::new(macho(&[(N_OSO, &overlong)]))).is_err());
        // Without a symbol table there is no map, which is not an error.
        let mut stripped = macho(&[]);
        let symtab = HEADER_LEN as usize + 24;
        stripped[symtab..symtab + 4].copy_from_slice(&0x1b_u32.to_le_bytes());
        assert!(object_names(&mut Cursor::new(stripped)).unwrap().is_empty());
    }

    #[test]
    fn object_names_belong_to_one_program() {
        assert!(is_object_of("app-1.a4mlof.139iyb0.rcgu.o", "app-1"));
        assert!(is_object_of("app-1.app.f407-cgu.0.rcgu.o", "app-1"));
        for (name, program) in [
            ("app-12.a.rcgu.o", "app-1"),
            ("app-1.rcgu.o", "app-1"),
            ("app-1..rcgu.o", "app-1"),
            ("app-1.a.o", "app-1"),
            ("app-1.d", "app-1"),
            ("app-1", "app-1"),
            ("app-1.a/b.rcgu.o", "app-1"),
            (".a.rcgu.o", ""),
        ] {
            assert!(!is_object_of(name, program), "{name} {program}");
        }
    }
}
