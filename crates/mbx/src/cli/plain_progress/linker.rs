// Observe a real linker under rustc. A binary being compiled, or a progress
// counter stuck at N-1, does not by itself mean linking has started.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn running(root: u32) -> bool {
    let mut pending = vec![(root, false)];
    let mut seen = std::collections::HashSet::new();
    while let Some((pid, below_rustc)) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if seen.len() > 256 {
            break;
        }
        let name = process_name(pid);
        if below_rustc && is_linker(name.trim()) {
            return true;
        }
        let compiler = below_rustc || name.trim() == "rustc";
        pending.extend(children(pid).into_iter().map(|child| (child, compiler)));
    }
    false
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn is_linker(name: &str) -> bool {
    matches!(
        name,
        "ld" | "ld64"
            | "ld.lld"
            | "ld.gold"
            | "ld.bfd"
            | "rust-lld"
            | "lld"
            | "lld-link"
            | "mold"
            | "wild"
            | "wasm-ld"
            | "ld64.lld"
    )
}

#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
    crate::elastic::task_children(pid).unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn process_name(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn children(pid: u32) -> Vec<u32> {
    let mut pids = [0u32; 128];
    // SAFETY: The buffer contains space for the supplied byte length.
    let n = unsafe {
        libc::proc_listchildpids(
            pid as i32,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as i32,
        )
    };
    pids[..(n.max(0) as usize).min(pids.len())].to_vec()
}

#[cfg(target_os = "macos")]
fn process_name(pid: u32) -> String {
    let mut buf = [0u8; 128];
    // SAFETY: proc_name writes at most the supplied buffer length.
    let n = unsafe { libc::proc_name(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    String::from_utf8_lossy(&buf[..(n.max(0) as usize).min(buf.len())]).into_owned()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn running(_: u32) -> bool {
    false
}
