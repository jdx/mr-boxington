//! Starting a process that outlives the one that started it.
//!
//! Such a process must share nothing with the build but the working directory
//! and environment it was given. Whoever reads a build's output waits for every
//! holder of the pipe to close it, so one handle too many keeps Cargo, or the
//! program that ran `mbx`, waiting for the detached process to end.

use std::fs::File;
use std::process::Command;

/// Start `command` in the background with `stderr`, or nothing, as its error
/// output. Its other standard streams are empty.
///
/// The process has its own process group, so the interrupt that stops the next
/// build does not stop it halfway through.
#[cfg(unix)]
pub(crate) fn spawn(command: &mut Command, stderr: Option<File>) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr.map_or_else(Stdio::null, Stdio::from))
        .process_group(0)
        .spawn()?;
    Ok(())
}

/// Start `command` in the background with `stderr`, or nothing, as its error
/// output. Its other standard streams are empty.
///
/// The process has its own process group, so the interrupt that stops the next
/// build does not stop it halfway through.
///
/// `Command::spawn` hands a child every inheritable handle this process has,
/// whatever its standard streams are. In a compiler shim those include the
/// pipes Cargo reads the compiler's output from, and any that Cargo inherited
/// itself. Only `CreateProcessW` can name the handles to pass on until the
/// standard library's equivalent is stable, so the program, arguments,
/// environment and directory are read back from `command`. It does not say
/// whether `env_clear` was called, so that has no effect here: remove each
/// variable by name instead.
#[cfg(windows)]
pub(crate) fn spawn(command: &mut Command, stderr: Option<File>) -> std::io::Result<()> {
    use std::io::Error;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        STARTUPINFOW,
    };

    let program = windows::wide(command.get_program())?;
    let mut command_line = windows::command_line(command)?;
    let environment = windows::environment(command)?;
    let directory = command
        .get_current_dir()
        .map(|directory| windows::wide(windows::working_directory(directory).as_os_str()))
        .transpose()?;

    // A bare `NUL` may name a file on the share this process works in.
    const NULL_DEVICE: &str = r"\\.\NUL";
    // Three files, because a handle may be listed only once.
    let stdin = File::open(NULL_DEVICE)?;
    let stdout = File::options().write(true).open(NULL_DEVICE)?;
    let stderr = match stderr {
        Some(stderr) => stderr,
        None => File::options().write(true).open(NULL_DEVICE)?,
    };
    let handles: [HANDLE; 3] = [
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    for handle in handles {
        // A listed handle must be inheritable as well. A process another thread
        // starts meanwhile may inherit these too, which delays nobody: they are
        // files, not pipes.
        // SAFETY: the file that owns `handle` lives until the end of this function.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(Error::last_os_error());
        }
    }
    let mut attributes = windows::HandleList::new(&handles)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: handles[0],
            hStdOutput: handles[1],
            hStdError: handles[2],
            ..Default::default()
        },
        lpAttributeList: attributes.as_mut_ptr(),
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: the strings and the environment block are NUL-terminated, the
    // command line is writable, and `startup`, with the attribute list and the
    // handles it refers to, outlives the call.
    let created = unsafe {
        CreateProcessW(
            program.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NEW_PROCESS_GROUP
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            directory
                .as_ref()
                .map_or(std::ptr::null(), |directory| directory.as_ptr()),
            (&raw const startup).cast(),
            &mut process,
        )
    };
    if created == 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: both handles were just opened for this process, which owns them.
    unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        drop(OwnedHandle::from_raw_handle(process.hProcess));
    }
    Ok(())
}

#[cfg(windows)]
mod windows {
    use crate::build_script::without_verbatim_prefix;
    use std::ffi::{OsStr, OsString};
    use std::io::{Error, ErrorKind, Result};
    use std::marker::PhantomData;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, UpdateProcThreadAttribute,
    };

    /// `text` as a NUL-terminated wide string.
    pub(super) fn wide(text: &OsStr) -> Result<Vec<u16>> {
        let mut wide: Vec<u16> = text.encode_wide().collect();
        if wide.contains(&0) {
            return Err(Error::new(ErrorKind::InvalidInput, "unexpected NUL"));
        }
        wide.push(0);
        Ok(wide)
    }

    /// `directory` as a process can best work in it. As `Command` does, this
    /// drops a verbatim prefix, which a current directory does not support,
    /// unless Windows would read the plain path as another one: only a verbatim
    /// path can name a directory that ends in a dot, for example.
    pub(super) fn working_directory(directory: &Path) -> PathBuf {
        directory
            .to_str()
            .and_then(without_verbatim_prefix)
            .filter(|plain| {
                std::path::absolute(plain).is_ok_and(|path| path.as_os_str() == OsStr::new(plain))
            })
            .map_or_else(|| directory.to_path_buf(), PathBuf::from)
    }

    /// The command line of `command`, whose arguments must need no quoting.
    pub(super) fn command_line(command: &Command) -> Result<Vec<u16>> {
        // A path cannot contain a quote, so the program needs no escapes.
        let mut line = OsString::from("\"");
        line.push(command.get_program());
        line.push("\"");
        for argument in command.get_args() {
            if argument.is_empty()
                || argument.encode_wide().any(|unit| {
                    [' ', '\t', '\n', '\x0b', '"']
                        .map(|c| c as u16)
                        .contains(&unit)
                })
            {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("a detached process cannot be given the argument {argument:?}"),
                ));
            }
            line.push(" ");
            line.push(argument);
        }
        wide(&line)
    }

    /// This process's environment with the changes `command` makes, as the
    /// block of `name=value` strings `CreateProcessW` takes.
    ///
    /// Names are compared without regard to ASCII case, which is as much as
    /// the names mbx sets need.
    pub(super) fn environment(command: &Command) -> Result<Vec<u16>> {
        let mut variables: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        for (name, value) in command.get_envs() {
            variables.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            if let Some(value) = value {
                variables.push((name.to_owned(), value.to_owned()));
            }
        }
        // Windows keeps the block sorted by name.
        variables.sort_by_cached_key(|(name, _)| name.to_ascii_uppercase());
        let mut block = Vec::new();
        for (mut variable, value) in variables {
            variable.push("=");
            variable.push(value);
            block.extend(wide(&variable)?);
        }
        // An empty string ends the block, and an empty block still has one
        // string before that.
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    /// A process attribute list that limits inheritance to `handles`.
    pub(super) struct HandleList<'a> {
        /// Pointer-sized elements, for the alignment the list needs.
        list: Vec<usize>,
        handles: PhantomData<&'a [HANDLE]>,
    }

    impl<'a> HandleList<'a> {
        pub(super) fn new(handles: &'a [HANDLE]) -> Result<Self> {
            let mut size = 0;
            // SAFETY: a null list asks only for the size, and fails doing so.
            unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
            let mut list = vec![0_usize; size.div_ceil(size_of::<usize>())];
            // SAFETY: `list` has room for the `size` bytes just asked for.
            if unsafe {
                InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), 1, 0, &mut size)
            } == 0
            {
                return Err(Error::last_os_error());
            }
            // From here on, dropping it deletes the list.
            let mut attributes = Self {
                list,
                handles: PhantomData,
            };
            // SAFETY: the list was initialized for one attribute, and keeps a
            // pointer to `handles`, which `'a` makes outlive it.
            if unsafe {
                UpdateProcThreadAttribute(
                    attributes.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            } == 0
            {
                return Err(Error::last_os_error());
            }
            Ok(attributes)
        }

        pub(super) fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.list.as_mut_ptr().cast()
        }
    }

    impl Drop for HandleList<'_> {
        fn drop(&mut self) {
            // SAFETY: `new` initialized the list, and nothing uses it again.
            unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
        }
    }
}

#[cfg(test)]
#[path = "detached_tests.rs"]
mod tests;
