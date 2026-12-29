//! Cargo workspace membership for invocation deduplication.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

const MEMBERS_ENV: &str = "MBX_WORKSPACE_MEMBERS";

/// Pass the existing Cargo metadata probe's member manifests to the shims.
/// Directory containment cannot distinguish members from vendored dependencies.
pub(crate) fn record_members(
    members: Option<&[PathBuf]>,
    session: &Path,
    environment: &mut BTreeMap<String, String>,
) {
    // A nested session must not inherit its parent's membership snapshot.
    environment.insert(MEMBERS_ENV.into(), String::new());
    let Some(members) = members else {
        return;
    };
    let recorded = (|| -> jdx_err::Result<()> {
        let path = session.join("workspace-members.json");
        // Only this session's shims read the private snapshot. Atomic publication
        // matters, but it never needs to survive a power loss.
        let mut staged = tempfile::NamedTempFile::new_in(session)?;
        staged.write_all(&serde_json::to_vec(members)?)?;
        staged.persist(&path).map_err(|error| error.error)?;
        environment.insert(MEMBERS_ENV.into(), path.to_string_lossy().into_owned());
        Ok(())
    })();
    if let Err(error) = recorded {
        log::debug!("workspace membership was not recorded: {error:#}");
    }
}

pub(crate) fn compiling_member() -> bool {
    let primary = std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some();
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .map(|root| root.join("Cargo.toml"));
    let members = std::env::var_os(MEMBERS_ENV)
        .filter(|path| !primary && manifest.is_some() && !path.is_empty())
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Vec<PathBuf>>(&bytes).ok());
    is_member(manifest.as_deref(), members.as_deref(), primary)
}

fn is_member(manifest: Option<&Path>, members: Option<&[PathBuf]>, primary: bool) -> bool {
    // A nested Cargo build may inherit an outer session's snapshot. Cargo's
    // marker still identifies packages explicitly selected by that build.
    if primary {
        return true;
    }
    let Some(members) = members else {
        // A standalone rustc shim cannot infer the *calling build's* workspace
        // from an external dependency's own package directory. Cargo still
        // identifies explicitly selected packages without that snapshot.
        return false;
    };
    let Some(manifest) = manifest else {
        return false;
    };
    if members.iter().any(|member| member == manifest) {
        return true;
    }
    let physical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let manifest = physical(manifest);
    members.iter().any(|member| physical(member) == manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_snapshot_is_replaced_and_never_inherited_on_failure() {
        let session = tempfile::tempdir().unwrap();
        let mut env = BTreeMap::new();
        for name in ["first", "second"] {
            let members = [session.path().join(name).join("Cargo.toml")];
            record_members(Some(&members), session.path(), &mut env);
            let snapshot = Path::new(&env[MEMBERS_ENV]);
            let bytes = std::fs::read(snapshot).unwrap();
            assert_eq!(
                serde_json::from_slice::<Vec<PathBuf>>(&bytes).unwrap(),
                members
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(snapshot.metadata().unwrap().permissions().mode() & 0o077, 0);
            }
        }
        let blocked = session.path().join("file");
        std::fs::write(&blocked, []).unwrap();
        record_members(Some(&[]), &blocked, &mut env);
        assert!(env[MEMBERS_ENV].is_empty());
    }

    #[test]
    fn membership_uses_cargos_package_ids_instead_of_directory_containment() {
        let members = vec![PathBuf::from("/project/member/Cargo.toml")];
        assert!(is_member(
            Some(Path::new("/project/member/Cargo.toml")),
            Some(&members),
            false
        ));
        assert!(!is_member(
            Some(Path::new("/project/vendor/dep/Cargo.toml")),
            Some(&members),
            false
        ));
        assert!(!is_member(
            Some(Path::new("/dependency/Cargo.toml")),
            Some(&members),
            false
        ));
    }

    #[test]
    fn standalone_shims_use_cargos_primary_package_marker() {
        let external = Path::new("/dependency/Cargo.toml");
        assert!(!is_member(Some(external), None, false));
        assert!(is_member(Some(external), None, true));
        assert!(is_member(
            Some(external),
            Some(&[PathBuf::from("/outer/Cargo.toml")]),
            true
        ));
    }

    #[cfg(unix)]
    #[test]
    fn manifest_aliases_still_resolve_to_the_same_member() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("member");
        let alias = directory.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("Cargo.toml"), []).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert!(is_member(
            Some(&alias.join("Cargo.toml")),
            Some(&[real.join("Cargo.toml")]),
            false
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_sources_do_not_change_the_packages_membership() {
        let directory = tempfile::tempdir().unwrap();
        let member = directory.path().join("member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname='member'\nversion='0.1.0'\n",
        )
        .unwrap();
        let source = directory.path().join("external.rs");
        std::fs::write(&source, "pub fn value() {}\n").unwrap();
        std::os::unix::fs::symlink(source, member.join("src/lib.rs")).unwrap();
        assert!(is_member(
            Some(&member.join("Cargo.toml")),
            Some(&[member.join("Cargo.toml")]),
            false
        ));
    }
}
