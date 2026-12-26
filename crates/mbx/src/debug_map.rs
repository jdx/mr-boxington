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
    layout_within(bytes, bytes.len())
}

/// [`layout`] from the header and load commands alone, for a file of
/// `length` bytes: everything it locates lies within that length.
fn layout_within(bytes: &[u8], length: usize) -> Option<Layout> {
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
    if symbols.end > length || strings.end > length {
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

#[cfg(unix)]
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
#[cfg(unix)]
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
#[cfg(unix)]
const CSSLOT_CODEDIRECTORY: u32 = 0;
/// `CS_LINKER_SIGNED`: the ad hoc signature ld64 writes itself.
#[cfg(unix)]
const CS_LINKER_SIGNED: u32 = 0x2_0000;
#[cfg(unix)]
const CS_HASHTYPE_SHA256: u8 = 2;
/// The CodeDirectory versions whose header ends at the execute-segment
/// fields at the latest, which is what ld64 writes.
#[cfg(unix)]
const CODE_DIRECTORY_VERSIONS: std::ops::RangeInclusive<u32> = 0x2_0100..=0x2_0400;
/// Where a CodeDirectory's version 0x20300 `codeLimit64` field sits.
#[cfg(unix)]
const CODE_LIMIT_64: usize = 56;
/// Bytes of the symbol table read at a time while looking for `N_OSO`.
#[cfg(unix)]
const SYMBOL_CHUNK: usize = NLIST_SIZE * 64 * 1024;
/// The longest debug map name read; a longer one is not a path rustc wrote.
#[cfg(unix)]
const MAX_NAME: usize = 64 * 1024;

#[cfg(unix)]
fn be_u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

#[cfg(unix)]
fn put_be_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// The one CodeDirectory of an ld64 ad hoc signature, as much of it as a
/// rewrite keeps: everything before the page hashes, and the hashes.
#[cfg(unix)]
struct LinkerSignature {
    /// The CodeDirectory up to its first page hash, identifier included.
    header: Vec<u8>,
    hashes: Vec<[u8; 32]>,
    page_size: u64,
}

#[cfg(unix)]
impl LinkerSignature {
    /// Read the signature ld64 left on a program whose signed bytes end at
    /// `code_limit`. Anything but a lone SHA-256 CodeDirectory flagged as
    /// linker-signed is somebody else's signature, which this does not
    /// reproduce.
    fn parse(blob: &[u8], code_limit: usize) -> Option<Self> {
        if be_u32_at(blob, 0)? != CSMAGIC_EMBEDDED_SIGNATURE
            || be_u32_at(blob, 8)? != 1
            || be_u32_at(blob, 12)? != CSSLOT_CODEDIRECTORY
        {
            return None;
        }
        let at = be_u32_at(blob, 16)? as usize;
        let directory = blob.get(at..at.checked_add(be_u32_at(blob, at + 4)? as usize)?)?;
        let version = be_u32_at(directory, 8)?;
        let flags = be_u32_at(directory, 12)?;
        let hash_offset = be_u32_at(directory, 16)? as usize;
        let special_slots = be_u32_at(directory, 24)?;
        let code_slots = be_u32_at(directory, 28)? as usize;
        let page_shift = *directory.get(39)?;
        if be_u32_at(directory, 0)? != CSMAGIC_CODEDIRECTORY
            || !CODE_DIRECTORY_VERSIONS.contains(&version)
            || flags & CS_LINKER_SIGNED == 0
            || special_slots != 0
            || be_u32_at(directory, 32)? as usize != code_limit
            || *directory.get(36)? != 32
            || *directory.get(37)? != CS_HASHTYPE_SHA256
            || !(12..=16).contains(&page_shift)
            // No scatter vector, and no 64-bit code limit.
            || be_u32_at(directory, 44)? != 0
            || (version >= 0x2_0300
                && directory.get(CODE_LIMIT_64..CODE_LIMIT_64 + 8)? != [0; 8])
        {
            return None;
        }
        let page_size = 1_u64 << page_shift;
        if code_slots as u64 != (code_limit as u64).div_ceil(page_size) {
            return None;
        }
        let hashes = directory
            .get(hash_offset..hash_offset.checked_add(code_slots.checked_mul(32)?)?)?
            .as_chunks::<32>()
            .0
            .to_vec();
        Some(Self {
            header: directory.get(..hash_offset)?.to_vec(),
            hashes,
            page_size,
        })
    }

    /// Hash the pages of `bytes` that `changed` touches into the signature
    /// parsed from it, which keeps its size and place.
    fn reseal<'a>(
        &self,
        bytes: &mut [u8],
        code_limit: usize,
        changed: impl Iterator<Item = &'a Range<usize>>,
    ) -> Result<()> {
        let page = usize::try_from(self.page_size)?;
        let at = be_u32_at(bytes, code_limit + 16)
            .ok_or_else(|| eyre::eyre!("signature has no CodeDirectory"))?;
        let slots = code_limit + at as usize + self.header.len();
        let dirty = changed
            .flat_map(|range| range.start / page..=(range.end - 1) / page)
            .collect::<std::collections::BTreeSet<_>>();
        for index in dirty {
            let start = index * page;
            let end = (start + page).min(code_limit);
            let hash: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&bytes[start..end]).into();
            bytes
                .get_mut(slots + index * 32..slots + index * 32 + 32)
                .ok_or_else(|| eyre::eyre!("signature has no hash for page {index}"))?
                .copy_from_slice(&hash);
        }
        Ok(())
    }

    /// The size [`Self::encode`] gives a signature over `pages` pages.
    fn encoded_size(&self, pages: u64) -> Option<usize> {
        let hashes = usize::try_from(pages).ok()?.checked_mul(32)?;
        Some((20 + self.header.len() + hashes).next_multiple_of(16))
    }

    /// The signature again, for signed bytes now ending at `code_limit` and
    /// hashing to `hashes`.
    fn encode(&self, code_limit: u32, hashes: &[[u8; 32]]) -> Option<Vec<u8>> {
        let mut directory = self.header.clone();
        for hash in hashes {
            directory.extend_from_slice(hash);
        }
        let length = u32::try_from(directory.len()).ok()?;
        put_be_u32(&mut directory, 4, length);
        put_be_u32(&mut directory, 28, u32::try_from(hashes.len()).ok()?);
        put_be_u32(&mut directory, 32, code_limit);
        let mut blob = Vec::with_capacity(20 + directory.len());
        blob.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
        blob.extend_from_slice(&length.checked_add(20)?.to_be_bytes());
        blob.extend_from_slice(&1_u32.to_be_bytes());
        blob.extend_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
        blob.extend_from_slice(&20_u32.to_be_bytes());
        blob.extend_from_slice(&directory);
        blob.resize(blob.len().next_multiple_of(16), 0);
        Some(blob)
    }
}

/// What [`patch`] did with a program.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Patched {
    /// Rewritten and renamed into place.
    Rewritten,
    /// Nothing in its debug map needed rewriting.
    Unchanged,
    /// Not a layout or a signature this reproduces; rewrite it the long way.
    Unsupported,
}

/// [`make_absolute`] without reading or writing the whole program.
///
/// A debug build's program is mostly code and symbols the debug map does not
/// touch: mise's is 745 MB, of which the names this rewrites are a few
/// kilobytes. So the staged program is a clone of the original, patched where
/// the names change -- the load commands, the `N_OSO` symbols, and the end of
/// the string table -- and its ld64 signature is sealed again by rehashing
/// only the pages those patches touched. The other page hashes are the
/// linker's, over bytes the clone shares with the original. Running `codesign`
/// instead read and hashed every page again, which took most of a second per
/// link of a large program.
#[cfg(unix)]
fn patch(program: &Path, prefix: &Path) -> Result<Patched> {
    use std::os::unix::fs::FileExt as _;

    let source = std::fs::File::open(program)
        .wrap_err_with(|| format!("failed to open {}", program.display()))?;
    let length = usize::try_from(source.metadata()?.len())?;
    let mut header = [0_u8; HEADER_SIZE];
    if source.read_exact_at(&mut header, 0).is_err() || u32_at(&header, 0) != Some(MAGIC_64) {
        return Ok(Patched::Unchanged);
    }
    let Some(commands_end) = u32_at(&header, 20)
        .and_then(|size| HEADER_SIZE.checked_add(size as usize))
        .filter(|end| *end <= length)
    else {
        return Ok(Patched::Unchanged);
    };
    let mut commands = vec![0_u8; commands_end];
    source.read_exact_at(&mut commands, 0)?;
    let Some(layout) = layout_within(&commands, length) else {
        return Ok(Patched::Unchanged);
    };
    let Some(prefix) = prefix.to_str().map(|prefix| prefix.trim_end_matches('/')) else {
        return Ok(Patched::Unchanged);
    };

    // Each `N_OSO` symbol the long way would rename, and its new name.
    let mut renamed = Vec::new();
    let mut chunk = Vec::new();
    let mut at = layout.symbols.start;
    while at < layout.symbols.end {
        let size = SYMBOL_CHUNK.min(layout.symbols.end - at);
        chunk.resize(size, 0);
        source.read_exact_at(&mut chunk, at as u64)?;
        for (index, symbol) in chunk.as_chunks::<NLIST_SIZE>().0.iter().enumerate() {
            if symbol[4] != N_OSO {
                continue;
            }
            let Some(name) = u32_at(symbol, 0)
                .and_then(|index| read_name(&source, &layout.strings, index as usize))
            else {
                continue;
            };
            let file = name
                .split_once('(')
                .map_or(name.as_str(), |(archive, _)| archive);
            if !name.starts_with('/')
                && !Path::new(file).is_absolute()
                && Path::new(prefix).join(file).is_file()
            {
                renamed.push((at + index * NLIST_SIZE, format!("{prefix}/{name}")));
            }
        }
        at += size;
    }
    if renamed.is_empty() {
        return Ok(Patched::Unchanged);
    }
    let Some((command, signature_at)) = layout.signature.clone() else {
        // Nothing to seal again; the long way is no slower here.
        return Ok(Patched::Unsupported);
    };
    if signature_at > length
        || signature_at < layout.strings.end
        || signature_at - layout.strings.end >= 16
    {
        return Ok(Patched::Unsupported);
    }
    let Some(signature_size) = u32_at(&commands, command.start + 12) else {
        return Ok(Patched::Unsupported);
    };
    let Some(signature_end) = signature_at
        .checked_add(signature_size as usize)
        .filter(|end| *end <= length)
    else {
        return Ok(Patched::Unsupported);
    };
    let mut blob = vec![0_u8; signature_end - signature_at];
    source.read_exact_at(&mut blob, signature_at as u64)?;
    let Some(signature) = LinkerSignature::parse(&blob, signature_at) else {
        return Ok(Patched::Unsupported);
    };

    // The new end of the string table, as the long way lays it out.
    let mut tail = Vec::new();
    let mut symbols = Vec::with_capacity(renamed.len());
    for (symbol, name) in &renamed {
        let Ok(index) = u32::try_from(layout.strings.end + tail.len() - layout.strings.start)
        else {
            return Ok(Patched::Unsupported);
        };
        symbols.push((*symbol, index));
        tail.extend_from_slice(name.as_bytes());
        tail.push(0);
    }
    let code_limit = (layout.strings.end + tail.len()).next_multiple_of(16);
    tail.resize(code_limit - layout.strings.end, 0);
    let (Ok(strings_size), Ok(code_limit_32)) = (
        u32::try_from(code_limit - layout.strings.start),
        u32::try_from(code_limit),
    ) else {
        return Ok(Patched::Unsupported);
    };
    let pages = (code_limit as u64).div_ceil(signature.page_size);
    let Some(sealed_size) = signature.encoded_size(pages) else {
        return Ok(Patched::Unsupported);
    };
    let Some(file_size) = u64_at(&commands, layout.linkedit + 40)
        .and_then(|offset| ((code_limit + sealed_size) as u64).checked_sub(offset))
    else {
        return Ok(Patched::Unsupported);
    };
    // Every signed byte is final before any page is hashed, and the load
    // commands are signed: the signature's own size and place are in them.
    put_u32(&mut commands, layout.symtab + 20, strings_size);
    put_u32(&mut commands, command.start + 8, code_limit_32);
    put_u32(
        &mut commands,
        command.start + 12,
        u32::try_from(sealed_size)?,
    );
    put_u64(&mut commands, layout.linkedit + 48, file_size);
    put_u64(
        &mut commands,
        layout.linkedit + 32,
        file_size.next_multiple_of(PAGE_SIZE),
    );

    // Pages the patches touch get new hashes; the rest keep the linker's.
    let page = signature.page_size;
    let mut dirty = std::collections::BTreeSet::new();
    dirty.extend(0..(commands_end as u64).div_ceil(page));
    for (symbol, _) in &symbols {
        dirty.insert(*symbol as u64 / page);
        dirty.insert((*symbol as u64 + 3) / page);
    }
    dirty.extend(layout.strings.end as u64 / page..pages);

    let (Some(directory), Some(name)) = (program.parent(), program.file_name()) else {
        return Ok(Patched::Unsupported);
    };
    let staging = tempfile::tempdir_in(directory)?;
    let staged = staging.path().join(name);
    reflink_copy::reflink_or_copy(program, &staged)
        .wrap_err_with(|| format!("failed to clone {}", program.display()))?;
    std::fs::set_permissions(&staged, writable(std::fs::metadata(program)?.permissions()))?;
    let output = std::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .open(&staged)?;
    output.set_len(code_limit as u64)?;
    output.write_all_at(&commands, 0)?;
    for (symbol, index) in &symbols {
        output.write_all_at(&index.to_le_bytes(), *symbol as u64)?;
    }
    output.write_all_at(&tail, layout.strings.end as u64)?;

    let mut hashes = Vec::with_capacity(usize::try_from(pages)?);
    let mut buffer = vec![0_u8; usize::try_from(page)?];
    for index in 0..pages {
        if !dirty.contains(&index)
            && let Some(hash) = signature.hashes.get(usize::try_from(index)?)
        {
            hashes.push(*hash);
            continue;
        }
        let start = index * page;
        let end = (start + page).min(code_limit as u64);
        let bytes = &mut buffer[..usize::try_from(end - start)?];
        output.read_exact_at(bytes, start)?;
        hashes.push(<sha2::Sha256 as sha2::Digest>::digest(&*bytes).into());
    }
    let Some(sealed) = signature.encode(code_limit_32, &hashes) else {
        return Ok(Patched::Unsupported);
    };
    if sealed.len() != sealed_size {
        return Ok(Patched::Unsupported);
    }
    output.write_all_at(&sealed, code_limit as u64)?;
    drop(output);
    std::fs::rename(&staged, program)
        .wrap_err_with(|| format!("failed to replace {}", program.display()))?;
    Ok(Patched::Rewritten)
}

/// The string at `index` in the string table at `strings`.
#[cfg(unix)]
fn read_name(file: &std::fs::File, strings: &Range<usize>, index: usize) -> Option<String> {
    use std::os::unix::fs::FileExt as _;

    let start = strings.start.checked_add(index)?;
    if start >= strings.end {
        return None;
    }
    let mut name = Vec::new();
    let mut buffer = [0_u8; 512];
    let mut at = start;
    while at < strings.end && name.len() < MAX_NAME {
        let size = buffer.len().min(strings.end - at);
        let read = file.read_at(&mut buffer[..size], at as u64).ok()?;
        if read == 0 {
            return None;
        }
        if let Some(end) = buffer[..read].iter().position(|&byte| byte == 0) {
            name.extend_from_slice(&buffer[..end]);
            return String::from_utf8(name).ok();
        }
        name.extend_from_slice(&buffer[..read]);
        at += read;
    }
    None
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

/// Name each object the debug map of `program` records under `prefix`, however
/// the directories are spelled, relative to it: what `-oso_prefix` writes for
/// a name that starts with the prefix itself.
///
/// The names are shortened where they are, so nothing in the program moves.
#[cfg(unix)]
pub(crate) fn make_relative(program: &Path, prefix: &Path) -> Result<()> {
    let mut bytes =
        std::fs::read(program).wrap_err_with(|| format!("failed to read {}", program.display()))?;
    let Ok(prefix) = prefix.canonicalize() else {
        return Ok(());
    };
    let Some(layout) = layout(&bytes) else {
        return Ok(());
    };
    let renamed = entries(&bytes, &layout)
        .filter_map(|(symbol, name)| {
            // The member of `archive(member)` is no part of the path, and the
            // directories in the path may hold parentheses of their own.
            let file = name
                .strip_suffix(')')
                .and_then(|name| name.rsplit_once('('))
                .map_or(name, |(archive, _)| archive);
            let file = Path::new(file);
            if !file.is_absolute() {
                return None;
            }
            let directory = file.parent()?.canonicalize().ok()?;
            let relative = directory
                .strip_prefix(&prefix)
                .ok()?
                .join(file.file_name()?);
            let mut relative = relative.to_str()?.to_owned();
            relative.push_str(&name[file.as_os_str().len()..]);
            let at = layout.strings.start + u32_at(&bytes, symbol)? as usize;
            (relative.len() <= name.len()).then(|| (at..at + name.len(), relative))
        })
        .collect::<Vec<_>>();
    if renamed.is_empty() {
        return Ok(());
    }
    let signed = layout.signature.map(|(_, code_limit)| code_limit);
    // Read before the names change.
    let signature = signed.and_then(|code_limit| {
        Some((
            code_limit,
            LinkerSignature::parse(bytes.get(code_limit..)?, code_limit)?,
        ))
    });
    for (range, name) in &renamed {
        bytes[range.clone()].fill(0);
        bytes[range.start..range.start + name.len()].copy_from_slice(name.as_bytes());
    }
    if let Some((code_limit, signature)) = &signature {
        let ranges = renamed.iter().map(|(range, _)| range);
        signature.reseal(&mut bytes, *code_limit, ranges)?;
    }
    replace(program, &bytes, signed.is_some() && signature.is_none())
}

/// Only ld64 writes a debug map, and only Apple hosts run it.
#[cfg(not(unix))]
pub(crate) fn make_relative(_program: &Path, _prefix: &Path) -> Result<()> {
    Ok(())
}

/// Rename a program holding `bytes` over `program`, signing it again first when
/// `resign` says its signature no longer covers it.
fn replace(program: &Path, bytes: &[u8], resign: bool) -> Result<()> {
    let (Some(directory), Some(name)) = (program.parent(), program.file_name()) else {
        return Ok(());
    };
    let staging = tempfile::tempdir_in(directory)?;
    let staged = staging.path().join(name);
    std::fs::write(&staged, bytes)?;
    std::fs::set_permissions(&staged, writable(std::fs::metadata(program)?.permissions()))?;
    if resign {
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

/// Make the debug map of `program` name its objects under `prefix` by absolute
/// path, signing it again if it was signed. The new program is renamed into
/// place, so a copy the store shares through a hard link is left alone.
pub(crate) fn make_absolute(program: &Path, prefix: &Path) -> Result<()> {
    #[cfg(unix)]
    match patch(program, prefix)? {
        Patched::Rewritten | Patched::Unchanged => return Ok(()),
        Patched::Unsupported => {}
    }
    let bytes =
        std::fs::read(program).wrap_err_with(|| format!("failed to read {}", program.display()))?;
    let Some((rebased, signed)) = rebased(&bytes, prefix) else {
        return Ok(());
    };
    replace(program, &rebased, signed)
}

#[cfg(test)]
#[path = "debug_map_tests.rs"]
mod tests;
