//! Whether a recorded checkout was deleted, or only cannot be reached now.
//!
//! A path that is missing because its drive is unplugged looks the same as one
//! somebody deleted, except that its nearest surviving parent is then on
//! another volume: the one the drive was mounted on. A record therefore names
//! the volume its checkout was on whenever that is not the volume the record
//! itself is on.

use super::same_filesystem_paths;
use std::io::ErrorKind;
use std::path::Path;

/// The volume to record for a checkout, for [`recorded_checkout_is_live`].
///
/// Nothing when the checkout is on the same volume as `store`, which is what a
/// record that names none stands for, and nothing when the platform or the
/// filesystem offers no identifier that survives a remount.
pub fn checkout_volume(store: &Path, workspace_root: &Path) -> Option<String> {
    // The first build records its checkout before the store exists.
    let store = store
        .ancestors()
        .find(|ancestor| std::fs::metadata(ancestor).is_ok())?;
    if same_filesystem_paths(store, workspace_root) {
        return None;
    }
    volume_id(workspace_root)
}

/// Whether the checkout a record names is still on disk, given the volume the
/// record says it was on.
///
/// Absence is believed only when the checkout is definitely absent and its
/// nearest existing ancestor is on the volume the checkout was on. Walking all
/// the way to that ancestor matters for worktree managers and temporary
/// directories, which commonly remove a checkout together with one or more of
/// its otherwise-empty parents.
///
/// A record without a volume is taken to be on the volume of `store`.
///
/// Any other volume can be the one a missing mount left behind, so uncertainty
/// there remains live. Errors are treated the same way: being wrong in that
/// direction only delays collection; the other way round throws away a warm
/// cache someone is still using.
pub fn recorded_checkout_is_live(
    store: &Path,
    workspace_root: &Path,
    volume: Option<&str>,
) -> bool {
    if !matches!(workspace_root.try_exists(), Ok(false)) {
        return true;
    }
    for ancestor in workspace_root.ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(_) => {
                return !match volume {
                    Some(volume) => volume_id(ancestor).is_some_and(|id| id == volume),
                    None => same_filesystem_paths(store, ancestor),
                };
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    true
}

/// Name the volume holding an existing path, the same way after a remount or a
/// restart.
///
/// A device number will not do: it is handed out at mount time, and another
/// volume may hold it next.
#[cfg(target_os = "macos")]
pub(crate) fn volume_id(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;

    #[repr(C, packed(4))]
    struct Reply {
        length: u32,
        uuid: [u8; 16],
    }

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path` is nul-terminated and `stats` is writable storage of the
    // size statfs fills.
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statfs succeeded, and the storage was zeroed before that.
    let stats = unsafe { stats.assume_init() };
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = Reply {
        length: 0,
        uuid: [0; 16],
    };
    // Volume attributes are only answered for the root of a volume.
    // SAFETY: statfs nul-terminates the mount point, and `request` and `reply`
    // outlive the call, which writes at most the size it is given.
    let result = unsafe {
        libc::getattrlist(
            stats.f_mntonname.as_ptr(),
            (&raw mut request).cast(),
            (&raw mut reply).cast(),
            std::mem::size_of::<Reply>(),
            0,
        )
    };
    let length = reply.length;
    (result == 0 && length as usize == std::mem::size_of::<Reply>())
        .then(|| identifier(&reply.uuid))?
}

/// Name the volume holding an existing path, the same way after a remount or a
/// restart.
///
/// Only the filesystems that derive `f_fsid` from an identifier stored on disk
/// are named. Others, XFS and tmpfs among them, derive it from the device
/// number, which is handed out at mount time, and another volume may hold it
/// next.
///
/// Where the mount is belongs to the name, since one filesystem can be mounted
/// in two places: with a bind mount gone, the directory it covered may be on
/// the same filesystem as the checkout that was reached through it. A volume
/// mounted somewhere else later costs nothing, because the recorded path of its
/// checkouts is not on it any more. Seen through other mounts, as from a
/// container, the name differs, which only keeps a deleted checkout for longer.
///
/// Btrfs mixes the subvolume into `f_fsid`, so the root of the mount stands for
/// everything reached through it. A subvolume deleted from inside a mount then
/// leaves a parent with the same name.
#[cfg(target_os = "linux")]
pub(crate) fn volume_id(path: &Path) -> Option<String> {
    const EXT: u32 = 0xef53;
    const BTRFS: u32 = 0x9123_683e;
    const ZFS: u32 = 0x2fc1_2fc1;

    let root = mount_root(path)?;
    let (kind, id) = filesystem(&root)?;
    if !matches!(kind, EXT | BTRFS | ZFS) {
        return None;
    }
    Some(format!("{}:{}", identifier(&id)?, root.display()))
}

/// The magic number and `f_fsid` of the filesystem holding an existing path.
#[cfg(target_os = "linux")]
fn filesystem(path: &Path) -> Option<(u32, [u8; 8])> {
    use std::os::unix::ffi::OsStrExt as _;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path` is nul-terminated and `stats` is writable storage of the
    // size statfs fills.
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statfs succeeded, and the storage was zeroed before that.
    let stats = unsafe { stats.assume_init() };
    // SAFETY: `fsid_t` is two C integers whose field libc keeps private, and
    // the compiler checks that the sizes agree.
    let id = unsafe { std::mem::transmute::<libc::fsid_t, [libc::c_int; 2]>(stats.f_fsid) };
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&id[0].to_be_bytes());
    bytes[4..].copy_from_slice(&id[1].to_be_bytes());
    // The type's width and sign vary by target; its magic number is 32 bits.
    Some((stats.f_type as u32, bytes))
}

/// The highest directory reached through the same mount as an existing path.
#[cfg(target_os = "linux")]
fn mount_root(path: &Path) -> Option<std::path::PathBuf> {
    let path = path.canonicalize().ok()?;
    let mount = mount_id(&path)?;
    path.ancestors()
        .take_while(|ancestor| mount_id(ancestor) == Some(mount))
        .last()
        .map(Path::to_path_buf)
}

/// The kernel's number for the mount holding an existing path. Only good for
/// comparing paths now: numbers are reused. Nothing before Linux 5.8.
#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt as _;

    // `struct statx` is 256 bytes with `stx_mask` first and `stx_mnt_id` at
    // byte 144 on every architecture. libc leaves it out for some musl targets.
    const STATX_MNT_ID: u32 = 0x1000;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut status = [0_u64; 32];
    // SAFETY: `path` is nul-terminated and `status` is writable, aligned
    // storage of the size statx fills.
    let result = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            path.as_ptr(),
            0,
            STATX_MNT_ID,
            status.as_mut_ptr(),
        )
    };
    let bytes = status[0].to_ne_bytes();
    let mask = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (result == 0 && mask & STATX_MNT_ID != 0).then_some(status[18])
}

/// Name the volume holding an existing path, the same way after a remount or a
/// restart.
#[cfg(windows)]
pub(crate) fn volume_id(path: &Path) -> Option<String> {
    super::windows_volume_name(path).map(|name| String::from_utf16_lossy(&name))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) fn volume_id(_path: &Path) -> Option<String> {
    None
}

/// Spell an identifier in hexadecimal. All zeros is a filesystem that has none.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn identifier(bytes: &[u8]) -> Option<String> {
    bytes
        .iter()
        .any(|byte| *byte != 0)
        .then(|| bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
