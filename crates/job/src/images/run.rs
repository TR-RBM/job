use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use super::trust;
use crate::isolation::subordinate::Holder;

const PLACES: [&str; 4] = ["proc", "sys", "dev", "tmp"];

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct View {
    pub host: PathBuf,
    pub inside: PathBuf,
    pub writable: bool,
}

impl View {
    pub fn parse(text: &str, here: &Path) -> Result<View, String> {
        let usage =
            || format!("--fs takes HOST:INSIDE, HOST:INSIDE:ro or HOST:INSIDE:rw, not {text}");
        let mut parts = text.split(':');
        let (Some(host), Some(inside)) = (parts.next(), parts.next()) else {
            return Err(usage());
        };
        let writable = match parts.next() {
            None | Some("ro") => false,
            Some("rw") => true,
            Some(_) => return Err(usage()),
        };
        if parts.next().is_some() || host.is_empty() || !inside.starts_with('/') {
            return Err(usage());
        }
        let inside = PathBuf::from(inside);
        if inside
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
            || inside == Path::new("/")
        {
            return Err(format!(
                "--fs: {} is not a place inside the image a path can be shown at",
                inside.display()
            ));
        }
        Ok(View {
            host: here.join(host),
            inside,
            writable,
        })
    }
}

struct Mounted {
    source: CString,
    target: CString,
    parents: Vec<CString>,
    file: bool,
    writable: bool,
}

pub struct Prepared {
    pub holder: Option<Holder>,
    pub entry: Entry,
}

pub struct Entry {
    namespace: Option<RawFd>,
    erofs: Option<(CString, CString)>,
    root: CString,
    overlay_options: CString,
    places: Vec<(CString, CString)>,
    tmp: CString,
    resolv: Option<(CString, CString)>,
    views: Vec<Mounted>,
    inside: CString,
}

fn c(path: &Path) -> Result<CString, String> {
    CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{}: a NUL byte in the path", path.display()))
}

pub fn tree(images: &super::Images, hex: &str) -> Result<PathBuf, String> {
    let tree = images.root.join(format!("{hex}.tree"));
    if tree.is_dir() {
        return Ok(tree);
    }
    let _lock = images.locked().map_err(|error| error.to_string())?;
    if tree.is_dir() {
        return Ok(tree);
    }
    let image = images.resolve(hex)?;
    images.verify(&image)?;
    let partial = images.root.join(format!(
        "{hex}.{}.{}.unpacking",
        std::process::id(),
        crate::shim::now_ms()
    ));
    let holder = crate::isolation::subordinate::image_holder()?;
    let namespace = holder.namespace();
    let mut command = std::process::Command::new("fsck.erofs");
    command
        .arg(format!("--extract={}", partial.display()))
        .arg("--preserve")
        .arg(images.file(hex))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    // SAFETY: enter makes system calls only, which allocate nothing and take no lock.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, move || {
            crate::isolation::subordinate::enter(namespace)
        });
    }
    let output = command
        .output()
        .map_err(|error| format!("fsck.erofs: {error}; erofs-utils must be installed"))?;
    drop(holder);
    if !output.status.success() {
        return Err(format!(
            "the image {hex} could not be unpacked: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    std::fs::rename(&partial, &tree).map_err(|error| error.to_string())?;
    Ok(tree)
}

pub fn merged(lower: &Path, layer: &Path, into: &Path) -> Result<(), String> {
    let root = layer.join("commit");
    std::fs::create_dir_all(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    let kernel = job_sys::ids::euid() == 0;
    let mounted = layer.join("commit-lower");
    if kernel {
        std::fs::create_dir_all(&mounted)
            .map_err(|error| format!("{}: {error}", mounted.display()))?;
    }
    let options = CString::new(format!(
        "lowerdir={},upperdir={},workdir={}{}",
        if kernel { &mounted } else { lower }.display(),
        layer.join("upper").display(),
        layer.join("work").display(),
        if kernel { "" } else { ",userxattr" }
    ))
    .map_err(|_| "a NUL byte in a path".to_owned())?;
    let target = c(&root)?;
    let erofs = if kernel {
        Some((c(lower)?, c(&mounted)?))
    } else {
        None
    };
    let holder = if kernel {
        None
    } else {
        Some(crate::isolation::subordinate::image_holder()?)
    };
    let namespace = holder.as_ref().map(Holder::namespace);
    super::mkfs_usable()?;
    let mut command = std::process::Command::new("mkfs.erofs");
    command
        .args(["--quiet", "-T0", "--mkfs-time", "-Uclear"])
        .arg(into)
        .arg(&root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let layered = move || {
        use job_sys::fs::mount;
        if let Some(namespace) = namespace {
            crate::isolation::subordinate::enter(namespace)?;
        }
        private_mounts()?;
        if let Some((file, lower)) = &erofs {
            mount(
                Some(file),
                lower,
                Some(c"erofs"),
                libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID,
                None,
            )?;
        }
        mount(
            Some(c"overlay"),
            &target,
            Some(c"overlay"),
            libc::MS_RDONLY,
            Some(&options),
        )
    };
    // SAFETY: the closure runs in the child between fork and exec; it makes system calls on values moved into it and takes no lock another thread could hold at the fork.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, layered) };
    let output = command
        .output()
        .map_err(|error| format!("mkfs.erofs: {error}; erofs-utils must be installed"))?;
    drop(holder);
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "the layer could not be made into an image: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn reachable(host: &Path, owner: (u32, u32)) -> Result<(), String> {
    let path = c(host)?;
    // SAFETY: the child makes only system calls and takes no lock until it exits, so a lock another thread held at the fork does not matter.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    if pid == 0 {
        let ok = job_sys::process::become_user(owner.0, owner.1, &[]).is_ok();
        let opened = ok && job_sys::fs::open(&path, libc::O_RDONLY, 0).is_ok();
        job_sys::process::exit_now(i32::from(!opened));
    }
    let status = job_sys::process::wait(pid, 0).map_or(-1, |(_, status)| status);
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        Ok(())
    } else {
        Err(format!(
            "--fs {}: uid {} cannot open it, so it is not shown to the Job",
            host.display(),
            owner.0
        ))
    }
}

impl Prepared {
    pub fn new(
        state: &Path,
        digest: &str,
        job_dir: &Path,
        inside: &Path,
        views: &[View],
        owner: (u32, u32),
    ) -> Result<Prepared, String> {
        let images = super::Images::open(state).map_err(|error| error.to_string())?;
        let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
        let kernel = job_sys::ids::euid() == 0;
        let base = job_dir.join("image");
        let (upper, work, root) = (base.join("upper"), base.join("work"), base.join("root"));
        let mounted_lower = base.join("lower");
        for place in [&upper, &work, &root, &mounted_lower] {
            std::fs::create_dir_all(place)
                .map_err(|error| format!("{}: {error}", place.display()))?;
        }
        trust::check(&images.resolve(hex)?, &trust::trusted(&trust::key_places()))?;
        let (holder, lower, erofs) = if kernel {
            let image = images.resolve(hex)?;
            images.verify(&image)?;
            for view in views {
                reachable(&view.host, owner)?;
            }
            (
                None,
                mounted_lower.clone(),
                Some((c(&images.file(hex))?, c(&mounted_lower)?)),
            )
        } else {
            (
                Some(crate::isolation::subordinate::image_holder()?),
                tree(&images, hex)?,
                None,
            )
        };
        let namespace = holder.as_ref().map(Holder::namespace);
        let options = format!(
            "lowerdir={},upperdir={},workdir={}{}",
            lower.display(),
            upper.display(),
            work.display(),
            if kernel { "" } else { ",userxattr" }
        );
        let mut places = Vec::new();
        for place in PLACES.iter().filter(|place| **place != "tmp") {
            places.push((c(&Path::new("/").join(place))?, c(&root.join(place))?));
        }
        let mut mounted = Vec::new();
        for view in views {
            let host = std::fs::canonicalize(&view.host)
                .map_err(|error| format!("--fs {}: {error}", view.host.display()))?;
            let target = root.join(view.inside.strip_prefix("/").unwrap_or(&view.inside));
            let mut parents = Vec::new();
            let mut walked = root.clone();
            if let Some(parent) = view.inside.parent() {
                for part in parent.components().skip(1) {
                    walked.push(part);
                    parents.push(c(&walked)?);
                }
            }
            mounted.push(Mounted {
                source: c(&host)?,
                target: c(&target)?,
                parents,
                file: !host.is_dir(),
                writable: view.writable,
            });
        }
        let resolv = Path::new("/etc/resolv.conf");
        let resolv = if resolv.exists() {
            Some((c(resolv)?, c(&root.join("etc/resolv.conf"))?))
        } else {
            None
        };
        Ok(Prepared {
            holder,
            entry: Entry {
                namespace,
                erofs,
                root: c(&root)?,
                overlay_options: CString::new(options)
                    .map_err(|_| "a NUL byte in a path".to_owned())?,
                places,
                tmp: c(&root.join("tmp"))?,
                resolv,
                views: mounted,
                inside: c(inside)?,
            },
        })
    }
}

impl Entry {
    pub fn enter(&self) -> io::Result<()> {
        use job_sys::fs::{change_directory, create, make_directory, mount, pivot_root, unmount};
        if let Some(namespace) = self.namespace {
            crate::isolation::subordinate::enter(namespace)?;
        }
        private_mounts()?;
        if let Some((file, lower)) = &self.erofs {
            mount(
                Some(file),
                lower,
                Some(c"erofs"),
                libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID,
                None,
            )?;
        }
        mount(
            Some(c"overlay"),
            &self.root,
            Some(c"overlay"),
            0,
            Some(&self.overlay_options),
        )?;
        for (_, target) in &self.places {
            let _ = make_directory(target, 0o755);
        }
        let _ = make_directory(&self.tmp, 0o1777);
        for (source, target) in &self.places {
            mount(
                Some(source),
                target,
                None,
                libc::MS_BIND | libc::MS_REC,
                None,
            )?;
        }
        mount(
            Some(c"tmpfs"),
            &self.tmp,
            Some(c"tmpfs"),
            libc::MS_NOSUID | libc::MS_NODEV,
            Some(c"mode=1777"),
        )?;
        for view in &self.views {
            for parent in &view.parents {
                let _ = make_directory(parent, 0o755);
            }
            if view.file {
                let _ = create(&view.target, 0o644);
            } else {
                let _ = make_directory(&view.target, 0o755);
            }
            mount(
                Some(&view.source),
                &view.target,
                None,
                libc::MS_BIND | libc::MS_REC,
                None,
            )?;
            if !view.writable {
                mount(
                    None,
                    &view.target,
                    None,
                    libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                    None,
                )?;
            }
        }
        if let Some((source, target)) = &self.resolv
            && create(target, 0o644).is_ok()
        {
            let _ = mount(Some(source), target, None, libc::MS_BIND, None);
        }
        change_directory(&self.root)?;
        pivot_root(c".", c".")?;
        unmount(c".", libc::MNT_DETACH)?;
        change_directory(&self.inside)
    }
}

fn private_mounts() -> io::Result<()> {
    // SAFETY: unshare takes flags only and touches no memory.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(io::Error::last_os_error());
    }
    job_sys::fs::mount(None, c"/", None, libc::MS_REC | libc::MS_PRIVATE, None)
}
