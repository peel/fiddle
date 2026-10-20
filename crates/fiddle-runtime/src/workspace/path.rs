use super::WorkspaceError;
use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const GIT_DIR: &str = ".git";
const LINK_HOPS: usize = 40;
const NEW_FILE_MODE: libc::c_uint = 0o644;
const NEW_DIRECTORY_MODE: libc::mode_t = 0o755;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opening {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug)]
pub struct Mounted<'a> {
    pub source: &'a Path,
    pub target: &'a str,
}

enum Entry {
    Link,
    Directory,
    File,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct WorkspacePath(String);

impl WorkspacePath {
    pub fn parse(raw: &str) -> Result<Self, WorkspaceError> {
        let escape = |reason: &str| WorkspaceError::Escape {
            path: raw.to_string(),
            reason: reason.to_string(),
        };

        if raw.is_empty() {
            return Err(escape("the path is empty"));
        }
        if raw.contains('\0') {
            return Err(escape("the path contains a NUL byte"));
        }
        if raw.starts_with('/') || raw.starts_with('\\') {
            return Err(escape("the path is absolute"));
        }
        if raw.chars().nth(1) == Some(':') {
            return Err(escape("the path carries a platform prefix"));
        }

        let mut parts = Vec::new();
        for part in raw.split(['/', '\\']) {
            match part {
                "" | "." => continue,
                ".." => return Err(escape("the path contains a parent-directory component")),
                other if other.eq_ignore_ascii_case(GIT_DIR) => {
                    return Err(WorkspaceError::NotProject {
                        path: raw.to_string(),
                        reason: "the path names the repository's own metadata".to_string(),
                    })
                }
                other => parts.push(other),
            }
        }
        if parts.is_empty() {
            return Err(escape("the path names no file"));
        }
        Ok(WorkspacePath(parts.join("/")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn open_in(&self, mounted: Mounted<'_>, opening: Opening) -> Result<File, WorkspaceError> {
        let io = |source: io::Error| WorkspaceError::Io {
            path: Path::new(mounted.target).join(&self.0),
            source,
        };
        let escape = |reason: &str| WorkspaceError::Escape {
            path: self.0.clone(),
            reason: reason.to_string(),
        };
        let refuse = |reason: &str| WorkspaceError::NotProject {
            path: self.0.clone(),
            reason: reason.to_string(),
        };
        let root = opened(
            None,
            mounted.source.as_os_str().as_bytes(),
            libc::O_DIRECTORY,
        )
        .map_err(io)?;
        let mut directories: Vec<OwnedFd> = Vec::new();
        let mut pending: VecDeque<Vec<u8>> = self
            .0
            .split('/')
            .map(|part| part.as_bytes().to_vec())
            .collect();
        let mut hops = 0;
        while let Some(part) = pending.pop_front() {
            match part.as_slice() {
                b"" | b"." => continue,
                b".." => {
                    if directories.pop().is_none() {
                        return Err(escape("a link in the path leads out of the workspace"));
                    }
                    continue;
                }
                name if name.eq_ignore_ascii_case(GIT_DIR.as_bytes()) => {
                    return Err(refuse("the path names the repository's own metadata"))
                }
                _ => {}
            }
            let leaf = pending.is_empty();
            let directory = directories.last().unwrap_or(&root);
            let next = match entry_at(directory, &part) {
                Ok(Entry::Link) => {
                    hops += 1;
                    if hops > LINK_HOPS {
                        return Err(escape("the path passes through too many links"));
                    }
                    let link = link_at(directory, &part).map_err(io)?;
                    let followed = match link.first() {
                        Some(b'/') => {
                            let rest = within(&link, mounted.target).ok_or_else(|| {
                                escape("a link in the path leads out of the workspace")
                            })?;
                            directories.clear();
                            rest
                        }
                        _ => link.as_slice(),
                    };
                    for component in followed.split(|byte| *byte == b'/').rev() {
                        pending.push_front(component.to_vec());
                    }
                    continue;
                }
                Ok(Entry::Directory) if !leaf => {
                    opened(Some(directory), &part, libc::O_DIRECTORY).map_err(io)?
                }
                Ok(Entry::File) if leaf => return file_at(directory, &part, opening).map_err(io),
                Ok(Entry::Directory) => {
                    return Err(refuse("the path names a directory, not a file"))
                }
                Ok(Entry::File) => {
                    return Err(refuse("a parent of the path is a file, not a directory"))
                }
                Ok(Entry::Other) => {
                    return Err(refuse(
                        "the path names something that is neither a file nor a directory",
                    ))
                }
                Err(missing)
                    if missing.kind() == io::ErrorKind::NotFound && opening == Opening::Write =>
                {
                    if leaf {
                        return created(directory, &part).map_err(io);
                    }
                    if pending.iter().any(|later| later == b"..") {
                        return Err(escape(
                            "the path climbs out of a directory that does not exist yet",
                        ));
                    }
                    made_directory(directory, &part).map_err(io)?;
                    opened(Some(directory), &part, libc::O_DIRECTORY).map_err(io)?
                }
                Err(source) => return Err(io(source)),
            };
            directories.push(next);
        }
        Err(refuse("the path names the workspace itself, not a file"))
    }
}

fn within<'l>(link: &'l [u8], target: &str) -> Option<&'l [u8]> {
    link.strip_prefix(target.as_bytes())
        .filter(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

fn named(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn checked(result: libc::c_int) -> io::Result<libc::c_int> {
    match result {
        failed if failed < 0 => Err(io::Error::last_os_error()),
        done => Ok(done),
    }
}

fn opened(directory: Option<&OwnedFd>, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
    opened_with(directory, name, flags, 0)
}

fn opened_with(
    directory: Option<&OwnedFd>,
    name: &[u8],
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    let name = named(name)?;
    let at = directory.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let fd = checked(unsafe { libc::openat(at, name.as_ptr(), flags, mode) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn entry_at(directory: &OwnedFd, name: &[u8]) -> io::Result<Entry> {
    let name = named(name)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    checked(unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    let mode = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
    Ok(match mode {
        libc::S_IFLNK => Entry::Link,
        libc::S_IFDIR => Entry::Directory,
        libc::S_IFREG => Entry::File,
        _ => Entry::Other,
    })
}

fn link_at(directory: &OwnedFd, name: &[u8]) -> io::Result<Vec<u8>> {
    let name = named(name)?;
    let mut buffer = vec![0u8; libc::PATH_MAX as usize + 1];
    let read = unsafe {
        libc::readlinkat(
            directory.as_raw_fd(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let read = usize::try_from(read).map_err(|_| io::Error::last_os_error())?;
    if read >= buffer.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    buffer.truncate(read);
    Ok(buffer)
}

fn file_at(directory: &OwnedFd, name: &[u8], opening: Opening) -> io::Result<File> {
    let flags = match opening {
        Opening::Read => libc::O_RDONLY,
        Opening::Write => libc::O_WRONLY,
    };
    let file = File::from(opened(Some(directory), name, flags)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    if opening == Opening::Write {
        file.set_len(0)?;
    }
    Ok(file)
}

fn created(directory: &OwnedFd, name: &[u8]) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    Ok(File::from(opened_with(
        Some(directory),
        name,
        flags,
        NEW_FILE_MODE,
    )?))
}

fn made_directory(directory: &OwnedFd, name: &[u8]) -> io::Result<()> {
    let name = named(name)?;
    checked(unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), NEW_DIRECTORY_MODE) })
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_refuses_every_shape_that_leaves_the_workspace() {
        for raw in [
            "../outside.txt",
            "a/../../outside.txt",
            "/etc/passwd",
            "C:\\Windows\\system32",
            "a\0b",
            "",
            "./",
            "src/sub/../lib.rs",
        ] {
            assert!(
                WorkspacePath::parse(raw).is_err(),
                "{raw:?} must be refused before it can reach the filesystem"
            );
        }
    }

    #[test]
    fn it_refuses_the_repositorys_own_bookkeeping() {
        for raw in [
            ".git",
            ".git/config",
            "./.git/info/exclude",
            "sub/.git",
            "sub/.git/config",
            ".git/worktrees/x/gitdir",
            ".GIT/config",
            ".Git",
        ] {
            assert!(
                WorkspacePath::parse(raw).is_err(),
                "{raw:?} names the repository's own metadata and must be refused"
            );
        }
    }

    #[test]
    fn it_does_not_mistake_project_files_for_that_bookkeeping() {
        for raw in [
            ".gitignore",
            ".gitattributes",
            ".gitmodules",
            ".github/workflows/ci.yml",
            "src/git.rs",
        ] {
            assert!(
                WorkspacePath::parse(raw).is_ok(),
                "{raw:?} is project content, not repository metadata"
            );
        }
    }

    #[test]
    fn it_accepts_ordinary_relative_paths_and_normalises_them() {
        assert_eq!(
            WorkspacePath::parse("src/lib.rs").unwrap().as_str(),
            "src/lib.rs"
        );
        assert_eq!(
            WorkspacePath::parse("./src/lib.rs").unwrap().as_str(),
            "src/lib.rs"
        );
        assert_eq!(
            WorkspacePath::parse("src/./lib.rs").unwrap().as_str(),
            "src/lib.rs"
        );
    }

    #[test]
    fn the_error_names_the_path_and_why() {
        match WorkspacePath::parse("../outside.txt") {
            Err(WorkspaceError::Escape { path, reason }) => {
                assert_eq!(path, "../outside.txt");
                assert!(
                    !reason.is_empty(),
                    "an operator needs to know which rule fired"
                );
            }
            other => panic!("expected an escape error, got {other:?}"),
        }
    }
}
