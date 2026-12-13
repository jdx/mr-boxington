//! The debug map ld64 leaves in a linked Mach-O program.
//!
//! With `split-debuginfo=unpacked`, debug info stays in the objects, and the
//! program names each one in an `N_OSO` symbol. A cached link carries those
//! names relative to the profile directory, so that checkouts can share it,
//! but a debugger or a panic backtrace resolves them against whatever
//! directory the program happens to run in. So the cache holds the relative
//! form, together with the objects it names, and each checkout rewrites its
//! own copy of the program to absolute names.
//!
//! Only thin little-endian 64-bit Mach-O is read, which is what rustc links on
//! Apple targets. Anything else has no debug map as far as this is concerned.

use eyre::{Context as _, Result, bail};
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

const MAGIC_64: u32 = 0xfeed_facf;
const HEADER_SIZE: usize = 32;
const LC_SYMTAB: u32 = 0x2;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const NLIST_SIZE: usize = 16;
const N_OSO: u8 = 0x66;
/// Apple silicon's page size, which covers Intel's too.
const PAGE_SIZE: u64 = 0x4000;

/// Where the parts of a program this module touches are.
struct Layout {
    symbols: Range<usize>,
    /// Offset of the `LC_SYMTAB` command.
    symtab: usize,
    strings: Range<usize>,
    /// Offset of the `__LINKEDIT` segment command.
    linkedit: usize,
    /// The `LC_CODE_SIGNATURE` command and where its signature starts.
    signature: Option<(Range<usize>, usize)>,
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn layout(bytes: &[u8]) -> Option<Layout> {
    if u32_at(bytes, 0)? != MAGIC_64 {
        return None;
    }
    let commands = u32_at(bytes, 16)?;
    let end = HEADER_SIZE.checked_add(u32_at(bytes, 20)? as usize)?;
    let (mut symtab, mut linkedit, mut signature) = (None, None, None);
    let mut offset = HEADER_SIZE;
    for _ in 0..commands {
        let size = u32_at(bytes, offset.checked_add(4)?)? as usize;
        let next = offset.checked_add(size)?;
        if size < 8 || next > end || next > bytes.len() {
            return None;
        }
        match u32_at(bytes, offset)? {
            LC_SYMTAB if size >= 24 => symtab = Some(offset),
            LC_SEGMENT_64 if size >= 72 => {
                if bytes[offset + 8..offset + 24].starts_with(b"__LINKEDIT\0") {
                    linkedit = Some(offset);
                }
            }
            LC_CODE_SIGNATURE if size >= 16 => {
                signature = Some((offset..next, u32_at(bytes, offset + 8)? as usize));
            }
            _ => {}
        }
        offset = next;
    }
    let symtab = symtab?;
    let symbols_at = u32_at(bytes, symtab + 8)? as usize;
    let symbols = symbols_at
        ..symbols_at
            .checked_add((u32_at(bytes, symtab + 12)? as usize).checked_mul(NLIST_SIZE)?)?;
    let strings_at = u32_at(bytes, symtab + 16)? as usize;
    let strings = strings_at..strings_at.checked_add(u32_at(bytes, symtab + 20)? as usize)?;
    if symbols.end > bytes.len() || strings.end > bytes.len() {
        return None;
    }
    Some(Layout {
        symbols,
        symtab,
        strings,
        linkedit: linkedit?,
        signature,
    })
}

/// Each `N_OSO` entry as the offset of its symbol and the name it records:
/// an object, or `archive(member)`.
fn entries<'a>(bytes: &'a [u8], layout: &Layout) -> impl Iterator<Item = (usize, &'a str)> {
    let strings = &bytes[layout.strings.clone()];
    layout
        .symbols
        .clone()
        .step_by(NLIST_SIZE)
        .filter_map(move |symbol| {
            if bytes[symbol + 4] != N_OSO {
                return None;
            }
            let name = strings.get(u32_at(bytes, symbol)? as usize..)?;
            let name = &name[..name.iter().position(|&byte| byte == 0)?];
            Some((symbol, std::str::from_utf8(name).ok()?))
        })
}

/// The loose objects the program at `program` names in the directory holding
/// it, among those rustc wrote for it: `<program>.*.rcgu.o`. Members of
/// archives are not loose, and an archive is cached on its own.
pub(crate) fn unit_objects(program: &Path) -> Result<Vec<PathBuf>> {
    let (Some(directory), Some(name)) = (
        program.parent(),
        program.file_name().and_then(|name| name.to_str()),
    ) else {
        return Ok(Vec::new());
    };
    // Asked of every program published, on every platform, so only a Mach-O
    // one is read in full.
    if !is_mach_o(program)? {
        return Ok(Vec::new());
    }
    let bytes =
        std::fs::read(program).wrap_err_with(|| format!("failed to read {}", program.display()))?;
    let Some(layout) = layout(&bytes) else {
        return Ok(Vec::new());
    };
    let mut objects = entries(&bytes, &layout)
        .filter_map(|(_, entry)| Path::new(entry).file_name()?.to_str())
        .filter(|object| is_unit_object(name, object))
        .map(|object| directory.join(object))
        .filter(|object| object.is_file())
        .collect::<Vec<_>>();
    objects.sort();
    objects.dedup();
    Ok(objects)
}

fn is_mach_o(program: &Path) -> Result<bool> {
    let mut magic = Vec::with_capacity(4);
    std::fs::File::open(program)
        .and_then(|file| file.take(4).read_to_end(&mut magic))
        .wrap_err_with(|| format!("failed to read {}", program.display()))?;
    Ok(magic == MAGIC_64.to_le_bytes())
}

/// Whether `object` is a file name rustc gives an object of the program named
/// `program`.
pub(crate) fn is_unit_object(program: &str, object: &str) -> bool {
    object
        .strip_prefix(program)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|rest| rest.ends_with(".rcgu.o") && !rest.contains(['/', '\\']))
}

/// The program in `bytes` with every relative debug map name that exists under
/// `prefix` made absolute, without a code signature. `None` when there is
/// nothing to rewrite.
fn rebased(bytes: &[u8], prefix: &Path) -> Option<(Vec<u8>, bool)> {
    let layout = layout(bytes)?;
    let prefix = prefix.to_str()?.trim_end_matches('/');
    let renamed = entries(bytes, &layout)
        .filter(|(_, name)| {
            let file = name.split_once('(').map_or(*name, |(archive, _)| archive);
            // A Mach-O name is absolute when it starts with `/`; the host's own
            // rule covers the names this wrote on a host that spells them
            // otherwise.
            !name.starts_with('/')
                && !Path::new(file).is_absolute()
                && Path::new(prefix).join(file).is_file()
        })
        .map(|(symbol, name)| (symbol, format!("{prefix}/{name}")))
        .collect::<Vec<_>>();
    if renamed.is_empty() {
        return None;
    }
    // The string table has to grow, which only works while nothing but the
    // signature and its alignment follows it.
    let end = layout
        .signature
        .as_ref()
        .map_or(bytes.len(), |(_, start)| *start);
    if end > bytes.len() || end < layout.strings.end || end - layout.strings.end >= 16 {
        return None;
    }
    let mut output = bytes[..layout.strings.end].to_vec();
    for (symbol, name) in renamed {
        let index = u32::try_from(output.len() - layout.strings.start).ok()?;
        output.extend_from_slice(name.as_bytes());
        output.push(0);
        put_u32(&mut output, symbol, index);
    }
    output.resize(output.len().next_multiple_of(16), 0);
    let strings_size = u32::try_from(output.len() - layout.strings.start).ok()?;
    put_u32(&mut output, layout.symtab + 20, strings_size);
    let file_offset = u64_at(&output, layout.linkedit + 40)?;
    let file_size = u64::try_from(output.len()).ok()?.checked_sub(file_offset)?;
    put_u64(&mut output, layout.linkedit + 48, file_size);
    put_u64(
        &mut output,
        layout.linkedit + 32,
        file_size.next_multiple_of(PAGE_SIZE),
    );
    let signed = layout.signature.is_some();
    if let Some((command, _)) = layout.signature {
        // Removed last, since it moves every command after it. `codesign`
        // adds it back into the space this leaves.
        let commands_end = HEADER_SIZE + u32_at(&output, 20)? as usize;
        let size = command.len();
        output.copy_within(command.end..commands_end, command.start);
        output[commands_end - size..commands_end].fill(0);
        let count = u32_at(&output, 16)?.checked_sub(1)?;
        put_u32(&mut output, 16, count);
        put_u32(
            &mut output,
            20,
            u32::try_from(commands_end - size - HEADER_SIZE).ok()?,
        );
    }
    Some((output, signed))
}

/// `permissions` with the owner's write bit, which a program restored as a
/// hard link lacks along with the rest of the store's read-only copy, so that
/// `codesign` can write the staged one.
#[cfg(unix)]
fn writable(mut permissions: std::fs::Permissions) -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt as _;
    permissions.set_mode(permissions.mode() | 0o200);
    permissions
}

/// Nothing signs a program where permissions have no write bit to add.
#[cfg(not(unix))]
fn writable(permissions: std::fs::Permissions) -> std::fs::Permissions {
    permissions
}

/// Make the debug map of `program` name its objects under `prefix` by absolute
/// path, signing it again if it was signed. The new program is renamed into
/// place, so a copy the store shares through a hard link is left alone.
pub(crate) fn make_absolute(program: &Path, prefix: &Path) -> Result<()> {
    let bytes =
        std::fs::read(program).wrap_err_with(|| format!("failed to read {}", program.display()))?;
    let Some((rebased, signed)) = rebased(&bytes, prefix) else {
        return Ok(());
    };
    let (Some(directory), Some(name)) = (program.parent(), program.file_name()) else {
        return Ok(());
    };
    let staging = tempfile::tempdir_in(directory)?;
    let staged = staging.path().join(name);
    std::fs::write(&staged, rebased)?;
    std::fs::set_permissions(&staged, writable(std::fs::metadata(program)?.permissions()))?;
    if signed {
        let output = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier"])
            .arg(name)
            .arg(&staged)
            .output()
            .wrap_err("failed to run codesign")?;
        if !output.status.success() {
            bail!(
                "codesign failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    std::fs::rename(&staged, program)
        .wrap_err_with(|| format!("failed to replace {}", program.display()))?;
    Ok(())
}

#[cfg(test)]
#[path = "debug_map_tests.rs"]
mod tests;
