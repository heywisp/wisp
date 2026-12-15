use std::collections::BTreeSet;
#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use wisp_instructions::Kind;
use wisp_instructions::{Added, Files, Meta};

pub const SETTINGS_FILE: &str = "settings.toml";
pub const PREFERENCES_FILE: &str = "preferences.md";
pub const PRIVATE_PREFERENCES: &str = "<private>/preferences.md";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowPlace {
    pub folder: PathBuf,
    pub label: PathBuf,
    pub tracked: Option<BTreeSet<PathBuf>>,
    pub private: Option<PathBuf>,
    pub voice: Option<PathBuf>,
}

impl FlowPlace {
    pub fn is_label(path: &Path) -> bool {
        !path.as_os_str().is_empty()
            && !path.starts_with("~")
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
    }

    pub fn label(&self, path: &Path) -> String {
        let shown = self.inside(path).map_or_else(
            |_| self.label.join("<outside>"),
            |relative| self.label.join(relative),
        );
        shown.display().to_string()
    }

    pub fn settings_label(&self) -> PathBuf {
        self.label.join(SETTINGS_FILE)
    }

    pub fn path(&self, written: &str) -> io::Result<PathBuf> {
        if written.starts_with("~/") {
            return Err(outside());
        }
        let path = self.folder.join(written);
        self.inside(&path)?;
        Ok(path)
    }

    pub fn replaced(&self, path: &Path) -> bool {
        let old = Path::new(PREFERENCES_FILE);
        self.private.is_some()
            && self.tracked.as_ref().is_some_and(|set| !set.contains(old))
            && self.inside(path).is_ok_and(|inside| inside == old)
    }

    fn inside(&self, path: &Path) -> io::Result<PathBuf> {
        let relative = path.strip_prefix(&self.folder).map_err(|_| outside())?;
        let mut inside = PathBuf::new();
        for part in relative.components() {
            match part {
                Component::Normal(name) => inside.push(name),
                Component::CurDir => (),
                Component::ParentDir if inside.pop() => (),
                _ => return Err(outside()),
            }
        }
        Ok(inside)
    }
}

#[derive(Debug)]
pub struct FlowFiles<'a>(pub &'a FlowPlace);

impl FlowFiles<'_> {
    pub fn read_text(&self, path: &Path) -> io::Result<String> {
        let bytes = self
            .read(path)?
            .ok_or_else(|| refused("not a regular file"))?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn preferences_set(&self) -> bool {
        self.added().is_some_and(|added| added.read.is_ok())
    }
}

fn outside() -> io::Error {
    refused("the path is outside the flow folder")
}

fn refused(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

impl Files for FlowFiles<'_> {
    fn flow_label(&self, path: &Path) -> Option<String> {
        Some(self.0.label(path))
    }

    fn added(&self) -> Option<Added> {
        let path = self.0.private.as_ref()?.join(PREFERENCES_FILE);
        let read = match crate::session::open_read_nofollow(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            opened => opened.and_then(|mut file| {
                crate::session::check_regular_owned(&file, PRIVATE_PREFERENCES)?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            }),
        };
        Some(Added {
            name: PRIVATE_PREFERENCES.to_owned(),
            read: read.map_err(|_| refused("it is not a plain file of yours")),
        })
    }

    fn replaced(&self, path: &Path) -> bool {
        self.0.replaced(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.metadata(path).is_ok()
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.metadata(path)?;
        Ok(self.0.folder.join(self.0.inside(path)?))
    }

    #[cfg(not(unix))]
    fn metadata(&self, _: &Path) -> io::Result<Meta> {
        Err(refused("flow files require no-follow file access"))
    }

    #[cfg(not(unix))]
    fn read(&self, _: &Path) -> io::Result<Option<Vec<u8>>> {
        Err(refused("flow files require no-follow file access"))
    }

    #[cfg(unix)]
    fn metadata(&self, path: &Path) -> io::Result<Meta> {
        let relative = self.0.inside(path)?;
        self.0.require_tracked(&relative, Probe::Metadata)?;
        let (dir, name) = beneath(self.0, &relative)?;
        let stat = fs::statat(&dir, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {
                self.0.require_tracked(&relative, Probe::Read)?;
                Kind::File
            }
            FileType::Directory => Kind::Directory,
            FileType::Symlink => return Err(refused("flow files can't be symlinks")),
            _ => Kind::Other,
        };
        Ok(Meta {
            kind,
            len: u64::try_from(stat.st_size).unwrap_or(0),
            mtime: None,
        })
    }

    #[cfg(unix)]
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let relative = self.0.inside(path)?;
        self.0.require_tracked(&relative, Probe::Read)?;
        let (dir, name) = beneath(self.0, &relative)?;
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | crate::session::read_nofollow_flags();
        let fd = fs::openat(&dir, name.as_os_str(), flags, Mode::empty()).map_err(link)?;
        let mut file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }
}

#[cfg(unix)]
enum Probe {
    Metadata,
    Read,
}

#[cfg(unix)]
impl FlowPlace {
    fn require_tracked(&self, path: &Path, probe: Probe) -> io::Result<()> {
        if self.tracked.as_ref().is_some_and(|files| match probe {
            Probe::Metadata => files
                .range(path.to_owned()..)
                .next()
                .is_none_or(|file| !file.starts_with(path)),
            Probe::Read => !files.contains(path),
        }) {
            return Err(refused("the file is not committed in the flow"));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn link(error: Errno) -> io::Error {
    match error {
        Errno::LOOP | Errno::NOTDIR => {
            refused("a flow path can't cross a symlink or non-directory")
        }
        _ => error.into(),
    }
}

#[cfg(unix)]
fn beneath(flow: &FlowPlace, relative: &Path) -> io::Result<(File, OsString)> {
    let mut parts = flow.folder.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(refused("the flow folder must be absolute"));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = flags | OFlags::PATH;
    let mut dir = File::from(fs::open("/", flags, Mode::empty())?);
    for part in parts.chain(relative.parent().into_iter().flat_map(Path::components)) {
        let Component::Normal(part) = part else {
            return Err(refused("the flow folder must be canonical"));
        };
        dir = File::from(fs::openat(&dir, part, flags, Mode::empty()).map_err(link)?);
    }
    let name = relative
        .file_name()
        .map_or_else(|| OsString::from("."), OsString::from);
    Ok((dir, name))
}
