//! Front coding for the path lists adapters store in their predictions.
//!
//! A prediction lists every file a compilation read, and those paths share long
//! prefixes: a C file in a large library reads a hundred headers from the same
//! few directories. Each entry is written as `<shared>:<suffix>`, where
//! `<shared>` is the number of leading bytes it has in common with the entry
//! before it. A sorted list shrinks to little more than its file names.

/// Front-code `paths`, each entry against the one before it.
///
/// Any order round-trips; sorted input is what makes the result small.
pub fn compact_paths(paths: &[String]) -> Vec<String> {
    let mut previous = "";
    paths
        .iter()
        .map(|path| {
            let mut shared = previous
                .bytes()
                .zip(path.bytes())
                .take_while(|(left, right)| left == right)
                .count();
            while !path.is_char_boundary(shared) {
                shared -= 1;
            }
            let compact = format!("{shared}:{}", &path[shared..]);
            previous = path;
            compact
        })
        .collect()
}

/// Expand a list written by [`compact_paths`].
///
/// Only the canonical encoding is accepted, and the expanded list may not
/// exceed `max_bytes` in total: a hostile chain of long shared prefixes would
/// otherwise turn a small payload into an unreasonable allocation.
pub fn expand_paths(compact: &[String], max_bytes: usize) -> Result<Vec<String>, &'static str> {
    let mut expanded: Vec<String> = Vec::with_capacity(compact.len());
    let mut decoded_bytes = 0_usize;
    for entry in compact {
        let (shared_text, suffix) = entry
            .split_once(':')
            .ok_or("compact prediction input has no prefix length")?;
        let shared: usize = shared_text
            .parse()
            .map_err(|_| "compact prediction prefix length is invalid")?;
        if shared.to_string() != shared_text
            || shared > expanded.last().map_or(0, String::len)
            || expanded
                .last()
                .is_some_and(|previous| !previous.is_char_boundary(shared))
        {
            return Err("compact prediction prefix is not canonical");
        }
        let mut path = expanded
            .last()
            .map_or_else(String::new, |previous| previous[..shared].to_string());
        path.push_str(suffix);
        decoded_bytes = decoded_bytes
            .checked_add(path.len())
            .ok_or("compact prediction is too large")?;
        if decoded_bytes > max_bytes {
            return Err("compact prediction is too large");
        }
        expanded.push(path);
    }
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_paths_round_trip_and_shrink() {
        let paths: Vec<String> = [
            "${cargo_home}/registry/src/aws-lc-sys/include/openssl/aes.h",
            "${cargo_home}/registry/src/aws-lc-sys/include/openssl/base.h",
            "${cargo_home}/registry/src/aws-lc-sys/include/openssl/bn.h",
            "${workspace}/src/é.c",
            "${workspace}/src/ê.c",
        ]
        .map(String::from)
        .into();
        let compact = compact_paths(&paths);
        assert_eq!(compact[1], "54:base.h");
        assert_eq!(compact[4], "17:ê.c");
        assert!(compact.iter().map(String::len).sum::<usize>() < paths.concat().len() / 2);
        assert_eq!(expand_paths(&compact, usize::MAX).unwrap(), paths);
    }

    #[test]
    fn non_canonical_or_oversized_lists_are_refused() {
        for compact in [
            vec!["a".to_string()],
            vec!["x:a".to_string()],
            vec!["01:a".to_string()],
            vec!["0:ab".to_string(), "3:c".to_string()],
            vec!["0:é".to_string(), "1:x".to_string()],
        ] {
            assert!(expand_paths(&compact, usize::MAX).is_err(), "{compact:?}");
        }
        let chain = vec!["0:aaaa".to_string(); 4];
        assert!(expand_paths(&chain, 15).is_err());
        assert!(expand_paths(&chain, 16).is_ok());
    }
}
