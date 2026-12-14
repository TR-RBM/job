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

pub(crate) fn enter_namespace(namespace: RawFd) -> io::Result<()> {
    unsafe {
        if libc::setns(namespace, libc::CLONE_NEWUSER) != 0
            || libc::setgroups(0, std::ptr::null()) != 0
            || libc::setresgid(0, 0, 0) != 0
            || libc::setresuid(0, 0, 0) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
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
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, move || {
            enter_namespace(namespace)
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
    let kernel = unsafe { libc::geteuid() } == 0;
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
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, move || {
            if let Some(namespace) = namespace {
                enter_namespace(namespace)?;
            }
            if libc::unshare(libc::CLONE_NEWNS) != 0
                || libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if let Some((file, lower)) = &erofs
                && libc::mount(
                    file.as_ptr(),
                    lower.as_ptr(),
                    c"erofs".as_ptr(),
                    libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID,
                    std::ptr::null(),
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::mount(
                c"overlay".as_ptr(),
                target.as_ptr(),
                c"overlay".as_ptr(),
                libc::MS_RDONLY,
                options.as_ptr().cast(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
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
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    if pid == 0 {
        unsafe {
            let ok = libc::setgroups(0, std::ptr::null()) == 0
                && libc::setresgid(owner.1, owner.1, owner.1) == 0
                && libc::setresuid(owner.0, owner.0, owner.0) == 0;
            let fd = if ok {
                libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
            } else {
                -1
            };
            libc::_exit(i32::from(fd < 0));
        }
    }
    let mut status = 0;
    unsafe { libc::waitpid(pid, &mut status, 0) };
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
        let kernel = unsafe { libc::geteuid() } == 0;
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
        let fail = || Err(io::Error::last_os_error());
        if let Some(namespace) = self.namespace {
            enter_namespace(namespace)?;
        }
        unsafe {
            if libc::unshare(libc::CLONE_NEWNS) != 0
                || libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                ) != 0
            {
                return fail();
            }
            if let Some((file, lower)) = &self.erofs
                && libc::mount(
                    file.as_ptr(),
                    lower.as_ptr(),
                    c"erofs".as_ptr(),
                    libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID,
                    std::ptr::null(),
                ) != 0
            {
                return fail();
            }
            if libc::mount(
                c"overlay".as_ptr(),
                self.root.as_ptr(),
                c"overlay".as_ptr(),
                0,
                self.overlay_options.as_ptr().cast(),
            ) != 0
            {
                return fail();
            }
            for (_, target) in &self.places {
                libc::mkdir(target.as_ptr(), 0o755);
            }
            libc::mkdir(self.tmp.as_ptr(), 0o1777);
            for (source, target) in &self.places {
                if libc::mount(
                    source.as_ptr(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND | libc::MS_REC,
                    std::ptr::null(),
                ) != 0
                {
                    return fail();
                }
            }
            if libc::mount(
                c"tmpfs".as_ptr(),
                self.tmp.as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                c"mode=1777".as_ptr().cast(),
            ) != 0
            {
                return fail();
            }
            for view in &self.views {
                for parent in &view.parents {
                    libc::mkdir(parent.as_ptr(), 0o755);
                }
                if view.file {
                    let fd = libc::open(
                        view.target.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC,
                        0o644,
                    );
                    if fd >= 0 {
                        libc::close(fd);
                    }
                } else {
                    libc::mkdir(view.target.as_ptr(), 0o755);
                }
                if libc::mount(
                    view.source.as_ptr(),
                    view.target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND | libc::MS_REC,
                    std::ptr::null(),
                ) != 0
                {
                    return fail();
                }
                if !view.writable
                    && libc::mount(
                        std::ptr::null(),
                        view.target.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                        std::ptr::null(),
                    ) != 0
                {
                    return fail();
                }
            }
            if let Some((source, target)) = &self.resolv {
                let fd = libc::open(
                    target.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC,
                    0o644,
                );
                if fd >= 0 {
                    libc::close(fd);
                    libc::mount(
                        source.as_ptr(),
                        target.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND,
                        std::ptr::null(),
                    );
                }
            }
            if libc::chdir(self.root.as_ptr()) != 0
                || libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) != 0
                || libc::umount2(c".".as_ptr(), libc::MNT_DETACH) != 0
                || libc::chdir(self.inside.as_ptr()) != 0
            {
                return fail();
            }
        }
        Ok(())
    }
}
