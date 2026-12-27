//! Whether the inline assembly in a Rust source file could read a file.
//!
//! An assembler reads another file only through a directive, such as `.incbin`
//! or `.include`, or through a macro it was given by one. Every directive is
//! spelled with a `.`, so assembly whose whole text is written out, without
//! one, reads nothing. The rule is deliberately narrow: anything that could
//! put other text into the assembly is refused rather than followed.

use proc_macro2::{Delimiter, TokenStream, TokenTree};

/// The largest source that is split into tokens, which takes many times its
/// size in memory.
pub(crate) const SOURCE_LIMIT: u64 = 1024 * 1024;

/// How source code usually asks for inline assembly. The macros can be renamed,
/// but only by a `use` that names them.
const SPELLINGS: [&str; 5] = ["global_asm", "naked_asm", "asm!", "arch::asm", "asm as"];

/// Whether `source` may ask for inline assembly: by one of [`SPELLINGS`], or by
/// `asm` as a whole name, which may be renamed over lines, listed in a `use`,
/// or handed to a macro.
pub(crate) fn may_assemble(source: &[u8]) -> bool {
    may_assemble_piece(source, true, true)
}

/// [`may_assemble`] of part of a source. A name at an edge that is not the
/// source's own may be part of a longer one, so it is left to the piece that
/// shows what is next to it.
fn may_assemble_piece(source: &[u8], at_start: bool, at_end: bool) -> bool {
    SPELLINGS
        .iter()
        .any(|text| memchr::memmem::find(source, text.as_bytes()).is_some())
        || memchr::memmem::find_iter(source, b"asm").any(|at| {
            let goes_on = |next: &u8| next.is_ascii_alphanumeric() || *next == b'_';
            let starts_a_name = match at.checked_sub(1) {
                Some(before) => !goes_on(&source[before]),
                None => at_start,
            };
            // Anything may follow a name handed to a macro, as in `asm="nop"`.
            let ends_a_name = source.get(at + 3).map_or(at_end, |next| !goes_on(next));
            starts_a_name && ends_a_name
        })
}

/// [`may_assemble`] of a source too large to hold, a piece at a time.
pub(crate) fn may_assemble_in(mut source: impl std::io::Read) -> std::io::Result<bool> {
    // Longer than any spelling and what follows it, so none is cut in two.
    const OVERLAP: usize = 16;
    let mut buffer = vec![0; 64 * 1024];
    let mut kept = 0;
    let mut at_start = true;
    loop {
        let read = match source.read(&mut buffer[kept..]) {
            Ok(0) => return Ok(may_assemble_piece(&buffer[..kept], at_start, true)),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let filled = kept + read;
        if may_assemble_piece(&buffer[..filled], at_start, false) {
            return Ok(true);
        }
        kept = filled.min(OVERLAP);
        at_start &= kept == filled;
        buffer.copy_within(filled - kept..filled, 0);
    }
}

/// Whether `text` spells a directive that makes an assembler read another
/// file: `.incbin` in any form, or `.include` where it is not a field or a
/// method. One put together from pieces is not seen.
pub(crate) fn names_a_file_directive(text: &[u8]) -> bool {
    let starts_with = |at: usize, word: &[u8]| {
        text.get(at..at + word.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(word))
    };
    memchr::memchr2_iter(b'i', b'I', text).any(|at| {
        starts_with(at, b"incbin")
            || (at > 0
                && text[at - 1] == b'.'
                && starts_with(at, b"include")
                && is_include_directive(&text[..at - 1], &text[at + b"include".len()..]))
    })
}

/// Whether a `.include` between `before` and `after` can be the directive. Rust
/// spells a field or a method of that name the same way.
fn is_include_directive(before: &[u8], after: &[u8]) -> bool {
    if after.first().is_some_and(|next| {
        next.is_ascii_alphanumeric() || matches!(next, b'_' | b'(' | b':' | b'`')
    }) {
        return false;
    }
    match before.last() {
        // An escape ends a line or a word of the assembly, as in `nop\n.include`.
        _ if ends_with_escape(before) => true,
        // An assembler takes `.` for part of a name, so this is a longer one,
        // unless the name is a macro's argument, which is replaced first: `$0` by
        // an assembler for Apple's systems, and `$before` by rustc, as in
        // `stringify!($before.include "file")`, where it can be a `;`.
        Some(last) if is_name_byte(*last) || *last == b'.' => {
            let name = before.iter().rev().take_while(|byte| is_name_byte(**byte));
            before.iter().rev().nth(name.count()) == Some(&b'$') && operand_may_follow(after)
        }
        // Either a statement of its own or, in Rust, a line of a method chain
        // or a field of what the bracket closes.
        Some(last)
            if last.is_ascii_whitespace()
                || !last.is_ascii()
                || matches!(last, b')' | b']' | b'}' | b'?')
                || before.ends_with(b"*/") =>
        {
            operand_may_follow(after)
        }
        _ => true,
    }
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `text` begins with what can be the operand of a directive: a string,
/// which may be escaped, in the next literal, or a macro's argument. Whitespace
/// and comments can come first, since rustc removes them from what a macro is
/// given.
///
/// A block comment that is not closed or holds another counts, since they nest
/// in Rust but not in assembly. So does anything not settled within a short
/// distance, or many mentions could each search the same long text.
fn operand_may_follow(text: &[u8]) -> bool {
    const LIMIT: usize = 1024;
    let goes_on = text.len() > LIMIT;
    let mut text = &text[..text.len().min(LIMIT)];
    loop {
        text = text.trim_ascii_start();
        if let Some(comment) = text.strip_prefix(b"/*") {
            match memchr::memmem::find(comment, b"*/") {
                Some(end) if memchr::memmem::find(&comment[..end], b"/*").is_none() => {
                    text = &comment[end + 2..];
                }
                _ => return true,
            }
        } else if text.starts_with(b"//") {
            match memchr::memchr(b'\n', text) {
                Some(end) => text = &text[end..],
                // An operand cannot follow a comment that ends the file.
                None => return goes_on,
            }
        } else {
            // Rust takes some other characters for whitespace, and the limit may
            // have cut the start of a comment in two.
            return text.first().is_none_or(|next| {
                matches!(next, b'"' | b'\\' | b'$') || next.is_ascii_control() || !next.is_ascii()
            }) || (goes_on && text == b"/");
        }
    }
}

/// Whether `text` ends with an escape that stands for one character, other than
/// `\u{...}`.
fn ends_with_escape(text: &[u8]) -> bool {
    matches!(text, [.., b'\\', b'n' | b'r' | b't' | b'0'])
        || matches!(text, [.., b'\\', b'x', high, low]
            if high.is_ascii_hexdigit() && low.is_ascii_hexdigit())
}

/// Whether the code of `source` names an inline assembly macro, rather than a
/// comment or a string in it. Outside a macro's arguments, only a call or an
/// import does, not a module or a variable of that name. A source that cannot
/// be split into tokens, or is larger than [`SOURCE_LIMIT`], counts when it
/// [may](may_assemble).
pub(crate) fn assembles(source: &[u8]) -> bool {
    if !may_assemble(source) {
        return false;
    }
    let Some(tokens) = std::str::from_utf8(source)
        .ok()
        .filter(|source| source.len() as u64 <= SOURCE_LIMIT)
        .and_then(|source| source.parse::<TokenStream>().ok())
    else {
        return true;
    };
    // Each stream goes with whether any use of the name in it counts.
    let mut pending = vec![(tokens, false)];
    while let Some((tokens, any_use)) = pending.pop() {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut importing = false;
        for (at, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => {
                    let counts = any_use || importing || is_given_to_a_macro(&tokens[..at]);
                    pending.push((group.stream(), counts));
                }
                // `use<...>` is a precise capture.
                TokenTree::Ident(ident) if ident == "use" => {
                    importing = !tokens.get(at + 1).is_some_and(|next| is_punct(next, '<'));
                }
                TokenTree::Ident(ident)
                    if matches!(name(ident).as_str(), "asm" | "global_asm" | "naked_asm")
                        && (any_use
                            || importing
                            || tokens.get(at + 1).is_some_and(|next| is_punct(next, '!'))) =>
                {
                    return true;
                }
                token if is_punct(token, ';') => importing = false,
                _ => {}
            }
        }
    }
    false
}

/// Whether every use of inline assembly in `source` is an `asm!` whose
/// templates are string literals that hold no directive, or an import of it.
/// Either has to name `core::arch` or `std::arch` if it names a path, since
/// another crate's `asm!` can expand to anything. For the same reason a bare
/// `asm!` counts unless the source imports it by name from there: otherwise a
/// glob could be what brought it.
///
/// An `asm` in any other place counts, since a `macro_rules!` can be handed the
/// name and call it. Outside a macro's arguments, a module of that name does
/// not. Inside them, an import of `asm` counts too: it may be only what the
/// macro matches on. So does a module named `core` or `std`, and so does a source that cannot be split into tokens, or is
/// larger than [`SOURCE_LIMIT`].
pub(crate) fn reads_no_file(source: &[u8]) -> bool {
    let Some(tokens) = std::str::from_utf8(source)
        .ok()
        .filter(|source| source.len() as u64 <= SOURCE_LIMIT)
        .and_then(|source| source.parse::<TokenStream>().ok())
    else {
        return false;
    };
    // Each stream goes with whether a macro is given it.
    let mut pending = vec![(tokens, false)];
    let (mut bare, mut imported) = (false, false);
    while let Some((tokens, in_macro)) = pending.pop() {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut at = 0;
        // Where the last `use` declaration ends.
        let mut declared = 0;
        while let Some(token) = tokens.get(at) {
            at += 1;
            let ident = match token {
                TokenTree::Group(group) => {
                    let given = in_macro || is_given_to_a_macro(&tokens[..at - 1]);
                    pending.push((group.stream(), given));
                    continue;
                }
                TokenTree::Ident(ident) => name(ident),
                _ => continue,
            };
            match ident.as_str() {
                "global_asm" | "naked_asm" => return false,
                // Another crate under this name would pass for the builtin one.
                // A cast to a type of theirs goes on with `::`, though to a macro
                // that is one more token to match.
                "as" | "mod"
                    if matches!(tokens.get(at), Some(TokenTree::Ident(next))
                        if is_builtin_root(&name(next)))
                        && (ident == "mod" || in_macro || !is_path_start(&tokens[at + 1..])) =>
                {
                    return false;
                }
                // `r#use` is a name, and `use<...>` is a precise capture.
                "use"
                    if matches!(token, TokenTree::Ident(keyword) if keyword == "use")
                        && !tokens.get(at).is_some_and(|next| is_punct(next, '<')) =>
                {
                    // One declaration ends before the next begins, and going
                    // over many to the same `;` would take quadratic time.
                    if at <= declared {
                        return false;
                    }
                    declared = tokens[at..]
                        .iter()
                        .position(|token| is_punct(token, ';'))
                        .map_or(tokens.len(), |end| at + end);
                    if let Some(import) = import(&tokens[at..]) {
                        if !import.plain {
                            return false;
                        }
                        imported |= import.asm;
                        // A macro may match any of these tokens, so what it
                        // is handed gets every other check as well.
                        if !in_macro {
                            at += import.length;
                        }
                    }
                }
                "asm"
                    if !in_macro
                        && (is_path_start(&tokens[at..]) || is_module_name(&tokens[..at - 1])) => {}
                "asm" => {
                    let before = &tokens[..at - 1];
                    if !is_path_end(before) {
                        bare = true;
                    } else if !is_builtin_path(before) {
                        return false;
                    }
                    let (Some(bang), Some(TokenTree::Group(arguments))) =
                        (tokens.get(at), tokens.get(at + 1))
                    else {
                        return false;
                    };
                    if !is_punct(bang, '!') || !invocation_reads_no_file(arguments.stream()) {
                        return false;
                    }
                    // The operands may hold assembly of their own.
                    pending.push((arguments.stream(), in_macro));
                    at += 2;
                }
                _ => {}
            }
        }
    }
    imported || !bare
}

/// A `use` declaration.
struct Import {
    /// How many tokens it takes after the `use`.
    length: usize,
    /// Whether it leaves every assembly macro under its own name, takes `asm`
    /// from nowhere else than `core::arch` or `std::arch`, and brings in
    /// nothing under the name of either crate.
    plain: bool,
    /// Whether it brings in something named `asm`.
    asm: bool,
}

/// Whether a group that follows `tokens` is what a macro is called or defined
/// with.
fn is_given_to_a_macro(tokens: &[TokenTree]) -> bool {
    match tokens {
        [.., TokenTree::Ident(_), bang] if is_punct(bang, '!') => true,
        [.., TokenTree::Ident(rules), bang, TokenTree::Ident(_)] => {
            rules == "macro_rules" && is_punct(bang, '!')
        }
        _ => false,
    }
}

/// Whether a name that follows `tokens` is that of a module being declared.
fn is_module_name(tokens: &[TokenTree]) -> bool {
    matches!(tokens, [.., TokenTree::Ident(keyword)] if keyword == "mod")
}

/// The longest path and the most branches of a `use` tree that are followed,
/// which bounds the memory that takes.
const PATH_LIMIT: usize = 1024;
const BRANCH_LIMIT: usize = 1024;

/// The `use` declaration `tokens` go on with. `None` when they are not a use
/// tree, as after the `use` of a precise capture.
fn import(tokens: &[TokenTree]) -> Option<Import> {
    let length = tokens.iter().position(|token| is_punct(token, ';'))?;
    // Each tree goes with the path that leads to it.
    let mut pending = vec![(Vec::new(), tokens[..length].to_vec())];
    let mut plain = true;
    let mut asm = false;
    while let Some((prefix, tree)) = pending.pop() {
        let mut path: Vec<String> = prefix.clone();
        let mut previous = String::new();
        for (at, token) in tree.iter().enumerate() {
            match token {
                TokenTree::Ident(ident) => {
                    let ident = name(ident);
                    let assembles = matches!(ident.as_str(), "global_asm" | "naked_asm");
                    let renames = previous == "asm" && ident == "as";
                    let builtin = matches!(&path[..], [root, module]
                        if is_builtin_root(root) && module == "arch");
                    // A module of that name brings in no macro.
                    let module = is_path_start(&tree[at + 1..]);
                    let foreign = ident == "asm" && !builtin && !module;
                    // A `self` brings in the last name of its path. One renamed
                    // binds the new name instead, which the `as` is checked for.
                    let renamed = matches!(tree.get(at + 1),
                        Some(TokenTree::Ident(next)) if next == "as");
                    let shadows = !renamed
                        && ((is_builtin_root(&ident) && !path.is_empty() && !module)
                            || (ident == "self"
                                && path.last().is_some_and(|last| {
                                    last == "asm" || (path.len() > 1 && is_builtin_root(last))
                                })));
                    plain &= !(assembles || renames || foreign || shadows);
                    asm |= ident == "asm" && !module;
                    path.push(ident.clone());
                    previous = ident;
                }
                TokenTree::Punct(punct) if matches!(punct.as_char(), ':' | '*') => {
                    previous.clear();
                }
                TokenTree::Punct(punct) if punct.as_char() == ',' => {
                    path.truncate(prefix.len());
                    previous.clear();
                }
                TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                    let length: usize = path.iter().map(String::len).sum();
                    if length > PATH_LIMIT || pending.len() >= BRANCH_LIMIT {
                        plain = false;
                        continue;
                    }
                    pending.push((path.clone(), group.stream().into_iter().collect()));
                    previous.clear();
                }
                _ => return None,
            }
        }
    }
    Some(Import {
        length: length + 1,
        plain,
        asm,
    })
}

/// Whether `tokens` end with the `::` of a path.
fn is_path_end(tokens: &[TokenTree]) -> bool {
    matches!(tokens, [.., first, second] if is_punct(first, ':') && is_punct(second, ':'))
}

/// Whether `tokens` begin with the `::` of a path.
fn is_path_start(tokens: &[TokenTree]) -> bool {
    matches!(tokens, [first, second, ..] if is_punct(first, ':') && is_punct(second, ':'))
}

fn is_builtin_root(name: &str) -> bool {
    matches!(name, "core" | "std")
}

/// Keywords an expression can follow, so that a `::` after one begins a path
/// rather than going on with it.
const BEFORE_EXPRESSION: [&str; 8] = [
    "break", "else", "if", "in", "match", "return", "while", "yield",
];

/// Whether the path `tokens` end with is `core::arch::` or `std::arch::` and no
/// more, after an optional `::`. Those names further along a path, as in
/// `dep::core::arch::`, are someone else's.
fn is_builtin_path(tokens: &[TokenTree]) -> bool {
    let Some(start) = tokens.len().checked_sub(6) else {
        return false;
    };
    let (before, path) = tokens.split_at(start);
    let goes_on = match before {
        [.., segment, first, second] if is_punct(first, ':') && is_punct(second, ':') => {
            match segment {
                // As written, `r#return` is a name; `return` is not.
                TokenTree::Ident(ident) => !BEFORE_EXPRESSION.contains(&ident.to_string().as_str()),
                _ => is_punct(segment, '>'),
            }
        }
        _ => false,
    };
    !goes_on && is_builtin_import(path)
}

/// Whether `tokens` begin with `core::arch::` or `std::arch::`, after an
/// optional `::`.
fn is_builtin_import(tokens: &[TokenTree]) -> bool {
    let tokens = match tokens {
        [first, second, rest @ ..] if is_punct(first, ':') && is_punct(second, ':') => rest,
        _ => tokens,
    };
    let [TokenTree::Ident(root), _, _, TokenTree::Ident(module), ..] = tokens else {
        return false;
    };
    is_builtin_root(&name(root))
        && name(module) == "arch"
        && is_path_end(&tokens[..3])
        && tokens.len() >= 6
        && is_path_end(&tokens[..6])
}

/// Whether an `asm!` with `arguments` assembles only text that is written in
/// them, none of it a directive.
fn invocation_reads_no_file(arguments: TokenStream) -> bool {
    // A `sym` operand puts a name chosen elsewhere into the text, and a `$` is
    // a macro's own argument, which can be anything.
    let mut pending = vec![arguments.clone()];
    while let Some(tokens) = pending.pop() {
        for token in tokens {
            match token {
                TokenTree::Group(group) => pending.push(group.stream()),
                TokenTree::Ident(ident) if name(&ident) == "sym" => return false,
                TokenTree::Punct(punct) if punct.as_char() == '$' => return false,
                _ => {}
            }
        }
    }
    // The templates come first, and rustc accepts none after an operand.
    let mut tokens = arguments.into_iter();
    loop {
        match tokens.next() {
            None => return true,
            Some(TokenTree::Literal(template)) => {
                if !is_plain_template(&template.to_string()) {
                    return false;
                }
                match tokens.next() {
                    None => return true,
                    Some(comma) if is_punct(&comma, ',') => {}
                    Some(_) => return false,
                }
            }
            Some(TokenTree::Ident(first)) => {
                // Only a keyword as written begins an operand: `r#options` is
                // an ordinary name, and rustc takes `options!()` for a
                // template that a macro builds.
                return match first.to_string().as_str() {
                    "const" => true,
                    "in" | "out" | "inout" | "lateout" | "inlateout" | "label" | "clobber_abi"
                    | "options" => {
                        matches!(tokens.next(), Some(TokenTree::Group(_)))
                    }
                    // `name = in(reg) value`.
                    _ => tokens.next().is_some_and(|next| is_punct(&next, '=')),
                };
            }
            Some(_) => return false,
        }
    }
}

/// Whether `literal`, as written, is a string with no `.` in it and no escape
/// that could stand for one.
fn is_plain_template(literal: &str) -> bool {
    let Some(text) = literal
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    else {
        return false;
    };
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match character {
            '.' => return false,
            '\\' if !matches!(characters.next(), Some('n' | 't' | '"' | '\\')) => return false,
            _ => {}
        }
    }
    true
}

fn name(ident: &proc_macro2::Ident) -> String {
    let ident = ident.to_string();
    ident.strip_prefix("r#").map(str::to_owned).unwrap_or(ident)
}

fn is_punct(token: &TokenTree, character: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == character)
}

#[cfg(test)]
mod tests {
    use super::{assembles, may_assemble, names_a_file_directive, reads_no_file};

    #[test]
    fn directives_that_read_a_file_are_found() {
        for text in [
            r#".incbin \"blob\""#,
            r#"\t.INCBIN "blob""#,
            r#"concat!(".", "incbin")"#,
            ".include \"macros.inc\"",
            r#"".include", " \"macros.inc\"""#,
            ".INCLUDE\t\"macros.inc\"",
            ".include",
            "nop\n    .include \"macros.inc\"",
            "nop;.include \"macros.inc\"",
            "start:.include \"macros.inc\"",
            "/* macros */.include \"macros.inc\"",
            ".text\n.include /* macros */ \"macros.inc\"",
            "nop;/**/.include \"macros.inc\"",
            ".macro load\n$0.include \"macros.inc\"\n.endmacro",
            ".macro load\n$0$1.include $2\n.endmacro",
            "stringify!($before.include \"macros.inc\")",
            ".macro load a\n\\a\\().include \"macros.inc\"\n.endm",
            ".text\n.include/**/ /* macros */\"macros.inc\"",
            ".text\n.include /* macros",
            "stringify!(nop; .include /* a /* b */ c */ \"macros.inc\")",
            "stringify!(nop; .include\u{200e}\"macros.inc\")",
            "stringify!(nop; .include\u{b}\"macros.inc\")",
            "stringify!(nop; .include // macros\n \"macros.inc\")",
            "stringify!(nop; .include // a\n /* b */ // c\n \"macros.inc\")",
            "load().include /* flag */ && x;\n.include /* macros */ \"macros.inc\"",
            ".macro load file\n.include \\file\n.endm",
            r#"asm!("nop\n.include \"macros.inc\"")"#,
            r#"asm!("nop\t.include\t\"macros.inc\"")"#,
            r#"asm!("nop\x0a.include \"macros.inc\"")"#,
            r#"asm!("nop\u{a}.include \"macros.inc\"")"#,
            r#"asm!("nop; .include ", "\"macros.inc\"")"#,
            r#"asm!("nop; .include", " \"macros.inc\"")"#,
            "stringify!(nop; .include $file)",
            "// .include \"macros.inc\"",
        ] {
            assert!(names_a_file_directive(text.as_bytes()), "{text}");
        }
        for text in [
            "include!(\"a.rs\")",
            "include_bytes!(\"a\")",
            "globs.include(pattern)",
            "globs.include::<T>(pattern)",
            "options.included",
            "options.include_all",
            "c.include",
            "if c.include { 1 } else { 2 }",
            "c.include && x",
            "skip(job.include);",
            "form.include.any()",
            "form.include?.any()",
            "c.include = true;",
            "Cfg { include: c.include }",
            "pair.0.include as u8",
            "0..include",
            "find(name)?.include;",
            "all[0].include,",
            "load().include }",
            "c/**/.include;",
            "c /* cfg */.include;",
            "/* cfg */ c.include;",
            "macro_rules! get { ($c:expr) => { $c.include } }",
            "macro_rules! get { ($c:expr) => { if $c.include { 1 } else { 0 } } }",
            "macro_rules! get { ($c:expr) => { $c.include && $c.exclude } }",
            "load().include /* flag */ && x",
            "all[0].include/* a */ /* b */;",
            "self.form\n    .include // see https://example.com\n    .any()",
            "self.form\n    .include // the last line",
            "self.form\n    .include\n    .any()",
            "match self.form\n    .include\n{",
            "\"tsconfig.include\"",
            "/// The `.include` field.",
            ".section .rodata",
            "incbi",
            "",
        ] {
            assert!(!names_a_file_directive(text.as_bytes()), "{text}");
        }
    }

    #[test]
    fn an_operand_far_from_the_directive_is_not_ruled_out() {
        for length in 1000..1040 {
            for comment in ["/* a */", "// a\n"] {
                let text = format!("nop\n.include{}{comment} \"a.inc\"", " ".repeat(length));
                assert!(
                    names_a_file_directive(text.as_bytes()),
                    "{length} {comment}"
                );
            }
        }
    }

    #[test]
    fn only_code_assembles() {
        for source in [
            "core::arch::global_asm!(\"nop\");",
            "macro_rules! embed { ($p:expr) => { global_asm!($p); } }",
            "use core::arch::asm as assemble;",
            "fn f() { unsafe { r#asm!(\"nop\") } }",
            "use core::arch::{asm as assemble, global_asm as embed};",
            "with!(asm);",
            "asm!(\"nop\") }",
        ] {
            assert!(assembles(source.as_bytes()), "{source}");
        }
        for source in [
            "// asm!(\"nop\")\nfn main() {}",
            "/// `asm!` and `global_asm!`\nfn main() {}",
            "const TEXT: &str = \"asm!(.incbin)\";",
            "pub mod asm { pub fn nop() {} } fn f() { asm::nop() }",
            "use std::fs; fn f(asm: u8) -> u8 { let global_asm = asm; global_asm }",
            "fn f<'a>(asm: &'a u8) -> impl Sized + use<'a> { asm }",
            "fn main() {}",
        ] {
            assert!(!assembles(source.as_bytes()), "{source}");
        }
    }

    #[test]
    fn a_rename_split_over_lines_may_assemble() {
        for source in [
            "use core::arch::{asm\nas assemble};",
            "use core::arch::asm /* */ as assemble;",
            "asm !(\"nop\");",
            "dep::invoke!(asm)",
            "dep::invoke!(asm, 1)",
            "dep::invoke!(asm; 1)",
            "dep::invoke! { asm }",
            "dep::invoke![asm]",
        ] {
            assert!(may_assemble(source.as_bytes()), "{source}");
        }
        assert!(!may_assemble(b"// built for wasm\nfn wasm () {}"));
        assert!(may_assemble(b"dep::invoke!(mod asm;)"));
        assert!(may_assemble(b"dep::invoke!(asm::x)"));
        assert!(may_assemble(b"dep::invoke!(asm=\"nop\")"));
        assert!(!may_assemble(b"let asm_text = asmx;"));
    }

    #[test]
    fn a_source_read_in_pieces_is_searched_across_them() {
        for at in [65535 - 2, 65536 - 2, 65536 + 5] {
            let source = format!("{}use core::arch::asm\nas other;", " ".repeat(at));
            assert!(super::may_assemble_in(source.as_bytes()).unwrap(), "{at}");
        }
        let source = " ".repeat(200_000);
        assert!(!super::may_assemble_in(source.as_bytes()).unwrap());
        // A longer name cut by the edge of a piece, on either side.
        for name in ["asmx", "xasm"] {
            for at in 64 * 1024 - 20..64 * 1024 + 4 {
                let source = format!("{}{name};{}", " ".repeat(at), " ".repeat(64 * 1024));
                assert!(
                    !super::may_assemble_in(source.as_bytes()).unwrap(),
                    "{name} {at}"
                );
            }
        }
        assert!(super::may_assemble_in(&b"use a::{asm"[..]).unwrap());
    }

    #[test]
    fn assembly_written_out_without_a_directive_reads_no_file() {
        for source in [
            r#"fn f() { unsafe { std::arch::asm!("call {0}", in(reg) address, options(noreturn)); } }"#,
            r#"::core::arch::asm!("nop");"#,
            r#"fn f() { unsafe { return ::core::arch::asm!("nop"); } }"#,
            r#"use ::std::arch::asm; fn f() { unsafe { asm!("nop") } }"#,
            r#"use std::arch::asm; fn f() { unsafe { asm!("nop") } }"#,
            r#"use core::arch::{self, asm}; fn f() { unsafe { asm!("nop", "nop",) } }"#,
            r#"use core::{arch::asm}; asm!("nop");"#,
            r#"use ::std::{fmt, arch::{self, asm}}; asm!("nop");"#,
            r#"use crate::core::Thing; asm!("nop");"#,
            r#"use std::{self, fmt}; asm!("nop");"#,
            r#"use dep::core::{self as other}; use dep::std as another; asm!("nop");"#,
            r#"asm!("mov {x}, 1\n\tnop", x = out(reg) value.field);"#,
            r#"asm!("push {}", const 1 + 2, clobber_abi("C"));"#,
            r#"asm!("jmp {}", label { asm!("nop") });"#,
            r#"fn f() -> impl Sized + use<> { asm!("nop") }"#,
            r#"fn f(_: r#use::A, _: r#use::B) {} asm!("nop");"#,
            r#"fn f(a: impl use<>, b: impl use<>) {} dep::m!(use a; use b;); asm!("nop");"#,
            r#"mod asm; pub mod other { mod asm {} } fn f() { asm::init(); asm!("nop") }"#,
            r#"use crate::asm::Thing; asm!("nop");"#,
            r#"let n = 1 as core::ffi::c_int; asm!("nop");"#,
            r#"cfg_if! { if #[cfg(unix)] { fn f() { asm!("nop") } } }"#,
            "// global_asm! and .incbin, in a comment\nasm!(\"nop\");",
        ] {
            let source = format!("use core::arch::asm; {source}");
            assert!(reads_no_file(source.as_bytes()), "{source}");
        }
    }

    #[test]
    fn a_bare_asm_has_to_be_imported_by_name() {
        assert!(!reads_no_file(br#"asm!("nop");"#));
        assert!(!reads_no_file(br#"use dep::*; asm!("nop");"#));
        assert!(reads_no_file(br#"core::arch::asm!("nop");"#));
        assert!(reads_no_file(br#"asm!("nop"); use std::arch::{asm};"#));
    }

    #[test]
    fn assembly_that_could_read_a_file_is_refused() {
        for source in [
            r#"asm!(".incbin \"blob\"");"#,
            r#"asm!(".INCBIN \"blob\"");"#,
            r#"asm!(".inc\x62in \"blob\"");"#,
            r#"asm!("\x2eincbin \"blob\"");"#,
            r#"asm!("\u{2e}incbin \"blob\"");"#,
            "asm!(\"nop \\\n nop\");",
            r##"asm!(r".incbin");"##,
            r##"asm!(r"nop");"##,
            r#"asm!("nop", concat!(".inc", "bin"));"#,
            r#"dep::asm!("nop");"#,
            r#"dep::core::arch::asm!("nop");"#,
            r#"::dep::std::arch::asm!("nop");"#,
            r#"<T>::core::arch::asm!("nop");"#,
            r#"r#return::core::arch::asm!("nop");"#,
            r#"use dep::core::arch::asm; asm!("nop");"#,
            r#"::dep::arch::asm!("nop");"#,
            r#"arch::asm!("nop");"#,
            r#"use dep::asm; asm!("nop");"#,
            r#"use dep::{asm}; asm!("nop");"#,
            r#"use dep::{arch::asm}; asm!("nop");"#,
            r#"use core::{arch::x, asm}; asm!("nop");"#,
            r#"use dep as core; core::arch::asm!("nop");"#,
            r#"extern crate dep as std; std::arch::asm!("nop");"#,
            r#"use dep::core; core::arch::asm!("nop");"#,
            r#"use dep::core::{self}; core::arch::asm!("nop");"#,
            r#"use dep::{std::{self, fmt}}; std::arch::asm!("nop");"#,
            r#"use dep::{other as std}; std::arch::asm!("nop");"#,
            r#"dep::invoke!(mod asm);"#,
            r#"dep::invoke!(mod asm;);"#,
            r#"dep::invoke!(asm::x);"#,
            r#"dep::invoke! { use core::{arch::asm}; }"#,
            r#"dep::invoke! { use crate::asm::Thing; }"#,
            r#"dep::invoke!(use use a;); core::arch::asm!("nop");"#,
            r#"dep::invoke! { use dep as core::x; } core::arch::asm!("nop");"#,
            r#"dep::invoke!(extern crate dep as core::x); core::arch::asm!("nop");"#,
            r#"dep::invoke!((use core::arch::asm;));"#,
            r#"macro_rules! m { () => { mod asm; } }"#,
            r#"mod core { pub use dep::arch; } core::arch::asm!("nop");"#,
            r#"mod std; std::arch::asm!("nop");"#,
            r#"use dep::asm::{self}; asm!("nop");"#,
            r#"asm!(blob!());"#,
            r#"asm!("nop", blob!());"#,
            r#"asm!(options!());"#,
            r#"asm!(out!());"#,
            r#"asm!("nop", label![]);"#,
            r#"asm!(r#options!());"#,
            r#"asm!(r#const!());"#,
            r#"asm!(options::blob!());"#,
            r#"asm!("nop", #[cfg(unix)] blob!());"#,
            r#"asm!("{} \"blob\"", sym directive);"#,
            r#"asm!("nop", name = sym directive);"#,
            r#"macro_rules! m { ($t:literal) => { asm!($t) } }"#,
            r#"macro_rules! m { ($($t:tt)*) => { asm!("nop", $($t)*) } }"#,
            r#"core::arch::global_asm!("nop");"#,
            r#"#[unsafe(naked)] extern "C" fn f() { core::arch::naked_asm!("ret") }"#,
            r#"use core::arch::{global_asm as assemble};"#,
            r#"use core::arch::asm as assemble;"#,
            r#"use core::arch::{asm as assemble};"#,
            r#"use core::arch::asm; run!(asm);"#,
            r#"run!(core::arch::asm);"#,
            r#"r#asm!(".incbin \"blob\"");"#,
            r#"fn f() -> impl Sized + use<> { asm!(blob!()); }"#,
            r#"asm!("jmp {}", label { asm!(blob!()) });"#,
            "asm!(\"nop\"); \"unterminated",
        ] {
            // Imported, so each is refused for what it holds itself.
            let source = format!("use core::arch::asm; {source}");
            assert!(!reads_no_file(source.as_bytes()), "{source}");
        }
        assert!(!reads_no_file(b"asm!(\"nop\"); // \xff"));
        let large = format!("asm!(\"nop\");{}", " ".repeat(super::SOURCE_LIMIT as usize));
        assert!(!reads_no_file(large.as_bytes()));
    }
}
